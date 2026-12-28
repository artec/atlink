# Pi 接入说明

> 使用开发版常驻服务时，参阅[多项目授权、审批与升级说明](upgrade-0.4.0.md)。

ATLink 专属适配器通过官方 `pi --mode rpc`（严格 LF 分隔 JSONL RPC）直接接入本机 Pi Coding Agent，无需额外安装第三方 `pi-acp` 桥接程序；同时在 `connect.rs` 中保留 `pi-acp` 作为仅安装旧桥接器时的兼容回退。

支持选择项目与会话、续聊、按需读取历史问答、接收附件，以及在本机确认后运行只读定时任务与简报追问。

## 前提条件

- 本机已安装 `pi`（`@mariozechner/pi-coding-agent`）且位于 `PATH` 中，并已配置好模型提供方凭据。
- `atlink` 仅开放你通过连接页或 `--project <id>=<dir>` 显式映射的项目目录，不访问未授权目录。

## 连接方式

1. 图形连接页：在终端运行 `npx @artec/atlink`（或 `atlink open`），选择文件夹和 **Pi** 后点击连接。
2. 命令行一键连接：在目标项目目录运行 `atlink connect`。
3. 指定参数运行：

```bash
atlink run --project default=/path/to/project -- pi --mode rpc
```

## 会话、历史与安全边界

- **工作目录绑定**：每个受控项目按其规范化路径启动对应工作目录的 `pi --mode rpc` 子进程，确保读取该项目的 `.pi/settings.json` 与会话存储目录。
- **会话列表与历史**：直接只读扫描 `$PI_CODING_AGENT_DIR/sessions/--<encoded-cwd>--/*.jsonl`（默认 `~/.pi/agent/sessions/...`），拒绝符号链接与超过 32 MiB 的异常文件，按 `id`/`parentId` 树结构提取当前活跃分支问答，并结合 `~/.atlink/pi-history.sqlite`（`0600`）关联 `deliveryId` 与隐藏已取消轮次。
- **扩展弹窗防护**：收到 `extension_ui_request` 交互弹窗（`confirm`/`select`/`input`/`editor`）时自动回复 `cancelled: true`，避免无头模式下进程挂起。
- **附件**：图片通过 Pi RPC `prompt.images` 原生传送；小文本内联，其他受支持文件写入 `0600` 临时副本并在回合结束后自动清理。

## 定时任务与简报追问

- 定时任务与简报追问运行在独立的只读隔离进程中：强制传入 `--mode rpc --no-session --tools read,grep,find,ls --no-extensions`，并设置 `PI_OFFLINE=1`、`PI_TELEMETRY=0`，同时强制 300 秒超时。
- 所有任务必须先在本机确认启用后才执行：

```bash
atlink pi-tasks list
atlink pi-tasks enable <id>
atlink pi-tasks pause <id>
```

也可在 `atlink open` 打开的本机连接页中直接查看、启用或暂停当前文件夹的任务。

## 真机探针

本机已安装并配置好 `pi` 后，可运行：

```bash
cargo test -p atlink-test-hub --test live_external_acp live_gate6_pi_rpc_roundtrip -- --ignored --nocapture
```
