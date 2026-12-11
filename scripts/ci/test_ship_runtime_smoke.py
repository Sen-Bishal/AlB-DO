"""Guards that keep the two ship runtime smoke cases distinct (stdlib only)."""

from pathlib import Path
import unittest
from unittest.mock import patch

import test_deploy_smoke as smoke


@unittest.skipUnless(smoke.BASH and Path(smoke.BASH).exists(), "bash is required")
class RuntimeSmokeGuardTests(unittest.TestCase):
    def run_with_bad_dockerfile(self, original, replacement):
        write_bytes = Path.write_bytes
        changed = []

        def write(path, data):
            if path.name == "albedo" and original in data:
                changed.append(path)
                data = data.replace(original, replacement)
            return write_bytes(path, data)

        with patch.object(Path, "write_bytes", write):
            result, trace = smoke.SmokeScriptTests().run_smoke()
        self.assertEqual(len(changed), 1, "the fake ship implementation was not changed")
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertNotIn("all serve, write and survive a restart", result.stdout)
        return trace

    def test_staged_case_rejects_a_dockerfile_without_the_staged_binary(self):
        trace = self.run_with_bad_dockerfile(
            b"echo 'COPY albedo-linux-amd64 /usr/local/bin/albedo'",
            b"echo 'FROM wrong-runtime AS builder'",
        )
        self.assertNotIn("docker build ", trace)

    def test_image_case_rejects_wrong_builder_or_runtime_stage(self):
        for stage in (b"builder", b"runtime"):
            with self.subTest(stage=stage.decode()):
                trace = self.run_with_bad_dockerfile(
                    b"AS " + stage,
                    b"AS wrong-" + stage,
                )
                self.assertEqual(trace.count("docker run "), 1)

    def test_default_check_rejects_a_different_release_version(self):
        trace = self.run_with_bad_dockerfile(
            b"ALBEDO_RUNTIME_IMAGE:-ghcr.io/sen-bishal/albedo:1.0.0",
            b"ALBEDO_RUNTIME_IMAGE:-ghcr.io/sen-bishal/albedo:9.9.9",
        )
        self.assertEqual(trace.count("docker run "), 2)
        self.assertEqual(trace.count("docker restart "), 2)


if __name__ == "__main__":
    unittest.main()
