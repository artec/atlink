# Kimi 接入说明

> 使用开发版常驻服务时，参阅[多项目授权、审批与升级说明](upgrade-0.4.0.md)。

ATLink 专属适配器通过官方 `kimi acp`（ACP v1 stdio）直接接入本机 Kimi，支持选择项目与会话、续聊、按需读取历史问答、审批工具、接收附件，以及在本机确认后运行只读定时任务与简报追问。

## 前提条件

- 本机已安装 Kimi 命令行工具（`kimi`）且位于 `PATH` 中，并已完成登录。
- `atlink` 仅开放你通过连接页或 `--project <id>=<dir>` 显式映射的项目目录，不访问未授权目录。

## 连接方式

1. 图形连接页：在终端运行 `npx @artec/atlink`（或 `atlink open`），选择文件夹和 **Kimi** 后点击连接。
2. 命令行一键连接：在目标项目目录运行 `atlink connect`。
3. 指定参数运行：

```bash
atlink run --project default=/path/to/project -- kimi acp
```

## 会话、历史与权限边界

- **会话列表**：调用官方 ACP `session/list` 按项目绝对路径分页查询，严格过滤非当前授权目录的会话。
- **历史回放**：利用 Kimi 声明的 `loadSession: true`，按需通过隔离的 `kimi acp` 子进程执行 `session/load` 回放问答，结合 `~/.atlink/kimi-history.sqlite`（`0600`）关联 `deliveryId` 并隐藏已取消轮次，同时剥离附件边界标记。
- **工具审批**：透传 `session/request_permission`，并自动屏蔽 `allow_always` 等永久放行选项，防止远端单次审批扩大本机长期权限。
- **附件**：支持图片、小文本内联以及临时私有文件（`0600`）受控读取，回合结束后自动清理。

## 定时任务与简报追问

- 定时任务与简报追问通过独立的只读执行器运行：启动子进程时自动剥离 `--permission-mode`、`--allowed-tools`（含 `=` 写法）、`--dangerously-skip-permissions`、`--yolo`、`-y`、`--auto` 等提权参数，创建隔离会话后强制调用 `session/set_mode("plan")`（失败则拒绝执行），拒绝所有 `session/request_permission` 请求，并强制 300 秒超时。
- 所有任务必须先在本机确认启用后才执行：

```bash
atlink kimi-tasks list
atlink kimi-tasks enable <id>
atlink kimi-tasks pause <id>
```

也可在 `atlink open` 打开的本机连接页中直接查看、启用或暂停当前文件夹的任务。

## 真机探针

本机已安装 `kimi` 后，可先验证会话创建、列表与历史加载（不消耗模型额度）：

```bash
cargo test -p atlink-cli --lib kimi::tests::local_kimi_lists_new_session_and_loads_history -- --ignored --exact --nocapture
```

当前订阅仍可使用 Kimi 时，可再跑完整反向拨号回合：

```bash
cargo test -p atlink-test-hub --test live_external_acp live_gate6_kimi_acp_roundtrip -- --ignored --exact --nocapture
```
