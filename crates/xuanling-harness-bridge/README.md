# xuanling-harness-bridge

`xuanling-harness-bridge` (binary `harness-bridge`) is a result-only MCP bridge.
A controller harness submits one task; the bridge runs one configured native
worker CLI with a fixed argv, extracts that worker's final answer and native
terminal status, and returns it in an ordinary MCP tool response. The controller
decides whether to accept the answer, continue, re-dispatch or stop.

The bridge is not a scheduler, a job database or a process dashboard. It keeps
no SQLite database, no event file, no progress log and no lease/heartbeat. Its
in-memory job table, request deduplication and active-job limit are scoped to one
bridge process. The [tool contract](contracts/tools.json) defines the public
inputs and results.

> The experimental **0.13.0** release implements contract v2 (six tools). The npm **0.11.2** binary implements contract v1 (four tools).
> Check the running binary with `harness_health`; a source build is not a
> publication. The [release boundary](RELEASE-BOUNDARY.md) and
> [host evidence](contracts/host-capabilities.json) distinguish distribution,
> native loopback and signed-in acceptance.

## Build and run

```sh
cargo build -p xuanling-harness-bridge
./target/debug/harness-bridge --config /absolute/path/to/bridge-config.json
```

On Windows the binary is `target/debug/harness-bridge.exe`. The binary speaks MCP
over stdio: stdout carries MCP framing only. Diagnostics go to stderr;
`HARNESS_BRIDGE_LOG` sets the tracing filter (default `warn`).

`harness-bridge run` executes one non-continuable turn synchronously with no
default task deadline, confirms process-tree cleanup, and exits once settled:

```sh
./target/debug/harness-bridge run \
  --config /absolute/path/to/bridge-config.json \
  --worker codex-review \
  --prompt-stdin
```

Use `--prompt`, `--task-file`, or `--prompt-stdin`. `--workspace` may be
omitted when the configuration defines a single workspace. `--output json`
(default) prints the `FinalResult` JSON to stdout on both completion (exit `0`)
and terminal failure/cancellation (exit `1`); `--output text` prints only
`worker_final_output` to stdout on success. If writing or flushing stdout fails,
either format exits `1` and reports `OUTPUT_WRITE_FAILED` on writable stderr
without copying the answer there. Startup, argument, input and admission errors
print a `BridgeError` JSON object to stderr and exit `2`; malformed `run`
arguments use `INVALID_REQUEST` without echoing values.

On interruption (Ctrl-C, or SIGTERM on Unix), an accepted job is cancelled
through the worker supervisor. Before acceptance, Bridge terminates and reaps
any active version probe and checks its process tree. It exits `1` with
`INTERRUPTED` on stderr (or `CLEANUP_UNCONFIRMED` if cleanup cannot be
confirmed); there is no job or `FinalResult` in this case. A host with background
task completion notifications can use the process exit to wake its controller.
Bridge itself does not send that notification.

`--config` is optional for MCP mode. Without it the instance starts with no adapters and
still answers `harness_health`; every `harness_submit` then fails with
`ADAPTER_UNAVAILABLE`.

`harness-bridge doctor --config /absolute/path/to/bridge-config.json` prints JSON
with configuration errors, measured CLI versions, declared-version matches,
submission eligibility, and environment-variable presence. It runs the
configured executables with `--version`, a three-second probe timeout, and the
baseline environment. The exit code is `1` for an invalid configuration,
probe failure, version mismatch or blocked single-turn worker. Compare the
worker kind, `os`, `arch` and `workers.<id>.detected_version` with the exact
tuples in `verified_isolation`. Check `workers.<id>.continuable` for resume support.

When a pin enables private storage but differs from the installed CLI, `doctor`
reports `version_matches: false` and the measured binary's `submittable` and
`continuable` values. The overall result is `ok: false` (exit code `1`).
Server startup rejects the entire configuration with `CONFIG_INVALID` (exit code
`2`). Legacy modes that use no scratch directory accept a valid explicit pin
without probing at startup.

For an auto-updating CLI, you can omit the Bridge `version` pin so startup probes
the installed executable. If your deployment relies on multi-turn continuity,
pin the installed CLI itself and rerun native qualification on the candidate
version before upgrading.

## Configuration

The configuration file is trusted input. It names executables, workspace roots
and environment-variable **names**; it must not contain secret values. All
`program`, `runner`, `script`, `workspaces` and `results_dir` paths are absolute.
The bridge validates them at startup and uses the resolved paths; it never
guesses a `PATH` entry for a worker.

### Example configuration

The repository ships [`config.example.json`](config.example.json); replace every
absolute path (and keep only the adapters you actually use).

```json
{
  "max_active_jobs": 1,
  "max_retained_jobs": 512,
  "max_final_bytes": 1048576,
  "max_diagnostic_bytes": 8192,
  "max_protocol_line_bytes": 4194304,
  "max_protocol_bytes": 8388608,
  "max_prompt_bytes": 1048576,
  "results_dir": "/absolute/path/to/bridge-results",
  "workspaces": {
    "default": "/absolute/path/to/workspace"
  },
  "env_allowlist": [
    "OPENAI_API_KEY",
    "ANTHROPIC_API_KEY",
    "DEEPSEEK_API_KEY",
    "ZCODE_BUILTIN_PROVIDER_CONFIG_FILE",
    "ZCODE_PERSONAL_PROVIDER_CONFIG_FILE"
  ],
  "secret_env": [
    "OPENAI_API_KEY",
    "ANTHROPIC_API_KEY",
    "DEEPSEEK_API_KEY",
    "ZCODE_BUILTIN_PROVIDER_CONFIG_FILE",
    "ZCODE_PERSONAL_PROVIDER_CONFIG_FILE"
  ],
  "adapters": {
    "codex": {
      "program": "/absolute/path/to/codex",
      "sandbox": "read-only",
      "skip_git_repo_check": true
    },
    "claude": {
      "program": "/absolute/path/to/claude",
      "version": "2.1.311",
      "permission_mode": "manual",
      "allowed_tools": []
    },
    "dsh": {
      "program": "/absolute/path/to/dsh",
      "profile": "headless"
    },
    "zcode": {
      "runner": "/absolute/path/to/node",
      "script": "/absolute/path/to/zcode.cjs",
      "mode": "plan"
    }
  }
}
```

Field notes:

- `workspaces` maps a controller-visible `workspace_id` to an absolute
  directory. `task_file` paths resolve under the selected root and cannot escape
  it.
- `results_dir` is required only for `save_result: true`. It must be an absolute
  directory; the bridge canonicalizes it at startup and re-checks that the
  resolved path is a real directory when publishing a report.
- `max_protocol_line_bytes` bounds one native NDJSON event. Keep it above
  `max_final_bytes` (the default is 4 MiB vs 1 MiB) so an oversized final answer
  is reported as `RESULT_TOO_LARGE` rather than mistaken for a broken stream.
- `env_allowlist` adds environment-variable names to a fixed baseline allowlist.
  The bridge forwards names, never values, and reads values at spawn time. List a
  provider key here only when the worker needs it in its environment.
- `secret_env` names variables whose **values** the redactor removes from the
  final answer and failure diagnostics. To forward and redact the same key, list
  it in both arrays. The bridge does not read credential files or keychains.
- The ZCode worker requires both `ZCODE_BUILTIN_PROVIDER_CONFIG_FILE` and
  `ZCODE_PERSONAL_PROVIDER_CONFIG_FILE`. The ZCode CLI resolver fails with
  `无法定位 CLI ZCode Built-in Provider Config` when they are absent, and the
  bridge clears the child environment, so both names must be present in the
  bridge process environment **and** in `env_allowlist`.
  `ZCODE_PERSONAL_PROVIDER_CONFIG_FILE` normally points at
  `~/.zcode/v2/provider_config.json`, a credentials-bearing file. The bridge
  forwards the name and value only; it never opens or parses that file — the
  ZCode CLI reads it.
- `permission_mode` for Claude must be one of `acceptEdits`, `auto`, `manual`,
  `dontAsk`, `plan`; `bypassPermissions` is refused.
- `sandbox` for Codex must be `read-only`, `workspace-write` or
  `danger-full-access`; `read-only` is the default.
- Codex accepts a trusted `reasoning_effort` (`low`, `medium`, `high`, `xhigh`,
  or `max`) and a `profile` name using ASCII letters, digits, `-` and `_`.
  Codex CLI 0.171.0 layers `<name>.config.toml` over the base user config.
  `ignore_user_config: true` skips the base user config. On a verified Codex
  tuple, this setting redirects both `HOME` and `CODEX_HOME` to job-private
  directories for single-turn and multi-turn jobs alike. The host's
  `~/.codex/auth.json` and `~/.codex/config.toml` are unavailable to either
  mode. For API-key authentication, supply `OPENAI_API_KEY` in the Bridge
  environment and list it in `env_allowlist`. Include it in `secret_env` for
  redaction. Set `api_base_url` for a custom Responses endpoint, and optionally
  set `api_key_env` (a valid ASCII env-var name; requires `api_base_url` and is
  mutually exclusive with `profile`) plus an absolute `model_catalog_json` file
  path when the custom provider needs explicit model metadata in isolated mode.
  Both `env_allowlist` and `secret_env` must explicitly list the `api_key_env`
  name. Doctor and startup reject a missing declaration with `CONFIG_INVALID`.
  An absent value is reported by doctor as `present: false`; the name check
  does not authenticate the worker. Bridge forwards the validated
  `model_catalog_json` path without reading it.
- `version` accepts a bare token or a CLI banner such as `codex-cli 0.172.0`.
  A leading `v` is stripped and prerelease suffixes are preserved.
  Restart the Bridge after changing a worker executable. For ZCode, the version
  probe invokes the configured runner with the configured script and `--version`.
- `profile` for DSH must be `headless`.
- `mode` for ZCode must be one of `build`, `edit`, `plan`, `guarded`; `yolo` is
  refused because it bypasses approvals.
- Unknown fields are rejected (`deny_unknown_fields`). The config file is
  limited to 1 MiB.

`workers` adds any number of named entries to the legacy `adapters` slots.
Each entry has a `kind` (`codex`, `claude`, `dsh`, or `zcode`) and the same
fields as that adapter. Worker IDs use ASCII letters, digits, `-` and `_`.
The four legacy IDs are reserved for `adapters`. The `adapter` argument to
`harness_submit` selects the ID, for example `codex-review`. See the
[two-worker configuration and submit example](integrations/antigravity.md#choose-workers-by-role).

For a Codex worker that needs a custom provider from the host's `config.toml`
or a file-based login from `auth.json`, set `ignore_user_config: false` and
submit single-turn jobs (`continuable: false`). A profile such as
`"profile": "bridge-review"` uses that host configuration and is mutually
exclusive with `ignore_user_config: true`. The following
`$CODEX_HOME/bridge-review.config.toml` disables the MCP server named `example`
while retaining the provider settings.

```toml
[mcp_servers.example]
enabled = false
```

## MCP tools

Contract version 2 exposes six tools over MCP stdio. Existing single-turn
clients can continue using health, submit, wait and cancel.

| Tool | Parameters | Result |
| --- | --- | --- |
| `harness_health` | none (`{}`) | `instance_id`, `bridge_version`, `contract_version`, four legacy `adapters`, configured `workers`, limits, and capability flags |
| `harness_submit` | `instance_id`, `request_id`, `adapter`, `workspace_id`, exactly one of `prompt` or `task_file`, optional `continuable` and `save_result` (both default `false`), optional `deadline_at` or `deadline_ms` | `job_id`, `instance_id`, `status`, `accepted: true`, `reused`, `turn: 1`, `continuable` |
| `harness_wait` | `job_id`, optional `wait_ms` | `pending` with activity, `turn_ready` or `needs_input` with `turn_result`, or `final` with `result` |
| `harness_continue` | `job_id`, job-local `request_id`, `prompt` or `task_file`, optional per-turn deadline | The accepted turn number and reuse status |
| `harness_finish` | `job_id` in `turn_ready`, optional `receipt_only` (default `false`) | The completed `FinalResult`; the compact receipt omits only `worker_final_output` from this reply |
| `harness_cancel` | `job_id` | `job_id`, `cancelled`, `result` (`FinalResult`) |

A `FinalResult` carries `job_id`, `instance_id`, `request_id`, `harness`,
`adapter_version`, `status`, `worker_final_output`, `output_complete`,
`redacted`, `exit_code`, `error`, `delivery_error`, `cleanup`
(`confirmed`/`detail`), `report_path`, `report_error`, `started_at` and
`finished_at`.

`duration_ms` measures execution time. A multi-turn final result sums the
executed turns and excludes time spent suspended. `usage` contains the counters
available for that worker and turn. Codex 0.171.0 resume reports session totals,
so the bridge takes differences between consecutive samples from the same session.
DSH reports per-step usage. ZCode reports per-run `usage`. Missing counters stay
unknown.

`harness_health.workers` reports each worker's static eligibility and policies.
`submittable` applies to single-turn calls. `continuable` applies to multi-turn
calls. `session_policy` and `continuation_session_policy` distinguish `disabled`,
`isolated_temporary` and `unsupported`.

### Multi-turn workflow

1. Call `harness_health`. Pick a worker with `continuable: true` and use the
   returned `instance_id` in `harness_submit` with `continuable: true`.
2. Call `harness_wait`. `turn_ready` returns the latest answer in
   `turn_result.worker_output`. `needs_input` can carry a question. Both states
   have already returned the worker slot, so another worker can review the
   answer even at `max_active_jobs: 1`.
3. Send just the follow-up in `harness_continue` and wait for the next result.
   Each turn has its own optional deadline. Repeating the same `request_id` and
   input reuses the accepted turn. Changing that input yields `REQUEST_CONFLICT`.
   When another worker holds the slot, `BUSY` leaves the original job suspended
   and the follow-up eligible for retry.
4. Call `harness_finish` from `turn_ready` or `harness_cancel` to close the job.
   If the last answer was already read and health advertises
   `capabilities.finish_receipt_only`, send
   `{"job_id":"<job_id>","receipt_only":true}`. The answer is omitted from
   both MCP representations; cleanup, errors, usage and report metadata
   remain. `output_complete` still describes the captured answer. A later
   default finish returns the full cached result without running the worker
   or writing a second report. `save_result: true` still publishes the answer.

A DSH controller can ask its worker to return exactly
`{"type":"harness_bridge.question","question":"Which target should I use?"}`
when a decision is required. A successful native turn containing that envelope
enters `needs_input` and accepts the answer through `harness_continue`. A native
`blocked` reason settles as terminal `NEEDS_INPUT`.

`wait_ms` bounds this RPC, not the task. Omit it when the host supports a
long call. With a host RPC timeout, use a long window below that limit
(for example, 50,000 ms with a **known** 60,000 ms timeout). On `pending`,
wait on the **same** job; do not resubmit. Ending or cancelling only the wait
keeps the job running.

A pending response reports `elapsed_ms` for that wait call. It can also report
`job_elapsed_ms` since the job entered `running`, `last_activity_age_ms` since
stdout or stderr was last observed, and `protocol_events_seen` for parsed Codex
or DSH envelopes. DSH also reports `steps_completed` for native
`status/step_end` events, even without usage. Counts start over on each turn;
absent means unavailable, not zero. No worker text, completion percentage,
idle timeout or ETA is inferred.

Domain failures are returned as structured tool errors with a stable `code` and
a safe `message` (`INVALID_REQUEST`, `INSTANCE_CHANGED`, `REQUEST_CONFLICT`,
`BUSY`, `MEMORY_CAPACITY`, `PATH_OUTSIDE_ROOT`, `TASK_READ_FAILED`,
`ADAPTER_UNAVAILABLE`, `NATIVE_SESSION_PERSISTENCE_UNSUPPORTED`, `INCOMPATIBLE_CLI`, `AUTH_REQUIRED`, `RATE_LIMIT`,
`WORKER_FAILED`, `NEEDS_INPUT`, `STREAM_INCOMPLETE`, `SPAWN_FAILED`,
`CLEANUP_UNCONFIRMED`, `JOB_NOT_FOUND`, `JOB_CONTEXT_LOST`, `INVALID_JOB_PHASE`, `RESULT_TOO_LARGE`,
`REPORT_WRITE_FAILED`, `CONFIG_INVALID`, `DEADLINE_EXCEEDED`, `INTERRUPTED`).
Unknown tools and malformed arguments are MCP `-32602` protocol errors.

### Terminal statuses

| Status | Meaning |
| --- | --- |
| `completed` | The worker produced a native success terminal event, a non-empty final answer and a consistent exit status |
| `failed` | A native failure, spawn failure, execution failure, or a stream that could not be classified as success; inspect `error` and `output_complete` |
| `cancelled` | `harness_cancel` settled the job before completion |
| `timed_out` | An explicit task deadline was reached |
| `needs_input` | The adapter recognized a native request for approval or input; the bridge does not answer it |
| `interrupted` | Bridge shutdown or an internal supervisor termination |

`JOB_CONTEXT_LOST` and `INSTANCE_CHANGED` are errors, not statuses: a job or
request from an earlier bridge process is not recoverable, and the bridge does
not replay it.

## Task freezing, instance-scoped deduplication and limits

- `prompt` or `task_file` is read and frozen when the job is accepted. Changing
  the source file afterwards does not change the accepted job. The same
  `request_id` with the same payload reuses the original job and frozen bytes;
  changing any execution parameter returns `REQUEST_CONFLICT`.
- `task_file` is canonicalized under the configured workspace root, must be a
  regular file, and must stay inside that root. Escapes fail with
  `PATH_OUTSIDE_ROOT`.
- `instance_id` is generated when the bridge starts and cannot be reused.
  Submitting with an older instance id returns `INSTANCE_CHANGED`.
- `max_active_jobs` defaults to `1`. A second concurrent submit returns `BUSY`;
  the bridge queues nothing. `max_retained_jobs` defaults to `512`; at capacity
  new submissions fail with `MEMORY_CAPACITY`, and retained deduplication
  records are not evicted.
- Deduplication, active-job accounting and the final-result cache are
  process-local. There is no cross-instance lock, global scheduler or
  cross-restart recovery.

## No default deadline and no consumption budget

- There is no default task deadline. `deadline_at` is a future RFC3339 time.
  `deadline_ms` is a positive interval from task acceptance measured on the
  monotonic clock. They are mutually exclusive. Retrying an identical
  `request_id` does not extend the original deadline.
- `wait_ms` limits one wait RPC; it is not a task timeout.
- The bridge injects no `--max-budget-usd` or token/amount budget. Cleanup,
  drain and wait constants are internal bounds, not task limits.
- `harness_health` reports `default_deadline_at: null` and
  `consumption_budget: null` to make this explicit.

## Optional Markdown result (`save_result`)

`save_result` defaults to `false`; in that mode the bridge performs no
task-related file write. When `save_result: true` and `results_dir` is
configured, the bridge waits until the job is terminal and then publishes one
file:

- Path: `<results_dir>/<job_id>.md`; the job id is validated as a safe file name
  and an existing file is never overwritten.
- Header: `format_version: 1`, job/adapter/status fields, timestamps,
  `exit_code`, `output_complete`, `redacted`, `cleanup_confirmed` and
  `report_is_data: true`. Optional `duration_ms` and `usage` mirror the result.
- Body: the worker's final answer plus, when applicable, a short failure and
  delivery diagnostic.
- Publication is atomic: write a temporary file with `create_new`, flush/sync,
  then `hard_link` to the final name and remove the temporary file. A write or
  publish failure sets `report_error: "REPORT_WRITE_FAILED"` without changing
  the worker's status or re-running the task.
- The Markdown is result data. The bridge never parses its body as instructions,
  a task queue or a recovery index. Running tasks produce no Markdown, no
  progress file and no event log.

## Native worker sessions

The bridge keeps only in-memory job state. In supported multi-turn modes,
the native worker owns its transcript under a private, per-job temporary
directory. A suspended `turn_result.cleanup` describes the current process
tree. A terminal `cleanup` also confirms removal of the private directory.
Finish, cancel, failure, timeout and orderly shutdown all settle the job.
A host crash or `SIGKILL` can leave native files behind. Restart creates a new
instance and waiting on an old job returns `JOB_CONTEXT_LOST`.

The following isolation modes were validated with the native CLI on macOS arm64
using loopback providers. Other targets retain the legacy Codex and Claude
single-turn modes.

| Worker | Single turn | Continuation |
| --- | --- | --- |
| Codex `0.171.0`, `0.172.0`, `0.173.0` with `ignore_user_config: true` | `--ephemeral`, with private HOME and CODEX_HOME | Private HOME and CODEX_HOME, plugins disabled, exact `exec resume` UUID |
| Claude Code | `--no-session-persistence` | Unsupported |
| DSH `0.4.0-rc.1` headless | Private DSH home, transcript persistence, search, query, projection and dependent session plugins disabled | Private transcript root and exact `--session-id` |
| ZCode `0.18.0`, `0.18.3` | Native session DB, storage and logs scoped to the Job | Same private storage with exact `--resume` |

Codex's isolated mode needs provider credentials through an explicit allowlist
such as `OPENAI_API_KEY`. Trusted `api_base_url` can point at an
OpenAI-compatible Responses endpoint. The legacy Codex single-turn mode can load
its existing user configuration. Use the isolated mode when a Codex controller
also registers this bridge in its own MCP configuration.

The local [DSH adapter](../../integrations/deepseek-harness/xuanling-harness/README.md)
provides a standard one-shot subagent provider and blocking `harness_run`
tool for Blueprint tool bindings. It adds no runtime store or scheduler.

## Verified CLI versions and current evidence

The [evidence contract](contracts/host-capabilities.json) distinguishes
shared synthetic stdio tests, native CLI loopbacks (worker and controller
roles separately), and independent signed-in controller journeys with a real
provider. A passed worker loopback does not establish the controller's tool
projection or model token cost. See the [native qualification procedure](evidence/README.md)
and the [Antigravity paired measurement](integrations/antigravity.md#measure-host-context).

Adapter contracts were written against these captured versions in this
checkout:

| Worker | Captured version | Minimum accepted | Evidence in this checkout |
| --- | --- | --- | --- |
| Codex | `codex-cli 0.165.0-alpha.1.2` | `0.160.0` | Captured success and failure event streams |
| Claude Code | `2.1.311` | `2.1.0` | Captured auth-failure result only |
| DSH | `0.4.0-rc.1` | `0.4.0-rc.1` | [Isolated native worker with synthetic loopback](evidence/2026-12-29-dsh-0.4.0-rc.1-macos.txt); no signed-in success claim |
| ZCode | `0.17.0` | `0.17.0` | Captured business-error stderr; live success verified with a personal BigModel coding-plan API-key provider |

The captures in this table describe historical invocations. The isolation
matrix above lists the versions exercised through the current native path.
The historical ZCode route needs both
provider-config variables above forwarded, and the headless CLI must resolve a
**personal API-key provider** for the BigModel coding plan (for example
`api=anthropic-messages`, `baseUrl=https://open.bigmodel.cn/api/anthropic`,
model `GLM-5.3-Flash`). The account-provider `defaultModelSelection`
(`account:bigmodel-individual-coding-plan`) is not resolved by the headless
path and falls back to the first personal provider. The bridge does not select
or override the model/provider. The native session policy above determines whether the configured DSH or ZCode
version can launch.

## Limitations

- **No restart recovery.** Jobs, request records and final results live in
  memory. A new bridge process cannot serve an old `job_id` or `request_id`
  (`JOB_CONTEXT_LOST` / `INSTANCE_CHANGED`) and never re-runs them.
- **No cross-instance deduplication.** Two bridge processes can run the same
  `request_id`; coordination across instances is the controller's job.
- For a question or handoff between two independently open windows,
  [XuanLing Peer](../xuanling-peer/src/lib.rs) exchanges messages. A message
  does not transfer a Bridge job or its private native session to the other window.
- **No process logs.** The result contains the final answer, a bounded failure
  diagnostic and numeric metadata. The bridge does not expose stdout/stderr
  streams, thinking, token deltas, tool-call timelines or phase events.
- **Worker permissions.** The native CLI applies its permission policy.
  `harness_continue` accepts follow-ups between turns when the job is suspended.
  DSH's answerable question envelope yields `needs_input`. A recognized native
  approval block settles the job as `NEEDS_INPUT`.
- **Worker final answers are not verified facts.** `completed` means the native
  run succeeded and a final answer was extracted. Claims inside that answer
  (for example "tests passed") are the worker's statements; the bridge does not
  verify them, and task completion is not controller acceptance.
- No daemon, Web UI, background wake-up claim, notification replay, automatic
  continuation or global scheduler.
- The bridge does not sandbox worker processes. They run with the bridge user's
  OS permissions; CLI-native sandbox/permission options are the only additional
  confinement, and they are supplied by trusted configuration.

## Related documents

- [`SECURITY.md`](SECURITY.md): argv, environment, redaction, path, buffer,
  report and trust-boundary rules.
- [`RELEASE-BOUNDARY.md`](RELEASE-BOUNDARY.md): what this crate deliberately does
  not ship or claim.
- [`integrations/`](integrations/): controller-host MCP entry examples
  and the evidence available for each host.
