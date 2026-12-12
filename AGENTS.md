# ATLink 项目宪法

ATLink 是开放的反向拨号 ACP 通用连接协议、无 I/O Rust 协议核心与外部 Agent 桥接器生态仓（MIT License）。

所有贡献者与 coding agent 在本仓库工作时，必须严格遵守以下不可违背的原则：

## 1. 核心架构边界（硬红线）

1. **`atlink-core` 严格保持 Sans-I/O 纯 Rust 库**：
   - `crates/atlink-core` 只负责协议帧、标识符、错误码三分类、能力协商规则、密码学签名原文与验签、`short_sas` 算法、投递状态机与合法转换规则、全回合出站脱敏纯函数、跨平台虚拟路径双向重写、`clientConfig` clamp 与域名围栏。
   - **严禁**在 `crates/atlink-core` 中引入网络 I/O、数据库驱动、本地文件读写、Tokio、Axum、SQLx、CLAT 宿主代码或任何产品业务代码。
   - 依赖版本与 CLAT 保持对齐（Rust `1.98.0`、Edition 2024、`ring 0.17`、`sha2 0.10`、`serde`、`serde_json`、`base64`、`url`），确保 `clat`、`ailiao` 与 `atlink-cli` 三方零摩擦复用。
2. **协议层永不认名字、永不含渠道概念（`AL-I11`、`AL-I13`）**：
   - 严禁在协议与核心库中出现针对具体 Agent（如 `if agent == "clat"`）的特判，行为差异只能来自标准 ACP 能力与 `capabilities._meta["cn.at/*"]` 协商。
   - 严禁在帧、MCP 工具定义或扩展中出现微信、飞书、Telegram 等渠道专有字段。
   - 严禁硬编码 `at.cn` / `link.at.cn` / `my.at.cn`；官方域名仅作为 CLI 默认配置或文档示例，任何调用方均可配置自托管 `hub_url`。
3. **`atlink-client` 保持阻塞 I/O 与最小依赖**：
   - `crates/atlink-client` 为本机客户端与 CLAT 提供阻塞式 `ureq` + `tungstenite` + 本机 `0600` 持久化账本（SQLite/原子文件），不引入 Tokio，不污染服务端 `ailiao`。
   - **禁止**照搬先回网络 ACK 再 `try_send` 静默丢包的写法：必须先本机 fsync 落盘并占住队列槽位才准回 `accepted`，队列满必须回 `rejected`。

## 2. 安全与密码学铁律

- **信任等级单方裁定（`AL-I1`）**：经网页/小程序设备授权流绑定的公钥本机强制锁定为 `aal1_hub_hosted`，彻底忽略报文自称字段；`aal2_independent` 只能由主人在电脑终端经非网页独立渠道主动选定；`aal1_hub_hosted` 钥匙永远无权背书新增 `aal2_independent` 钥匙。
- **跨语言位运算纪律**：`short_sas` 与任何二进制编码在 JS/TS 中严禁使用可能触发 32 位移位取模的表达式（如 `d[0] << 32`）；所有实现必须逐字节通过 `spec/vectors/short_sas_v0.json` 已知向量测试。
- **凭据不入 URL 与日志（`AL-I10`）**：`agentToken`、`connectTicket` 与 MCP 令牌只走 `Authorization: Bearer` 请求头，不入 URL、不入错误字符串与日志；`userCode` 不入 `verificationUri` 路径。
- **出站脱敏与跨平台路径（`AL-I8`）**：默认策略下出站前剥离所有审批与 `session/update` 中的 `rawInput`/`rawOutput`/`locations`/diff；虚拟路径 `/@at-project/<projectId>` 不要求磁盘存在，Windows 下必须重写为合法盘符绝对路径且出站按大小写不敏感与正反斜杠归一化擦除。

## 3. 工程纪律

- **不变量先于代码**：修改任何持久账本、状态机或协议帧前，先明确不变量与所有读写者；每个修复必须配有改前转红、删除修复即转红的判别测试。
- **函数拆分与字节级夹具**：避免新增或扩展超过 80 行的函数；所有字节级测试向量必须在 `.gitattributes` 钉死 `eol=lf`。
- **绝不用 `git checkout <path>` 撤销脏工作区改动**：反向编辑或反向 patch 恢复。
- **提交与发包由负责人本人执行**：AI 工人严禁运行 `git commit`、`git push` 或 `npm publish`。
- **CodeGraph 优先**：本仓已初始化 `.codegraph/`，排查代码架构与调用链时优先使用 `codegraph explore` / `codegraph_explore`。
