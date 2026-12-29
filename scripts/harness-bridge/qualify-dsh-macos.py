#!/usr/bin/env python3
"""Qualify the DSH worker only: no signed-in Host, browser, or external provider."""

import argparse
import hashlib
import json
import os
import platform
import runpy
import subprocess
import tempfile
import threading
import uuid
from http.server import ThreadingHTTPServer
from pathlib import Path

SHARED = runpy.run_path(str(Path(__file__).with_name("qualify-native-macos.py")))
VERSION = "0.4.0-rc.1"
SINGLE_DISABLED = (
    "session-persistence-jsonl", "session-query-sqlite", "session-search-sqlite",
    "session-projection-cache", "session-checkpoint-policy", "tool-agent-team", "agent-team",
)


class Provider(SHARED["Provider"]):
    def do_POST(self):
        self.server.requests += 1
        if self.server.single_root is not None:
            scratch, = self.server.single_root.glob("harness-bridge-job-*")
            self.server.patch_seen = (scratch / "dsh-patch.yml").read_text() == (
                self.server.single_patch
            )
        if not self.server.reject:
            return super().do_POST()
        self.rfile.read(int(self.headers["content-length"]))
        self.send_response(401)
        self.send_header("Content-Type", "application/json")
        self.end_headers()
        self.wfile.write(b'{"error":{"message":"synthetic unauthorized","type":"authentication_error"}}')


def check(root, server, args):
    work, home, tmp = [root / name for name in ("work", "home", "tmp")]
    for directory in (work, home, tmp, root / "results"):
        directory.mkdir(mode=0o700)
    url = f"http://127.0.0.1:{server.server_port}"
    env = dict(PATH=os.environ["PATH"], HOME=str(home), TMPDIR=str(tmp),
               DEEPSEEK_BASE_URL=url, DEEPSEEK_API_KEY="fixture-key",
               DSH_TELEMETRY_MODE="DISABLED")
    sandbox = SHARED["sandbox"](root)
    cli = str(args.dsh.resolve(strict=True))
    version = subprocess.check_output([*sandbox, cli, "--version"], cwd=work,
                                      env=env, text=True, timeout=10).strip()
    assert version == VERSION, version
    # Inspect a finished CLI before removing its private home. A post-cleanup
    # Bridge directory alone cannot prove that no transcript was ever saved.
    direct = root / "direct"
    direct.mkdir(mode=0o700)
    patch = direct / "once.yml"
    patch.write_text("".join(f"- id: {key}\n  disabled: true\n" for key in SINGLE_DISABLED))
    server.single_patch = patch.read_text()
    command = [*sandbox, cli, "--profile", "headless", "--patch", str(patch), "--json", "-"]
    once = subprocess.run(command, cwd=work, input="Fixture first prompt", text=True,
                          env={**env, "HOME": str(direct), "DSH_HOME": str(direct / "dsh")},
                          capture_output=True, timeout=25, check=True)
    events = [json.loads(line) for line in once.stdout.splitlines()]
    assert events[0]["type"] == "session" and events[-1]["type"] == "final"
    assert events[-1]["sessionId"] == events[0]["sessionId"]
    assert events[-1]["reason"]["kind"] == "completed" and events[-1]["text"] == "OK"
    assert not any(direct.rglob("*.jsonl*")) and not any(direct.rglob("*.sqlite*"))
    assert not (direct / "dsh/sessions").exists()
    assert not (direct / "dsh/storages/session_projcache").exists()
    print("headless", version, "direct one-shot: no transcript or session database before cleanup", flush=True)

    cfg = root / "config.json"
    cfg.write_text(json.dumps({
        "workspaces": {"local": str(work)}, "results_dir": str(root / "results"),
        "workers": {"seek": {"kind": "dsh", "program": cli}},
        "env_allowlist": ["DEEPSEEK_BASE_URL", "DEEPSEEK_API_KEY"],
        "secret_env": ["DEEPSEEK_API_KEY"],
    }))
    proc = subprocess.Popen([*sandbox, str(args.bridge.resolve(strict=True)), "--config", str(cfg)],
                            env=env, cwd=work, stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True)
    try:
        client = SHARED["Client"](proc)
        health = client.call("harness_health", {})
        worker, = health["workers"]
        assert worker["id"] == "seek" and worker["version"] == VERSION
        assert worker["minimum_version"] == VERSION and worker["submittable"] and worker["continuable"]
        assert worker["session_policy"] == "disabled"
        assert worker["continuation_session_policy"] == "isolated_temporary"
        print("bridge", health["bridge_version"], "admission: disabled / isolated_temporary", flush=True)

        def submit(prompt, multi):
            return client.call("harness_submit", {
                "instance_id": health["instance_id"], "request_id": uuid.uuid4().hex,
                "adapter": "seek", "workspace_id": "local", "prompt": prompt,
                "continuable": multi, "deadline_ms": 25000,
            })["job_id"]

        def wait(job):
            return client.call("harness_wait", {"job_id": job})

        def clean(result):
            assert result["cleanup"]["confirmed"]
            assert not list(tmp.glob("harness-bridge-job-*"))
            assert not (home / ".dsh").exists() and not list(work.iterdir())

        server.single_root = tmp
        result = wait(submit("Fixture first prompt", False))["result"]
        server.single_root = None
        assert server.patch_seen, "Bridge one-shot did not use the qualified suppression patch"
        assert result["status"] == "completed" and result["worker_final_output"] == "OK"
        clean(result)
        print("bridge one-shot: completed and cleaned", flush=True)
        nonce = uuid.uuid4().hex
        job = submit("TASK_" + nonce, True)
        first = wait(job)
        assert first["state"] == "turn_ready" and first["turn_result"]["worker_output"] == "FIRST_" + nonce
        scratch, = tmp.glob("harness-bridge-job-*")
        assert scratch.stat().st_mode & 0o777 == 0o700
        session_root = scratch / "dsh-sessions"
        transcript, = scratch.rglob("*.jsonl.zstd")
        assert transcript.is_relative_to(session_root) and transcript.stat().st_size > 0
        identity = transcript.parent.name
        assert identity.startswith("session-") and identity not in json.dumps(first)
        follow = {"job_id": job, "request_id": "next", "prompt": "Fixture second prompt", "deadline_ms": 25000}
        assert client.call("harness_continue", follow)["turn"] == 2
        assert client.call("harness_continue", follow)["reused"]
        second = wait(job)
        assert second["state"] == "turn_ready" and second["turn_result"]["worker_output"] == "SECOND_" + nonce
        assert list(scratch.rglob("*.jsonl.zstd")) == [transcript]
        assert identity not in json.dumps(second)
        done = client.call("harness_finish", {"job_id": job})
        assert done["status"] == "completed" and done["worker_final_output"] == "SECOND_" + nonce
        assert done["usage"]["input_tokens"] == 20 and second["turn_result"]["usage"]["input_tokens"] == 10
        clean(done)
        print("resume: two turns, same private transcript and history nonce, replay deduplicated, usage and finish cleanup confirmed", flush=True)

        server.reject = True
        before = server.requests
        failed = wait(submit("Fixture rejected", False))["result"]
        assert server.requests > before and failed["status"] == "failed"
        assert failed["error"]["code"] == "AUTH_REQUIRED", failed["error"]["code"]
        assert "fixture-key" not in json.dumps(failed)
        clean(failed)
        print("HTTP 401: AUTH_REQUIRED, no key disclosure, cleanup confirmed", flush=True)
        server.reject = False
        pending = submit("Fixture first prompt", True)
        assert wait(pending)["state"] == "turn_ready"
        scratch, = tmp.glob("harness-bridge-job-*")
        proc.stdin.close()
        assert proc.wait(timeout=10) == 0 and not scratch.exists()
        print("orderly shutdown: suspended Job removed", flush=True)
    finally:
        if proc.poll() is None:
            if not proc.stdin.closed:
                proc.stdin.close()
            try:
                proc.wait(timeout=10)
            except subprocess.TimeoutExpired:
                proc.kill()
                proc.wait(timeout=10)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--bridge", type=Path, default=Path("target/debug/harness-bridge"))
    parser.add_argument("--dsh", type=Path, default=Path("test/blueprint/node_modules/.bin/dsh"))
    args = parser.parse_args()
    if not __debug__ or (platform.system(), platform.machine()) != ("Darwin", "arm64"):
        parser.error("requires macOS arm64 and assertions enabled")
    print("worker-only qualification; synthetic loopback, no signed-in controller or external model")
    print("bridge_sha256", hashlib.sha256(args.bridge.read_bytes()).hexdigest())
    with ThreadingHTTPServer(("127.0.0.1", 0), Provider) as server:
        server.custom_route = SHARED["CustomRouteProbe"]()
        server.single_root = None
        server.patch_seen = False
        server.requests = 0
        server.reject = False
        threading.Thread(target=server.serve_forever, daemon=True).start()
        try:
            with tempfile.TemporaryDirectory(prefix="xl-dsh-only-") as directory:
                check(Path(directory).resolve(), server, args)
        finally:
            server.shutdown()


if __name__ == "__main__":
    main()
