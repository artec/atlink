# 把 Grok 接到我的艾特

> 使用开发版常驻服务时，参阅[多项目授权、审批与升级说明](upgrade-0.4.0.md)。

先在电脑上安装 Grok CLI 并完成登录，确认终端能运行 `grok --version`。本版以 Grok 1.0.116 为验证基线。

Grok 原生支持 Agent Client Protocol（ACP），ATLink 通过专属 stdio 后端连接，不需要另装 `grok-acp`。它不使用 Codex 的私有 app-server 或 Unix 控制套接字。

## 连接与项目

在源码仓库运行：

```sh
cargo run --locked -p atlink-cli --bin atlink -- open
```

选择 Grok 和允许远程访问的项目文件夹，按页面提示完成绑定，并保持 ATLink 运行。也可以直接使用 `npx @artec/atlink` 打开连接页。

绑定后可在命令行开放一个或多个项目。将目录替换为实际路径：

```sh
cargo run --locked -p atlink-cli --bin atlink -- run \
  --project "default=$HOME/src/one" --project "two=$HOME/src/two" \
  -- grok --no-auto-update agent stdio
```

项目按规范化后的工作目录精确匹配，子目录和其他 worktree 需要分别授权。ATLink 将 `/@at-project/<projectId>` 映射到已授权目录，并对出站内容执行既有路径脱敏。项目映射不构成操作系统级文件隔离；不要添加 `--always-approve` 绕过工具审批。

## 对话、历史和附件

- 在助手中选择电脑、项目和会话，或新建会话。ATLink 使用独立 Grok ACP 进程，不能接管桌面或 TUI 会话，也不能可靠识别其他客户端正在写入的回合；避免两端同时写同一会话。
- 会话目录最多读取十页、每页五十条。标题使用 Grok 本地标题，无标题时显示会话 ID 尾号。当前进程会显式跟踪尚未产生问答的空会话，重开后以 Grok 本地目录为准。切换项目或会话时核对工作目录，不会改投最近使用的其他会话。
- 历史按需分页读取 Grok 的会话重放，只有收到对应的 `_x.ai/session/update` 完成事件（`turn_completed` 且 `stop_reason=end_turn`）才展示问答。缺少完成标记的旧记录不会显示。原生轮数与重放不一致时停止返回该页，避免关联到其他轮次。结合本机终态记录，过滤工具、推理和已取消回复。电脑端 `grok-history.sqlite` 保存原始轮次与远程投递 ID 的对应关系及取消标记，用于历史去重；不会主动批量上传旧对话。
- Grok 的 ACP 权限请求沿用本地审批策略，只接受本次列出的已知审批选项，等待审批时取消对话会使迟到的同意失效。新建和恢复会话只传入本机核对过的参数，不接收远端指定的 MCP 服务。取消针对当前回合，已经执行的操作无法撤销，失败不会自动重投。
- 普通会话可接收一个最大 8 MiB 的附件。ATLink 只从绑定服务拉取本轮附件，禁止重定向，并核对设备、类型、实际长度和 SHA-256；校验失败时整条消息失败。
- 不超过 64 KiB 的 UTF-8 文本或 JSON 作为不可信资料内联，图片使用 Grok 图片输入。PDF、ZIP、其他二进制和大文本使用私有临时副本，能否读取取决于项目允许的工具。临时副本在正常结束、取消或错误返回时删除，强制杀进程可能留下文件。模型和 Grok 本地记录仍可能保留附件内容，不会自动把电脑文件上传到手机。

## 定时任务和简报

1. 在「我的艾特 → 任务」中选择这台电脑和项目，填写指令与时间，保存草稿。支持单次、固定间隔、每日和每周任务。
2. 在电脑连接页核对项目、接收账号、完整指令、时间和剩余次数，再确认启用。电脑端可以暂停或重新启用；手机可暂停已授权任务、删除未启用草稿，不能远程批准或恢复。
3. 到期后在「动态」查看简报并追问。追问使用独立会话，只引用该简报及本进程最近八轮追问；重启后不再携带之前的追问上下文。

多项目或无浏览器时，在相同的本机状态目录运行：

```sh
atlink grok-tasks list
atlink grok-tasks enable TASK_ID
atlink grok-tasks pause TASK_ID
```

自定义目录时在命令末尾加 `--state-dir <目录>`。未安装新版二进制时，可将 `atlink` 换为 `cargo run --locked -p atlink-cli --bin atlink --`。

- 任务使用独立临时会话，启用 Grok `plan` 模式、`read-only` 沙箱和 `read_file,grep,list_dir` 工具，关闭联网搜索并拒绝权限请求。模型服务本身仍需联网，按实际模型用量计费。
- 仅在当前连接和发布授权有效时运行。单次任务执行一轮，周期任务最多 30 轮，每次 300 秒触发中断；失败或崩溃不会自动重发该轮。
- 任务与简报保存在 `grok-jobs.sqlite`，与其他助手分开。正文经路径脱敏后最多发送 64 KiB。暂停不会删除已发送简报，重新启用会更新授权代次，旧代次不再接受追问。
- `--strict-zero-hub-tcb` 同时关闭历史、附件、任务、简报和追问能力。

## 验证

```sh
cargo test --locked -p atlink-cli
python3 crates/atlink-cli/tests/grok_local.py
```

第二条命令需要 Python 3、Grok CLI 和本地回环监听权限。它使用临时 HOME、独立 GROK_HOME 和本地 OpenAI 兼容模型替身，不读取真实账号凭据，也不产生真实模型费用；验证真实 Grok CLI 的首发、跨进程恢复、历史投递关联、流式取消后的历史过滤及只读任务执行。离线夹具另覆盖权限请求和取消信号路由。

真实反向拨号探针：

```sh
cargo test --locked -p atlink-test-hub --test live_external_acp \
  live_gate6_grok_acp_roundtrip -- --ignored --exact --nocapture
```

该探针需要已登录 Grok，会发起真实模型请求并可能产生费用。本版使用 Grok 1.0.116 实测返回 `ATLINK_P0_OK`，终态为 `end_turn`、`truncated=false`，并通过路径脱敏断言。

上线验收仍需使用测试绑定检查两个项目的会话隔离、手机与电脑交替发言、真实权限允许/拒绝和取消、图片与文件附件、任务电脑启用、动态追问及掉线重连。模拟模型与本地测试 Hub 不覆盖线上商业 Hub、真实计费或手机端交互。
