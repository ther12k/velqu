#!/usr/bin/env python3
"""Exercise the diagnostic with a tiny loopback child, no build required."""

import copy
import hashlib
import importlib.util
import json
import os
from pathlib import Path
import platform
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch

spec = importlib.util.spec_from_file_location("diagnostic", Path(__file__).with_name("measure-first-handler.py"))
probe = importlib.util.module_from_spec(spec)
spec.loader.exec_module(probe)

PACK = {"appId": "proof", "integrity": {"bundleSha256": "bundle", "routesSha256": "routes"},
        "routes": [{"id": "hello.get", "handler": "hello.get", "method": "GET", "path": "/hello/:name",
                    "nativeLiveness": None, "params": {"schema": "sch:hello.get.params"}}]}

CHILD = r'''
import http.server, json, os, pathlib, sys, time

mode = pathlib.Path(sys.argv[0]).name
pathlib.Path(sys.argv[0] + ".pid").write_text(str(os.getpid()))
if mode == "rejected":
    print(json.dumps({"event": "startup.rejected", "stage": "listen"}), file=sys.stderr, flush=True)
    time.sleep(60)
if mode == "exit":
    sys.exit(7)
if mode == "partial-ready":
    print('{"event":"ready"', end="", flush=True)
    time.sleep(60)

class Handler(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        with open(sys.argv[0] + ".requests", "a") as log:
            log.write(self.path + "\n")
        if mode == "stall-reply":
            time.sleep(60)
        valid = self.path == "/hello/Rafi"
        body = b'{"message":"Hello Rafi"}' if valid and mode != "wrong-body" else b'{}'
        self.send_response(200 if valid and mode != "wrong-status" else 503)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body) + (mode == "short-body")))
        self.end_headers()
        self.wfile.write(body)

host, port = sys.argv[sys.argv.index("--host") + 1], int(sys.argv[sys.argv.index("--port") + 1])
server = http.server.HTTPServer((host, port), Handler)
print(json.dumps({"event": "ready", "addr": f"{host}:{port if mode != 'wrong-addr' else 0}",
                  "appId": "proof", "bundleSha256": "bundle",
                  "routesSha256": "routes" if mode != "wrong-pack" else "different",
                  "startupMs": 100000.0 if mode == "negative-gap" else 0.25}),
      file=sys.stderr if mode == "stderr-ready" else sys.stdout, flush=True)
server.serve_forever()
'''


class ReceiptHelpersTest(unittest.TestCase):
    def test_phase_ms(self):
        self.assertEqual(probe.phase_ms(10.0, 10.004, 10.0095),
                         {"firstHandlerMs": 9.5, "readyMs": 4.0, "replyMs": 5.5})

    def test_ready_gap_ms(self):
        self.assertEqual(probe.ready_gap_ms(6.709, 5.742), 0.967)
        self.assertEqual(probe.ready_gap_ms(4.0, 4.0), 0.0)
        self.assertEqual(probe.ready_gap_ms(1.0, 1.25), -0.25)

    def test_phase_percentiles(self):
        ready_ms = [6.0, 4.0, 8.0, 2.0]
        reply_ms = [5.5, 1.5, 3.5, 2.5]
        self.assertEqual(probe.percentiles(ready_ms), {"p50": 4.0, "p95": 8.0, "p99": 8.0})
        self.assertEqual(probe.percentiles(reply_ms), {"p50": 2.5, "p95": 5.5, "p99": 5.5})

    def test_source_receipt(self):
        with patch.dict(os.environ, {"GITHUB_SHA": "71275a9e", "GITHUB_RUN_ID": "123456"}, clear=True):
            self.assertEqual(probe.source_receipt(), {"gitSha": "71275a9e", "workflowRunId": "123456"})
        with patch.dict(os.environ, {}, clear=True):
            self.assertEqual(probe.source_receipt(), {"gitSha": None, "workflowRunId": None})


@unittest.skipUnless(sys.platform == "linux", "requires Linux procfs")
class FirstHandlerTest(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.root = Path(directory.name)
        self.pack = self.root / "app.qpack"
        self.pack.write_text(json.dumps(PACK))
        self.identity = probe.pack_identity(PACK)

    def child(self, mode):
        path = self.root / mode
        path.write_text(f"#!{sys.executable}\n{CHILD}")
        path.chmod(0o700)
        return path

    def check_child(self, binary, requests):
        pid = int(binary.with_suffix(".pid").read_text())
        with self.assertRaises(ChildProcessError):
            os.waitpid(pid, os.WNOHANG)
        self.assertFalse(Path(f"/proc/{pid}").exists(), "diagnostic leaked its child")
        log = binary.with_suffix(".requests")
        self.assertEqual(log.read_text().splitlines() if log.exists() else [], requests)

    def test_measure_success_and_exact_artifact_identity(self):
        binary = self.child("success")
        source_env = {"GITHUB_SHA": "71275a9e", "GITHUB_RUN_ID": "123456"}
        with patch.object(probe, "SAMPLES", 3), patch.dict(os.environ, source_env):
            report = probe.measure(binary, self.pack)
        self.check_child(binary, ["/hello/Rafi"] * 3)
        self.assertEqual(report["schema"], "velqu-first-handler-receipt/1")
        self.assertEqual(report["verdict"], "diagnostic-only")
        self.assertEqual(report["environment"], {"platform": sys.platform, "machine": platform.machine(),
                                                 "python": platform.python_version(), "cpuCount": os.cpu_count()})
        self.assertEqual(report["source"], {"gitSha": "71275a9e", "workflowRunId": "123456"})
        self.assertEqual(report["flags"], {"samples": 3, "sampleTimeoutSeconds": probe.SAMPLE_TIMEOUT})
        self.assertEqual(report["request"], "GET /hello/Rafi")
        for key, path in (("runtime", binary), ("qpack", self.pack)):
            self.assertEqual(report[key], {"bytes": path.stat().st_size,
                                           "sha256": hashlib.sha256(path.read_bytes()).hexdigest()})
        self.assertEqual(len(report["samples"]), 3)
        for sample in report["samples"]:
            self.assertGreater(sample["firstHandlerMs"], 0)
            self.assertGreater(sample["readyMs"], 0)
            self.assertGreaterEqual(sample["replyMs"], 0)
            self.assertLessEqual(abs(sample["readyMs"] + sample["replyMs"] - sample["firstHandlerMs"]), 0.002)
            self.assertGreater(sample["vmRssKiB"], 0)
            self.assertEqual(sample["startupMs"], 0.25)
            self.assertEqual(sample["readyGapMs"], round(sample["readyMs"] - sample["startupMs"], 3))
        self.assertEqual(report["percentiles"]["startupMs"], {"p50": 0.25, "p95": 0.25, "p99": 0.25})
        for phase in ("readyMs", "replyMs", "readyGapMs"):
            self.assertEqual(report["percentiles"][phase],
                             probe.percentiles([sample[phase] for sample in report["samples"]]))
        self.assertEqual(probe.percentiles(range(1, 33)), {"p50": 16, "p95": 31, "p99": 32})

    def test_measure_aggregates_paired_ready_gaps(self):
        binary = self.child("success")
        samples = [
            {"firstHandlerMs": 10.5, "readyMs": 10.0, "startupMs": 9.0,
             "readyGapMs": 1.0, "vmRssKiB": 1024, "replyMs": 0.5},
            {"firstHandlerMs": 2.5, "readyMs": 2.0, "startupMs": 0.0,
             "readyGapMs": 2.0, "vmRssKiB": 1024, "replyMs": 0.5},
        ]
        with patch.object(probe, "SAMPLES", 2), patch.object(probe, "sample", side_effect=samples):
            report = probe.measure(binary, self.pack)
        # The p50 of the paired gaps is 1.0; subtracting the separate p50s gives 2.0.
        self.assertEqual(report["percentiles"]["readyGapMs"]["p50"], 1.0)

    def test_sample_preserves_negative_ready_gap(self):
        binary = self.child("negative-gap")
        sample = probe.sample(binary, self.pack, self.identity)
        self.check_child(binary, ["/hello/Rafi"])
        self.assertEqual(sample["startupMs"], 100000.0)
        self.assertLess(sample["readyGapMs"], 0)
        self.assertEqual(sample["readyGapMs"], round(sample["readyMs"] - sample["startupMs"], 3))

    def test_measure_without_github_source(self):
        binary = self.child("success")
        with patch.object(probe, "SAMPLES", 1), patch.dict(os.environ):
            os.environ.pop("GITHUB_SHA", None)
            os.environ.pop("GITHUB_RUN_ID", None)
            report = probe.measure(binary, self.pack)
        self.check_child(binary, ["/hello/Rafi"])
        self.assertEqual(report["source"], {"gitSha": None, "workflowRunId": None})

    def test_native_or_shadowed_route_is_rejected(self):
        pack = copy.deepcopy(PACK)
        pack["routes"][0]["nativeLiveness"] = {"status": 200}
        with self.assertRaisesRegex(ValueError, "non-native"):
            probe.pack_identity(pack)
        pack = copy.deepcopy(PACK)
        pack["routes"].append({"method": "GET", "path": probe.REQUEST})
        with self.assertRaisesRegex(ValueError, "non-native"):
            probe.pack_identity(pack)

    def test_startup_failure_does_not_send_a_request(self):
        cases = {"rejected": "rejected startup", "exit": "before readiness", "wrong-addr": "wrong address",
                 "wrong-pack": "pack identity", "partial-ready": "ready line", "stderr-ready": "ready line"}
        for mode, error in cases.items():
            with self.subTest(mode=mode), patch.object(probe, "SAMPLE_TIMEOUT", 1):
                binary = self.child(mode)
                with self.assertRaisesRegex((ValueError, TimeoutError), error):
                    probe.sample(binary, self.pack, self.identity)
                self.check_child(binary, [])

    def test_no_retry_after_bad_reply_or_timeout(self):
        for mode, error in {"wrong-body": "expected JSON", "wrong-status": "HTTP 503",
                            "short-body": "incomplete", "stall-reply": "timed out"}.items():
            with self.subTest(mode=mode), patch.object(probe, "SAMPLE_TIMEOUT", 1):
                binary = self.child(mode)
                with self.assertRaisesRegex((ValueError, TimeoutError), error):
                    probe.sample(binary, self.pack, self.identity)
                self.check_child(binary, ["/hello/Rafi"])

    def test_missing_rss_is_a_failure_and_reaps_the_child(self):
        binary = self.child("success")
        with patch.object(probe, "vm_rss", side_effect=ValueError("no VmRSS")):
            with self.assertRaisesRegex(ValueError, "no VmRSS"):
                probe.sample(binary, self.pack, self.identity)
        self.check_child(binary, ["/hello/Rafi"])

    def test_cli_fails_without_emitting_a_report(self):
        binary = self.child("wrong-body")
        run = subprocess.run([sys.executable, spec.origin, binary, self.pack], capture_output=True, timeout=5)
        self.assertNotEqual(run.returncode, 0)
        self.assertIn(b"sample 1/32", run.stderr)
        self.assertEqual(run.stdout, b"")
        self.check_child(binary, ["/hello/Rafi"])


if __name__ == "__main__":
    unittest.main()
