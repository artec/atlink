# ATLink

[English](README.md) | 中文

面向本机 AI Agent 的开放反向拨号 ACP 协议、Sans-I/O Rust 协议核心、阻塞本机客户端与通用桥接 CLI。

普通用户请先看：[把电脑上的助手接到 my.at.cn](docs/connect-my.md)。

## 项目概览

ATLink 是一个 MIT 许可的协议与工具链，用于在不开放入站端口的情况下将本机 AI Agent 接入远端协作平台。Agent 主动发起出站 WebSocket 连接，同时保持 ACP v1（JSON-RPC 2.0）语义不变；可选的 HTTP MCP 与带版本的 `_meta["cn.at/*"]` 扩展按能力协商，未声明能力自动降级。

核心边界：

- `atlink-core` 严格保持 Sans-I/O：不依赖网络、数据库、本地文件系统或异步运行时。
- 协议帧永不按 Agent 名称分支，也不包含任何渠道专有字段；行为只来自标准 ACP 能力与协商出的 `_meta["cn.at/*"]` 扩展。
- 信任等级由主人设备在本机单方裁定。网页/小程序设备授权流强制锁定为 `aal1_hub_hosted`；`aal2_independent` 只能经本机终端独立渠道锚定。
- 令牌与票据只通过 `Authorization: Bearer` 请求头传输。本机状态目录权限为 `0700`、文件权限为 `0600`（Unix 平台）。

## 仓库结构

| 路径 | 说明 |
| --- | --- |
| [`crates/atlink-core`](crates/atlink-core/README.md) | Sans-I/O 协议核心：SAS、Ed25519、信任状态机、投递账本规则、出站脱敏、线缆帧、分片、MCP 门控、接力配额与可选扩展线缆类型。 |
| [`crates/atlink-client`](crates/atlink-client/README.md) | 同步阻塞本机客户端（零 Tokio）：设备绑定、动态发现、反向 WebSocket、SQLite 持久化账本、Worker 心跳、权限审批、动态与控制泵。 |
| [`crates/atlink-cli`](crates/atlink-cli/README.md) | `atlink` 命令行工具，提供 `bind`、`trust-key`、`run`、`status`，通过 `-- <agent-cmd> [args...]` 桥接任意 stdio ACP Agent。 |
| [`crates/atlink-test-hub`](crates/atlink-test-hub/README.md) | P0 故障注入测试 Hub 夹具：崩溃窗口、租约仲裁、恶意绑定钩子、MCP 门控与房间同步检查。 |
| [`packages/atlink-web`](packages/atlink-web/README.md) | 零运行时依赖的 Web/Node 工具库，与 Rust 核心逐字节共享 `short_sas`、WebCrypto Ed25519 与帧分片实现。 |
| [`npm/@artec/atlink`](npm/@artec/atlink/package.json) | npm 启动器包与平台相关 `optionalDependencies` 骨架，用于 `npx @artec/atlink`。 |
| [`spec/`](spec/atlink-v0.md) | 协议规范、可选扩展规范、黄金测试向量与 P0 冻结实测报告。 |

## 文档

- [把电脑上的助手接到 my.at.cn](docs/connect-my.md)
- [ATLink v0 协议规范](spec/atlink-v0.md)
- [可选动态与控制扩展](spec/activity-v0.md)
- [`short_sas` 跨语言测试向量](spec/vectors/short_sas_v0.json)
- [Activity 扩展黄金向量](spec/vectors/activity_v0.json)
- [P0 冻结实测报告](spec/p0-freeze-report.md)
- [Web 工具包 README](packages/atlink-web/README.md)

## 环境要求

- Rust `1.98.0` 与 Edition 2024（由 [`rust-toolchain.toml`](rust-toolchain.toml) 固定）。
- `@artec/atlink-web` 需要 Node.js `>= 20.0.0`（ESM）。
- `@artec/atlink` npm 启动器需要 Node.js `>= 18.0.0`。

## 快速开始

```bash
# 构建 `atlink` CLI 二进制
cargo build -p atlink-cli
./target/debug/atlink --help

# 运行离线检查
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
(cd packages/atlink-web && npm test)
(cd npm/@artec/atlink && npm test) # 依赖上一步构建出的 target/debug/atlink
```

典型 CLI 流程：

```bash
# 经 Hub 托管设备授权流绑定（始终锁定为 aal1_hub_hosted）
atlink bind --hub-url https://link.example.com --state-dir ~/.atlink

# 查看本机绑定与账本状态
atlink status --state-dir ~/.atlink

# 桥接 stdio ACP Agent，并将 /@at-project/demo 映射到宿主机目录
atlink run --state-dir ~/.atlink --project demo=/path/to/project -- <agent-cmd> [args...]
```

独立的 `aal2_independent` 主人钥匙只能在终端显式执行 `atlink trust-key --aal2 --pub-key <hex> --sig <b64>` 锚定。

## 测试与真机探针

`cargo test --workspace` 会运行离线测试套件（包含 P0 故障注入门禁）。真机外部 ACP 探针标记为 `#[ignore]`，需要本机已安装对应 Agent；命令见 [P0 冻结实测报告](spec/p0-freeze-report.md) 与 [`crates/atlink-test-hub/README.md`](crates/atlink-test-hub/README.md)。

## 许可证

MIT License — 详见 [`LICENSE`](LICENSE)。
