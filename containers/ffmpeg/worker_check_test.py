"""The direct PCM runner must select installed tools before it executes Rust tests."""
import json
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch

import worker_check


class WorkerCheckTests(unittest.TestCase):
    def test_installed_profiles_override_ambient_native_selection(self):
        cases = {
            "transcode_conformance": {
                "pcm_container_real_worker_archival_matrix",
                "pcm_container_real_worker_explicit_downmix",
                "pcm_container_rejects_reduction_and_conflicting_precision_before_output",
                "pcm_container_preserves_untouched_unknown_layout_stream",
                "pcm_container_copied_audio_timing",
            },
            "container_audio": {"installed_container_tools_cross_owner_child_environment"},
        }
        executed = []

        def run(command, **kwargs):
            if command[0] == "python3":
                return subprocess.CompletedProcess(command, 0, json.dumps({
                    "ffmpeg_bin": "/fixture/ffmpeg", "ffprobe_bin": "/fixture/ffprobe"}).encode())
            if command[:2] == ["cargo", "test"]:
                target = command[command.index("--test") + 1]
                artifact = {"reason": "compiler-artifact", "target": {"name": target},
                            "executable": "/fixture/" + target}
                return subprocess.CompletedProcess(command, 0, json.dumps(artifact).encode())
            if "--list" in command:
                names = cases[Path(command[0]).name]
                return subprocess.CompletedProcess(command, 0,
                    "\n".join(name + ": test" for name in sorted(names)).encode())
            if command[0].startswith("/fixture/"):
                executed.append(kwargs["env"])
            return subprocess.CompletedProcess(command, 0, b"")

        with tempfile.TemporaryDirectory() as root:
            with (patch.object(sys, "argv", ["worker-check", "--engine", "docker", "--image", "fixture", "--root", root]),
                  patch.dict(worker_check.os.environ, {"VOOM_FFMPEG_PROFILE": "native", "VOOM_FFPROBE_PROFILE": "native"}),
                  patch.object(worker_check.subprocess, "run", side_effect=run)):
                worker_check.main()
        self.assertEqual(len(executed), 2)
        for environment in executed:
            self.assertEqual(environment["VOOM_FFMPEG_PROFILE"], "container")
            self.assertEqual(environment["VOOM_FFPROBE_PROFILE"], "container")
            self.assertNotIn("VOOM_MEDIA_CONTAINER_CONFIG", environment)
