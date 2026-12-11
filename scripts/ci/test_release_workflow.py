"""Release-workflow checks using the actual run blocks and local stand-ins."""

import hashlib
import importlib.util
import os
from pathlib import Path
import re
import shutil
import subprocess
import tarfile
import tempfile
import unittest


ROOT = Path(__file__).resolve().parents[2]
WORKFLOW = ROOT / ".github/workflows/release.yml"
BASH = (str(Path(os.environ.get("ProgramFiles", "C:/Program Files")) / "Git/bin/bash.exe")
        if os.name == "nt" else shutil.which("bash"))


def bash_path(path):
    value = Path(path).resolve().as_posix()
    if os.name == "nt":
        return "/" + value[0].lower() + value[2:]
    return value


def job_text(name):
    text = WORKFLOW.read_text(encoding="utf-8")
    match = re.search(r"^  " + re.escape(name) + r":\n(.*?)(?=^  [a-z][\w-]*:|\Z)",
                      text, re.M | re.S)
    if not match:
        raise AssertionError(f"missing workflow job {name}")
    return match.group(1)


def run_block(job, name):
    lines = job_text(job).splitlines()
    marker = "      - name: " + name
    start = lines.index(marker) + 1
    for index in range(start, len(lines)):
        line = lines[index]
        if line.startswith("      - "):
            break
        if line.startswith("        run: "):
            value = line[len("        run: "):]
            if value != "|":
                return value + "\n"
            body = []
            for following in lines[index + 1:]:
                if following and not following.startswith("          "):
                    break
                body.append(following[10:])
            return "\n".join(body) + "\n"
    raise AssertionError(f"missing run block {job}/{name}")


class WorkflowContractTests(unittest.TestCase):
    @unittest.skipUnless(importlib.util.find_spec("yaml"), "PyYAML is unavailable")
    def test_yaml_parses(self):
        import yaml
        with WORKFLOW.open(encoding="utf-8") as source:
            self.assertIn("jobs", yaml.safe_load(source))

    def test_macos_architectures_and_smoke_precede_packaging(self):
        job = job_text("build-macos")
        self.assertIn("target: x86_64-apple-darwin\n            runner: macos-15-intel", job)
        self.assertIn("target: aarch64-apple-darwin\n            runner: macos-15", job)
        self.assertIn("fail-fast: false", job)
        self.assertEqual(run_block("build-linux", "Check the tag matches the crate version"),
                         run_block("build-macos", "Check the tag matches the crate version"))
        self.assertIn("SKIP_DOCKER=1 bash scripts/ci/deploy-smoke.sh target/release/albedo",
                      run_block("build-macos", "Serve smoke"))
        self.assertLess(job.index("name: Serve smoke"), job.index("name: Package"))
        self.assertIn("cargo build --release --locked -p albedo-server --bin albedo",
                      run_block("build-macos", "Build"))

    def test_publication_is_tag_only_and_draft(self):
        job = job_text("release")
        self.assertIn("if: github.ref_type == 'tag'", job)
        self.assertIn("needs: [build-linux, build-macos, build-windows, image]", job)
        self.assertIn("draft: true", job)
        self.assertIn("files: dist/*", job)
        self.assertIn("not signed or notarised", job)


@unittest.skipUnless(BASH and Path(BASH).exists(), "bash is required")
class WorkflowRunTests(unittest.TestCase):
    def setUp(self):
        self.temporary = tempfile.TemporaryDirectory(prefix="albedo-release-")
        self.addCleanup(self.temporary.cleanup)
        self.work = Path(self.temporary.name)

    def run_step(self, job, name, **environment):
        script = self.work / "step.sh"
        script.write_bytes(run_block(job, name).encode("utf-8"))
        env = dict(os.environ, **environment)
        return subprocess.run([BASH, "--noprofile", "--norc", "-eo", "pipefail",
                               bash_path(script)], cwd=self.work, env=env,
                              capture_output=True, text=True, timeout=30)

    def fake_binary(self):
        binary = self.work / "target/release/albedo"
        binary.parent.mkdir(parents=True, exist_ok=True)
        binary.write_bytes(b'''#!/bin/sh
set -eu
case "$1" in
  --version) printf 'albedo %s\n' "$FAKE_VERSION" ;;
  completions) [ "$2" != "$FAIL_COMPLETION" ]; printf 'completion for %s\n' "$2" ;;
  init) mkdir -p "$2" ;;
  build) : ;;
  *) exit 9 ;;
esac
''')
        binary.chmod(0o755)
        return binary

    def test_tag_check_rejects_mismatch_and_accepts_rehearsal(self):
        (self.work / "Cargo.toml").write_text('[package]\nversion = "1.2.3"\n')
        for job in ("build-linux", "build-macos", "build-windows"):
            for kind, ref, accepted in (("tag", "v9.9.9", False),
                                        ("tag", "v1.2.3", True),
                                        ("branch", "main", True)):
                with self.subTest(job=job, kind=kind, ref=ref):
                    output = self.work / "github-env"
                    output.unlink(missing_ok=True)
                    result = self.run_step(job, "Check the tag matches the crate version",
                                           GITHUB_REF_TYPE=kind, GITHUB_REF_NAME=ref,
                                           GITHUB_ENV=bash_path(output))
                    self.assertEqual(result.returncode == 0, accepted, result.stdout + result.stderr)
                    if accepted:
                        self.assertEqual(output.read_text(), "VERSION=1.2.3\n")
                    else:
                        self.assertFalse(output.exists())

    def test_macos_smoke_rejects_wrong_version_and_failed_completions(self):
        self.fake_binary()
        for version, failure, accepted in (("9.9.9", "", False),
                                            ("1.2.3", "fish", False),
                                            ("1.2.3", "", True)):
            with self.subTest(version=version, failure=failure):
                result = self.run_step("build-macos", "Smoke test and generate completions",
                                       VERSION="1.2.3", FAKE_VERSION=version,
                                       FAIL_COMPLETION=failure)
                self.assertEqual(result.returncode == 0, accepted, result.stdout + result.stderr)
        for name in ("albedo.bash", "_albedo", "albedo.fish", "_albedo.ps1"):
            self.assertTrue((self.work / "stage/completions" / name).stat().st_size)

    def test_macos_packages_both_targets_with_matching_checksum_and_contents(self):
        self.fake_binary()
        for document in ("LICENSE.md", "README.md"):
            (self.work / document).write_text(document)
        completions = self.work / "stage/completions"
        completions.mkdir(parents=True)
        for name in ("albedo.bash", "_albedo", "albedo.fish", "_albedo.ps1"):
            (completions / name).write_text(name)
        for target in ("x86_64-apple-darwin", "aarch64-apple-darwin"):
            with self.subTest(target=target):
                result = self.run_step("build-macos", "Package", VERSION="1.2.3", TARGET=target)
                self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
                name = "albedo-1.2.3-" + target
                archive = self.work / "dist" / (name + ".tar.gz")
                expected = hashlib.sha256(archive.read_bytes()).hexdigest()
                actual, filename = Path(str(archive) + ".sha256").read_text().split()
                self.assertEqual(actual, expected)
                self.assertEqual(filename.lstrip("*"), archive.name)
                with tarfile.open(archive) as contents:
                    self.assertEqual(contents.extractfile(name + "/albedo").read(),
                                     (self.work / "target/release/albedo").read_bytes())
                    self.assertEqual(contents.getmember(name + "/albedo").mode & 0o777, 0o755)
                    for document in ("LICENSE.md", "README.md"):
                        self.assertIsNotNone(contents.extractfile(name + "/" + document))
                    for completion in completions.iterdir():
                        self.assertIsNotNone(contents.extractfile(name + "/completions/" + completion.name))

    def publish_fixture(self):
        dist = self.work / "dist"
        dist.mkdir()
        install = self.work / "install"
        install.mkdir()
        for filename in ("install.sh", "install.ps1"):
            shutil.copyfile(ROOT / "install" / filename, install / filename)
        targets = ("x86_64-unknown-linux-gnu", "aarch64-unknown-linux-gnu",
                   "x86_64-apple-darwin", "aarch64-apple-darwin")
        assets = ["albedo-1.2.3-" + target + ".tar.gz" for target in targets]
        assets += ["albedo-1.2.3-x86_64-pc-windows-msvc.zip", "AlBDO-1.2.3-x64.msi"]
        for filename in assets:
            payload = filename.encode()
            (dist / filename).write_bytes(payload)
            (dist / (filename + ".sha256")).write_text(
                hashlib.sha256(payload).hexdigest() + "  " + filename + "\n")
        result = self.run_step("release", "SHA256SUMS and install scripts")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        sums = {}
        for line in (dist / "SHA256SUMS").read_text().splitlines():
            digest, filename = line.split(None, 1)
            filename = filename.lstrip("*")
            sums[filename] = digest
            self.assertEqual(digest, hashlib.sha256((dist / filename).read_bytes()).hexdigest())
        return dist, sums

    def test_publish_checksums_all_archives_and_installer_scripts(self):
        _, sums = self.publish_fixture()
        self.assertGreaterEqual(len(sums), 8)
        self.assertIn("install.sh", sums)
        self.assertIn("install.ps1", sums)
        self.assertIn("albedo-1.2.3-aarch64-apple-darwin.tar.gz", sums)
        self.assertIn("albedo-1.2.3-x86_64-apple-darwin.tar.gz", sums)

    def test_publish_checksums_every_attached_asset_except_itself(self):
        dist, sums = self.publish_fixture()
        attached = {path.name for path in dist.iterdir() if path.name != "SHA256SUMS"}
        self.assertEqual(set(sums), attached)


if __name__ == "__main__":
    unittest.main()
