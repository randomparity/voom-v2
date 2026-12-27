#!/usr/bin/env python3
"""Exercise acceptance setup at its subprocess and filesystem boundaries."""

import contextlib
import importlib.util
import io
import itertools
import json
import os
import subprocess
import sys
import tempfile
import tomllib
import unittest
from pathlib import Path
from unittest.mock import patch

spec = importlib.util.spec_from_file_location(
    "acceptance_bootstrap", Path(__file__).with_name("acceptance-bootstrap.py")
)
bootstrap = importlib.util.module_from_spec(spec)
sys.modules[spec.name] = bootstrap
spec.loader.exec_module(bootstrap)

TOKEN = "voom-node-v1.selftest-secret-never-retain"


class BootstrapTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.workdir = Path(self.temp.name) / "evidence"
        self.args = bootstrap.parser().parse_args(
            [
                "serve",
                "--workdir",
                str(self.workdir),
                "--input",
                str(Path(self.temp.name) / "input"),
            ]
        )
        self.stack = bootstrap.Bootstrap(self.args)
        self.addCleanup(self.stack.close)

    def assert_secret_absent(self, directory=None):
        for path in (directory or self.workdir).rglob("*"):
            if path.is_file():
                self.assertNotIn(TOKEN.encode(), path.read_bytes(), str(path))

    def test_supervised_children_inherit_group_and_credentials_stay_owned(self):
        expected_workdir = Path(self.temp.name) / "workdir-alias"
        expected_workdir.symlink_to(self.workdir, target_is_directory=True)
        with patch.dict(os.environ, {"VOOM_ACCEPTANCE_PROCESS_GROUP": "inherit"}):
            credential = self.stack.write_credential(TOKEN)
            self.assertTrue(credential.resolve().is_relative_to(expected_workdir.resolve()))
            with patch.object(bootstrap.subprocess, "Popen") as launch:
                self.stack.launch("voom-api", [])
                self.assertFalse(launch.call_args.kwargs["start_new_session"])
            self.stack.children.clear()
        self.stack.close()
        self.assertFalse(credential.exists())

    def test_registration_evidence_contains_only_nonsecret_node_metadata(self):
        envelope = {
            "schema_version": "0",
            "command": "node",
            "status": "ok",
            "data": {
                "node": {"id": 1, "name": "fixture", "kind": "remote"},
                "token": TOKEN,
                "token_hint": TOKEN[-12:],
            },
        }
        completed = subprocess.CompletedProcess([], 0, json.dumps(envelope), "")
        with patch.object(bootstrap.subprocess, "run", return_value=completed):
            result = self.stack.voom("node", "register", "--name", "fixture", "--kind", "remote")
        self.assertEqual(result["data"]["token"], TOKEN)
        evidence = list(self.workdir.rglob("*.json"))
        self.assertTrue(evidence)
        self.assert_secret_absent()
        self.assertTrue(all("token_hint" not in path.read_text() for path in evidence))

    def test_failed_registration_does_not_retain_raw_output_or_print_token(self):
        completed = subprocess.CompletedProcess([], 2, TOKEN, TOKEN)
        with (
            patch.object(bootstrap.subprocess, "run", return_value=completed),
            self.assertRaises(RuntimeError) as caught,
        ):
            self.stack.voom("node", "register", "--name", "fixture", "--kind", "remote")
        self.assertNotIn(TOKEN, str(caught.exception))
        self.assert_secret_absent()

    def test_malformed_node_metadata_cannot_smuggle_token_into_allowlisted_evidence(self):
        envelope = {"status": "ok", "data": {"node": {"id": TOKEN}, "token": TOKEN}}
        completed = subprocess.CompletedProcess([], 0, json.dumps(envelope), "")
        with (
            patch.object(bootstrap.subprocess, "run", return_value=completed),
            self.assertRaises(RuntimeError),
        ):
            self.stack.voom("node", "register", "--name", "fixture", "--kind", "remote")
        self.assert_secret_absent()

    def test_credential_is_private_outside_evidence_and_removed_at_shutdown(self):
        credential = self.stack.write_credential(TOKEN)
        self.assertFalse(credential.resolve().is_relative_to(self.workdir.resolve()))
        self.assertEqual(credential.stat().st_mode & 0o777, 0o600)
        self.assertEqual(credential.parent.stat().st_mode & 0o777, 0o700)
        self.assertEqual(credential.read_text(), TOKEN)
        self.stack.close()
        self.assertFalse(credential.exists())
        self.assert_secret_absent()

    def test_accelerator_descriptors_round_trip_through_agent_toml(self):
        descriptors = [
            {"backend": "vaapi", "max_sessions": 1, "decoders": ["h264", "hevc"]},
            {
                "backend": "video_toolbox",
                "max_sessions": 1,
                "decoders": [{"codec": "h264", "pixel_formats": ["yuv420p", "yuv420p10le"]}],
            },
        ]
        for index, descriptor in enumerate(descriptors):
            with self.subTest(backend=descriptor["backend"]):
                document = Path(self.temp.name) / f"accelerator-{index}.json"
                document.write_text(json.dumps(descriptor))
                self.args.accelerator_json = document
                self.stack.node_id = 1
                with patch.object(
                    bootstrap.shutil, "which", side_effect=lambda name: f"/fixture/{name}"
                ):
                    config = self.stack.configuration(
                        Path(self.temp.name) / "token", "http://127.0.0.1:1"
                    )
                decoded = tomllib.loads(config)
                self.assertEqual(decoded["workers"][3]["accelerator"], descriptor)

    def test_execution_timeout_matches_selected_launcher_profiles(self):
        self.args.execution_timeout = None
        self.args.ffprobe_profile = "native"
        completed = subprocess.CompletedProcess([], 0, '{"status":"ok","data":{}}', "")
        for profile in ["native", "container"]:
            self.args.ffmpeg_profile = profile
            for arguments, expected in [
                (("health",), 60), (("scan", "--root", "1", "--no-wait"), 60),
                (("scan", "--root", "1"), 900 if profile == "container" else 60),
                (("compliance", "execute"), 900 if profile == "container" else 60),
            ]:
                with self.subTest(profile=profile, arguments=arguments):
                    with patch.object(bootstrap.subprocess, "run", return_value=completed) as run:
                        self.stack.voom(*arguments)
                    self.assertEqual(run.call_args.kwargs["timeout"], expected)

    def test_profiles_are_written_only_to_workers_with_the_matching_dependency(self):
        self.args.ffmpeg_profile = "native"
        self.args.ffprobe_profile = "container"
        self.stack.node_id = 1
        with patch.object(bootstrap.shutil, "which", side_effect=lambda name: f"/fixture/{name}"):
            config = tomllib.loads(self.stack.configuration(Path(self.temp.name) / "token", "http://127.0.0.1:1"))
        workers = {worker["name"]: worker for worker in config["workers"]}
        self.assertNotIn("dependencies", workers["scan"])
        self.assertNotIn("ffmpeg_profile", workers["probe"]["dependencies"])
        self.assertEqual(workers["probe"]["dependencies"]["ffprobe_profile"], "container")
        self.assertEqual(workers["ffmpeg"]["dependencies"]["ffmpeg_profile"], "native")
        self.assertEqual(workers["ffmpeg"]["dependencies"]["ffprobe_profile"], "container")
        self.assertNotIn("ffprobe_profile", workers["remux"]["dependencies"])

    def test_container_readiness_receives_a_fresh_phase_after_provisioning(self):
        for profile, override, expected in [("native", None, 500), ("container", None, 711), ("container", "500", 600), ("container", "10", 15)]:
            with self.subTest(profile=profile, override=override):
                arguments = ["serve", "--workdir", str(Path(self.temp.name) / f"{profile}-{override}"), "--ffprobe-profile", profile]
                if override is not None:
                    arguments.extend(["--startup-timeout", override])
                args = bootstrap.parser().parse_args(arguments)
                stack = bootstrap.Bootstrap(args)
                self.addCleanup(stack.close)
                clock = [0]
                registered = {"data": {"node": {"id": 1}, "token": TOKEN, "library_id": 1}}
                def provision():
                    clock[0] = 5 if override == "10" else 100
                with (patch.object(bootstrap.time, "monotonic", side_effect=lambda: clock[0]),
                      patch.object(stack, "voom", return_value=registered),
                      patch.object(stack, "configure_roots", side_effect=provision),
                      patch.object(stack, "launch"), patch.object(stack, "wait_api", return_value="http://127.0.0.1:1"),
                      patch.object(stack, "configuration", return_value=""),
                      patch.object(stack, "wait_ready", return_value={}) as ready):
                    stack.start()
                self.assertEqual(ready.call_args.args[0], expected)
                self.assertEqual(stack.startup_deadline, expected)

    def test_default_container_readiness_accepts_a_sixth_publication_after_500_seconds(self):
        self.args.ffmpeg_profile = "container"
        self.args.ffprobe_profile = "container"
        clock = [0]
        registered = {"data": {"node": {"id": 1}, "token": TOKEN, "library_id": 1}}
        original_wait_ready = self.stack.wait_ready
        def ready(deadline):
            clock[0] = 499
            self.stack.roots = [{"root_id": 2}]
            def poll(*arguments, **_kwargs):
                if arguments[:3] == ("library", "root", "list"):
                    return {"data": {"roots": [{"root_id": 2, "effectively_available": True}]}}
                count = 6 if clock[0] >= 502 else 5
                return {"data": {"workers": [{"id": n, "node_id": 1} for n in range(count)]}}
            def advance(_seconds):
                clock[0] += 3
            with (patch.object(self.stack, "voom", side_effect=poll),
                  patch.object(bootstrap.time, "sleep", side_effect=advance)):
                return original_wait_ready(deadline)
        with (patch.object(bootstrap.time, "monotonic", side_effect=lambda: clock[0]),
              patch.object(self.stack, "voom", return_value=registered),
              patch.object(self.stack, "configure_roots"), patch.object(self.stack, "launch"),
              patch.object(self.stack, "wait_api", return_value="http://127.0.0.1:1"),
              patch.object(self.stack, "configuration", return_value=""),
              patch.object(self.stack, "wait_ready", side_effect=ready)):
            self.stack.start()
        self.assertTrue(self.stack.ready)
        self.assertEqual(len(self.stack.receipt["worker_ids"]), 6)
        self.assertEqual(self.stack.startup_deadline, 986)

    def test_default_container_readiness_encloses_a_stale_in_flight_worker_snapshot(self):
        self.args.ffmpeg_profile = self.args.ffprobe_profile = "container"
        clock = [0]
        registered = {"data": {"node": {"id": 1}, "token": TOKEN, "library_id": 1}}
        original_wait_ready = self.stack.wait_ready
        def ready(deadline):
            clock[0] = 681
            self.stack.roots = [{"root_id": 2}]
            calls = []
            def run(command, **kwargs):
                duration = 1 if not calls else 55
                if "root" in command:
                    data = {"roots": [{"root_id": 2, "effectively_available": True}]}
                else:
                    # The first list samples five before publication but returns after it.
                    count = 6 if clock[0] >= 690 else 5
                    data = {"workers": [{"id": n, "node_id": 1} for n in range(count)]}
                calls.append((clock[0], kwargs["timeout"]))
                if duration > kwargs["timeout"]:
                    raise subprocess.TimeoutExpired(command, kwargs["timeout"])
                clock[0] += duration
                return subprocess.CompletedProcess(command, 0, json.dumps({"status": "ok", "data": data}), "")
            def advance(seconds):
                clock[0] += seconds
            with (patch.object(self.stack, "voom", side_effect=bootstrap.Bootstrap.voom.__get__(self.stack)),
                  patch.object(bootstrap.subprocess, "run", side_effect=run),
                  patch.object(bootstrap.time, "sleep", side_effect=advance)):
                receipt = original_wait_ready(deadline)
            self.assertEqual(len(calls), 4)
            self.assertTrue(all(timeout == 60 for _, timeout in calls))
            return receipt
        with (patch.object(bootstrap.time, "monotonic", side_effect=lambda: clock[0]),
              patch.object(self.stack, "voom", return_value=registered),
              patch.object(self.stack, "configure_roots"), patch.object(self.stack, "launch"),
              patch.object(self.stack, "wait_api", return_value="http://127.0.0.1:1"),
              patch.object(self.stack, "configuration", return_value=""),
              patch.object(self.stack, "wait_ready", side_effect=ready)):
            self.stack.start()
        self.assertTrue(self.stack.ready)
        self.assertAlmostEqual(clock[0], 847.2)

    def test_pre_ready_container_close_encloses_queued_startup(self):
        from unittest.mock import Mock
        for profile, probe, ready, expected in [("native", "native", False, 45), ("container", "native", True, 45), ("container", "native", False, 745), ("container", "container", False, 820)]:
            with self.subTest(profile=profile, probe=probe, ready=ready):
                args = bootstrap.parser().parse_args(["serve", "--workdir", str(Path(self.temp.name) / f"close-{profile}-{probe}-{ready}"), "--ffmpeg-profile", profile, "--ffprobe-profile", probe])
                stack = bootstrap.Bootstrap(args)
                stack.ready = ready
                process = Mock()
                process.poll.return_value = None
                process.wait.side_effect = [subprocess.TimeoutExpired("node", expected), 0]
                stack.children = [("voom-node-agent", process)]
                stack.close()
                self.assertEqual(process.method_calls, [unittest.mock.call.poll(), unittest.mock.call.terminate(), unittest.mock.call.wait(timeout=expected), unittest.mock.call.kill(), unittest.mock.call.wait(timeout=5)])

    def test_mixed_pre_ready_close_waits_through_serial_readiness_publication(self):
        from unittest.mock import Mock
        self.args.ffprobe_profile = "container"
        self.args.startup_timeout = 10
        process = Mock()
        process.poll.return_value = None
        # 67s outstanding probes + six successful 28s readiness reports + shutdown.
        remaining = 67 + 6 * 28 + 45
        def wait(timeout):
            if not process.kill.called and timeout < remaining:
                raise subprocess.TimeoutExpired("node", timeout)
            return 0
        process.wait.side_effect = wait
        self.stack.children = [("voom-node-agent", process)]
        self.stack.close()
        process.kill.assert_not_called()

    def test_native_ffmpeg_binary_abbreviations_remain_accepted(self):
        option = "--ffmpeg-bin"
        for length in range(3, len(option) + 1):
            for flags in [[option[:length], "/usr/bin/ffmpeg"], [option[:length] + "=/usr/bin/ffmpeg"]]:
                with self.subTest(flags=flags):
                    args = bootstrap.parser().parse_args(["serve", "--workdir", str(self.workdir), *flags])
                    self.assertEqual(args.ffmpeg_bin, Path("/usr/bin/ffmpeg"))
                    self.assertEqual(args.ffmpeg_profile, "native")

    def test_container_ready_poll_cannot_accept_a_late_receipt(self):
        self.args.ffprobe_profile = "container"
        self.stack.startup_deadline = 3
        self.stack.node_id = 1
        self.stack.library_id = 1
        self.stack.roots = [{"root_id": 2}]
        responses = [
            {"status": "ok", "data": {"roots": [{"root_id": 2, "effectively_available": True}]}},
            {"status": "ok", "data": {"workers": [{"id": n, "node_id": 1} for n in range(6)]}},
        ]
        clock = [2.8]
        timeouts = []
        def run(_command, **kwargs):
            timeouts.append(kwargs["timeout"])
            result = responses.pop(0)
            clock[0] += 0.15
            return subprocess.CompletedProcess([], 0, json.dumps(result), "")
        with (patch.object(bootstrap.time, "monotonic", side_effect=lambda: clock[0]),
              patch.object(bootstrap.subprocess, "run", side_effect=run), self.assertRaises(RuntimeError)):
            self.stack.wait_ready(3)
        self.assertFalse(self.stack.ready)
        self.assertAlmostEqual(timeouts[0], 0.2)
        self.assertAlmostEqual(timeouts[1], 0.05)
        self.assertFalse((self.workdir / "ready.json").exists())

    def test_shell_adapter_encloses_every_accepted_container_profile_spelling(self):
        script = r'''
repo_root=$1
shift
source "$repo_root/scripts/acceptance-bootstrap.sh"
python3() { printf '{"status":"ready","node_id":1}\n'; cat >/dev/null; }
polls=0
jq() {
  if [[ "$1" == -er ]]; then printf '1\n'; return 0; fi
  if ((polls++ == 0)); then SECONDS=$((SECONDS + 600)); return 1; fi
  return 0
}
acceptance_start "$@" || exit 1
acceptance_stop
'''
        cases = [[], ["--ffmpeg-prof=container", "--ffmpeg-profile", "native"],
                 ["--ffp", "container", "--ffprobe-profile=native"],
                 ["--ffmpeg-profile=native", "--ffmpeg-p", "container"]]
        for full, shortest in [("--ffmpeg-profile", "--ffmpeg-p"), ("--ffprobe-profile", "--ffp")]:
            for length in range(len(shortest), len(full) + 1):
                prefix = full[:length]
                cases.extend([[prefix, "container"], [prefix + "=container"]])
        for index, flags in enumerate(cases):
            with self.subTest(flags=flags):
                parsed = bootstrap.parser().parse_args(["serve", "--workdir", str(self.workdir), *flags])
                expected = 0 if "container" in (parsed.ffmpeg_profile, parsed.ffprobe_profile) else 1
                directory = Path(self.temp.name) / f"adapter-{index}"
                result = subprocess.run(["bash", "-c", script, "adapter", str(Path(__file__).resolve().parents[1]), str(directory), *flags], capture_output=True, text=True, timeout=5)
                self.assertEqual(result.returncode, expected, result.stderr)

    def test_explicit_execution_override_and_invalid_durations(self):
        self.args.execution_timeout = 120
        completed = subprocess.CompletedProcess([], 0, '{"status":"ok","data":{}}', "")
        with patch.object(bootstrap.subprocess, "run", return_value=completed) as run:
            self.stack.voom("compliance", "execute")
        self.assertEqual(run.call_args.kwargs["timeout"], 120)
        for value in ["nan", "inf", "0", "901"]:
            with self.assertRaises(bootstrap.argparse.ArgumentTypeError):
                bootstrap.seconds(value)

    def test_container_smoke_uses_host_native_fixture_generator(self):
        self.args.workdir = Path(self.temp.name) / "smoke"
        self.args.ffmpeg_bin = Path("/fixture/container-ffmpeg")
        self.args.ffmpeg_profile = "container"
        with (patch.object(bootstrap.shutil, "which", return_value="/fixture/native-ffmpeg"),
              patch.object(bootstrap.subprocess, "run") as run,
              patch.object(bootstrap, "Bootstrap") as stack_class,
              patch("builtins.print")):
            stack = stack_class.return_value.__enter__.return_value
            stack.roots = [{"role": "input", "root_id": 1}]
            stack.node_id = 1
            stack.voom.side_effect = [
                {"data": {"status": "succeeded", "observation_count": 1}},
                {"data": {"input_set": {"included_count": 1, "input_set_id": 1}}},
            ]
            bootstrap.smoke(self.args)
        self.assertEqual(run.call_args.args[0][0], "/fixture/native-ffmpeg")
        self.assertEqual(self.args.ffmpeg_bin, Path("/fixture/container-ffmpeg"))

    def test_cancelled_setup_does_not_start_another_cli_process(self):
        self.stack.stopping = True
        completed = subprocess.CompletedProcess([], 0, '{"status":"ok","data":{}}', "")
        with (
            patch.object(bootstrap.subprocess, "run", return_value=completed) as command,
            self.assertRaises(InterruptedError),
        ):
            self.stack.voom("scan", "--root", "1")
        command.assert_not_called()

    def test_printed_agent_log_ends_the_same_and_hides_the_credential(self):
        lines = [f"line {number}" for number in range(50)] + [f"token {TOKEN}"]
        (self.stack.evidence / "voom-node-agent.stderr").write_text("\n".join(lines))
        self.stack.token = TOKEN
        with contextlib.redirect_stderr(io.StringIO()) as printed:
            self.stack.print_agent_log()
        shown = printed.getvalue().splitlines()
        self.assertEqual(len(shown), 40)
        self.assertEqual(shown[-1], "voom-node-agent: token <credential>")

    def test_failed_agent_or_activation_timeout_prevents_scan_and_reaps_children(self):
        handlers = {
            kind: bootstrap.signal.getsignal(kind)
            for kind in [bootstrap.signal.SIGTERM, bootstrap.signal.SIGINT]
        }
        for ordinal, agent_exits in enumerate([True, False]):
            with self.subTest(agent_exits=agent_exits):
                workdir = Path(self.temp.name) / f"failure-{ordinal}"
                args = bootstrap.parser().parse_args(
                    [
                        "smoke",
                        "--workdir",
                        str(workdir),
                        "--startup-timeout",
                        "3",
                    ]
                )
                commands = []
                children = []
                next_root = itertools.count(1)

                def run(command, commands=commands, next_root=next_root, **_kwargs):
                    if Path(command[0]).name != "voom":
                        return subprocess.CompletedProcess(command, 0, "", "")
                    operation = command[3:]
                    commands.append(operation)
                    if operation[:1] == ["scan"]:
                        self.fail("scan requested before authenticated root activation")
                    data = {}
                    if operation[:2] == ["node", "register"]:
                        data = {"node": {"id": 1}, "token": TOKEN}
                    elif operation[:2] == ["library", "add"]:
                        data = {"library_id": 1}
                    elif operation[:3] == ["library", "root", "add"]:
                        data = {"root_id": next(next_root)}
                    elif operation[:3] == ["library", "root", "list"]:
                        data = {"roots": []}
                    elif operation[:2] == ["worker", "list"]:
                        data = {"workers": []}
                    return subprocess.CompletedProcess(
                        command, 0, json.dumps({"status": "ok", "data": data}), ""
                    )

                class Child:
                    def __init__(
                        self, command, agent_exits=agent_exits, children=children, **kwargs
                    ):
                        self.returncode = None
                        if Path(command[0]).name == "voom-api":
                            kwargs["stderr"].write(
                                json.dumps(
                                    {"fields": {"event": "listening", "bind": "127.0.0.1:32123"}}
                                )
                                + "\n"
                            )
                            kwargs["stderr"].flush()
                        elif agent_exits:
                            self.returncode = 2
                            kwargs["stderr"].write("why it stopped\n")
                            kwargs["stderr"].flush()
                        children.append(self)

                    def poll(self):
                        return self.returncode

                    def terminate(self):
                        self.returncode = 0

                    def kill(self):
                        self.returncode = -9

                    def wait(self, **_kwargs):
                        return self.returncode

                clock = [0.0]

                def advance(delay, clock=clock):
                    clock[0] += delay

                with (
                    patch.object(bootstrap.subprocess, "run", side_effect=run),
                    patch.object(bootstrap.subprocess, "Popen", Child),
                    patch.object(
                        bootstrap.shutil, "which", side_effect=lambda name: f"/fixture/{name}"
                    ),
                    patch.object(
                        bootstrap.time, "monotonic", side_effect=lambda clock=clock: clock[0]
                    ),
                    patch.object(bootstrap.time, "sleep", side_effect=advance),
                    contextlib.redirect_stderr(io.StringIO()) as printed,
                    self.assertRaisesRegex(RuntimeError, "activation"),
                ):
                    bootstrap.smoke(args)
                self.assertEqual(
                    "voom-node-agent: why it stopped" in printed.getvalue(), agent_exits
                )
                self.assertFalse(any(command[0] == "scan" for command in commands))
                self.assertEqual(len(children), 2)
                self.assertTrue(all(child.poll() is not None for child in children))
                shutdown = json.loads(
                    (workdir / "bootstrap-evidence" / "shutdown.json").read_text()
                )
                self.assertTrue(shutdown["credential_removed"])
                self.assertFalse(list(workdir.parent.glob(".voom-acceptance-secret-*")))
                self.assert_secret_absent(workdir)
                for kind, handler in handlers.items():
                    self.assertIs(bootstrap.signal.getsignal(kind), handler)


class BashAdapterTests(unittest.TestCase):
    def test_adapter_waits_for_readiness_and_closes_stdin_on_stop(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            (root / "scripts").mkdir()
            helper = root / "scripts/acceptance-bootstrap.py"
            helper.write_text(
                "import json, pathlib, sys\n"
                "print(json.dumps({'status':'ready','node_id':7,'roots':"
                "[{'role':'input','provider_locator':'/fixture','root_id':11}]}), flush=True)\n"
                "sys.stdin.read()\n"
                f"pathlib.Path({str(root / 'stopped')!r}).write_text('stopped')\n"
            )
            adapter = Path(__file__).with_name("acceptance-bootstrap.sh")
            command = (
                'set -eu; repo_root=$1; source "$2"; '
                'acceptance_start "$1/run"; '
                'test "$VOOM_LOCAL_NODE_ID" = 7; '
                'test "$(acceptance_root input /fixture)" = 11; '
                'acceptance_stop; test -f "$1/stopped"'
            )
            completed = subprocess.run(
                ["bash", "-c", command, "adapter-test", str(root), str(adapter)],
                capture_output=True,
                text=True,
                timeout=10,
                check=False,
            )
            self.assertEqual(completed.returncode, 0, completed.stderr)
            helper.write_text("raise SystemExit(2)\n")
            failed = subprocess.run(
                [
                    "bash",
                    "-c",
                    'repo_root=$1; source "$2"; acceptance_start "$1/failed"',
                    "adapter-test",
                    str(root),
                    str(adapter),
                ],
                capture_output=True,
                text=True,
                timeout=10,
                check=False,
            )
            self.assertNotEqual(failed.returncode, 0)


if __name__ == "__main__":
    unittest.main()
