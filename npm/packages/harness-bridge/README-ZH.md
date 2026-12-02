# @xuanling-rs/harness-bridge

XuanLing 结果桥的启动包。bridge 本身是普通 stdio MCP server；该 npm 包只负责
解析原生 `harness-bridge` 可执行文件并通过无 shell 的方式启动。

npm 发行版包含 macOS Apple Silicon、Linux x64（glibc 2.35+）和 Windows x64
平台包，启动器自动安装匹配的二进制。Bridge 仍处于实验阶段；包已发布不等于所有
worker、控制端和真实依赖场景均已通过验收。

**0.12.0** 实现合同 v2（六个工具）；0.11.2 的二进制实现合同 v1（四个工具）。连接后读取 `harness_health` 的
`bridge_version`、`contract_version` 和能力标志，不要仅凭启动包判断。

## 使用

通过 npm 启动 v2 服务，或查看单轮 CLI 的用法：

```sh
npx @xuanling-rs/harness-bridge@0.12.0 --config /absolute/path/to/bridge-config.json
npx @xuanling-rs/harness-bridge@0.12.0 run --help
```

也可以从源码构建并运行：

```sh
cargo build -p xuanling-harness-bridge
./target/debug/harness-bridge --config /absolute/path/to/bridge-config.json
```

stdout 只承载 MCP framing；诊断走 stderr（`HARNESS_BRIDGE_LOG`，默认 `warn`）。

## 二进制解析顺序

1. `HARNESS_BRIDGE_BIN`（绝对路径，或相对当前目录）。
2. 已安装的平台包 `@xuanling-rs/harness-bridge-<target>`，且 manifest 带
   `harnessBridgeBinary`/`xuanlingBinary` 元数据。
3. 当前 checkout 的本地 Cargo 构建：优先 `target/release`，其次
   `target/debug`（也支持 `CARGO_TARGET_DIR`）。
4. `PATH` 中的 `harness-bridge`。

找不到时直接报错，不会静默执行别的二进制。

安装后可运行 `harness-bridge --print-bin`，校验平台包声明的 SHA-256 后输出原生
二进制的绝对路径。需要把路径写入 MCP 宿主配置时，请使用稳定的安装目录。缺少
对应平台包或校验失败时，命令返回错误。

## 边界

bridge 只运行一个已配置的原生 worker 并返回最终回答与终态，不是调度器、任务
数据库或进程面板。Rust crate 未发布到 crates.io，原生可执行文件没有 Developer ID
或 Authenticode 签名。v2 中的 `harness-bridge doctor --config /absolute/path/to/bridge-config.json`
列出已验证的隔离组合及各命名 worker 的单轮、多轮策略。DSH、ZCode 仅在已验证的模式下准入；
有平台安装包不代表该平台的所有 worker 均已通过。派单时在 `harness_submit.adapter` 传 worker ID。
宿主支持长调用时省略 `wait_ms`；否则在 RPC 时限内选长窗口，`pending` 后继续等同一个 job。
读过末轮正文后，`harness_finish` 可传 `receipt_only: true`，省略重复正文但保留清理与报告。
本地 DSH 单轮适配插件不包含在此 npm 包中。

## 维护者发布

`.github/workflows/harness-bridge-npm.yml` 在三个原生 runner 上构建四个发布包。
推送发布 tag 会触发上传，首次上传可使用 npm CLI 的浏览器认证。CI 上传需在
**全部四个** npm 包上配置 GitHub Actions Trusted Publisher：owner 为
`umbrella22`，repository 为 `xuanling`，workflow 为 `harness-bridge-npm.yml`，
environment 为 `npmjs`。如需重试，可在原 release tag 手动运行工作流并设置
`publish: true`。平台包先于启动器上传，使用
`platform-<target>` 标签。

## License

MIT
