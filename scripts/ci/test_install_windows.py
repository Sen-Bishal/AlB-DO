"""Local HTTP adversarial checks for the Windows release installer (stdlib only)."""

from concurrent.futures import ThreadPoolExecutor
import ctypes
import functools
import hashlib
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import threading
import unittest
from http.server import SimpleHTTPRequestHandler, ThreadingHTTPServer
import zipfile

ROOT = Path(__file__).resolve().parents[2]
INSTALLER = ROOT / "install" / "install.ps1"
POWERSHELL = shutil.which("powershell")
CSC = Path(os.environ.get("WINDIR", "C:/Windows")) / "Microsoft.NET/Framework64/v4.0.30319/csc.exe"
ASSET = "albedo-test-x86_64-pc-windows-msvc.zip"


class QuietHandler(SimpleHTTPRequestHandler):
    def log_message(self, *args):
        pass


@unittest.skipUnless(os.name == "nt" and POWERSHELL and CSC.exists(), "requires Windows PowerShell and .NET Framework compiler")
class WindowsInstallerTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.temp = tempfile.TemporaryDirectory(prefix="albedo-installer-test-")
        cls.base = Path(cls.temp.name)
        cls.good = cls.compile("good", 0)
        cls.bad = cls.compile("bad", 23)
        cls.killer = cls.compile("killer", 0, 'System.Diagnostics.Process.GetProcessById(int.Parse(Environment.GetEnvironmentVariable("ALBEDO_TEST_PARENT_PID"))).Kill();')

    @classmethod
    def tearDownClass(cls):
        cls.temp.cleanup()

    @classmethod
    def compile(cls, name, code, statement=""):
        source = cls.base / (name + ".cs")
        output = cls.base / (name + ".exe")
        source.write_text('using System; class Program { static int Main(string[] args) { ' + statement + ' Console.WriteLine("albedo fixture"); return ' + str(code) + '; } }')
        subprocess.run([str(CSC), "/nologo", "/out:" + str(output), str(source)], check=True, capture_output=True)
        return output.read_bytes()

    def setUp(self):
        self.case = Path(self.enterContext(tempfile.TemporaryDirectory(prefix="case-", dir=self.base)))
        self.web = self.case / "web"
        self.web.mkdir()
        self.dest = self.case / "install space 雪 [literal]"
        self.tmp = self.case / "temp"
        self.tmp.mkdir()
        self.archive(self.good)
        handler = functools.partial(QuietHandler, directory=str(self.web))
        self.server = ThreadingHTTPServer(("127.0.0.1", 0), handler)
        self.thread = threading.Thread(target=self.server.serve_forever, daemon=True)
        self.thread.start()
        self.addCleanup(self.stop_server)

    def stop_server(self):
        self.server.shutdown()
        self.server.server_close()
        self.thread.join()

    def archive(self, executable, filename="albedo.exe"):
        with zipfile.ZipFile(self.web / ASSET, "w", zipfile.ZIP_DEFLATED) as archive:
            if filename:
                archive.writestr("albedo-test/" + filename, executable)
        self.sums()

    def sums(self, text=None):
        if text is None:
            text = hashlib.sha256((self.web / ASSET).read_bytes()).hexdigest() + "  " + ASSET + "\r\n"
        (self.web / "SHA256SUMS").write_bytes(text.encode())

    def run_installer(self, check_cleanup=True, overrides=None, export_parent_pid=False):
        env = os.environ.copy()
        env.update(ALBEDO_BASE_URL=f"http://127.0.0.1:{self.server.server_port}", ALBEDO_INSTALL=str(self.dest), ALBEDO_NO_MODIFY_PATH="1", TEMP=str(self.tmp), TMP=str(self.tmp))
        env.update(overrides or {})
        command = [POWERSHELL, "-NoProfile", "-ExecutionPolicy", "Bypass"]
        if export_parent_pid:
            command += ["-Command", "$env:ALBEDO_TEST_PARENT_PID=$PID; & '" + str(INSTALLER) + "'"]
        else:
            command += ["-File", str(INSTALLER)]
        result = subprocess.run(command, env=env, capture_output=True, text=True, encoding="utf-8", errors="replace", timeout=30)
        if check_cleanup:
            self.assertEqual(list(self.tmp.iterdir()), [], result.stdout + result.stderr)
        return result

    def old_install(self):
        self.dest.mkdir()
        (self.dest / "albedo.exe").write_bytes(b"previous installation")

    def assert_refused(self, result):
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual((self.dest / "albedo.exe").read_bytes(), b"previous installation")

    def test_parser(self):
        command = "$t=$null;$e=$null;[System.Management.Automation.Language.Parser]::ParseFile('" + str(INSTALLER) + "',[ref]$t,[ref]$e)|Out-Null; $e; exit $e.Count"
        result = subprocess.run([POWERSHELL, "-NoProfile", "-Command", command], capture_output=True, text=True)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

    def test_success_with_crlf_checksums_and_unicode_space_brackets_destination(self):
        result = self.run_installer()
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual((self.dest / "albedo.exe").read_bytes(), self.good)
        self.assertIn("albedo fixture", result.stdout)

    def test_default_destination_is_localappdata_albedo_bin(self):
        localappdata = self.case / "local app data"
        self.dest = localappdata / "albedo" / "bin"
        result = self.run_installer(overrides={"ALBEDO_INSTALL": "", "LOCALAPPDATA": str(localappdata)})
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual((self.dest / "albedo.exe").read_bytes(), self.good)

    def test_tampered_archive_does_not_create_a_fresh_destination(self):
        with (self.web / ASSET).open("ab") as archive:
            archive.write(b"tampered")
        result = self.run_installer()
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertFalse(self.dest.exists())

    def test_tampered_archive_preserves_existing_install(self):
        self.old_install()
        data = bytearray((self.web / ASSET).read_bytes())
        data[len(data) // 2] ^= 1
        (self.web / ASSET).write_bytes(data)
        self.assert_refused(self.run_installer())

    def test_missing_target_preserves_existing_install(self):
        self.old_install()
        self.sums("a" * 64 + "  unrelated.zip\n")
        self.assert_refused(self.run_installer())

    def test_malformed_hash_preserves_existing_install(self):
        self.old_install()
        self.sums("invalid  " + ASSET + "\n")
        self.assert_refused(self.run_installer())

    def test_missing_archive_preserves_existing_install(self):
        self.old_install()
        (self.web / ASSET).unlink()
        self.assert_refused(self.run_installer())

    def test_invalid_zip_preserves_existing_install(self):
        self.old_install()
        (self.web / ASSET).write_bytes(b"not a zip")
        self.sums()
        self.assert_refused(self.run_installer())

    def test_missing_executable_preserves_existing_install(self):
        self.old_install()
        self.archive(b"data", "readme.txt")
        self.assert_refused(self.run_installer())

    def test_nonzero_version_preserves_existing_install(self):
        self.old_install()
        self.archive(self.bad)
        self.assert_refused(self.run_installer())

    def test_unlaunchable_executable_preserves_existing_install(self):
        self.old_install()
        self.archive(b"not an executable")
        self.assert_refused(self.run_installer())

    def test_missing_checksums_preserves_existing_install(self):
        self.old_install()
        (self.web / "SHA256SUMS").unlink()
        self.assert_refused(self.run_installer())

    def test_large_manifest_selects_only_the_windows_zip(self):
        text = (self.web / "SHA256SUMS").read_text()
        self.sums(("a" * 64 + "  unrelated-asset.tar.gz\n") * 20000 + text)
        result = self.run_installer()
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual((self.dest / "albedo.exe").read_bytes(), self.good)

    def test_locked_destination_fails_without_changing_existing_install(self):
        self.old_install()
        create = ctypes.windll.kernel32.CreateFileW
        create.argtypes = [ctypes.c_wchar_p, ctypes.c_uint32, ctypes.c_uint32, ctypes.c_void_p, ctypes.c_uint32, ctypes.c_uint32, ctypes.c_void_p]
        create.restype = ctypes.c_void_p
        close = ctypes.windll.kernel32.CloseHandle
        close.argtypes = [ctypes.c_void_p]
        handle = create(str(self.dest / "albedo.exe"), 0x80000000, 1, None, 3, 0, None)
        self.assertNotEqual(handle, ctypes.c_void_p(-1).value)
        try:
            result = self.run_installer()
        finally:
            close(handle)
        self.assert_refused(result)

    def test_concurrent_installers_leave_one_complete_binary_and_no_temp_files(self):
        with ThreadPoolExecutor(max_workers=2) as workers:
            results = list(workers.map(lambda _: self.run_installer(check_cleanup=False), range(2)))
        self.assertTrue(any(result.returncode == 0 for result in results), str(results))
        self.assertEqual((self.dest / "albedo.exe").read_bytes(), self.good)
        self.assertEqual(list(self.tmp.iterdir()), [])

    def test_killed_installer_preserves_existing_binary_and_restart_succeeds(self):
        self.old_install()
        self.archive(self.killer)
        result = self.run_installer(check_cleanup=False, export_parent_pid=True)
        self.assert_refused(result)
        # A terminated process cannot run finally. A fresh attempt must succeed
        # independently of its abandoned private download directory.
        abandoned = set(self.tmp.iterdir())
        self.assertTrue(abandoned)
        self.archive(self.good)
        result = self.run_installer(check_cleanup=False)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual((self.dest / "albedo.exe").read_bytes(), self.good)
        self.assertEqual(set(self.tmp.iterdir()), abandoned)

    def test_extended_long_destination_succeeds_or_preserves_existing_binary(self):
        long_dest = self.case / ("long-" + "a" * 75) / ("long-" + "b" * 75) / ("long-" + "c" * 75)
        self.dest = Path("\\\\?\\" + str(long_dest))
        self.assertGreater(len(str(self.dest)), 260)
        self.dest.mkdir(parents=True)
        (self.dest / "albedo.exe").write_bytes(b"previous installation")
        result = self.run_installer()
        if result.returncode == 0:
            self.assertEqual((self.dest / "albedo.exe").read_bytes(), self.good)
        else:
            self.assert_refused(result)

    def test_destination_directory_is_refused_without_nesting_executable(self):
        target = self.dest / "albedo.exe"
        target.mkdir(parents=True)
        (target / "keep.txt").write_bytes(b"preserve directory contents")
        result = self.run_installer()
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(list(target.iterdir()), [target / "keep.txt"])
        self.assertEqual((target / "keep.txt").read_bytes(), b"preserve directory contents")

    def test_duplicate_target_checksums_are_refused(self):
        self.old_install()
        text = (self.web / "SHA256SUMS").read_text()
        self.sums(text + text)
        self.assert_refused(self.run_installer())


if __name__ == "__main__":
    unittest.main()
