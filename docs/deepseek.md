# DeepSeek 接入说明

> 使用开发版常驻服务时，参阅[多项目授权、审批与升级说明](upgrade-0.4.0.md)。

ATLink 专属适配器通过官方 `dsh acp`（等价入口 `dsh --profile acp`，ACP v1 stdio）直接接入本机 DeepSeek Harness CLI，支持选择项目与会话、续聊、按需读取历史问答、审批工具、接收附件，以及在本机确认后运行只读定时任务与简报追问。

## 前提条件

- 本机已安装 `dsh` 且位于 `PATH` 中，并已完成账号或模型凭据配置。
- `atlink` 仅开放你通过连接页或 `--project <id>=<dir>` 显式映射的项目目录，不访问未授权目录。

## 连接方式

1. 图形连接页：在终端运行 `npx @artec/atlink`（或 `atlink open`），选择文件夹和 **DeepSeek** 后点击连接。
2. 命令行一键连接：在目标项目目录运行 `atlink connect`。
3. 指定参数运行：

```bash
atlink run --project default=/path/to/project -- dsh acp
```

等价写法也支持 `dsh --profile acp`。

## 会话、历史与权限边界

- **会话列表与续聊**：调用官方 ACP `session/list` 按项目绝对路径分页查询，严格过滤非当前授权目录的会话。由于 `dsh` 当前未声明 `loadSession` 能力，适配器自动通过 `session/resume` 接续会话；若后续版本声明 `loadSession: true`，会自动切换回放。
- **历史记录**：由于 `dsh` 不提供 `session/load` 回放，适配器会在 `~/.atlink/deepseek-history.sqlite`（`0600`）本地持久化每轮问答与 `deliveryId` 并隐藏已取消轮次，同时剥离附件边界标记，保证移动端可按需分页读取历史。
- **工具审批**：透传 `session/request_permission`，并自动屏蔽 `allow_always` 等永久放行选项，防止远端单次审批扩大本机长期权限。
- **附件**：支持小文本与临时私有文件（`0600`）受控读取，回合结束后自动清理。当 `dsh` 在 `initialize` 中声明 `promptCapabilities.image: false` 时，图片附件会明确返回 `attachment_unavailable`，避免发送上游不支持的媒体块。

## 定时任务与简报追问

- 定时任务与简报追问通过独立的只读执行器运行：创建隔离会话后尽力调用 `session/set_mode("plan")`，拒绝所有 `session/request_permission` 请求，并强制 300 秒超时。
- 所有任务必须先在本机确认启用后才执行：

```bash
atlink deepseek-tasks list
atlink deepseek-tasks enable <id>
atlink deepseek-tasks pause <id>
```

也可在 `atlink open` 打开的本机连接页中直接查看、启用或暂停当前文件夹的任务。

## 真机探针

本机已安装并登录 `dsh` 后，可运行：

```bash
cargo test -p atlink-test-hub --test live_external_acp live_gate6_deepseek_acp_roundtrip -- --ignored --nocapture
```
