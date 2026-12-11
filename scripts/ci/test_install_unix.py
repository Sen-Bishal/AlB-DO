"""Local HTTP tests for the real Unix installer (Git Bash can simulate uname)."""

from concurrent.futures import ThreadPoolExecutor
from functools import partial
import hashlib
from http.server import SimpleHTTPRequestHandler, ThreadingHTTPServer
import io
import os
from pathlib import Path
import shutil
import subprocess
import tarfile
import tempfile
import threading
import unittest

ROOT = Path(__file__).resolve().parents[2]
BASH = (str(Path(os.environ.get("ProgramFiles", "C:/Program Files")) / "Git/bin/bash.exe")
        if os.name == "nt" else shutil.which("bash"))


def shell_path(path):
    value = Path(path).resolve().as_posix()
    return "/" + value[0].lower() + value[2:] if os.name == "nt" else value


class QuietHandler(SimpleHTTPRequestHandler):
    def log_message(self, *args):
        pass


@unittest.skipUnless(BASH and Path(BASH).exists(), "bash is required")
class UnixInstallerTests(unittest.TestCase):
    def setUp(self):
        # The system temp directory, not the checkout: a cleanup that fails
        # must not leave an unreadable directory in the repository.
        self.temporary = tempfile.TemporaryDirectory(prefix="albedo-install-unix-")
        self.addCleanup(self.temporary.cleanup)
        self.base = Path(self.temporary.name)
        self.host = self.base / "host"
        self.host.mkdir()
        self.commands = self.base / "commands"
        self.commands.mkdir()
        self.dest = self.base / "destination with spaces"
        self.executable("uname", '#!/bin/sh\ncase "$1" in -s) echo "$TEST_OS";; -m) echo "$TEST_ARCH";; esac\n')
        self.server = ThreadingHTTPServer(("127.0.0.1", 0), partial(QuietHandler, directory=str(self.host)))
        self.thread = threading.Thread(target=self.server.serve_forever, daemon=True)
        self.thread.start()
        self.addCleanup(self.stop_server)

    def stop_server(self):
        self.server.shutdown()
        self.server.server_close()
        self.thread.join()

    def executable(self, name, body):
        path = self.commands / name
        path.write_bytes(body.encode())
        path.chmod(0o755)
        return path

    def archive(self, *, target="x86_64-unknown-linux-gnu", body=None, binary=True):
        name = "albedo-1.0.0-" + target + ".tar.gz"
        body = body if body is not None else b'#!/bin/sh\necho "albedo 1.0.0"\n'
        archive = self.host / name
        with tarfile.open(archive, "w:gz") as tar:
            item = tarfile.TarInfo("albedo-1.0.0/" + ("albedo" if binary else "README.md"))
            item.mode = 0o755
            item.size = len(body)
            tar.addfile(item, io.BytesIO(body))
        digest = hashlib.sha256(archive.read_bytes()).hexdigest()
        (self.host / "SHA256SUMS").write_bytes((digest + "  " + name + "\n").encode())
        return archive

    def install(self, *, system="Linux", arch="x86_64", dest=None, timeout=20, overrides=None):
        env = dict(os.environ, ALBEDO_BASE_URL="http://127.0.0.1:" + str(self.server.server_port),
                   ALBEDO_INSTALL=shell_path(dest or self.dest), TEST_OS=system, TEST_ARCH=arch,
                   PATH=str(self.commands) + os.pathsep + os.environ["PATH"],
                   INSTALL_BARRIER=shell_path(self.base), TEST_COMMANDS=shell_path(self.commands))
        env.update(overrides or {})
        return subprocess.run([BASH, "-c", 'export PATH="$TEST_COMMANDS:$PATH"; exec sh "$1"', "installer-test", shell_path(ROOT / "install/install.sh")], env=env,
                              capture_output=True, text=True, timeout=timeout)

    def old_install(self):
        self.dest.mkdir()
        old = b'#!/bin/sh\necho "albedo old"\n'
        (self.dest / "albedo").write_bytes(old)
        return old

    def assert_refused(self, result, old=None):
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        if old is None:
            self.assertFalse((self.dest / "albedo").exists())
        else:
            self.assertEqual((self.dest / "albedo").read_bytes(), old)

    def test_linux_success_and_space_path(self):
        self.archive()
        result = self.install()
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("installed albedo 1.0.0", result.stdout)
        self.assertTrue((self.dest / "albedo").exists())

    def test_default_destination_is_home_albedo_bin(self):
        self.archive()
        home = self.base / "home"
        self.dest = home / ".albedo/bin"
        result = self.install(overrides={"HOME": shell_path(home), "ALBEDO_INSTALL": ""})
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertTrue((self.dest / "albedo").exists())
        self.assertIn('export PATH="' + shell_path(self.dest) + ':$PATH"', result.stdout)

    def test_latest_and_prerelease_download_urls(self):
        self.archive()
        # Keep real HTTP downloads while redirecting only the public host.
        self.executable("curl", r'''#!/bin/sh
printf '%s\n' "$4" >> "$URL_TRACE"
exec "$REAL_CURL" -fsSL -o "$3" "$LOCAL_SERVER/$(basename "$4")"
''')
        lookup = subprocess.run([BASH, "-c", "command -v curl"], capture_output=True, text=True, check=True)
        trace = self.base / "urls"
        for version, suffix in [("", "latest/download"), ("v1.2.3-rc.1", "download/v1.2.3-rc.1")]:
            with self.subTest(version=version):
                trace.write_bytes(b"")
                result = self.install(overrides={"ALBEDO_BASE_URL": "", "ALBEDO_VERSION": version,
                    "REAL_CURL": lookup.stdout.strip(), "URL_TRACE": shell_path(trace),
                    "LOCAL_SERVER": "http://127.0.0.1:" + str(self.server.server_port)})
                self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
                urls = trace.read_text().splitlines()
                self.assertEqual(len(urls), 2)
                prefix = "https://github.com/Sen-Bishal/AlB-DO/releases/" + suffix + "/"
                self.assertEqual(urls[0], prefix + "SHA256SUMS")
                self.assertEqual(urls[1], prefix + next(self.host.glob("*.tar.gz")).name)

    def test_supported_platform_selection(self):
        for system, arch, target in [
            ("Linux", "aarch64", "aarch64-unknown-linux-gnu"),
            ("Darwin", "arm64", "aarch64-apple-darwin"),
            ("Darwin", "x86_64", "x86_64-apple-darwin"),
        ]:
            with self.subTest(target=target):
                self.archive(target=target)
                result = self.install(system=system, arch=arch)
                self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
                self.assertIn(target, result.stdout)

    def test_tampered_archive_never_installs(self):
        archive = self.archive()
        body = bytearray(archive.read_bytes())
        body[len(body) // 2] ^= 1
        archive.write_bytes(body)
        result = self.install()
        self.assert_refused(result)
        self.assertIn("checksum mismatch", result.stderr)

    def test_tampered_update_preserves_old_binary(self):
        old = self.old_install()
        archive = self.archive()
        archive.write_bytes(archive.read_bytes() + b"tampered")
        self.assert_refused(self.install(), old)

    def test_missing_checksums_preserves_old_binary(self):
        old = self.old_install()
        self.assert_refused(self.install(), old)

    def test_missing_target_preserves_old_binary(self):
        old = self.old_install()
        self.archive(target="aarch64-apple-darwin")
        self.assert_refused(self.install(), old)

    def test_missing_archive_preserves_old_binary(self):
        old = self.old_install()
        self.archive().unlink()
        self.assert_refused(self.install(), old)

    def test_malformed_checksum_is_refused(self):
        self.archive()
        sums = self.host / "SHA256SUMS"
        sums.write_bytes(b"not-a-digest  " + next(self.host.glob("*.tar.gz")).name.encode() + b"\n")
        self.assert_refused(self.install())

    def test_verified_non_archive_is_refused(self):
        old = self.old_install()
        archive = self.archive()
        archive.write_bytes(b"not a tar file")
        (self.host / "SHA256SUMS").write_bytes((hashlib.sha256(archive.read_bytes()).hexdigest() + "  " + archive.name + "\n").encode())
        self.assert_refused(self.install(), old)

    def test_archive_without_binary_is_refused(self):
        old = self.old_install()
        self.archive(binary=False)
        self.assert_refused(self.install(), old)

    def test_unsupported_machine_is_refused(self):
        self.assert_refused(self.install(arch="riscv64"))
        self.assert_refused(self.install(system="FreeBSD"))

    def test_failed_version_probe_preserves_old_binary(self):
        old = self.old_install()
        self.archive(body=b'#!/bin/sh\necho BROKEN >&2\nexit 7\n')
        self.assert_refused(self.install(), old)

    def test_duplicate_target_checksums_are_refused(self):
        old = self.old_install()
        self.archive()
        sums = self.host / "SHA256SUMS"
        sums.write_bytes(sums.read_bytes() * 2)
        self.assert_refused(self.install(), old)

    def test_interrupted_probe_preserves_old_install_and_restart_succeeds(self):
        old = self.old_install()
        self.archive(body=b'#!/bin/sh\nkill -TERM "$PPID"\nexit 0\n')
        self.assert_refused(self.install(), old)
        self.assertEqual(list(self.dest.glob(".albedo.*")), [])
        self.archive()
        result = self.install()
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

    def test_large_verified_payload(self):
        self.archive(body=b'#!/bin/sh\necho "albedo 1.0.0"\nexit 0\n#' + b'x' * (8 * 1024 * 1024))
        result = self.install()
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertGreater((self.dest / "albedo").stat().st_size, 8 * 1024 * 1024)

    def test_directory_at_binary_path_is_refused(self):
        self.archive()
        binary_directory = self.dest / "albedo"
        binary_directory.mkdir(parents=True)
        marker = binary_directory / "keep"
        marker.write_bytes(b"untouched")
        result = self.install()
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(list(binary_directory.iterdir()), [marker])
        self.assertEqual(marker.read_bytes(), b"untouched")

    def test_shared_staging_hardlink_is_not_overwritten(self):
        self.archive()
        self.dest.mkdir()
        victim = self.base / "unrelated-file"
        victim.write_bytes(b"do not overwrite")
        os.link(victim, self.dest / "albedo.tmp")
        result = self.install()
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(victim.read_bytes(), b"do not overwrite")

    def test_concurrent_installers_use_independent_staging(self):
        self.archive()
        self.executable("cp", r'''#!/bin/sh
/usr/bin/cp "$@" || exit
: > "$INSTALL_BARRIER/ready.$PPID"
i=0
while [ "$(find "$INSTALL_BARRIER" -maxdepth 1 -name 'ready.*' | wc -l)" -lt 2 ]; do
  i=$((i + 1)); [ "$i" -lt 150 ] || exit 9
  sleep 0.05
done
''')
        with ThreadPoolExecutor(max_workers=2) as workers:
            futures = [workers.submit(self.install) for _ in range(2)]
            results = [future.result() for future in futures]
        for result in results:
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual((self.dest / "albedo").read_bytes(), b'#!/bin/sh\necho "albedo 1.0.0"\n')


if __name__ == "__main__":
    unittest.main()
