# 把 Gemini CLI 接到我的艾特

> 使用开发版常驻服务时，参阅[多项目授权、审批与升级说明](upgrade-0.4.0.md)。

先在电脑上安装 Gemini CLI 并完成登录，确认终端能运行 `gemini --version`。本版以 Gemini CLI `0.74.1` 为验证基线。

Gemini CLI 原生支持 Agent Client Protocol（ACP），ATLink 通过专属 stdio 后端连接 `gemini --acp`。

## 连接与项目

在源码仓库运行：

```sh
cargo run --locked -p atlink-cli --bin atlink -- open
```

选择 `Gemini` 和允许远程访问的项目文件夹，按页面提示完成绑定，并保持 ATLink 运行。也可以直接使用 `npx @artec/atlink` 打开连接页。

绑定后可在命令行开放一个或多个项目。将目录替换为实际路径：

```sh
cargo run --locked -p atlink-cli --bin atlink -- run \
  --project "default=$HOME/src/one" --project "two=$HOME/src/two" \
  -- gemini --acp
```

也支持附加 `--sandbox` 或 `-s`。项目按规范化后的工作目录精确匹配，子目录和其他 worktree 需要分别授权。ATLink 会在目标项目目录下启动 `gemini --acp`，确保项目级 `.gemini/settings.json` 策略在新建和加载会话时均生效；不要添加 `--yolo` 或 `--approval-mode yolo` 绕过工具审批。

## 对话、历史和附件

- 在助手中选择电脑、项目和会话，或新建会话。ATLink 使用独立 `gemini --acp` 进程，不能接管终端交互会话，避免两端同时写同一会话。
- Gemini CLI `0.74.1` 的 ACP 模式未开放 `session/list`，适配器会自动扫描本机 `~/.gemini/tmp/<project>/chats/`（按工作目录 SHA-256 或 `.project_root` 精确匹配，拒绝符号链接）列出最近 500 个会话；若后续版本在 ACP 能力中开放 `session/list`，将自动切换为 ACP 列表。无标题时显示 `Gemini · <ID 尾号>`。
- 历史按需分页优先从本机一致快照读取已完成的文字问答（同时支持 `.json` 与 `.jsonl` 格式），未命中磁盘时回退到独立连接的 ACP `session/load` 重放；结合 `gemini-history.sqlite` 关联远程 `deliveryId` 去重并过滤已取消轮次，不会主动批量上传旧对话。
- ACP 权限请求沿用本地审批策略，只接受本次列出的已知单次选项并禁止 `allow_always`，等待审批时取消对话会使迟到的同意失效。新建和加载会话只传入本机核对过的参数，不接收远端指定的 MCP 服务。
- 普通会话可接收一个最大 8 MiB 的附件。ATLink 只从绑定服务拉取本轮附件，禁止重定向，并核对设备、类型、实际长度和 SHA-256；校验失败时整条消息失败。不超过 64 KiB 的 UTF-8 文本或 JSON 作为不可信资料内联，图片使用 ACP 图片输入，其他文件使用 `0600` 临时副本并在回合结束或取消时清理。

## 定时任务和简报

1. 在「我的艾特 → 任务」中选择这台电脑和项目，填写指令与时间，保存草稿。支持单次、固定间隔、每日和每周任务。
2. 在电脑连接页核对项目、接收账号、完整指令、时间和剩余次数，再确认启用。电脑端可以暂停或重新启用；手机可暂停已授权任务、删除未启用草稿，不能远程批准或恢复。
3. 到期后在「动态」查看简报并追问。追问使用独立会话，只引用该简报及本进程最近八轮追问。

多项目或无浏览器时，在相同的本机状态目录运行：

```sh
atlink gemini-tasks list
atlink gemini-tasks enable TASK_ID
atlink gemini-tasks pause TASK_ID
```

自定义目录时在命令末尾加 `--state-dir <目录>`。

- 任务使用独立临时 `gemini --acp --approval-mode plan` 进程（移除任何 `--yolo` / `auto_edit` 参数），进入只读 `plan` 模式并拒绝全部权限请求，单次 300 秒触发中断；失败或崩溃不会自动重发该轮。
- 任务与简报保存在 `gemini-jobs.sqlite`，与其他助手分开。正文经路径脱敏后最多发送 64 KiB。
- `--strict-zero-hub-tcb` 同时关闭历史、附件、任务、简报和追问能力。

## 验证

```sh
cargo test --locked -p atlink-cli gemini
```

真实反向拨号探针（需要已登录 `gemini`，会发起真实模型请求）：

```sh
cargo test --locked -p atlink-test-hub --test live_external_acp \
  live_gate6_gemini_acp_roundtrip -- --ignored --exact --nocapture
```
