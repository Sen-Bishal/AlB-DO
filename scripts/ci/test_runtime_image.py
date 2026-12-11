"""Runtime-image release falsifiers using the workflow's actual shell blocks."""

from concurrent.futures import ThreadPoolExecutor
import io
import os
from pathlib import Path
import re
import subprocess
import tarfile
import tempfile
import unittest

from test_release_workflow import BASH, ROOT, bash_path, job_text, run_block


@unittest.skipUnless(BASH and Path(BASH).exists(), "bash is required")
class RuntimeImageTests(unittest.TestCase):
    def setUp(self):
        self.temporary = tempfile.TemporaryDirectory(prefix="albedo image release ")
        self.addCleanup(self.temporary.cleanup)
        self.work = Path(self.temporary.name)
        (self.work / "archives").mkdir()
        (self.work / "install/docker").mkdir(parents=True)
        (self.work / "install/docker/Dockerfile.runtime").write_bytes(
            (ROOT / "install/docker/Dockerfile.runtime").read_bytes())

    def fixture(self, version="1.2.3-rc.1", size=32):
        (self.work / "Cargo.toml").write_bytes(
            ('[workspace.package]\nversion = "' + version + '"\n').encode())
        self.payloads = {}
        for platform, arch in (("amd64", "x86_64"), ("arm64", "aarch64")):
            name = "albedo-" + version + "-" + arch + "-unknown-linux-gnu"
            payload = (platform.encode() + b"\0") * size
            self.payloads[platform] = payload
            with tarfile.open(self.work / "archives" / (name + ".tar.gz"), "w:gz") as archive:
                member = tarfile.TarInfo(name + "/albedo")
                member.size = len(payload)
                member.mode = 0o755
                archive.addfile(member, io.BytesIO(payload))
        return version

    def step(self, name, **environment):
        script = self.work / "step.sh"
        script.write_bytes(run_block("image", name).encode())
        return subprocess.run([BASH, "--noprofile", "--norc", "-eo", "pipefail",
                               bash_path(script)], cwd=self.work,
                              env=dict(os.environ, **environment), capture_output=True,
                              text=True, timeout=30)

    def layout(self):
        return self.step("Lay out one binary per platform",
                         GITHUB_ENV=bash_path(self.work / "github-env"))

    def test_both_archives_keep_exact_bytes_in_space_path(self):
        self.fixture()
        result = self.layout()
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        for platform, payload in self.payloads.items():
            self.assertEqual((self.work / "image/bin" / platform / "albedo").read_bytes(), payload)
        self.assertEqual((self.work / "image/Dockerfile").read_bytes(),
                         (ROOT / "install/docker/Dockerfile.runtime").read_bytes())

    def test_prerelease_has_no_latest_tag(self):
        self.fixture()
        result = self.layout()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual((self.work / "github-env").read_text().splitlines(),
                         ["VERSION=1.2.3-rc.1", "TAGS=ghcr.io/sen-bishal/albedo:1.2.3-rc.1"])

    def test_stable_also_has_latest_tag(self):
        self.fixture("1.2.3")
        self.assertEqual(self.layout().returncode, 0)
        self.assertIn("TAGS=ghcr.io/sen-bishal/albedo:1.2.3,ghcr.io/sen-bishal/albedo:latest",
                      (self.work / "github-env").read_text())

    def test_missing_arm_archive_fails_before_tags_are_exported(self):
        self.fixture()
        next((self.work / "archives").glob("*aarch64*.tar.gz")).unlink()
        self.assertNotEqual(self.layout().returncode, 0)
        self.assertNotIn("TAGS=", (self.work / "github-env").read_text())

    def test_corrupt_archive_fails_before_tags_are_exported(self):
        self.fixture()
        next((self.work / "archives").glob("*x86_64*.tar.gz")).write_bytes(b"truncated tar")
        self.assertNotEqual(self.layout().returncode, 0)
        self.assertNotIn("TAGS=", (self.work / "github-env").read_text())

    def test_missing_binary_fails_before_tags_are_exported(self):
        self.fixture()
        archive = next((self.work / "archives").glob("*aarch64*.tar.gz"))
        with tarfile.open(archive, "w:gz"):
            pass
        self.assertNotEqual(self.layout().returncode, 0)
        self.assertNotIn("TAGS=", (self.work / "github-env").read_text())

    def test_failed_layout_can_restart_in_a_fresh_runner(self):
        self.fixture()
        next((self.work / "archives").glob("*aarch64*.tar.gz")).unlink()
        self.assertNotEqual(self.layout().returncode, 0)
        # A GitHub job rerun uses a new workspace, not the half-written context.
        with tempfile.TemporaryDirectory(prefix="albedo-image-retry-") as retry:
            previous = self.work
            try:
                self.work = Path(retry)
                (self.work / "archives").mkdir()
                (self.work / "install/docker").mkdir(parents=True)
                (self.work / "install/docker/Dockerfile.runtime").write_bytes(
                    (ROOT / "install/docker/Dockerfile.runtime").read_bytes())
                self.fixture()
                self.assertEqual(self.layout().returncode, 0)
            finally:
                self.work = previous

    def test_large_payload_is_not_truncated(self):
        self.fixture(size=1024 * 1024)
        result = self.layout()
        self.assertEqual(result.returncode, 0, result.stderr)
        for platform, payload in self.payloads.items():
            self.assertEqual((self.work / "image/bin" / platform / "albedo").read_bytes(), payload)

    def test_image_run_rejects_wrong_empty_and_failed_version_output(self):
        shim = self.work / "shims"
        shim.mkdir()
        docker = shim / "docker"
        docker.write_bytes(b'#!/bin/sh\nprintf "%s" "$DOCKER_OUTPUT"\nexit "$DOCKER_EXIT"\n')
        docker.chmod(0o755)
        for output, code, accepted in (("albedo 1.2.3", "0", True),
                                       ("albedo 9.9.9", "0", False),
                                       ("", "0", False),
                                       ("albedo 1.2.3", "7", False),
                                       ("albedo 1.2.3\nextra", "0", False)):
            with self.subTest(output=output, code=code):
                result = self.step("Run it", VERSION="1.2.3", DOCKER_OUTPUT=output,
                                   DOCKER_EXIT=code, PATH=bash_path(shim) + os.pathsep + os.environ["PATH"])
                self.assertEqual(result.returncode == 0, accepted, result.stdout + result.stderr)

    def test_parallel_layouts_use_independent_workspaces(self):
        def layout_once(version):
            case = RuntimeImageTests("test_both_archives_keep_exact_bytes_in_space_path")
            case.setUp()
            try:
                case.fixture(version)
                result = case.layout()
                self.assertEqual(result.returncode, 0, result.stderr)
                return (case.work / "github-env").read_text()
            finally:
                case.doCleanups()
        versions = ["1.2.3-rc.1", "1.2.4-rc.2"]
        with ThreadPoolExecutor(max_workers=2) as pool:
            outputs = list(pool.map(layout_once, versions))
        for version, output in zip(versions, outputs):
            self.assertIn("VERSION=" + version + "\n", output)
            self.assertIn("TAGS=ghcr.io/sen-bishal/albedo:" + version + "\n", output)


class RuntimeImageContractTests(unittest.TestCase):
    def test_native_linux_targets_and_release_gates(self):
        linux = job_text("build-linux")
        self.assertIn("container: rust:1-bookworm", linux)
        for target, runner in (("x86_64", "ubuntu-latest"), ("aarch64", "ubuntu-24.04-arm")):
            self.assertIn("target: " + target + "-unknown-linux-gnu\n            runner: " + runner, linux)
        self.assertLess(linux.index("name: Serve smoke"), linux.index("name: Package"))
        self.assertIn("needs: [build-linux]", job_text("image"))
        self.assertIn("needs: [build-linux, build-macos, build-windows, image]", job_text("release"))

    def test_platforms_permissions_and_checks_precede_publication(self):
        image = job_text("image")
        self.assertIn("packages: write", image)
        self.assertIn("platforms: linux/amd64,linux/arm64", image)
        self.assertLess(image.index("name: Run it"), image.index("name: Log in to GHCR"))
        self.assertIn("load: true", image)
        self.assertIn("org.opencontainers.image.source=https://github.com/Sen-Bishal/AlB-DO", image)

    def test_runtime_base_arch_selection_and_runtime_dependencies(self):
        dockerfile = (ROOT / "install/docker/Dockerfile.runtime").read_text()
        self.assertIn("FROM debian:bookworm-slim", dockerfile)
        self.assertIn("ca-certificates wget", dockerfile)
        self.assertIn("ARG TARGETARCH\nCOPY bin/${TARGETARCH}/albedo /usr/local/bin/albedo", dockerfile)
        self.assertIn("chmod 755 /usr/local/bin/albedo && albedo --version", dockerfile)

    def test_manual_tag_rehearsal_cannot_authenticate_push_or_create_release(self):
        # workflow_dispatch accepts tags as well as branches. All three external
        # publication gates must require the push event, not just a tag ref.
        image = job_text("image")
        login = re.search(r"- name: Log in to GHCR\n\s+if: (.+)", image).group(1)
        push = re.search(r"^\s+push: (.+)$", image, re.M).group(1)
        release = re.search(r"^\s+if: (.+)$", job_text("release"), re.M).group(1)
        for name, expression in (("login", login), ("push", push), ("release", release)):
            with self.subTest(gate=name):
                expression = expression.removeprefix("${{").removesuffix("}}").strip()
                for event, kind, expected in (("workflow_dispatch", "branch", False),
                                               ("workflow_dispatch", "tag", False),
                                               ("push", "branch", False),
                                               ("push", "tag", True)):
                    actual = eval(expression.replace("github.event_name", repr(event))
                                  .replace("github.ref_type", repr(kind))
                                  .replace("&&", " and "), {"__builtins__": {}})
                    self.assertEqual(actual, expected, (name, event, kind, expression))


if __name__ == "__main__":
    unittest.main()
