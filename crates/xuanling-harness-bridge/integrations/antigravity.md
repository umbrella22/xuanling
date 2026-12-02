# Antigravity as controller

Antigravity can mount `harness-bridge` as a local MCP server. The `adapter`
argument selects a worker from the bridge configuration. The worker version and
its `continuable` capability are available in `harness_health`.

For Antigravity CLI, put the entry in the test workspace's
`.agents/mcp_config.json`. Follow the equivalent MCP setup in the desktop app
when using Antigravity 2.0.

```json
{
  "mcpServers": {
    "harness-bridge": {
      "command": "/absolute/path/to/harness-bridge",
      "args": ["--config", "/absolute/path/to/bridge-config.json"]
    }
  }
}
```

## Choose workers by role

The host mounts **one** server. The separate `bridge-config.json` names the
workers; the controller selects an ID at submit time. For example:

```json
{
  "workspaces": {"review": "/absolute/path/to/test-workspace"},
  "results_dir": "/absolute/path/to/test-reports",
  "env_allowlist": ["OPENAI_API_KEY", "DEEPSEEK_API_KEY"],
  "secret_env": ["OPENAI_API_KEY", "DEEPSEEK_API_KEY"],
  "workers": {
    "code-review": {
      "kind": "codex", "program": "/absolute/path/to/codex",
      "sandbox": "read-only", "ignore_user_config": true, "reasoning_effort": "medium"
    },
    "second-opinion": {
      "kind": "dsh", "program": "/absolute/path/to/dsh", "profile": "headless"
    }
  }
}
```

On a verified Codex tuple, `ignore_user_config: true` gives both single-turn
and multi-turn jobs private `HOME` and `CODEX_HOME` directories. The worker
cannot read the host's `~/.codex/auth.json` or `~/.codex/config.toml`. For
API-key authentication, supply `OPENAI_API_KEY` in the Bridge environment and
list it in `env_allowlist` as shown above. Include it in `secret_env` for
redaction. If the worker needs a custom provider from the host config or a
file-based login, set `ignore_user_config: false` and submit single-turn jobs
with `continuable: false`.

Use existing absolute directories, trusted CLI paths and only authorized
test-provider variables. No credentials belong in the JSON. Run
`harness-bridge doctor --config /absolute/path/to/bridge-config.json`.
Match the installed worker version and platform to `verified_isolation`.
On the running server, check `harness_health.contract_version == 2` and
pick a named worker with `continuable: true`. For example, pass these
arguments to `harness_submit`, substituting the returned instance ID:

```json
{
  "instance_id": "<instance_id>", "request_id": "review-1",
  "workspace_id": "review", "adapter": "code-review", "continuable": true,
  "prompt": "Review the sample function in example.txt. Return only your finding."
}
```

Wait without `wait_ms` if the host can keep the call open. Otherwise choose a
long window below its known RPC timeout; on `pending`, wait again on the
**same** `job_id`. The DSH plugin loops in code; a directly mounted Bridge
does not add this wrapper to Antigravity. After `turn_ready`, submit just
the finding to `second-opinion` with a new request ID and the same
instance/workspace. Only send its short verdict to the **original job** via
`harness_continue`. After reading the last turn, call `harness_finish`
with `{"job_id":"<original_job_id>","receipt_only":true}` if health advertises
`finish_receipt_only`. The default finish still returns the full answer.
See the [multi-turn workflow](../README.md#multi-turn-workflow).

## One-shot dispatch from a host background task

When you only need a single long-thinking turn and want to avoid foreground MCP
`wait_ms` polling, launch `harness-bridge run` as a background shell task.
Automatic wake-up requires the host to notify its controller when that task
exits. Without that host feature, collect the exit status and output yourself;
Bridge settles the turn and exits, but does not wake the conversation.

```sh
harness-bridge run \
  --config /absolute/path/to/bridge-config.json \
  --worker code-review \
  --workspace review \
  --prompt-stdin <<'EOF'
Review the sample function in example.txt and return your findings.
EOF
```

`harness-bridge run` has no default task deadline, enforces the same fixed-argv,
containment and redaction rules as MCP mode, and prints the `FinalResult` JSON
for an accepted job. Exit `0` means completion and successful delivery;
`1` indicates terminal failure, interruption or failed output delivery;
`2` indicates a startup, input or admission error. An interruption before job
acceptance has no `FinalResult`. For multi-turn conversations that also
avoid foreground polling, keep one liaison subagent
attached to a single `harness-bridge` MCP connection and omit `wait_ms` on
`harness_wait`.

## Isolated custom-provider Codex multi-turn

If your Codex worker uses an OpenAI-compatible custom endpoint and catalog in
isolated mode (`ignore_user_config: true`, `continuable: true`), supply the
endpoint, key env-var name and catalog path explicitly instead of relying on
host `~/.codex` files:

```json
{
  "env_allowlist": ["MY_CUSTOM_CODEX_KEY"],
  "secret_env": ["MY_CUSTOM_CODEX_KEY"],
  "workers": {
    "astra-multi": {
      "kind": "codex",
      "program": "/absolute/path/to/codex",
      "sandbox": "read-only",
      "model": "gpt-6.2-astra",
      "reasoning_effort": "max",
      "ignore_user_config": true,
      "api_base_url": "https://example.invalid/v1",
      "api_key_env": "MY_CUSTOM_CODEX_KEY",
      "model_catalog_json": "/absolute/path/to/model-catalog.json"
    }
  }
}
```

## Measure host context

1. Use an independent, authorized, signed-in test profile. Record the host
   build, controller model/provider, platform, Bridge version and binary
   SHA-256. Discover all six tools; complete submit → bounded wait → continue
   → wait → finish with a disposable workspace and `save_result: true`.
   Verify cleanup and the final report. Record facts, not prompts, raw host
   traces or authentication data.
2. For the cost comparison, prepare two fresh equivalent chats with the same
   fixed synthetic worker answer (for example 16 KiB of non-sensitive ASCII),
   model, prompt and wait policy. Keep the answer out of the controller
   prompt. Read the last turn exactly once in each. Use default finish in A
   and receipt-only finish in B. Record the number of calls, pending replies
   and answer bytes in each MCP representation, independently of host usage.
3. Make the same short follow-up in both chats. Compare the **controller's**
   input and cached-input counters on that next model call, not the worker's
   `FinalResult.usage`. Repeat with A/B order reversed. Record whether host
   tracing actually shows structured content, text fallback, or both entering
   the model. Without those observations, mark projection or token cost
   `unknown`; MCP bytes and a UI rendering cannot establish either.

The [host capability contract](../contracts/host-capabilities.json) records
signed-in acceptance separately from the incomplete local host probe and the
historical user observation. A fixture or a successful native worker run
cannot set Antigravity's signed-in journey to verified.
