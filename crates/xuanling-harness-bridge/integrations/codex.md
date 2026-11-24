# Codex as controller

Codex CLI `0.171.0` on macOS arm64 completed a two-turn Codex job and a
DSH cross-review through the MCP server using loopback providers. The
signed-in provider journey is pending.

Codex CLI is a controller here: it mounts the bridge as one MCP server through
its user configuration. A worker is a separately configured CLI selected by
`harness_submit.adapter` (for example `codex` for a nested Codex run). For Codex-to-Codex work, select the isolated worker mode documented in
the [bridge README](../README.md#native-worker-sessions). Build the
bridge first with `cargo build -p xuanling-harness-bridge`.

## MCP server entry

Codex configuration is TOML. Add one server entry to the user config:

```toml
# ~/.codex/config.toml
[mcp_servers.harness_bridge]
command = "/absolute/path/to/harness-bridge"
args = [
  "--config",
  "/absolute/path/to/bridge-config.json"
]
```

- Mount point: `~/.codex/config.toml`.
- The project-local `.codex/config.toml` form is Codex-version dependent and is
  not verified here; use the user-level file above for the first journey.
- Tool names should appear as `mcp__harness_bridge__<tool>`; confirm the exact
  names in the host tool list because display naming is host-owned.

## Headless controller permissions and environment

The controller's MCP approval policy applies to `harness_submit`,
`harness_continue`, `harness_finish`, and `harness_cancel`. A headless Codex
profile with `approval_policy = "never"` needs tool-specific approval for
mutating calls to a trusted bridge. For example, this entry approves job
submission in that profile.

```toml
[mcp_servers.harness_bridge.tools.harness_submit]
approval_mode = "approve"
```

The MCP server's `env_vars` names select worker settings to forward from the
launching process. Bridge's `env_allowlist` then selects which of those
settings can reach the native worker. For example, a DSH worker that uses a
key from the process environment needs `DEEPSEEK_API_KEY` in both lists.

## Minimal journey

1. `harness_health` with `{}`. Keep `instance_id` for this bridge process.
2. `harness_submit`:
   ```json
   {
     "instance_id": "<instance_id from health>",
     "request_id": "codex-journey-1",
     "adapter": "codex",
     "workspace_id": "default",
     "prompt": "Reply with exactly: OK",
     "save_result": false
   }
   ```
   Keep the returned `job_id`.
3. `harness_wait` with `{"job_id": "<job_id>"}`. If the host limits one tool
   call, call it again with a `wait_ms` window such as `30000` and repeat until
   `state` is `final`. Ending one wait does not stop the worker.
4. Inspect `result.worker_final_output`, `result.status`,
   `result.output_complete` and `result.cleanup`.

There is no default task deadline or budget. Continuation requires an explicit `harness_continue` call on a suspended job.
