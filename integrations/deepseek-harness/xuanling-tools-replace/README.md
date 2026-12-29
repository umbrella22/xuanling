# xuanling-dsh-tools-replace

English | [Simplified Chinese](README-ZH.md)

**Opt-in DeepSeek Harness filesystem replacement: DSH's native
`read`/`write`/`edit` surface backed by XuanLing's SHA-256-guarded file
operations, with host approval, observation, image, and diff behavior
preserved.** Package `@xuanling-rs/xuanling-dsh-tools-replace@0.13.0`.

## What it is

The shipped patch sets `scopeToAgent: true` and `agentTools: true`. It leaves native `tool-fs`
in place. In a local `standard`, `ptc` or `cordis` Agent at the configured root, or a headless
Agent without a preset that inherits the native file tools, it replaces `read`, `write` and `edit`
and hides `apply_patch`. The other XuanLing tools are inherited through DSH’s tool filters.
`read_image` comes from the preset or host when an attachment store is available. This gives
ten file and project operations; PTC calls them through `run_code`. A standalone mount with
both switches omitted provides the six file operations.

- `read` returns numbered UTF-8 lines and binds the whole-file SHA-256 for subsequent edits.
- `write` creates or replaces a file; replacing an existing file requires a
  same-session `read` or `file_hash`.
- `edit` and `edit_batch` support exact replacements, read-only previews and reversible writes.
- `file_hash` records a byte fingerprint only; it enables a guarded whole-file
  write but not `edit` or `edit_batch`.
- `read_image` remains the native Harness implementation.
- `search` finds files by `glob` or searches contents by `query`, optionally filtered by `glob`.
- `project` detects the project or resolves an action without running it. `run` executes an approved
  `check`, `test`, `lint`, `format_check` or `build` at the configured root.
- `changes` manages the current session’s reversible edits.

Reads and writes stay bound to the host filesystem version, so read/diff
cards and observation rules keep working.

## Why use it

- **Use it** for XuanLing's exact edits, SHA-256 CAS, atomic replacement, batch
  preflight, and recovery under DSH's existing prompts and cards, including
  migrations from the historical replacement package.
- **Do not start here for a new installation.** Prefer the recommended Memory
  preset or the full additive tools bundle; see the
  [bundle guide](../README.md).
- Do not combine it with `xuanling-dsh-tools` or `xuanling-dsh-memory`. This
  preset adds no XuanLing Memory tools.

## Requirements

- DSH with the shipped `web` or `headless` profile; Node.js `^24.22.3 || >=26.13.1`.
- A DSH build that provides `@deepseek-ai/dsh-mcp-client` and
  `@deepseek-ai/dsh-tool-fs` from the `^0.4.0-rc.1` release line.
- `XUANLING_WORKSPACE_ROOT` set to the confirmed absolute workspace; the facade
  fails startup when the root, bridge, or required XuanLing definitions are missing.
- macOS ARM64, Linux x64 with glibc 2.35+, or Windows x64 with MSVC.

## Install

Pin all XuanLing packages in a profile to the same release. The examples below use `0.13.0`.

```sh
export XUANLING_WORKSPACE_ROOT=/absolute/path/to/project
dsh plugin --profile web remove @xuanling-rs/xuanling-dsh-memory @xuanling-rs/xuanling-dsh-tools
dsh plugin --profile web add @xuanling-rs/xuanling-dsh-tools-replace@0.13.0
dsh --profile web --dump-config
```

The dump should show one `xuanling-tools-replace` row with both switches enabled.
Omit `remove` if those packages are absent. Use `--profile headless` for
the headless profile; a custom new profile name starts from the base bundle.

## Quickstart

1. Restart the profile and refresh DSH.
2. Call `read` on a text file inside `XUANLING_WORKSPACE_ROOT`; expect a native
   read card. Then call `edit` on it: the mutation requires approval and renders
   a native diff card.
3. Optionally call `edit_batch` with `dry_run: true` first; the whole request
   is validated before any file changes.

## Verify or undo an edit

1. `read` every target. Inspect the Rust diff with `dry_run: true` on `edit` or `edit_batch`.
2. Remove `dry_run` and set `reversible: true` when applying. Keep the returned `change_id`.
3. `changes({action: "verify", change_id})` runs project tests after approval and checks file
   fingerprints before and after. `check: "files"` checks bytes only. Use `list` for this session
   or `status` with an ID for the last recorded outcome.
4. After a successful check, `changes({action: "commit", change_id})` ends rollback eligibility
   without creating a Git commit. Or request `rollback` explicitly. A failing test never triggers
   an automatic rollback; `rollback_conflict` means the external modification was preserved.

Recovery is scoped to the originating session and running MCP process. Restarting loses that state.
Reread restored files. After `WRITE_UNVERIFIED` or disconnection, inspect disk before retrying.

## Configuration

- `XUANLING_WORKSPACE_ROOT` is required, absolute, and is the target root; the
  DSH process working directory is not an authorization source.
- The local Session directory must resolve to the same directory as the configured root.
  Switching to another directory, an execution host, `chat`, or `minimal` removes the override.
  A restricted or conflicting Agent keeps its original tools if a required native operation is
  missing, an added name is occupied or filtered, or the Agent has its own file operation.
  Unloading the bundle removes its contributions without modifying other registrations.
- Observation is session-scoped. `write` on an existing file needs a
  same-session `read` or `file_hash`; `edit` and `edit_batch` need a
  same-session `read` — a fingerprint alone is not enough. A formatter or other
  external writer invalidates the next CAS; reread or rehash before continuing.
- `read` accepts `offset` and `limit` (default 2,000 lines). Multi-line requests return complete
  lines within 65,536 source bytes; continue at the next offset. Use `limit: 1` for a larger record.
- Mutations require host approval; a rejected, cancelled, or unavailable
  approval fails closed.
- Tool-call budget: 120 seconds. Server name is fixed to `xuanling`, and raw
  XuanLing mutation names are never exposed.

## Limits and safety

- The facade does not expose raw MCP calls. Use `edit_batch` for ordered multi-file operations,
  not the native `apply_patch` syntax. Project commands can run repository code.
- **Approval is required.** A non-interactive profile or a missing approval
  channel fails closed by design.
- **A hash is not a read.** `file_hash` permits a guarded whole-file `write` but
  cannot authorize `edit` or `edit_batch`.
- **No sandbox change.** Pathname capabilities apply under the workspace root,
  but other tools and processes are unaffected; untrusted execution still needs
  host approval and an OS sandbox.

## Troubleshooting

- **Startup fails on the workspace root.** Export the confirmed absolute path
  in the environment of the DSH process; a non-absolute value reports
  `[XUANLING_FACADE_INVALID_ROOT]`.
- **Startup mentions a missing XuanLing definition.** The runtime is incomplete
  or mismatched; reinstall the matching package versions and restart.
- **`[XUANLING_FACADE_NOT_OBSERVED]` or a rejected edit.** Read the file first
  (or take `file_hash` for a whole-file write) in the same session; for an
  ambiguous edit, make `old_string` unique or re-read after an external change.
- **A mutation was rejected or blocked on approval.** Approval was denied,
  cancelled, or unavailable; retry from an interactive profile.
- **A conflict is reported for multiple runtime bundles.** Remove the other
  XuanLing runtime packages and restart.

## Links

- [XuanLing for DeepSeek Harness: bundle guide and runtime configuration](../README.md)
- [XuanLing Blueprint: visual workflow editor and durable runs](../xuanling-blueprint/README.md)
- [XuanLing MCP server project](../../../README.md)
- [npm package](https://www.npmjs.com/package/@xuanling-rs/xuanling-dsh-tools-replace)
- [Issues](https://github.com/umbrella22/xuanling/issues)
