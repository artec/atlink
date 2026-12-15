# v0 可选动态扩展

协议串沿用 `atlink.v0`。双方分别以布尔值协商 `cn.at/activity.publish`、`cn.at/briefings.followup`、`cn.at/schedules.draft`。缺失、非布尔或单方声明均不生效。三项互不暗示，未协商的方法返回 -32601，不允许退回通用回合。

## 身份与生命周期

Hub 在长期凭据鉴权、短票消费和活动租约提交后，在 initialize 的 `clientCapabilities._meta["cn.at/activity.recipient"]` 返回 `{agentId, hubUserId, ownerAccountLabel, leaseEpoch}`。收件人标签只展示已掩码的账号。客户端以本机绑定的 Hub 地址、不可复用的绑定标识和账号主键确定收件范围，核对实际握手代次。缺少鉴证或不匹配时停发。此对象由客户端消费，不传递到外部后端，不改变信任等级。

## 独立请求

ready 之后 Host 可发送下表的 JSON-RPC 请求。不占交互回合，不改变普通消息游标。字段使用 camelCase，模式为 status_only 或 with_body。授权与撤销代次均为正整数，撤销版本从 0 起。

| 方法（前缀 `_cn.at/activity/`） | 参数 | 成功回执 |
| --- | --- | --- |
| report_gap | utcDay（UTC 日期相对 Unix 纪元的天数） | 原 utcDay、feedSeq |
| register_grant | scheduleId, publishAuthEpoch, expectedRevokeVersion, publishMode, allowFollowup | 原任务、代次、模式、追问许可 |
| revoke_schedule | scheduleId, revokedUpToAuthEpoch | 原任务与撤至代次、minValidAuthEpoch、currentRevokeVersion |
| publish | payload, contentSha256 | receiptId, sourceEventId, contentSha256, feedSeq, briefingId（仅简报有值） |
| resolve_action | actionId, resolution | actionId, resolution |

payload 的字段与校验见 `wire::ext::ActivityPublishPayload` 和 [黄金向量](vectors/activity_v0.json)。紧凑 UTF-8 JSON 键按 Unicode 标量序，不含空的可选字段，整数使用十进制，SHA-256 小写十六进制。receiptId 使用紧凑 UTF-8 JSON 数组 `["cn.at/activity.v0",agentId,sourceEventId]` 的 SHA-256 前 16 字节，按 UUIDv8 设置版本和变体位。status_only 不得携带正文、截断或长度信息，标题和摘要只能来自允许的状态字段。with_body 简报按 UTF-8 边界取前 65536 字节，标注原长度和是否截断。

Hub 加锁后先判断仍活跃的同代同配置重送，再比较撤销版本和代次下限。失效/墓碑判断先于历史回执。业务错误 code 为 403、409、410，拒绝时按需携带 currentRevokeVersion 与 minValidAuthEpoch。429 退避，服务端异常保留原请求重试。离线登记不得自动更新冻结的 expectedRevokeVersion。

## 账本与读写约束

- 绑定身份和活动代次由连接线程确认。宿主只能向已鉴证的同一目标排队，禁止换绑沿用。宿主本地另行决定任务授权及脱敏。
- 本机发布扫描器、关闭审批和本机明确登记/撤销写入 SQLite。同一身份、方法与业务键不可替换原内容。撤销同事务阻止旧代次再入队并清除未发的登记和发布。仅当同代登记已签收才发送该代次的动态。
- WS 线程在 ready 后独立排空，RPC 与当前租约及随机请求 ID 绑定。超时、重连保留请求，合法回执才清除正文并持久记录结果。拒绝与冲突隔离，不覆盖后续授权。宿主读取结果对账，不因补交重做模型调用。
- 限制每个绑定的普通发布积压，优先保留关闭和撤销。不在本机日志输出正文、账号或凭据。

待发布超过 256 条或等候达到 72 小时，客户端丢弃该项正文并持久记录缺口。report_gap 只携带日期，Hub 按用户和 UTC 日去重，自行生成不含设备、任务和正文的系统提示。不写简报与通知外发箱。

## 按期追问

prepare_followup_session 与 session/prompt 上的 _meta["cn.at/briefings.followup"] 共用同一目标字段。准备返回 followupSessionId。目标包含 briefingId、projectId、sourceEventId、publishAuthEpoch、contentSha256。双方必须协商该能力，普通会话不得加载追问会话。控制请求不等待推理。
客户端与投递准入同事务写入独立的追问范围记录。仅匹配该 deliveryId 的 scope 为 briefing_followup 的回执可清除补交。合法回执有正数 followupSeq 或 status 为 revoked_discarded、finalized_purged。普通回执只接受正数 msgSeq，绝不混写游标。

## 独立草稿控制

双方协商 `cn.at/schedules.draft`。Hub 在 initialize 的 `clientCapabilities._meta["cn.at/schedules.connection"]` 提供 `{agentId,connectionId,leaseEpoch}`。每次调用携带 `{connection,rpcId,expiresAtMs,activeGrants?,request}`，其中 connection 为原三元组。Hub 为项目任务列表和暂停请求从当前绑定读取 activeGrants（任务 ID 到有效发布代次的映射），手机请求不得携带此字段。Host 仅在双方授权代次相同且仍生效时展示共享任务或允许暂停。字段缺失视作无共享授权，未确认草稿仍按绑定归属管理。客户端要求本机身份及租约匹配、帧与参数的 RPC ID 相同、未消费且有效期不超过 30 秒。断连关闭该连接上的授权，写入前在本地锁内再次检查。推理、工具审批不占用控制通道。

| 方法（前缀 `_cn.at/schedules/`） | request | 范围 |
| --- | --- | --- |
| list | projectId 可选 | 省略时仅列可选项目，指定后返回本绑定未确认草稿及已共享任务的摘要 |
| create_draft | projectId、clientRequestId、requestedAtMs、title、instruction、time、previousDay 可选 | 仅创建独立草稿，拒绝代传模型、预算、现有会话和其他未知字段 |
| pause | projectId、id、revision | 仅已启用且对当前绑定共享的任务 |
| delete_draft | projectId、id、revision | 仅当前绑定创建且从未在本机确认的草稿 |

`time.kind` 支持 once_at（atMs）、fixed_interval（anchorMs、everyMs）、daily（hour、minute、timezone）和 weekly（额外带单个 weekday，周一为 1）。间隔精确到毫秒，范围为 1000 至 31622400000。previousDay 仅适用于带时区的日历规则。确认、恢复和删除已确认任务均留在本机。

## 独立离开模式

双方分别声明 `cn.at/away: true`，沿用草稿控制的连接身份封装与一次性 RPC 校验，权限独立协商。仅支持草稿的一方不能操作离开模式，反之亦然。不支持时关闭对应入口。请求必须来自当前绑定和连接租约，RPC 标识匹配、未消费且在截止时间内。短期 RPC 时效与下面的项目有效期分别计算。

| 方法 | request | 返回 |
| --- | --- | --- |
| `_cn.at/away/get` | 空对象或仅带虚拟 `projectId` | 省略项目时返回 `projects`，指定项目时返回该项目当前状态 |
| `_cn.at/away/set` | `projectId`、`revision`、`profile`、`minutes` | 仅当观察到的版本仍为当前版本时更新，返回新状态。旧版本返回 `stale_revision`，须重新读取 |

状态含 `projectId`、不透明字符串 `revision`、`profile`、`expiresAtMs` 和 `nowMs`。时间为 Unix 毫秒。严格档 `strict` 配 0 分钟，截止时间为 null。只读档 `read_only` 和报告档 `reports` 仅配 15、30 或 60 分钟。不接收任意命令、路径、额外规则或未知字段。

宿主保留最终否决权。临时档只允许既有本机策略允许的项目读取，报告档可另限于新建报告，不得覆盖、执行命令或代答审批。临时档限定原连接，断连、到期、撤销、宿主重启均回到严格档并使旧版本失效。排队工作在实际调用时重新判定，已执行动作无法撤回。
