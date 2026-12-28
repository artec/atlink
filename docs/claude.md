# 把 Claude Code 接到我的艾特

> 使用开发版常驻服务时，参阅[多项目授权、审批与升级说明](upgrade-0.4.0.md)。

电脑上先安装 Claude Code，完成登录，在准备开放的项目中确认可以正常对话。用 `claude --version` 检查当前终端能找到它。原生接入无需另装 ACP 桥。

## 连接

在 ATLink 源码仓库执行 `cargo run --locked -p atlink-cli --bin atlink -- open`，在电脑连接页选择 Claude Code 和项目文件夹，按页面提示绑定，保持 ATLink 运行。两个启动器都存在时只显示原生入口。仅有 `claude-agent-acp` 时继续使用通用桥，能力取决于桥的实现。

已绑定的电脑可显式开放多个目录。替换示例路径后运行：

```sh
cargo run --locked -p atlink-cli --bin atlink -- run \
  --project "default=$HOME/src/one" --project "two=$HOME/src/two" \
  -- claude
```

原生入口使用不带额外参数的 `claude`。只开放可信目录，先检查 Claude Code 的本地权限、插件和钩子。项目映射约束会话路由，不提供操作系统级文件隔离。

## 对话、历史和附件

- 在我的艾特选项目和会话，或点「新建」。每轮启动独立 CLI，显式传入新 UUID 或用 `--resume` 续接同一 UUID。新会话首次写入前只在内存中。适配器无法接管桌面进程或可靠识别它的忙闲，请避免两端同时写同一会话。
- 列表最多返回最近 500 个已保存会话，标题优先采用本地标题，无标题显示 UUID 尾号。读取 `CLAUDE_CONFIG_DIR`（默认 `~/.claude`）下的项目 JSONL，核对目录和会话 ID。移动项目、日志损坏、CLI 格式变化或未保存历史时，可能无法列出或续接。不会改投最近使用的会话。
- 历史按需分页提供完成的文字问答，过滤工具结果、推理、旁支和未完成回复。电脑端 `claude-deliveries.sqlite` 记录项目、会话、消息 UUID 与投递 ID，供历史去重。对话中只把匹配会话的成功结果作为最终回复。取消会终止本轮 CLI，已执行的操作无法撤销。
- 交互模式沿用本地默认权限。CLI 主动请求的 Bash、Read、Write、Edit 审批可以在手机上单次允许或拒绝，其他未识别请求拒绝。本地已自动放行的操作不再询问。
- 接收手机附件时检查绑定、投递、长度及摘要。图片作为图片输入，最多 64 KiB 的 UTF-8 文本和 JSON 内联，较大文件、PDF、ZIP 等使用临时副本，正常结束或取消后清理。读取副本可能需要授权。Claude Code 的本地日志和模型请求仍可能包含内容。不会自动把电脑文件上传到手机。

## 任务和简报

手机创建任务草稿，在电脑连接页核对项目、时间和指令后启用。也可使用同一状态目录执行以下命令，其中 `atlink` 指本次构建的二进制。

```sh
atlink claude-tasks list
atlink claude-tasks enable <id>
atlink claude-tasks pause <id>
```

支持单次、间隔、每日和每周计划。手机可暂停或删除，任务存放在电脑的 `claude-jobs.sqlite`，与其他助手分开。仅管理通过 ATLink 创建的任务。执行依赖电脑在线、连接有效和模型可用，会消耗模型额度。

结果进入「动态」，可从简报追问。任务和追问均使用独立、不保存会话的 CLI，仅提供 Read、Glob、Grep，禁用钩子和外部 MCP 配置，不执行 shell 或写文件，单次上限 5 分钟。请勿安排需要执行命令或修改文件的任务。使用 `--strict-zero-hub-tcb` 时不开放历史问答、附件、任务和简报扩展。

## 验证

```sh
cargo test --locked -p atlink-cli -p atlink-client -p atlink-test-hub
python3 crates/atlink-cli/tests/claude_local.py
```

第二条需 Python 3、本机 Claude Code 和回环端口。用临时 HOME、测试密钥和模拟 Messages 服务单独运行两个忽略用例，检查新建、重启续聊、分页、投递关联、只读执行及本地 Hub 终态。验证基线为 Claude Code 2.1.145。升级 CLI 后请复测，特别是本地日志格式和流式控制消息。

线上验收还需在手机切换两个项目并查历史，发送图片和文档，测试允许、拒绝和取消，再创建任务、电脑启用、收取简报并追问。确认同一会话在电脑恢复后能看到手机问答，其他项目没有新增消息。
