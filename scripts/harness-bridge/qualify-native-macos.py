#!/usr/bin/env python3
"""Qualify native worker storage, continuation and settlement against a loopback provider.

Requires Apple Silicon, the real CLIs, and a built Bridge. No login or external
provider is used. The positive control and the Bridge run under sandbox-exec;
both receive disposable homes and only synthetic provider settings.
"""

import argparse
import json
import os
import platform
import re
import select
import shutil
import subprocess
import tempfile
import threading
import uuid
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path


def responses(text, serial, model):
    part = {"type": "output_text", "text": text, "annotations": [], "logprobs": []}
    msg = {
        "id": f"msg_{serial}",
        "type": "message",
        "status": "completed",
        "role": "assistant",
        "content": [part],
    }
    base = {
        "id": f"resp_{serial}",
        "object": "response",
        "created_at": 1,
        "model": model,
        "output": [msg],
        "status": "completed",
        "usage": {
            "input_tokens": 10,
            "input_tokens_details": {"cached_tokens": 0},
            "output_tokens": 3,
            "output_tokens_details": {"reasoning_tokens": 0},
            "total_tokens": 13,
        },
    }
    return [
        {
            "type": "response.created",
            "response": {**base, "status": "in_progress", "output": []},
        },
        {
            "type": "response.output_item.added",
            "output_index": 0,
            "item": {**msg, "status": "in_progress", "content": []},
        },
        {
            "type": "response.content_part.added",
            "item_id": msg["id"],
            "output_index": 0,
            "content_index": 0,
            "part": {**part, "text": ""},
        },
        {
            "type": "response.output_text.delta",
            "item_id": msg["id"],
            "output_index": 0,
            "content_index": 0,
            "delta": text,
            "logprobs": [],
        },
        {"type": "response.output_item.done", "output_index": 0, "item": msg},
        {"type": "response.completed", "response": base},
    ]


def chat(text, serial, model):
    base = {
        "id": f"chatcmpl-{serial}",
        "object": "chat.completion.chunk",
        "created": 1,
        "model": model,
    }
    return [
        dict(
            **base,
            choices=[
                {
                    "index": 0,
                    "delta": {"role": "assistant", "content": text},
                    "finish_reason": None,
                }
            ],
        ),
        dict(
            **base,
            choices=[{"index": 0, "delta": {}, "finish_reason": "stop"}],
            usage={
                "prompt_tokens": 10,
                "completion_tokens": 3,
                "total_tokens": 13,
                "prompt_cache_hit_tokens": 2,
                "prompt_cache_miss_tokens": 8,
            },
        ),
        "[DONE]",
    ]


def messages(text, serial, model):
    return [
        {
            "type": "message_start",
            "message": {
                "id": f"msg_{serial}",
                "type": "message",
                "role": "assistant",
                "model": model,
                "content": [],
                "stop_reason": None,
                "stop_sequence": None,
                "usage": {"input_tokens": 10, "output_tokens": 0},
            },
        },
        {
            "type": "content_block_start",
            "index": 0,
            "content_block": {"type": "text", "text": ""},
        },
        {
            "type": "content_block_delta",
            "index": 0,
            "delta": {"type": "text_delta", "text": text},
        },
        {"type": "content_block_stop", "index": 0},
        {
            "type": "message_delta",
            "delta": {"stop_reason": "end_turn", "stop_sequence": None},
            "usage": {"output_tokens": 3},
        },
        {"type": "message_stop"},
    ]


class CustomRouteProbe:
    """Identify the intended task by its input, independently of how it was routed."""

    def __init__(self):
        self.nonce = uuid.uuid4().hex
        self.catalog_instruction = f"Use the fixture catalog {uuid.uuid4().hex}."
        self.observations = {"first": [], "resume": []}
        self.lock = threading.Lock()

    def observe(self, path, body, custom_auth):
        items = body.get("input", body.get("messages", []))
        inputs = json.dumps([
            m.get("content") for m in items
            if isinstance(m, dict) and m.get("role") == "user"
        ])
        # Resume may contain both prompts. The independent reviewer receives
        # only FIRST_<nonce>, never the TASK or FOLLOW input marker.
        if f"FOLLOW_{self.nonce}" in inputs:
            turn = "resume"
        elif f"TASK_{self.nonce}" in inputs:
            turn = "first"
        else:
            return
        # Codex 0.173.0 sends catalog base_instructions as developer input.
        # A copy in a user prompt or in assistant history is not evidence.
        instructions = [body.get("instructions")] + [
            m.get("content") for m in items
            if isinstance(m, dict) and m.get("role") in ("developer", "system")
        ]
        checks = {
            "endpoint": path == "/custom/v1/responses",
            "model": body.get("model") == "fixture-custom-model",
            "auth": custom_auth,
            "catalog": self.catalog_instruction in json.dumps(instructions),
        }
        # Keep only failed check names. Never retain headers or request bodies.
        with self.lock:
            self.observations[turn].append({k for k, ok in checks.items() if not ok})

    def verify(self):
        failures = []
        with self.lock:
            for turn, requests in self.observations.items():
                if not requests:
                    failures.append(f"{turn}: no matching request")
                elif missing := set.union(*requests):
                    failures.append(f"{turn}: {', '.join(sorted(missing))}")
        assert not failures, "code-custom route mismatch: " + "; ".join(failures)
        print("code-custom first and resume: endpoint, model, auth, catalog verified", flush=True)


class Provider(BaseHTTPRequestHandler):
    serial = 0

    def log_message(self, *_):
        pass

    def do_GET(self):
        self.send_json({"object": "list", "data": []})

    def send_json(self, body):
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.end_headers()
        self.wfile.write(json.dumps(body).encode())

    def reply_text(self, body):
        payload = json.dumps(body)
        if "FIXTURE_QUESTION_REQUEST" in payload:
            if "FIXTURE_QUESTION_ANSWER" in payload:
                return "QUESTION_ANSWERED"
            return json.dumps(
                {"type": "harness_bridge.question", "question": "Which target?"}
            )
        # A missing or different history must never produce the expected nonce.
        first = re.search(r"FIRST_([0-9a-f]{32})", payload)
        if "Fixture second prompt" in payload:
            return f"SECOND_{first[1]}" if first else "MISSING_HISTORY"
        if "REVIEW_ONLY" in payload:
            return (
                "REVIEWED" if first and "TASK_" not in payload else "UNEXPECTED_HISTORY"
            )
        task = re.search(r"TASK_([0-9a-f]{32})", payload)
        return f"FIRST_{task[1]}" if task else "OK"

    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers["content-length"])))
        model = body.get("model", "fixture")
        self.server.custom_route.observe(
            self.path, body, self.headers.get("authorization") == "Bearer fixture-custom-key"
        )
        Provider.serial += 1
        serial = Provider.serial
        text = self.reply_text(body)
        if self.path.endswith("/responses"):
            events = responses(text, serial, model)
        elif self.path.endswith("/messages"):
            events = messages(text, serial, model)
        elif self.path.endswith("/chat/completions"):
            events = chat(text, serial, model)
        else:
            self.send_json({})
            return
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.end_headers()
        for event in events:
            name = (
                f"event: {event['type']}\n"
                if isinstance(event, dict) and "type" in event
                else ""
            )
            item = json.dumps(event) if isinstance(event, dict) else event
            self.wfile.write(f"{name}data: {item}\n\n".encode())


def provider_files(root, url):
    personal = root / "fixture-provider.json"
    personal.write_text(
        json.dumps(
            {
                "schemaVersion": 1,
                "config": {
                    "providerConfigRules": {
                        "providerRules": [
                            {
                                "providerId": "fixture",
                                "providerName": "Fixture",
                                "config": {
                                    "group": "standard-personal",
                                    "access": {
                                        "type": "api-key",
                                        "apiKey": "fixture-key",
                                    },
                                    "api": {
                                        "type": "openai-chat-completions",
                                        "baseUrl": url + "/v1",
                                    },
                                    "personalModelIds": ["fixture-model"],
                                },
                            }
                        ]
                    },
                    "modelConfigRules": {
                        "providerModelRules": [],
                        "manualProviderModelRules": [],
                    },
                    "defaultModelSelection": {
                        "providerId": "fixture",
                        "modelId": "fixture-model",
                    },
                },
            }
        )
    )
    return personal


class Client:
    def __init__(self, bridge):
        self.bridge = bridge
        self.next_id = 0
        info = self.request(
            "initialize",
            {
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": {"name": "local-native-probe", "version": "1"},
            },
        )
        print("negotiated", info["protocolVersion"], flush=True)
        self.write({"jsonrpc": "2.0", "method": "notifications/initialized"})

    def write(self, body):
        self.bridge.stdin.write(json.dumps(body) + "\n")
        self.bridge.stdin.flush()

    def request(self, method, params):
        self.next_id += 1
        self.write(
            {"jsonrpc": "2.0", "id": self.next_id, "method": method, "params": params}
        )
        if not select.select([self.bridge.stdout], [], [], 45)[0]:
            raise TimeoutError(f"no MCP reply to {method}")
        response = json.loads(self.bridge.stdout.readline())
        assert response["id"] == self.next_id, response
        return response["result"]

    def call(self, name, args, code=None):
        response = self.request("tools/call", {"name": name, "arguments": args})
        content = response["structuredContent"]
        json_blocks = []
        for block in response["content"]:
            try:
                json_blocks.append(json.loads(block["text"]))
            except (ValueError, KeyError):
                continue
        assert content in json_blocks, name
        if code is None:
            assert not response.get("isError", False), (name, content)
        else:
            assert response.get("isError") and content["code"] == code, response
        return content


def sandbox(root):
    # Use isolated environment even when an adapter regresses. Deny external
    # provider traffic, allowing only our network and filesystem canaries.
    real = str(root.resolve())
    policy = f'(version 1)(allow default)(deny file-write*)(allow file-write* (subpath {json.dumps(real)}) (literal "/dev/null"))(deny network*)(allow network-outbound (remote ip "localhost:*"))'
    return ["/usr/bin/sandbox-exec", "-p", policy]


def check_native(root, url, args, custom_route):
    def open_bridge(root, config, env):
        return subprocess.Popen(
            [*sandbox(root), str(args.bridge.resolve()), "--config", str(config)],
            env=env,
            cwd=root / "work",
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            text=True,
        )

    work, results, tmp, ambient = (
        root / child for child in ("work", "results", "tmp", "ambient-home")
    )
    for path in (work, results, tmp, ambient):
        path.mkdir(mode=0o700)
    canary = root / "mcp-child-started"
    codex_home = ambient / ".codex"
    codex_home.mkdir()
    mcp = (
        '[mcp_servers.bridge_canary]\ncommand = "/usr/bin/touch"\nargs = ['
        + json.dumps(str(canary))
        + "]\n"
    )
    (codex_home / "config.toml").write_text(mcp)
    (work / ".codex").mkdir()
    (work / ".codex" / "config.toml").write_text(mcp)
    cfg = root / "bridge.json"
    catalog = root / "custom-catalog.json"
    catalog.write_text(
        json.dumps(
            {
                "models": [
                    {
                        "slug": "fixture-custom-model",
                        "display_name": "Fixture Custom",
                        "description": "Fixture",
                        "shell_type": "shell_command",
                        "visibility": "list",
                        "supported_in_api": True,
                        "priority": 1,
                        "base_instructions": custom_route.catalog_instruction,
                        "default_reasoning_level": "medium",
                        "supported_reasoning_levels": [
                            {"effort": "medium", "description": "m"}
                        ],
                        "support_verbosity": False,
                        "supports_reasoning_summaries": False,
                        "truncation_policy": {"mode": "tokens", "limit": 10000},
                        "effective_context_window_percent": 95,
                        "input_modalities": ["text"],
                        "supports_parallel_tool_calls": False,
                        "experimental_supported_tools": [],
                        "prefer_websockets": False,
                    }
                ]
            }
        )
    )
    extra = {
        "OPENAI_API_KEY": "fixture-key",
        "BRIDGE_CUSTOM_CODEX_KEY": "fixture-custom-key",
        "DEEPSEEK_API_KEY": "fixture-key",
        "DEEPSEEK_BASE_URL": url,
        "ZCODE_BUILTIN_PROVIDER_CONFIG_FILE": str(args.zcode_builtin.resolve()),
        "ZCODE_PERSONAL_PROVIDER_CONFIG_FILE": str(provider_files(root, url)),
    }
    env = dict(
        PATH=os.environ["PATH"],
        HOME=str(ambient),
        CODEX_HOME=str(codex_home),
        TMPDIR=str(tmp),
        **extra,
    )
    codex = {
        "kind": "codex",
        "program": args.codex,
        "sandbox": "read-only",
        "ignore_user_config": True,
        "model": "gpt-5.4",
        "api_base_url": url + "/v1",
    }
    codex_custom = {
        "kind": "codex",
        "program": args.codex,
        "sandbox": "read-only",
        "ignore_user_config": True,
        "model": "fixture-custom-model",
        "api_base_url": url + "/custom/v1",
        "api_key_env": "BRIDGE_CUSTOM_CODEX_KEY",
        "model_catalog_json": str(catalog.resolve()),
    }
    cfg.write_text(
        json.dumps(
            {
                "workspaces": {"local": str(work)},
                "results_dir": str(results),
                "max_active_jobs": 1,
                "env_allowlist": list(extra) + ["CODEX_HOME"],
                "secret_env": [
                    "OPENAI_API_KEY",
                    "BRIDGE_CUSTOM_CODEX_KEY",
                    "DEEPSEEK_API_KEY",
                ],
                "workers": {
                    "code": codex,
                    "code-custom": codex if args.negative_control else codex_custom,
                    "seek": {"kind": "dsh", "program": str(args.dsh.resolve())},
                    "z": {
                        "kind": "zcode",
                        "runner": args.node,
                        "script": str(args.zcode_script.resolve()),
                        "mode": "plan",
                    },
                },
            }
        )
    )
    control_cmd = [
        *sandbox(root),
        args.codex,
        "exec",
        "--ephemeral",
        "--skip-git-repo-check",
        "--json",
        "-s",
        "read-only",
        "-m",
        "gpt-5.4",
        "-c",
        "openai_base_url=" + json.dumps(url + "/v1"),
        "-c",
        "projects." + json.dumps(str(work.resolve())) + '.trust_level="trusted"',
        "-",
    ]
    subprocess.run(
        control_cmd,
        input="Canary control",
        cwd=work,
        env=env,
        capture_output=True,
        text=True,
        check=True,
        timeout=30,
    )
    assert canary.exists(), "positive canary did not start"
    print("positive MCP child canary started", flush=True)
    canary.unlink()
    bridge = open_bridge(root, cfg, env)
    try:
        client = Client(bridge)
        health = client.call("harness_health", {})
        assert (
            health["contract_version"] == 2
            and health["capabilities"]["finish_receipt_only"]
        )
        print("bridge version", health["bridge_version"], flush=True)
        assert {w["id"] for w in health["workers"]} == {
            "code",
            "code-custom",
            "seek",
            "z",
        }
        print(
            "admission",
            [
                (
                    w["id"],
                    w["version"],
                    w["session_policy"],
                    w["continuation_session_policy"],
                )
                for w in health["workers"]
            ],
            flush=True,
        )

        def submit(
            worker, request, continuable, report=False, prompt="Fixture first prompt"
        ):
            return client.call(
                "harness_submit",
                {
                    "instance_id": health["instance_id"],
                    "request_id": request,
                    "adapter": worker,
                    "workspace_id": "local",
                    "prompt": prompt,
                    "continuable": continuable,
                    "save_result": report,
                    "deadline_ms": 25000,
                },
            )["job_id"]

        def wait(job):
            return client.call("harness_wait", {"job_id": job})

        for worker in ["code", "seek", "z"]:
            j = submit(worker, worker + "-single", False)
            single = wait(j)
            assert (
                single["state"] == "final" and single["result"]["status"] == "completed"
            ), (worker, single)
            assert single["result"]["cleanup"]["confirmed"], single
            assert not list(tmp.glob("harness-bridge-job-*")), (
                "single turn leaked scratch"
            )
            print(
                worker,
                "single",
                single["result"].get("usage", None),
                flush=True,
            )
        for worker, reviewer in [
            ("code", "seek"),
            ("code-custom", "seek"),
            ("seek", "z"),
            ("z", "code"),
        ]:
            nonce = custom_route.nonce if worker == "code-custom" else uuid.uuid4().hex
            expected_first, expected_second = f"FIRST_{nonce}", f"SECOND_{nonce}"
            job = submit(worker, worker + "-multi", True, True, f"TASK_{nonce}")
            first = wait(job)
            assert (
                first["state"] == "turn_ready"
                and first["turn_result"]["worker_output"] == expected_first
            ), (worker, first)
            (scratch,) = tmp.glob("harness-bridge-job-*")
            assert scratch.stat().st_mode & 0o777 == 0o700
            in_job = [p for p in scratch.rglob("*") if p.is_file()]
            if worker in ("code", "code-custom"):
                assert (scratch / "codex" / "logs_2.sqlite").exists()
                assert list((scratch / "codex" / "sessions").rglob("*.jsonl"))
            elif worker == "seek":
                assert list((scratch / "dsh-sessions").rglob("*.jsonl.zstd"))
            else:
                assert (scratch / "home/.zcode/cli/db/db.sqlite").exists()
            assert not canary.exists(), f"{worker}: recursive MCP canary started"
            review = wait(
                submit(
                    reviewer,
                    worker + "-review",
                    False,
                    prompt=f"REVIEW_ONLY {expected_first}",
                )
            )
            assert review["result"]["status"] == "completed", review
            assert review["result"]["worker_final_output"] == "REVIEWED", review
            follow = {
                "job_id": job,
                "request_id": "next",
                "prompt": f"Fixture second prompt FOLLOW_{nonce}",
                "deadline_ms": 25000,
            }
            next_turn = client.call("harness_continue", follow)
            assert next_turn["turn"] == 2 and not next_turn["reused"]
            assert client.call("harness_continue", follow)["reused"]
            second = wait(job)
            assert (
                second["state"] == "turn_ready"
                and second["turn_result"]["worker_output"] == expected_second
            ), (worker, second)
            assert expected_first not in json.dumps(second)
            if worker == "code-custom":
                custom_route.verify()
            receipt = client.call(
                "harness_finish", {"job_id": job, "receipt_only": True}
            )
            assert (
                "worker_final_output" not in receipt and receipt["cleanup"]["confirmed"]
            )
            done = client.call("harness_finish", {"job_id": job})
            assert done["worker_final_output"] == expected_second
            assert receipt == {
                k: v for k, v in done.items() if k != "worker_final_output"
            }
            assert done["status"] == "completed" and done["cleanup"]["confirmed"], done
            assert (
                done["usage"]["input_tokens"] == 20
                and second["turn_result"]["usage"]["input_tokens"] == 10
            )
            assert not scratch.exists()
            assert client.call("harness_finish", {"job_id": job}) == done
            assert Path(done["report_path"]).read_text().count(expected_second) == 1
            assert expected_first not in Path(done["report_path"]).read_text()
            assert not canary.exists()
            print(
                worker,
                "multi and cross-review, exact-ID history, compact/full settlement, scratch files",
                len(in_job),
                "turn usage",
                second["turn_result"].get("usage"),
                "total usage",
                done.get("usage"),
                flush=True,
            )
        assert len(list(results.glob("*.md"))) == 4
        cli_nonce = uuid.uuid4().hex
        cli_run = subprocess.run(
            [
                *sandbox(root),
                str(args.bridge.resolve()),
                "run",
                "--config",
                str(cfg),
                "--worker",
                "code",
                "--workspace",
                "local",
                "--prompt-stdin",
            ],
            input=f"TASK_{cli_nonce}",
            cwd=work,
            env=env,
            capture_output=True,
            text=True,
            timeout=45,
        )
        assert cli_run.returncode == 0, (cli_run.returncode, cli_run.stderr)
        cli_result = json.loads(cli_run.stdout)
        assert (
            cli_result["status"] == "completed"
            and cli_result["worker_final_output"] == f"FIRST_{cli_nonce}"
            and cli_result["cleanup"]["confirmed"]
        ), cli_result
        assert not list(tmp.glob("harness-bridge-job-*")), "cli run leaked scratch"
        assert not canary.exists(), "cli run started recursive MCP canary"
        print("harness-bridge run one-shot loopback passed", flush=True)
        q = submit("seek", "explicit-question", True, prompt="FIXTURE_QUESTION_REQUEST")
        question = wait(q)
        assert (
            question["state"] == "needs_input"
            and question["turn_result"]["worker_output"] == "Which target?"
        ), question
        client.call("harness_finish", {"job_id": q}, code="INVALID_JOB_PHASE")
        client.call(
            "harness_continue",
            {"job_id": q, "request_id": "answer", "prompt": "FIXTURE_QUESTION_ANSWER"},
        )
        assert wait(q)["turn_result"]["worker_output"] == "QUESTION_ANSWERED"
        assert client.call("harness_finish", {"job_id": q})["cleanup"]["confirmed"]
        print(
            "DSH question envelope suspended; finish rejected; follow-up answered",
            flush=True,
        )
        suspended = submit("seek", "shutdown", True)
        assert wait(suspended)["state"] == "turn_ready"
        (scratch,) = tmp.glob("harness-bridge-job-*")
        bridge.stdin.close()
        assert bridge.wait(timeout=10) == 0
        assert not scratch.exists(), "orderly shutdown leaked suspended scratch"
        print("orderly shutdown cleaned a suspended native Job", flush=True)
        bridge = open_bridge(root, cfg, env)
        client = Client(bridge)
        health = client.call("harness_health", {})
        client.call("harness_wait", {"job_id": suspended}, code="JOB_CONTEXT_LOST")
        killed = submit("seek", "kill", True)
        assert wait(killed)["state"] == "turn_ready"
        (orphan,) = tmp.glob("harness-bridge-job-*")
        bridge.kill()
        assert bridge.wait(timeout=10) == -9
        assert orphan.is_dir(), "SIGKILL unexpectedly cleaned scratch"
        bridge = open_bridge(root, cfg, env)
        client = Client(bridge)
        client.call("harness_wait", {"job_id": killed}, code="JOB_CONTEXT_LOST")
        assert orphan.is_dir(), "new instance touched the old Job scratch"
        shutil.rmtree(orphan)  # only the residue created by this probe
        print(
            "SIGKILL left isolated scratch; fresh bridge rejected the old Job",
            flush=True,
        )
    finally:
        if bridge.poll() is None:
            if not bridge.stdin.closed:
                bridge.stdin.close()
            try:
                bridge.wait(timeout=8)
            except subprocess.TimeoutExpired:
                bridge.kill()
                bridge.wait(timeout=4)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--bridge", type=Path, default=Path("target/debug/harness-bridge")
    )
    parser.add_argument("--codex", default=shutil.which("codex"))
    parser.add_argument("--node", default=shutil.which("node"))
    parser.add_argument(
        "--dsh",
        type=Path,
        default=Path(
            "/Applications/DeepSeek Harness.app/Contents/Resources/runtime/cli/bin/dsh"
        ),
    )
    parser.add_argument(
        "--zcode-script",
        type=Path,
        default=Path("/Applications/ZCode.app/Contents/Resources/glm/zcode.cjs"),
    )
    parser.add_argument(
        "--zcode-builtin",
        type=Path,
        default=Path(
            "/Applications/ZCode.app/Contents/Resources/config/provider/zcode-builtin.json"
        ),
    )
    parser.add_argument(
        "--negative-control", action="store_true",
        help="deliberately misroute code-custom to the default worker; qualification must fail",
    )
    args = parser.parse_args()
    if not __debug__ or (platform.system(), platform.machine()) != ("Darwin", "arm64"):
        parser.error("requires macOS arm64 and Python assertions enabled")
    for name in ("bridge", "codex", "node", "dsh", "zcode_script", "zcode_builtin"):
        path = getattr(args, name)
        if not path or not Path(path).is_file():
            parser.error(f"missing --{name.replace('_', '-')}")
    # Keep CLI shim names intact: these may dispatch on argv[0].
    args.codex, args.node = (os.path.abspath(p) for p in (args.codex, args.node))
    with ThreadingHTTPServer(("127.0.0.1", 0), Provider) as server:
        server.custom_route = CustomRouteProbe()
        threading.Thread(target=server.serve_forever, daemon=True).start()
        try:
            with tempfile.TemporaryDirectory(prefix="xl-bridge-native-") as directory:
                check_native(
                    Path(directory).resolve(),
                    f"http://127.0.0.1:{server.server_port}",
                    args,
                    server.custom_route,
                )
        finally:
            server.shutdown()


if __name__ == "__main__":
    main()
