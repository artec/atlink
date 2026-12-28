# MiniMax 接入说明

> 使用开发版常驻服务时，参阅[多项目授权、审批与升级说明](upgrade-0.4.0.md)。

ATLink 专属适配器通过官方 `mcode acp`（ACP v1 stdio）直接接入本机 MiniMax，支持选择项目与会话、续聊、按需读取历史问答、审批工具、接收附件，以及在本机确认后运行只读定时任务与简报追问。

## 前提条件

- 本机已安装 MiniMax 命令行工具（`mcode`）且位于 `PATH` 中，并已完成登录。
- `atlink` 仅开放你通过连接页或 `--project <id>=<dir>` 显式映射的项目目录，不访问未授权目录。

## 连接方式

1. 图形连接页：在终端运行 `npx @artec/atlink`（或 `atlink open`），选择文件夹和 **MiniMax** 后点击连接。
2. 命令行一键连接：在目标项目目录运行 `atlink connect`。
3. 指定参数运行：

```bash
atlink run --project default=/path/to/project -- mcode acp
```

## 会话、历史与权限边界

- **会话列表**：调用官方 ACP `session/list` 分页查询全部会话，再按项目绝对路径过滤。MiniMax 在 `session/load` 之前，带 `cwd` 的 `session/list` 可能返回空列表，因此适配器不把项目路径传给这一步。本机刚创建、尚未写入列表的空会话会与查询结果合并。
- **历史回放**：利用 MiniMax 声明的 `loadSession: true`，按需通过隔离的 `mcode acp` 子进程执行 `session/load` 回放问答，结合 `~/.atlink/minimax-history.sqlite`（`0600`）关联 `deliveryId` 并隐藏已取消轮次，同时剥离附件边界标记。
- **工具审批**：透传 `session/request_permission`，并自动屏蔽 `allow_always` 等永久放行选项，防止远端单次审批扩大本机长期权限。
- **附件**：支持图片、小文本内联以及临时私有文件（`0600`）受控读取，回合结束后自动清理。

## 定时任务与简报追问

- 定时任务与简报追问通过独立的只读执行器运行：启动子进程时自动剥离 `--permission-mode`、`--allowed-tools`（含 `=` 写法）、`--dangerously-skip-permissions`、`--yolo`、`-y`、`--auto` 等提权参数，创建隔离会话后强制调用 `session/set_mode("plan")`（失败则拒绝执行），拒绝所有 `session/request_permission` 请求，并强制 300 秒超时。
- 所有任务必须先在本机确认启用后才执行：

```bash
atlink minimax-tasks list
atlink minimax-tasks enable <id>
atlink minimax-tasks pause <id>
```

也可在 `atlink open` 打开的本机连接页中直接查看、启用或暂停当前文件夹的任务。

## 真机探针

本机已安装 `mcode` 后，可先验证会话创建、列表与历史加载（不消耗模型额度）：

```bash
cargo test -p atlink-cli --lib minimax::tests::local_minimax_lists_new_session_and_loads_history -- --ignored --exact --nocapture
```

账号仍有可用额度时，可再跑完整反向拨号回合：

```bash
cargo test -p atlink-test-hub --test live_external_acp live_gate6_minimax_acp_roundtrip -- --ignored --exact --nocapture
```
