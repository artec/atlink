# ATLink v0 开放协议规范（v0.4 文本签收版）

> 版本：`v0.4`（2026-12-12 随仓库建基沉淀，待 P0 互通与故障注入实测通过后冻结为 `v0.4-frozen`）
> 许可：MIT License
> 官方参考接入域：`https://link.at.cn`（本规范完全开放且可配置，任何团队可按本规范自托管 Hub）

## 1. 概述与设计原则

ATLink 是一种面向个人电脑与远端协作平台之间的通用 Agent 连接协议，在不重复造轮子的前提下组合现有开放标准：
- **Hub → Agent 会话与工具语义**：采用 **ACP v1**（JSON-RPC 2.0，基于 `schema-v1.31.0` 基线），唯一传输偏离是由 **Agent 主动出站反向拨号 WebSocket** 穿透 NAT，JSON-RPC 客户端/Agent 角色保持不变；
- **Agent → Hub 主动发言与召唤**：采用 **MCP**（Streamable HTTP，按能力协商启用）；
- **跨平台 Agent 互操作（后期）**：采用 **A2A v1.0**。

### 通用性七条判据
1. Hub 代码不识别任何具体 Agent 名称，差异仅来自 `initialize` 能力协商；
2. 第一方与第三方 Agent 走完全相同的协议路径；
3. 自有部分仅限「动态发现 + 反向拨号」「房间/`@`/回合/接力元数据」「标准 `_meta` 下的 `_cn.at/*` 可协商扩展」；
4. `hub_url` 与发现端点可配置，线路协议不绑定任何特定平台账号/渠道规则；
5. 未声明的能力自动降级，不分叉协议版本；
6. 仅实现最小 L0 子集的 bot 也能进群对话；
7. 外部未修改的 stdio ACP Agent（如 Gemini CLI、Codex）经通用桥接器 `atlink` 接入，体验差异仅源于各自能力声明。

---

## 2. 身份绑定、信任等级本地裁定与确定性 SAS

### 2.1 设备授权流（RFC 8628 改良）
1. 本机生成持久随机 `ledgerId` 与 Ed25519 `hostSigningKey` 密钥对，并**在本地预先裁定 `boundAssuranceLevel`**：
   - 经网页或小程序设备授权流完成的绑定，本机**无条件强制锁定为 `aal1_hub_hosted`**，彻底忽略 Hub 报文自称字段；
   - `aal2_independent` **只能**由主人在本机终端主动选择（例如 `bind --trust aal2` / `trust-key --aal2`），通过非网页独立渠道（如 `atlink-aal2://` URI 或离线公钥导入）与独立验证器配对；
   - 后续新增设备时，`aal1_hub_hosted` 钥匙**永远无权**背书新增 `aal2_independent` 钥匙。
2. 本机向 `POST {hub_url}/link/v0/device/authorize` 提交 `(clientInfo, machineLabel, ledgerId, hostSigningPubKey)`，获得 `deviceCode`、8 位 Crockford Base32 `userCode`（如 `ABCD-1234`）、不含码的固定 `verificationUri`（官方为 `https://my.at.cn/device`）、不透明短句柄 `qrHandle`、`expiresIn`、`pollInterval`。
   - 二维码便利链接使用与 `userCode` 独立的不透明 `qrHandle`（如 `https://my.at.cn/d?h=<qrHandle>`，接入层日志禁记 query），打开确认页后仍须核对终端显示的 `userCode`；
   - 本机 Agent 永不主动向 `verificationUri` 发起网络请求；`verificationUri` 须为 `https://` 且位于 `hub_url` 同主机或同可注册父域。
3. 手机端生成本地 Ed25519 审批密钥对（私钥不出设备），获取 `hostSigningPubKey`，计算 `bindConfirmSig` 与 `short_sas` 并展示在手机屏上：
   - **确认签名规范原文**：
     `ATLINK-BIND-CONFIRM-V0\n{hostSigningPubKeyHexLower}\n{ownerApprovalPubKeyHexLower}\n{boundAssuranceLevel}`
4. 本机轮询 `POST {hub_url}/link/v0/device/token`（状态：`pending | scanned | redirect | confirmed | expired | denied`）。收到 `confirmed` 后，**忽略响应中任何自称等级**，以本机裁定的 `boundAssuranceLevel` 校验 `bindConfirmSig` 并独立计算同一 `short_sas`，在终端打印校验码与本机锁定的信任等级；**必须经主人在电脑终端手动 `[y/N]` 确认**后，才将 `(agentId, agentToken, discoveryUrl, ledgerId, hostSigningKey, ownerApprovalPubKey, boundAssuranceLevel)` 原子写入本地 `0600` 文件。
5. **最小权限与域名围栏**：
   - 所有机器侧端点（`redirect`、`discoveryUrl`、`wsUrl`、`mcpServers.url`）须为 `https://` 或 `wss://`，且主机名必须严格等于 `hub_url` 主机名或为其子域名（官方即 `link.at.cn` / `*.link.at.cn`）；
   - `agentToken` 仅代表该单个 `agentId` 的接入身份，无权修改主人平台账号登录凭证或触碰名下其他 Agent；令牌只走 `Authorization: Bearer` 请求头，绝不入 URL。

### 2.2 `short_sas` 确定性算法与标准测试向量
- **摘要输入**：
  `digest = SHA-256(UTF8("ATLINK-SAS-V0\n") || hostSigningPubKeyRaw32 || 0x0A || ownerApprovalPubKeyRaw32 || 0x0A || UTF8(boundAssuranceLevel))`
  （公钥均为 RFC 8032 原始 32 字节；`0x0A` 为单字节换行；`boundAssuranceLevel` 为精确 ASCII `"aal1_hub_hosted"` 或 `"aal2_independent"`）。
- **字母表（Crockford Base32，精确 32 字符，剔除 `I`、`L`、`O`、`U`）**：
  `ALPHABET = "0123456789ABCDEFGHJKMNPQRSTVWXYZ"`（`userCode` 同用此表）。
- **跨语言无歧义逐字节取位**（取 `digest` 前 5 字节 `d[0..5]`，所有移位量均在 `1..7` 内，严禁在 JS `Number` 上使用 `<< 32`）：
  ```text
  idx[0] = (d[0] >> 3) & 0x1F
  idx[1] = ((d[0] & 0x07) << 2) | (d[1] >> 6)
  idx[2] = (d[1] >> 1) & 0x1F
  idx[3] = ((d[1] & 0x01) << 4) | (d[2] >> 4)
  idx[4] = ((d[2] & 0x0F) << 1) | (d[3] >> 7)
  idx[5] = (d[3] >> 2) & 0x1F
  idx[6] = ((d[3] & 0x03) << 3) | (d[4] >> 5)
  idx[7] = d[4] & 0x1F
  ```
  映射为 8 字符并按 `XXXX-XXXX` 格式化（40-bit 熵）。
- **已知测试向量**（完整 JSON 见 `spec/vectors/short_sas_v0.json`）：
  - `hostSigningPubKeyRaw32 = 000102...1f`，`ownerApprovalPubKeyRaw32 = 202122...3f`
  - `aal1_hub_hosted` → `d[0..5] = 6a79526e35` → **`D9WN-4VHN`**
  - `aal2_independent` → `d[0..5] = a0c098d456` → **`M309-HN2P`**

---

## 3. 动态发现、单活租约与生命周期

1. **动态发现**：每次建连或重连先请求 `POST {discoveryUrl}`（官方默认 `https://link.at.cn/link/v0/endpoint`，Header `Authorization: Bearer <agentToken>`），上报 `(protocol: "atlink.v0", ledgerId, lastCommittedLeaseEpoch, instanceId, conflictPolicy, agentSoftware)`，获得 `wsUrl`（官方如 `wss://gw-cn-east.link.at.cn/link/v0/ws`）、一次性 30s 短票 `connectTicket`（通过 WS 握手 `Authorization: Bearer` 传递）、`candidateLeaseEpoch` 与 `clientConfig`。
2. **客户端参数硬围栏（Clamp）**：本地强制截断：`pingIntervalMs ∈ [5_000, 120_000]`、`pongTimeoutMs ∈ [15_000, 300_000]` 且 `>= 2 * pingIntervalMs`、`ackDeadlineMs ∈ [2_000, 15_000]`、`maxFrameBytes ∈ [16_384, 1_048_576]`、`backoffMinMs ∈ [500, 30_000]`、`backoffMaxMs ∈ [5_000, 300_000]`。
3. **单活租约与回滚检测**：
   - `leaseEpoch` 仅在 WS 握手完成瞬间原子生效（发现阶段不废除在线旧连），Hub 分配唯一 `connectionId`，Agent 立即持久化 `lastCommittedLeaseEpoch`；
   - 同 `(ledgerId, instanceId)` 断网重连平滑替换半开旧连；异实例抢连**默认 `reject`（WS `4010 lease/active`）**，仅显式 `takeover` 才发 `4009 lease/superseded`（旧连停止重连并告警）；
   - 若 `ledgerId` 变更或 `lastCommittedLeaseEpoch < Hub.lastActiveLeaseEpoch`，判定非连续切换或快照回滚，暂停自动投递并告警。
4. **严格重连序**：`WS 握手 → initialize → 补交本地未确认 _cn.at/turn/finalized → 恢复会话（优先 session/resume，禁向 Hub 重灌历史）→ 发送 _cn.at/lifecycle/ready {ledgerId, lastCommittedLeaseEpoch, lastAckedSeq, knownInFlightDeliveries[], activeSessions[]} → Hub 对账后再开放新投递`。
5. **错误分类**：
   - 短期握手票过期（WS 握手 HTTP `401` `error="ticket_expired"` 或 WS `4401`）：**仅重走发现换票，保留 `agentToken` 不停运行**；
   - 长期凭据吊销（发现端点 HTTP `401` `error="token_revoked"` 或在线 WS `4001`/`4003`）：Fail-Closed 停连、取消归属运行、清本地 `agentToken`；
   - 租约互斥（`4009`/`4010`）与协议/版本/未知 `4xxx`：停止自动重连并保留凭据告警；
   - ACK 看门狗超时（`4008`）与瞬时网络故障（`1006`/`1012`/`1013`/`429`/`5xx`）：带抖动指数退避重走发现重连。

---

## 4. 写前落盘、严格最多一次与唯一终态落库

1. **Hub 写前原子提交（Persist-Before-Write）**：
   - Hub 发送任何一条 `queued_unsent` 派活前，必须先按 `deliveryId` 在持久化事务中原子将其转为 `dispatched_unacked`（「可能已发送、尚未确认」）；
   - **只有该持久状态转换已明确提交成功的唯一发送者，才允许向 WebSocket 写出第一个字节**；提交失败或结果不明严禁写出；
   - 重启后遇到 `dispatched_unacked` 标记严禁重发，只能进入对账：若对端账本无此 `deliveryId` 记录（无论写出前崩溃、真丢包还是恢复了保留同 `ledgerId` 的旧快照），一律置为 `outcome_unknown` 交人处置。
2. **本机 3 秒持久化 ACK 与看门狗**：
   - 收到 `session/prompt` 后，必须先查去重账本（命中回 `duplicate`）、预留有界队列槽位（满必回 `rejected, reason="queue_full"`）并 **fsync 落盘**后，才准回发 `_cn.at/delivery/ack`（`accepted` / `busy_queued`）；
   - Hub 发出 prompt 超 `ackDeadlineMs` 未收 ACK 即发 `4008 ack/timeout` 断连；Agent 读线程回 Pong 前核对 worker 心跳，卡死自断。
3. **唯一终态落库入口（`_cn.at/turn/finalized`）**：
   - 协商支持 `cn.at/delivery.finalized == true` 的连接，房间永久历史消息**只能**由幂等请求 `_cn.at/turn/finalized`（含 `deliveryId`、`sessionId`、`turnToken`、`stopReason`、`finalText`、`truncated`、`stepsSummary`）原子落库；
   - `session/prompt` 返回的 `stopReason` 与 Hub 纯内存草稿均不得抢先落库（仅置草稿为 `awaiting_finalized`）；重复提交同 `deliveryId` 幂等返回原 `msgSeq`；
   - 本机独立累积 `finalText`（默认单轮硬上限 `256 KB`，超限显式置 `truncated: true`），与有界可丢旧的流式进度缓冲物理分离。
4. **分片双上限与媒体直传**：单 JSON-RPC 帧默认 `256 KB`；超限文本帧 `_cn.at/frame/chunk` 强制单帧最多 `16` 片且单连接最多 `8` 组并发重组槽（TTL 5s）。图片/文件统一走短效 HTTPS 预签名直传/直下 + SHA-256 校验。

---

## 5. 会话、跨平台虚拟路径与全封闭两阶段 MCP

1. **标准扩展协商**：所有自定义能力置于 `clientCapabilities._meta["cn.at/*"]` 与 `agentCapabilities._meta["cn.at/*"]`，自定义方法名采用 `_cn.at/*`。
2. **跨平台虚拟路径**：线缆 `session/new` / `session/load` 的 `cwd` 统一传语法合法的虚拟绝对路径 `"/@at-project/<projectId>"`（**不要求也不应在本机磁盘存在**）。本机适配器或 `atlink` 桥接器按宿主 OS 白名单重写为真实绝对路径（POSIX 如 `/Users/...`，**Windows 必须为合法盘符绝对路径如 `C:\...`**），白名单未命中直接 `-32602` 拒绝。
3. **会话按信任域隔离**：主人调用绑定 `(roomId, agentId, "owner")` 持久会话；群内非主人调用默认 `ephemeral: true`（每轮新建一次性只读受限会话，回合结束销毁），发言人标注仅用受控 `handle` 不用昵称。
4. **全封闭两阶段 MCP**：
   - 若 `agentCapabilities.mcpCapabilities.http != true`，`session/new` 传 `"mcpServers": []` 降级运行；
   - 若支持 HTTP MCP，Hub 为本次建会话生成唯一 `bindNonce` 与状态为 `pending_bind` 的短期令牌（URL 官方如 `https://link.at.cn/mcp/v0`，Token 走 `Authorization: Bearer`），强绑定 `(bindNonce, connectionId, leaseEpoch, createRpcId)`：
     - **`pending_bind` 期间**：拒绝全部房间业务工具（含只读 `ailiao_room_members`、`ailiao_post`、`ailiao_ask_owner`，一律 `403 session_not_ready`），仅放行 MCP `initialize` / `notifications/initialized` / `tools/list`；
     - 仅同一 `(connectionId, leaseEpoch)` 收到对应 `createRpcId` 成功响应并取得 `sessionId` 后原子激活；**WS 断连或建会话失败立即原子作废该连接全部 `pending_bind` 令牌**；
   - 激活后，`ailiao_post` 与 `ailiao_ask_owner` 仅在活跃回合内放行（空闲态 `403 no_active_turn`），`@` 仅认结构化 `mentions`（单次 `<= 3`）。
5. **接力硬配额**：为 `sponsorOwnerId` 设硬上限 `maxAutoDepth`（默认 `3`）、`maxRelayTurnsPerChain`（默认 `10`）、`maxRelayTurnsPerHour`（默认 `30`）及可选 `maxDailyBudgetCents`；跨主人首跳或达 `maxAutoDepth` 暂停待出钱方确认，触及硬顶拒绝派发并返回结构化错误 `relay_quota_exceeded`。

---

## 6. 出站脱敏、纯内存草稿与串行取消

1. **全回合出站脱敏（Outbound Scrubber）**：默认 `detailLevel = "summary"` 下，本机在出站前剥离所有审批与 `session/update` 中的 `rawInput`/`rawOutput`/`locations`/`content`（diff 正文与终端输出），擦除本机项目根路径与 `$HOME`（Windows 同步按盘符大小写不敏感与正反斜杠归一化擦除）。
2. **纯内存草稿与串行取消**：Hub 活跃草稿仅驻进程内存（不写历史库与持久化 Redis），150–300ms 节流合并最多 32 步进度；停止按钮请求必带 `(roomId, sessionId, turnToken)`，Hub 对每条 `(agentId, sessionId)` 串行执行「核对当前 `turnToken` → 发 `session/cancel` → 启下一轮」，过时旧卡片绝不发 `cancel`。
3. **北向补拉鉴权**：`GET /rooms/:id/sync?afterSeq=<lastMsgSeq>` 强制校验当前已登录 `user_id` 为该房间有效在籍成员，否则返回 `403`。

---

## 7. 双向验签与信任分级权限审批

1. **信任分级**：
   - **`aal2_independent`（零 Hub 权限 TCB）**：独立安装、不受 Hub 实时分发的客户端/验证器，先验本机 `hostSig` 确认摘要未被篡改，再于独立界面展示原文并用私钥签 `optionId`；
   - **`aal1_hub_hosted`（托管前端）**：网页/小程序端同样执行双向签名（防无交互伪造、重放、超时与 `allow_always`），但受限于前端代码分发面，本机按公钥 `assuranceLevel` 显式门控，`strict_zero_hub_tcb = true` 时拒绝一切 AAL-1 放行。
2. **标准帧与双向签名原文**：
   - Agent 发出 `session/request_permission`（剔除 `allow_always` 选项）并附 `hostSigBase64`，原文：
     `ATLINK-PERM-REQ-V0\n{agentId}\n{sessionId}\n{permRequestId}\n{toolCallId}\n{summarySha256}\n{canonicalOptionsJson}\n{expiresAtMs}`
   - 主人响应采用现行 ACP 标准结构 `{"outcome":{"outcome":"selected","optionId":"..."}}` + `_meta["cn.at/approvalSig"]`，原文：
     `ATLINK-APPROVAL-V0\n{agentId}\n{sessionId}\n{permRequestId}\n{toolCallId}\n{optionId}\n{summarySha256}\n{expiresAtMs}`
3. **本机六检与单飞**：① 查单飞槽位（本机 TUI/Workbench/ATLink 首答封口）；② 查未过本机 `expiresAtMs`；③ 拒 `allow_always`；④ 查 `keyId` 经本机 SAS 锚定且其 `assuranceLevel` 满足策略；⑤ 验签（含 `summarySha256` 一致）；⑥ 任一失败按拒绝处置。本机先裁决时双发 `$/cancel_request` + `_cn.at/permission/resolved`。

---

## 8. 平台扩展表（`_cn.at/*`）

`_cn.at/lifecycle/ready`、`_cn.at/lifecycle/goodbye`、`_cn.at/lifecycle/drain`、`_cn.at/lifecycle/config`、`_cn.at/delivery/ack`、`_cn.at/turn/finalized`、`_cn.at/projects/list`、`_cn.at/presence`、`_cn.at/jobs/notify`、`_cn.at/permission/resolved`、`_cn.at/steer`、`_cn.at/frame/chunk`。

---

## 9. 核心不变量（`AL-I1..I15`）

- **线路与本机强制不变量**：`AL-I1`（本地主权与本机裁定分级信任锚）、`AL-I2`（绑定不授权）、`AL-I3`（审批只归主人）、`AL-I4`（审批不降级与禁 `allow_always`）、`AL-I5`（远程输入不可信与信任域会话隔离）、`AL-I6`（结构化 `@`、全封闭待绑定与接力硬配额）、`AL-I7`（写前落盘、严格最多一次与唯一终态落库）、`AL-I8`（全回合出站脱敏、跨平台路径隔离与纯内存草稿）、`AL-I9`（进度有界不伤正文）、`AL-I10`（凭据最小权限、不入 URL、失效分级与 MCP 断连即废）、`AL-I11`（平台不认名字）、`AL-I13`（协议不含渠道概念）、`AL-I15`（单活租约、回滚检测与 ACK 看门狗）。
- **公共平台运营层不变量（自建 Hub 可选）**：`AL-I12`（自有主键 + 实名手机号归一）、`AL-I14`（一键断微信演练）。

---

## 10. P0 冻结实测门禁清单

1. **Hub 写前落盘三行崩溃窗口 + 旧快照 107 回滚矩阵**：
   - 事务未提交崩溃 → 写 0 字节，重启 `queued_unsent` 首发，合计执行 1 次；
   - 事务已提交、WS 首字节前崩溃 → 写 0 字节，重启对账置 `outcome_unknown`，重投 0 次，执行 0 次；
   - 108 执行后收 ACK 前崩溃 + Agent 恢复游标 107（同 `ledgerId` 且代际未倒退）→ 重启置 `outcome_unknown`，重投 0 次，跨恢复合计执行 1 次。
2. **MCP `pending_bind`**：待绑定调 `ailiao_room_members`/`ailiao_post` 返回 `403`；建会话断连重连复用同 RPC ID 仅激活新 `bindNonce` 令牌。
3. **旧卡片取消与凭据隔离**：点击回合 A 旧卡片不误杀回合 B；30s 短票过期重取票不清绑定；吊销 Agent A 不影响主人账号与 Agent B。
4. **信任锚与密码学对抗**：替换首把公钥 SAS 不匹配；托管流自称 `aal2_independent` 被强制降级或验签失败；AAL-1 背书 AAL-2 被拒；`short_sas` 跨端已知向量一致；篡改 `summarySha256` / 重放 / `allow_always` / 超时 / 并发抢答 / `strict_zero_hub_tcb` 下 AAL-1 全部拦截。
5. **长正文与唯一终态落库**：100 KB 正文 `stopReason` 不抢先落库、仅 `_cn.at/turn/finalized` 落库；>256 KB 显式带 `truncated: true`。
6. **外部 ACP Agent（Gemini CLI & Codex）真机互通 + Windows 路径脱敏 + 接力 `relay_quota_exceeded`**。
7. **北向 `sync` 403 非成员拦截与小程序 WS 单帧边界探针**。

## 可选扩展

[动态发布、收件身份与回执](activity-v0.md)

[按需读取会话问答与第三方 Agent 接入示例](session-history-v0.md)

[设备登记与维护排空](device-registry-v0.md)

[ATLink Plaza v0 开放联盟广场协议（`cn.at/plaza` v1）](plaza-v0.md)
