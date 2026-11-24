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

Discover the server's six tools, then follow the
[multi-turn workflow](../README.md#multi-turn-workflow). If one tool call has a
short timeout, use `wait_ms` and call `harness_wait` again. The existing job ID
identifies the same job across those waits.

Live model acceptance requires an independent signed-in Antigravity profile.
The [host capability contract](../contracts/host-capabilities.json) records the
current evidence status.
