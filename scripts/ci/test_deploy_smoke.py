"""Exercise the real smoke shell with deterministic CLI/probe stand-ins."""

import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest


BASH = (str(Path(os.environ.get("ProgramFiles", "C:/Program Files")) / "Git/bin/bash.exe")
        if os.name == "nt" else shutil.which("bash"))
ROOT = Path(__file__).resolve().parents[2]


def bash_path(path):
    value = Path(path).resolve().as_posix()
    if os.name == "nt":
        return "/" + value[0].lower() + value[2:]
    return value


@unittest.skipUnless(BASH and Path(BASH).exists(), "bash is required")
class SmokeScriptTests(unittest.TestCase):
    def run_smoke(self, *, spaced=False, failure="", skip_docker=False):
        with tempfile.TemporaryDirectory(prefix="albedo-smoke-") as temporary:
            base = Path(temporary)
            checkout = base / ("checkout with spaces" if spaced else "checkout")
            scripts = checkout / "scripts/ci"
            scripts.mkdir(parents=True)
            script = scripts / "deploy-smoke.sh"
            shutil.copyfile(ROOT / "scripts/ci/deploy-smoke.sh", script)
            runtime = checkout / "install/docker"
            runtime.mkdir(parents=True)
            (runtime / "Dockerfile.runtime").write_bytes(b"FROM scratch\n")
            commands = base / "commands"
            commands.mkdir()
            trace = base / "trace"

            def executable(name, text):
                path = commands / name
                path.write_bytes(text.encode())
                path.chmod(0o755)
                return path

            albedo = executable("albedo", r'''#!/usr/bin/env bash
set -eu
printf 'albedo %s\n' "$*" >> "$TRACE"
case "$1" in
  --version) echo 'albedo 1.0.0';;
  init) mkdir "$2";;
  build) [ "$FAILURE" != build ];;
  ship)
    [ "$FAILURE" != ship ]
    if [ "$3" = binary ]; then
      if [ "$FAILURE" = boot ]; then
        printf '#!/usr/bin/env bash\necho BOOT_REFUSED_TEST >&2\nexit 1\n' > app.albedo-bin
      else
        printf '#!/usr/bin/env bash\nexec sleep 600\n' > app.albedo-bin
      fi
      chmod +x app.albedo-bin
    elif [ -f albedo-linux-amd64 ]; then
      echo 'COPY albedo-linux-amd64 /usr/local/bin/albedo' > Dockerfile
    else
      image="${ALBEDO_RUNTIME_IMAGE:-ghcr.io/sen-bishal/albedo:1.0.0}"
      printf 'FROM %s AS builder\nFROM %s AS runtime\n' "$image" "$image" > Dockerfile
    fi;;
  *) exit 9;;
esac
''')
            executable("python3", r'''#!/usr/bin/env bash
set -eu
# Reject a split probe path, just as Python would reject a nonexistent script.
[ "$#" -ge 3 ] && [ "${1##*/}" = deploy_probe.py ] || exit 8
shift
printf 'probe %s\n' "$*" >> "$TRACE"
if [ "$FAILURE" = boot ]; then sleep 0.1; exit 1; fi
[ "$FAILURE" != "probe-$1" ]
[ "$FAILURE" != "probe-$1-${2##*:}" ]
''')
            executable("docker", r'''#!/usr/bin/env bash
set -eu
printf 'docker %s\n' "$*" >> "$TRACE"
if [ "$1" = logs ]; then echo BOOT_REFUSED_DOCKER; fi
[ "$FAILURE" != "docker-$1" ]
[ "$FAILURE" != docker-runtime-build ] || [ "$1" != build ] || [[ "${!#}" != */runtime-image ]]
''')
            env = dict(os.environ, PATH=str(commands) + os.pathsep + os.environ["PATH"],
                       TRACE=bash_path(trace), FAILURE=failure,
                       SKIP_DOCKER="1" if skip_docker else "0")
            result = subprocess.run([BASH, bash_path(script), bash_path(albedo)],
                                    env=env, capture_output=True, text=True, timeout=20)
            return result, trace.read_text() if trace.exists() else ""

    def test_all_ship_paths_write_restart_and_read(self):
        result, trace = self.run_smoke()
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("all serve, write and survive a restart", result.stdout)
        self.assertEqual(trace.count("probe write "), 3)
        self.assertEqual(trace.count("probe read "), 3)
        self.assertEqual(trace.count("docker restart "), 2)
        self.assertEqual(trace.count("docker run "), 2)
        for port in (37312, 37313):
            self.assertIn(f"ALBEDO_PUBLIC_ORIGIN=http://localhost:{port}", trace)
        runs = [line for line in trace.splitlines() if line.startswith("docker run ")]
        volumes = [line.split(" -v ", 1)[1].split()[0] for line in runs]
        self.assertEqual(volumes[0], volumes[1])
        self.assertTrue(volumes[0].endswith(":/data"))

    def test_checkout_path_with_spaces(self):
        result, _ = self.run_smoke(spaced=True)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

    def test_refused_binary_boot_prints_refusal_and_exits_one(self):
        result, trace = self.run_smoke(failure="boot")
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertIn("BOOT_REFUSED_TEST", result.stdout + result.stderr)
        self.assertNotIn("docker build ", trace)

    def test_skip_docker_never_reports_full_deploy_success(self):
        result, trace = self.run_smoke(skip_docker=True)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertNotIn("docker ", trace)
        self.assertIn("docker step skipped", result.stdout)
        self.assertNotIn("all serve, write and survive a restart", result.stdout)

    def test_refused_docker_boot_prints_logs_and_exits_one(self):
        for port in (37312, 37313):
            with self.subTest(port=port):
                result, trace = self.run_smoke(failure=f"probe-wait-{port}")
                self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
                self.assertIn("docker logs ", trace)
                self.assertIn("BOOT_REFUSED_DOCKER", result.stdout)
                self.assertNotIn("all serve, write and survive a restart", result.stdout)

    def test_failures_cannot_print_full_deploy_success(self):
        for failure in ("build", "ship", "probe-write", "probe-read",
                        "docker-build", "docker-run", "docker-restart",
                        "docker-runtime-build", "probe-write-37312", "probe-read-37312",
                        "probe-write-37313", "probe-read-37313"):
            with self.subTest(failure=failure):
                result, _ = self.run_smoke(failure=failure)
                self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
                self.assertNotIn("all serve, write and survive a restart", result.stdout)


if __name__ == "__main__":
    unittest.main()
