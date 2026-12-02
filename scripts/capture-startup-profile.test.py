#!/usr/bin/env python3
"""Focused startup-profiler regressions using an isolated fake runtime.

Run: python3 -B scripts/capture-startup-profile.test.py
"""
import contextlib
import importlib.util
import io
import json
import os
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch


SPEC = importlib.util.spec_from_file_location(
    "startup_profile", Path(__file__).with_name("capture-startup-profile.py")
)
profiler = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(profiler)

RUNTIME = """
import argparse
import json
import os
import signal
import socket
import sys

parser = argparse.ArgumentParser()
parser.add_argument("--pack", required=True)
parser.add_argument("--host", required=True, choices=["127.0.0.1"])
parser.add_argument("--port", required=True, type=int, choices=range(1, 65536))
parser.add_argument("--log", required=True, choices=["off"])
args = parser.parse_args()
addr = f"{args.host}:{args.port}"
mode = open(args.pack).read()

with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as listener:
    try:
        listener.bind((args.host, args.port))
        listener.listen()
    except OSError:
        print(json.dumps({"event": "startup.rejected", "stage": "listen", "error": "bind failed"}),
              file=sys.stderr, flush=True)
        sys.exit(2)

    ready = {"event": "ready", "addr": addr, "startupMs": 1.6,
             "stages": [{"stage": "pack.load", "ms": 1.5}, {"stage": "listen", "ms": 0.1}]}
    if mode == "rejection":
        print(json.dumps({"event": "startup.rejected", "stage": "pack.load", "error": "invalid pack"}),
              file=sys.stderr, flush=True)
        sys.exit(2)
    if mode == "not-ready":
        print(json.dumps(ready), file=sys.stderr, flush=True)
        ready["addr"] = "127.0.0.1:0"
        print(json.dumps(ready), flush=True)
        os.write(1, b"unfinished line")
    else:
        signal.signal(signal.SIGTERM, lambda *_: sys.exit(0))
        # The profiler must see the second line even if both arrive in one read.
        os.write(1, ("true\\n" + json.dumps(ready) + "\\n").encode())
    signal.alarm(5)  # Test-only watchdog if profiler timeout handling regresses.
    while True:
        signal.pause()
"""


class StartupProfileTest(unittest.TestCase):
    def setUp(self):
        stack = contextlib.ExitStack()
        self.addCleanup(stack.close)
        scratch = stack.enter_context(tempfile.TemporaryDirectory())
        self.root = Path(scratch) / "repo"
        self.runtime = self.root / "target/release/velqu-runtime"
        self.runtime.parent.mkdir(parents=True)
        self.executable(self.runtime, RUNTIME)
        self.pack = self.root / "app.qpack"
        # Allow absolute output paths outside the worktree.
        self.out = Path(scratch) / "evidence/startup.json"
        self.alloc = self.out.with_suffix(".alloc.json")
        self.tools = {}
        stack.enter_context(patch.object(profiler.shutil, "which", self.tools.get))
        stack.enter_context(patch.dict(os.environ, {"VELQU_HOST": "0.0.0.0", "VELQU_PORT": "0"}))

    def executable(self, path, source):
        path.write_text(f"#!{sys.executable} -I\n{source}")
        path.chmod(0o755)

    def capture(self, mode):
        self.pack.write_text(mode)
        stdout = io.StringIO()
        with contextlib.redirect_stdout(stdout):
            code = profiler.capture(self.root, self.pack, self.out)
        return code, json.loads(stdout.getvalue())

    def test_capture_requires_runtime_ready_and_startup_stages(self):
        code, record = self.capture("ready")
        self.assertEqual(code, 0)
        self.assertEqual(record["status"], "captured")
        self.assertEqual(record["tool"], "wall-clock")
        self.assertEqual(record["exitCode"], 0)
        self.assertRegex(record["ready"]["addr"], r"^127\.0\.0\.1:[1-9][0-9]*$")
        self.assertEqual(record["startupStages"], record["ready"]["stages"])
        self.assertEqual(record["startupStages"][-1]["stage"], "listen")
        self.assertEqual(json.loads(self.out.read_text()), record)
        self.assertFalse(self.alloc.exists())

    def test_ready_requires_a_positive_finite_startup_duration(self):
        addr = "127.0.0.1:8080"
        ready = {"event": "ready", "addr": addr, "stages": [{"stage": "listen", "ms": 0.1}]}
        for invalid in (None, False, 0, -1, float("inf"), float("nan")):
            with self.subTest(startup_ms=invalid):
                self.assertFalse(profiler.is_ready({**ready, "startupMs": invalid}, addr))
        self.assertTrue(profiler.is_ready({**ready, "startupMs": 0.1}, addr))

    def test_perf_without_counters_falls_back_to_wall_clock(self):
        fake_perf = self.root / "perf"
        self.executable(fake_perf, 'import sys\nprint("No permission to enable task-clock", file=sys.stderr)\nsys.exit(255)\n')
        self.tools["perf"] = str(fake_perf)
        code, record = self.capture("ready")
        self.assertEqual(code, 0)
        self.assertEqual(record["tool"], "wall-clock")
        self.assertEqual([attempt["tool"] for attempt in record["attempts"]], ["perf", "wall-clock"])
        self.assertEqual(record["attempts"][0]["exitCode"], 255)
        self.assertIn("retried with wall-clock", record["perfUnavailable"])

    def test_runtime_rejection_is_nonzero_and_keeps_prior_evidence(self):
        code, successful = self.capture("ready")
        self.assertEqual(code, 0)
        self.alloc.write_text('{"mallocCalls": 5}\n')
        code, record = self.capture("rejection")
        self.assertNotEqual(code, 0)
        self.assertEqual(record["status"], "startup-rejected")
        self.assertEqual(record["exitCode"], 2)
        self.assertEqual(record["rejection"]["stage"], "pack.load")
        self.assertNotIn("ready", record)
        self.assertEqual(json.loads(self.out.read_text()), successful)
        self.assertEqual(self.alloc.read_text(), '{"mallocCalls": 5}\n')

    def test_listen_collision_does_not_probe_or_retry_the_other_listener(self):
        fake_perf = self.root / "perf"
        self.executable(fake_perf, 'import os, sys\ncmd = sys.argv[sys.argv.index("--") + 1:]\nos.execv(cmd[0], cmd)\n')
        self.tools["perf"] = str(fake_perf)
        with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as other:
            other.bind((profiler.HOST, 0))
            other.listen()
            with patch.object(profiler, "free_port", return_value=other.getsockname()[1]) as chooser:
                code, record = self.capture("ready")
            chooser.assert_called_once()
            other.setblocking(False)
            with self.assertRaises(BlockingIOError):
                other.accept()
        self.assertNotEqual(code, 0)
        self.assertEqual(record["status"], "startup-rejected")
        self.assertEqual(record["rejection"]["stage"], "listen")
        self.assertEqual(json.loads(self.out.read_text()), record)

    def test_bad_ready_lines_and_partial_output_timeout_without_evidence(self):
        with patch.dict(profiler.STARTUP_TIMEOUT, {"wall-clock": 1}):
            code, record = self.capture("not-ready")
        self.assertNotEqual(code, 0)
        self.assertEqual(record["status"], "not-ready")
        self.assertEqual(record["exitCode"], -signal.SIGTERM)
        self.assertIsNone(record["attempts"][0]["ready"])
        self.assertNotIn("startupStages", record)
        self.assertIn("unfinished line", record["stdout"])
        self.assertEqual(json.loads(self.out.read_text()), record)
        self.assertFalse(self.alloc.exists())

    def test_missing_pack_exits_nonzero_from_cli(self):
        script = self.root / "scripts/capture-startup-profile.py"
        script.parent.mkdir()
        shutil.copyfile(SPEC.origin, script)
        result = subprocess.run(
            [sys.executable, "-I", str(script), str(self.pack), str(self.out)],
            cwd=self.root, capture_output=True, text=True, timeout=5,
        )
        self.assertNotEqual(result.returncode, 0)
        record = json.loads(result.stdout)
        self.assertEqual(record["status"], "missing-artifact")
        self.assertEqual(json.loads(self.out.read_text()), record)


if __name__ == "__main__":
    unittest.main()
