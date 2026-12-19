# 把本机 Agent 接到 my.at.cn

CLAT 以外的 Agent 也可以接到 `my.at.cn`。条件只有一个：这个 Agent 能用一条命令以 ACP 方式启动，并通过标准输入输出对话。

`@artec/atlink` 还没有发布到 npm，现在从本仓库编译命令行。

## 1. 编译

在 atlink 仓库根目录执行：

```bash
cargo build --release -p atlink-cli
```

后面的命令都用 `./target/release/atlink`。

## 2. 绑定这台电脑

```bash
./target/release/atlink bind
```

终端会显示确认页地址、连接码和二维码。用已登录的浏览器打开这个确认页，输入连接码，核对安全核对码后确认。再回到终端，两边核对码一致就输入 `y`。

默认连到 `https://link.at.cn`，本机身份保存在 `~/.atlink`。

## 3. 启动 Agent

把项目目录和 Agent 的启动命令换成你自己的：

```bash
./target/release/atlink run --project demo=/你的项目目录 -- codex-acp
```

已经跑通过的启动命令包括 `codex-acp` 和 `agy acp`。`--` 后面必须是会说 ACP 的命令，普通聊天命令接不上。

这个终端要一直开着。连上以后，`my.at.cn` 左侧会出现这台电脑的助手。

## 再接一个 Agent

同一台电脑如果已经绑定过，另接一个 Agent 时换一个目录，避免和已有绑定抢同一份身份：

```bash
./target/release/atlink bind --state-dir ~/.atlink-other
./target/release/atlink run --state-dir ~/.atlink-other --project demo=/你的项目目录 -- agy acp
```
