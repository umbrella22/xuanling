# Release boundary

The bridge is distributed experimentally through
`@xuanling-rs/harness-bridge` and its three native npm packages. Distribution
follows the workspace release version; each package records its source commit
and the native packages include dependency notices. The initial npm upload
uses browser-authenticated CLI publishing. GitHub Actions Trusted Publishing
is available after a maintainer configures all four package identities.

The Rust crate is not published to crates.io. Native binaries have no Developer
ID or Authenticode signatures. Public package availability is a distribution
claim; it does not close the development plan's live-worker, controller-host or
full native acceptance gates. Those gates retain their own evidence status.

## Not included

| Capability | Status |
| --- | --- |
| Daemon, background service or Web UI | Not implemented; not planned here |
| Bridge-owned SQLite, WAL, checkpointing or runtime database | Forbidden by the boundary guard. Verified native CLI modes can own temporary files in a private Job directory. |
| JSON/event-file/periodic-progress task store | Not implemented; in-memory state only |
| Notification replay or background model wake-up | Not implemented; MCP tool responses are the delivery channel |
| Automatic continuation, retry or re-dispatch | Not implemented; the controller decides |
| Global scheduler, cross-instance queue or cross-instance coordination | Not implemented; limits and deduplication are per bridge process |
| User-data migration, schema migration, backup/restore | Not applicable; no product data or runtime store exists |
| Approval proxying, interactive steering or worker message queue | The native CLI controls approvals. A recognized native approval block yields terminal `NEEDS_INPUT`. An answerable DSH question can suspend between turns. |
| Process logs, raw stdout/stderr, thinking text or tool-call timeline | Excluded from controller results and terminal reports. Native temporary logging is scoped to the Job in isolated modes. |
| Platform publisher signing, installers or marketplace entry | Not provided by this npm distribution |

## What the bridge returns

The bridge returns a bounded current turn while the job is suspended and a
`FinalResult` at settlement. The latter carries the native terminal status,
selected output, delivery diagnostics, exit code, process and applicable
directory cleanup, and an optional Markdown report path. Worker activity and
available usage are numeric. A receipt-only finish omits the selected answer
from that reply; it does not modify the stored result or any report. Native
session IDs stay in the instance.

It does not evaluate the answer, verify claims such as "tests passed", decide
that work is accepted, or derive the next task. `completed` means the worker's
native run succeeded and produced a final answer; it is not controller
acceptance.

## Version and compatibility

- The crate and npm versions follow the workspace version. The bridge is
  experimental; pin an exact version when configuring a controller.
- The controller-facing contract is the six-tool MCP surface (contract version 2) described in
  [`README.md`](README.md). There is no compatibility guarantee for the retired
  pre-plan five/ten-tool surface, any SQLite schema or any old bridge file.
- The optional Markdown result carries `format_version: 1` in its header. That
  version describes the file layout only; the file is never used as a job
  database or an instruction source.
- Package build, registry and clean-consumer evidence must be recorded for the
  exact release commit. Unexecuted live worker/controller gates must remain
  explicit and cannot be inferred from package publication or synthetic tests.
