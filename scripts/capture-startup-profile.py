#!/usr/bin/env python3
"""Capture bounded startup profile evidence for a generated runtime pack.

Use perf stat when available and fall back to wall-clock measurement. Publish
startup/allocator evidence only from an attempt that reached runtime readiness.
"""
import json
import os
import selectors
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import time
from pathlib import Path


HOST = "127.0.0.1"
STARTUP_TIMEOUT = {"perf": 2, "wall-clock": 8}
SHUTDOWN_TIMEOUT = 3
OUTPUT_LIMIT = 12000
ALLOC_COUNTERS = (
    "mallocCalls", "callocCalls", "reallocCalls", "freeCalls", "allocatedBytes", "reallocatedBytes",
)


def free_port():
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as sock:
        sock.bind((HOST, 0))
        return sock.getsockname()[1]


def is_ready(event, addr):
    stages = event.get("stages")
    startup_ms = event.get("startupMs")
    return (
        event.get("event") == "ready"
        and event.get("ok") is not False
        and event.get("addr") == addr
        and type(startup_ms) in (float, int)
        and 0 < startup_ms < float("inf")
        and isinstance(stages, list)
        and all(
            isinstance(stage, dict)
            and isinstance(stage.get("stage"), str)
            and type(stage.get("ms")) in (float, int)
            and 0 <= stage["ms"] < float("inf")
            for stage in stages
        )
        and any(stage["stage"] == "listen" for stage in stages)
    )


def run_attempt(root, tool, command, addr, env):
    started = time.monotonic()
    ready, rejection = None, None
    captured = {"stdout": b"", "stderr": b""}
    pending = captured.copy()
    with selectors.DefaultSelector() as selector:
        proc = subprocess.Popen(
            command, cwd=root, env=env, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
            start_new_session=True,
        )

        def drain(deadline, watch_startup=False):
            nonlocal ready, rejection
            while selector.get_map() and time.monotonic() < deadline:
                for key, _ in selector.select(max(0, deadline - time.monotonic())):
                    chunk = os.read(key.fd, 4096)
                    if not chunk:
                        selector.unregister(key.fileobj)
                        continue
                    name = key.data
                    captured[name] = (captured[name] + chunk)[-OUTPUT_LIMIT:]
                    if not watch_startup:
                        continue
                    *lines, tail = chunk.split(b"\n")
                    # A bounded pending buffer avoids blocking on partial lines
                    # and discards overlong lines, not just their first chunk.
                    prefix = pending[name]
                    if lines:
                        if prefix is None:
                            lines.pop(0)
                        else:
                            lines[0] = prefix + lines[0]
                        prefix = b""
                    pending[name] = (
                        prefix + tail if prefix is not None and len(prefix) + len(tail) <= OUTPUT_LIMIT else None
                    )
                    for line in lines:
                        if len(line) > OUTPUT_LIMIT:
                            continue
                        try:
                            event = json.loads(line)
                        except (ValueError, RecursionError):
                            continue
                        if not isinstance(event, dict):
                            continue
                        if event.get("event") == "startup.rejected" or (
                            event.get("event") == "ready" and event.get("ok") is False
                        ):
                            rejection = event
                        elif name == "stdout" and is_ready(event, addr):
                            ready = event
                if watch_startup and (ready is not None or rejection is not None):
                    break

        def finish(deadline):
            drain(deadline)
            if selector.get_map():
                raise subprocess.TimeoutExpired(command, SHUTDOWN_TIMEOUT)
            proc.wait(timeout=max(0, deadline - time.monotonic()))

        def signal_attempt(sig):
            # Only this attempt's private process group (perf and its child).
            # Do not signal by port or reap the leader before group cleanup.
            try:
                os.killpg(proc.pid, sig)
            except ProcessLookupError:
                pass

        try:
            selector.register(proc.stdout, selectors.EVENT_READ, "stdout")
            selector.register(proc.stderr, selectors.EVENT_READ, "stderr")
            deadline = started + STARTUP_TIMEOUT[tool]
            drain(deadline, watch_startup=True)
            if rejection is not None or not selector.get_map():
                # Let startup rejections exit naturally so the real code is retained.
                try:
                    finish(time.monotonic() + SHUTDOWN_TIMEOUT if rejection else deadline)
                except subprocess.TimeoutExpired:
                    pass
        finally:
            try:
                if proc.returncode is None:
                    signal_attempt(signal.SIGTERM)
                    try:
                        finish(time.monotonic() + SHUTDOWN_TIMEOUT)
                    except subprocess.TimeoutExpired:
                        signal_attempt(signal.SIGKILL)
                        finish(time.monotonic() + SHUTDOWN_TIMEOUT)
            finally:
                proc.stdout.close()
                proc.stderr.close()
    return {
        "tool": tool,
        "exitCode": proc.returncode,
        "elapsedMs": round((time.monotonic() - started) * 1000, 3),
        "stdout": captured["stdout"].decode(errors="replace"),
        "stderr": captured["stderr"].decode(errors="replace"),
        "ready": ready if rejection is None else None,
        "rejection": rejection,
    }


def collect(root, pack, runtime, alloc_source, alloc_library, alloc_profile, scratch, record):
    allocation = record["allocation"]
    cc = record["tools"]["cc"]
    if cc and alloc_source.is_file():
        try:
            with tempfile.TemporaryDirectory(dir=alloc_library.parent) as tmp:
                staged_library = Path(tmp) / alloc_library.name
                compiled = subprocess.run(
                    [cc, "-shared", "-fPIC", "-O2", "-ldl", "-o", str(staged_library), str(alloc_source)],
                    cwd=root, capture_output=True, text=True, timeout=30,
                )
                if compiled.returncode == 0:
                    staged_library.replace(alloc_library)
                    allocation["status"] = "ready"
                else:
                    allocation.update(status="blocked", error=compiled.stderr[-4000:])
        except (OSError, subprocess.TimeoutExpired) as exc:
            allocation.update(status="blocked", error=f"allocation tracer build failed: {exc}")
    else:
        allocation.update(status="blocked", error="C compiler or allocation tracer source unavailable")

    perf = record["tools"]["perf"]
    record["attempts"] = attempts = []
    for tool in (["perf", "wall-clock"] if perf else ["wall-clock"]):
        # Release the ephemeral reservation before launch. A competing bind
        # surfaces as the child's listen rejection, not as readiness.
        port = free_port()
        cmd = [str(runtime), "--pack", str(pack), "--host", HOST, "--port", str(port), "--log", "off"]
        env = os.environ.copy()
        env.pop("VELQU_ALLOC_PROFILE", None)
        attempt_alloc = scratch / f"{tool}.alloc.json"
        if allocation["status"] == "ready":
            tracer_env = {"VELQU_ALLOC_PROFILE": str(attempt_alloc), "LD_PRELOAD": str(alloc_library)}
            if tool == "perf":
                # Only preload the runtime, never the profiler wrapper.
                cmd = ["env", *(f"{key}={value}" for key, value in tracer_env.items()), *cmd]
            else:
                env.update(tracer_env)
        if tool == "perf":
            cmd = [perf, "stat", "-x,", "-e", "task-clock,context-switches,page-faults", "--", *cmd]
        try:
            attempt = run_attempt(root, tool, cmd, f"{HOST}:{port}", env)
        except OSError as exc:
            if tool != "perf":
                raise
            attempts.append({"tool": tool, "error": str(exc)})
            record["perfUnavailable"] = "could not launch perf; retried with wall-clock"
            continue
        attempts.append(attempt)
        if tool == "perf" and attempt["ready"] is None and attempt["rejection"] is None:
            record["perfUnavailable"] = "perf attempt did not reach readiness; retried with wall-clock"
            continue
        break

    record.update({key: attempt[key] for key in ("tool", "exitCode", "elapsedMs", "stdout", "stderr")})
    if attempt["rejection"] is not None:
        record.update(status="startup-rejected", error="runtime rejected startup", rejection=attempt["rejection"])
    elif attempt["ready"] is None:
        record.update(status="not-ready", error="runtime did not emit a valid ready line before exit or timeout")
    elif attempt["exitCode"] not in (0, -signal.SIGTERM, 128 + signal.SIGTERM):
        record.update(status="error", error="runtime or profiler exited unexpectedly after readiness")
    else:
        record.update(
            status="captured", ready=attempt["ready"], startupStages=attempt["ready"]["stages"],
            termination="ready-line-bounded",
        )
        if tool == "perf":
            metrics = {}
            for line in attempt["stderr"].splitlines():
                fields = line.split(",")
                if len(fields) >= 3 and fields[2].strip():
                    metrics[fields[2].strip()] = fields[0].strip()
            record["perfStat"] = metrics
    if allocation["status"] == "ready":
        if record["status"] != "captured":
            allocation["status"] = "not-run"
        else:
            try:
                counts = json.loads(attempt_alloc.read_text())
                if not isinstance(counts, dict) or any(
                    type(counts.get(key)) is not int or counts[key] < 0 for key in ALLOC_COUNTERS
                ):
                    raise ValueError("invalid allocation counters")
            except (OSError, ValueError) as exc:
                allocation.update(status="blocked", error=f"allocation profile unavailable: {exc}")
            else:
                attempt_alloc.replace(alloc_profile)
                allocation.update(status="captured", counts=counts)


def capture(root, pack, out):
    runtime = root / "target/release/velqu-runtime"
    alloc_source = root / "scripts/alloc-tracer.c"
    alloc_library = root / "target/alloc-tracer.so"
    alloc_profile = out.with_suffix(".alloc.json")

    def display(path):
        return str(path.relative_to(root) if path.is_relative_to(root) else path)

    record = {
        "format": "velqu-startup-profile-v1",
        "generatedAt": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
        "pack": display(pack),
        "runtime": display(runtime),
        "tools": {
            "perf": shutil.which("perf"),
            "time": "/usr/bin/time" if Path("/usr/bin/time").exists() else shutil.which("time"),
            "valgrind": shutil.which("valgrind"),
            "cc": shutil.which("cc"),
        },
        "allocation": {
            "status": "not-run",
            "source": display(alloc_source),
            "library": display(alloc_library),
            "output": display(alloc_profile),
        },
        "status": "not-run",
    }
    try:
        out.parent.mkdir(parents=True, exist_ok=True)
        with tempfile.TemporaryDirectory(dir=out.parent) as tmp:
            scratch = Path(tmp)
            if not runtime.is_file() or not pack.is_file():
                record.update(status="missing-artifact", error=f"runtime or pack missing: {runtime}, {pack}")
            else:
                try:
                    collect(root, pack, runtime, alloc_source, alloc_library, alloc_profile, scratch, record)
                except (OSError, ValueError, subprocess.TimeoutExpired) as exc:
                    record.update(status="error", error=str(exc))
            staged = scratch / "profile.json"
            staged.write_text(json.dumps(record, indent=2) + "\n")
            if record["status"] == "captured":
                staged.replace(out)
            else:
                # Keep any prior evidence; a failed run is still visible on
                # stdout and via its non-zero exit status to the harness.
                try:
                    out.hardlink_to(staged)
                except FileExistsError:
                    pass
    except OSError as exc:
        record.update(status="error", error=f"could not publish startup profile: {exc}")
    print(json.dumps(record, indent=2))
    return 0 if record["status"] == "captured" else 1


def main(argv):
    root = Path(__file__).resolve().parents[1]
    pack = root / (argv[0] if argv else "benchmarks/raw/packs/app-10000.qpack")
    out = root / (argv[1] if len(argv) > 1 else "benchmarks/raw/profiles/startup-10000.json")
    return capture(root, pack, out)


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
