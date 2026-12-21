# 把 Grok 接到我的艾特

先在电脑上安装 Grok CLI 并完成登录，确认终端能运行 `grok --version`。本版用 Grok 1.0.116 完成真实 ACP 全链路验证。

Grok 原生支持 Agent Client Protocol（ACP），ATLink 直接通过通用 stdio ACP 后端连接，不需要另装 `grok-acp`，也不复制 Codex 的专属 app-server 适配。

## 使用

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

ATLink 将线缆虚拟路径 `/@at-project/<projectId>` 映射到已授权的宿主机目录，并对出站内容执行既有路径脱敏。不要添加 `--always-approve` 绕过工具审批；审批行为由 Grok 配置与 ACP 协商决定。

当前连接复用通用 ACP 能力，不包含 Codex 专属的定时任务、简报、追问、附件接收和本地历史适配。Grok 声明的其他能力只有在 ATLink 通用桥已实现且双方协商成功时才可使用。

## 验证

常规回归：

```sh
cargo test --locked -p atlink-cli --lib connect::tests::detects_grok_native_acp_launcher -- --exact
```

真实全链路探针：

```sh
cargo test --locked -p atlink-test-hub --test live_external_acp \
  live_gate6_grok_acp_roundtrip -- --ignored --exact --nocapture
```

真机探针需要本机已安装并登录 Grok，会发起一次真实模型请求，可能产生模型费用。它验证动态发现、反向 WebSocket、ACP 初始化、虚拟路径建会话、只读 prompt、流式正文、`_cn.at/turn/finalized` 唯一终态落库及路径脱敏；不覆盖权限审批、取消、会话恢复或线上商业 Hub。

本次使用 Grok 1.0.116 实测返回 `ATLINK_P0_OK`，终态为 `end_turn`、`truncated=false`，正文 12 字节。
