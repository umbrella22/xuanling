# Bridge acceptance receipts

[Host capabilities](../contracts/host-capabilities.json) records three independent
claims. The shared protocol suite runs the production stdio binary with synthetic
clients and workers. Native loopbacks run installed CLIs with a local synthetic
model; worker and controller receipts are separate. A signed-in journey needs
the named controller and its real provider. The attempted Antigravity CLI launch
on November 24 did not reach an MCP call.

Receipts here are sanitized text, pinned by SHA-256. The historical implementation
commit or the tested **local binary** SHA-256 identifies their scope. Worker usage
returned by the fixture provider is synthetic; it is not a cost measurement.

| Surface | Recorded result | What remains unverified |
| --- | --- | --- |
| Shared stdio protocol | [Receipt-only settlement and deterministic suites](2026-12-02-stdio-finish.txt) | How a host projects the two MCP representations into model context |
| macOS arm64 native workers | [Codex 0.172.0, DSH 0.2.2-rc.5, ZCode 0.18.3](2026-12-02-native-workers.txt); [Codex 0.173.0 + `run`](2026-12-02-codex-0.173.0-native-workers.txt); [per-turn custom provider verification and wrong-route control](2026-12-02-cli-and-provider-qualification.txt) | Real-provider behavior and other versions/targets |
| Current DSH worker, macOS arm64 | [DSH 0.4.0-rc.1, three runs](2026-12-29-dsh-0.4.0-rc.1-macos.txt) | Synthetic loopback only; historical 0.2 receipts no longer unlock the worker |
| Native controllers | [Codex 0.171.0 loopback](2026-11-24-codex-controller.txt); [Antigravity attempt](2026-11-24-antigravity-attempt.txt) stopped before its first tool call | Independent signed-in Antigravity journey and controller usage |
| Linux x64 GNU / Windows x64 MSVC | All-targets cross-check from macOS | Native worker isolation, continuation and cleanup on each OS |

## Reproduce a worker qualification

For the DSH-only macOS arm64 gate, install the frozen test harness with the
workspace Node and pnpm versions. The probe uses the public headless CLI, a
fresh private home, a loopback-only sandbox and synthetic model responses.
It checks the single-turn patch before cleanup, a two-turn history witness,
a rejected request and disposal with a suspended Job.

```sh
pnpm --dir test/blueprint install --frozen-lockfile
cargo build --locked -p xuanling-harness-bridge --bin harness-bridge
for i in 1 2 3; do python3 scripts/harness-bridge/qualify-dsh-macos.py || exit 1; done
```

From the repository root on macOS arm64 with Codex, DSH, Node and ZCode installed:

```sh
cargo build --locked -p xuanling-harness-bridge --bins
for i in 1 2 3; do python3 scripts/harness-bridge/qualify-native-macos.py || exit 1; done
```

The [probe](../../../scripts/harness-bridge/qualify-native-macos.py) accepts
explicit executable and bundled ZCode config paths (`--help`). It creates
disposable workspace, provider settings and homes; both Bridge and the positive
control are restricted to loopback networking and writes under the test root.
It checks single-turn cleanup, private session storage, cross-review at capacity
one, resumption of the original answer, compact/full settlement, terminal
reports and the behavior of orderly shutdown and forced termination.

For the custom Codex worker, the loopback server identifies the first prompt
and the follow-up by fresh task markers. On **both** turns it must receive the
custom Responses endpoint, configured model, synthetic bearer key and an
instruction unique to the fixture model catalog. A reviewer's request does
not count. No header values or request bodies are included in the receipt.

To check the oracle itself, run
`python3 scripts/harness-bridge/qualify-native-macos.py --negative-control`.
This deliberately routes the custom task to the default worker. The expected
result is exit `1` with `code-custom route mismatch` for both `first` and
`resume`; a launch failure or timeout is not a successful negative control.

For an unlisted tuple, run the probe first on a disposable candidate build
with only the exact candidate rows added to the existing matrix. Promote only matching OS/arch/CLI/mode rows
that pass; repeat on the final binary and record its digest and sanitized
receipt. A version probe, synthetic worker, cross-compile or package build
cannot qualify a new tuple. Linux/Windows need their own native run, isolation
and cleanup controls before opening the corresponding rows.

## Reproduce the wire comparison

```sh
cargo test --locked -p xuanling-harness-bridge --test protocol compact_finish_preserves_full_result_and_report -- --nocapture
python3 scripts/harness-bridge/verify-fixtures.py
```

The wire test runs on the qualified macOS arm64 configuration and prints the
measured JSON-RPC frame sizes. Other targets must not report a filtered-out
test as a pass. [Antigravity host measurement](../integrations/antigravity.md#measure-host-context)
is a separate paired experiment using controller-side observations.
