#!/usr/bin/env python3
"""Linux CI diagnostic: fresh process to first proof C3 response (no thresholds)."""

import hashlib
import http.client
import json
import math
import os
import platform
import selectors
import signal
import socket
import subprocess
import sys
import time
from pathlib import Path

HOST = "127.0.0.1"
REQUEST = "/hello/Rafi"
SAMPLES = 32
SAMPLE_TIMEOUT = 10  # Functional deadline, not a performance budget.
LOG_LIMIT = 64 * 1024
BODY_LIMIT = 1024


def pack_identity(pack):
    routes = [r for r in pack["routes"] if r["method"] == "GET"]
    hello = [r for r in routes if r["path"] == "/hello/:name"]
    if (pack["appId"] != "proof" or len(hello) != 1 or hello[0]["id"] != "hello.get"
            or hello[0]["handler"] != "hello.get"
            or hello[0]["nativeLiveness"] is not None
            or hello[0]["params"]["schema"] != "sch:hello.get.params"
            or any(r["path"] == REQUEST for r in routes)):
        raise ValueError("proof C3 must be the parameterized, non-native hello.get handler")
    return {"appId": pack["appId"], **{
        field: pack["integrity"][field] for field in ("bundleSha256", "routesSha256")
    }}


def remaining(deadline):
    seconds = deadline - time.monotonic()
    if seconds <= 0:
        raise TimeoutError("sample deadline expired")
    return seconds


def wait_ready(child, addr, identity, deadline):
    total = 0
    ready = None
    ready_at = None
    with selectors.DefaultSelector() as selector:
        selector.register(child.stdout, selectors.EVENT_READ, bytearray())
        selector.register(child.stderr, selectors.EVENT_READ, bytearray())
        while selector.get_map():
            events = selector.select(remaining(deadline))
            if not events:
                raise TimeoutError("timed out waiting for child ready line")
            for key, _ in events:
                chunk = os.read(key.fd, 4096)
                if not chunk:
                    selector.unregister(key.fileobj)
                    continue
                total += len(chunk)
                if total > LOG_LIMIT:
                    raise ValueError("startup log exceeded diagnostic limit")
                key.data.extend(chunk)
                *lines, tail = key.data.split(b"\n")
                key.data[:] = tail
                for line in lines:
                    try:
                        event = json.loads(line)
                    except (ValueError, RecursionError):
                        continue
                    if not isinstance(event, dict):
                        continue
                    name = event.get("event")
                    if name == "startup.rejected" or (name == "ready" and event.get("ok") is False):
                        raise ValueError(f"child rejected startup (stage: {event.get('stage', 'unknown')})")
                    if name != "ready" or key.fileobj is not child.stdout:
                        continue
                    if event.get("addr") != addr or any(event.get(k) != v for k, v in identity.items()):
                        raise ValueError("child ready line has wrong address or pack identity")
                    startup_ms = event.get("startupMs")
                    if type(startup_ms) not in (int, float) or not 0 <= startup_ms < math.inf:
                        raise ValueError("child ready line has invalid startupMs")
                    if ready_at is None:
                        ready_at = time.monotonic()
                    # Keep validating the rest of the batch and preserve startupMs selection.
                    ready = startup_ms
            if child.poll() is not None:
                break
            if ready_at is not None:
                return ready, ready_at
    raise ValueError(f"child closed its logs or exited before readiness (exit={child.poll()})")


def http_timeout(_signum, _frame):
    raise TimeoutError("timed out reading first handler response")


def first_reply(port, deadline):
    # Socket timeouts alone measure inactivity, not the whole HTTP exchange.
    # The main-thread alarm also bounds a peer that continually trickles bytes.
    previous = signal.signal(signal.SIGALRM, http_timeout)
    connection = http.client.HTTPConnection(HOST, port)
    try:
        signal.setitimer(signal.ITIMER_REAL, remaining(deadline))
        connection.request("GET", REQUEST, headers={"Connection": "close"})
        with connection.getresponse() as response:
            if response.status != 200:
                raise ValueError(f"first handler returned HTTP {response.status}, expected 200")
            if response.headers.get_content_type() != "application/json":
                raise ValueError("first handler did not return application/json")
            body = response.read(BODY_LIMIT + 1)
            finished = time.monotonic()
            if len(body) > BODY_LIMIT or response.length not in (None, 0):
                raise ValueError("first handler body too large or incomplete")
        if finished > deadline:
            raise TimeoutError("first handler reply arrived after the sample deadline")
        return body, finished
    finally:
        signal.setitimer(signal.ITIMER_REAL, 0)
        signal.signal(signal.SIGALRM, previous)
        connection.close()


def vm_rss(pid):
    for line in Path(f"/proc/{pid}/status").read_text().splitlines():
        if line.startswith("VmRSS:"):
            fields = line.split()
            if len(fields) == 3 and fields[2] == "kB" and int(fields[1]) > 0:
                return int(fields[1])  # Linux procfs kB fields are KiB.
            break
    raise ValueError("child has no valid VmRSS in /proc status")


def phase_ms(started, ready_at, finished):
    # readyMs includes parent scheduling and log-pipe delivery/parsing, not just runtime startup.
    # replyMs includes remaining log processing, connect, request and the first handler reply.
    return {"firstHandlerMs": round((finished - started) * 1000, 3),
            "readyMs": round((ready_at - started) * 1000, 3),
            "replyMs": round((finished - ready_at) * 1000, 3)}


def ready_gap_ms(ready_ms, startup_ms):
    # Parent spawn and runtime startup use different clock origins; keep negative gaps.
    return round(ready_ms - startup_ms, 3)


def sample(binary, pack, identity):
    # The runtime reports its configured port and does not support port 0.
    # Select a free port without sending any probe; a bind race fails closed.
    with socket.socket() as reservation:
        reservation.bind((HOST, 0))
        port = reservation.getsockname()[1]
    started = time.monotonic()
    child = subprocess.Popen(
        [binary, "--pack", pack, "--host", HOST, "--port", str(port)],
        stdout=subprocess.PIPE, stderr=subprocess.PIPE,
    )
    try:
        deadline = started + SAMPLE_TIMEOUT
        startup_ms, ready_at = wait_ready(child, f"{HOST}:{port}", identity, deadline)
        body, finished = first_reply(port, deadline)
        rss = vm_rss(child.pid)
        if json.loads(body, object_pairs_hook=list) != [("message", "Hello Rafi")]:
            raise ValueError("first handler response did not match the expected JSON")
        if child.poll() is not None:
            raise ValueError(f"child exited unexpectedly (exit={child.returncode})")
    finally:
        # The sample ends at the reply/RSS observation, not a graceful drain.
        # Require our SIGKILL on success so an independent exit can't pass.
        try:
            child.kill()
            exit_code = child.wait(timeout=3)
        finally:
            child.stdout.close()
            child.stderr.close()
    if exit_code != -signal.SIGKILL:
        raise ValueError(f"child exited unexpectedly (exit={exit_code})")
    phases = phase_ms(started, ready_at, finished)
    return {"firstHandlerMs": phases["firstHandlerMs"],
            "startupMs": round(startup_ms, 3), "vmRssKiB": rss,
            "readyMs": phases["readyMs"], "replyMs": phases["replyMs"],
            "readyGapMs": ready_gap_ms(phases["readyMs"], round(startup_ms, 3))}


def percentiles(values):
    ordered = sorted(values)
    return {f"p{p}": ordered[math.ceil(p * len(ordered) / 100) - 1] for p in (50, 95, 99)}


def source_receipt():
    return {"gitSha": os.environ.get("GITHUB_SHA"),
            "workflowRunId": os.environ.get("GITHUB_RUN_ID")}


def measure(binary, pack):
    if sys.platform != "linux":
        raise ValueError("first-handler diagnostic requires Linux procfs")
    binary, pack = Path(binary).resolve(), Path(pack).resolve()
    with binary.open("rb") as f:
        runtime_artifact = {"bytes": os.fstat(f.fileno()).st_size,
                            "sha256": hashlib.file_digest(f, "sha256").hexdigest()}
    pack_bytes = pack.read_bytes()
    identity = pack_identity(json.loads(pack_bytes))
    samples = []
    for i in range(SAMPLES):
        try:
            samples.append(sample(binary, pack, identity))
        except (OSError, ValueError, http.client.HTTPException, subprocess.SubprocessError) as exc:
            raise ValueError(f"sample {i + 1}/{SAMPLES}: {exc}") from exc
    return {
        "schema": "velqu-first-handler-receipt/1",
        "verdict": "diagnostic-only",
        "environment": {"platform": sys.platform, "machine": platform.machine(),
                        "python": platform.python_version(), "cpuCount": os.cpu_count()},
        "source": source_receipt(),
        "flags": {"samples": SAMPLES, "sampleTimeoutSeconds": SAMPLE_TIMEOUT},
        "diagnostic": "linux-proof-first-handler",
        "request": f"GET {REQUEST}",
        "runtime": runtime_artifact,
        "qpack": {"bytes": len(pack_bytes), "sha256": hashlib.sha256(pack_bytes).hexdigest()},
        "percentileMethod": "nearest-rank",
        "percentiles": {k: percentiles([s[k] for s in samples]) for k in samples[0]},
        # startupMs is the runtime's ready-line window, not firstHandlerMs.
        "samples": samples,
    }


if __name__ == "__main__":
    if len(sys.argv) != 3:
        sys.exit(f"usage: {sys.argv[0]} RUNTIME PROOF_QPACK")
    try:
        print(json.dumps(measure(*sys.argv[1:]), separators=(",", ":")))
    except (OSError, ValueError, KeyError, TypeError) as exc:
        sys.exit(f"first-handler diagnostic: {exc}")
