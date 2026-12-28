# ATLink v0 会话控制与纠偏

双方 initialize 的 _meta 分别以布尔值声明 cn.at/session.controls 和 cn.at/turn.steer。独立取交集，缺省禁用，未协商返回 -32601。见 [LF 向量](vectors/session_controls_v0.json)。

- _cn.at/session/controls 接收 projectId 和 sessionId，返回 controls 所示快照本身。models、modes、reasoningEffort、commands 均为可选列表，每项包含 id、label 和 selected。contextUsage 使用 used、limit 表示令牌数，缺省隐藏。
- _cn.at/session/set_control 增加 key（model、mode 或 reasoningEffort）、value。只允许选择该会话真实上报的选项，下一轮使用；不得提升本机授权。忙时返回 409。
- _cn.at/steer 必须同时提供 sessionId、turnToken、text、clientMsgId。每轮按 clientMsgId 去重。只转发给当前租约正在执行的回合，错轮、已结束、已取消或重复均返回 409。未声明时由用户端按普通消息排队，超时未知不得自动重发。

参数使用裸 JSON 对象，未知键拒绝。Hub 每次核对成员、房间、助手和当前租约。接收端检查握手绑定的连接、租约及本机会话。租约切换后旧轮不继承。任何身份或令牌不得出现在 URL 或诊断中。

## 追加确认与审批兼容

追加成功须明确返回 `{"accepted":true}`。明确拒绝可返回 `{"accepted":false}`。缺少明确确认、断线或超时按结果未知处理，保留未确认的草稿。

双方声明 `cn.at/permission.preview` 时，审批请求的 `_meta["cn.at/preview"]` 参与摘要。按顺序将 summaryText、actionKind、riskLevel、commandPreview、targetPaths、diffSummary（缺省为 null）组成数组，以无多余空白的 UTF-8 JSON 计算 SHA-256。沿用原有请求签名与审批签名。未协商时仅对原摘要文本计算摘要。

拒绝选项附言可在响应元数据中增加 `cn.at/reason` 与 `cn.at/reasonSig`。后者由本次审批钥匙对以下三行的 UTF-8 字节签名，行间使用 LF，末尾无换行。第一行为 `ATLINK-REJECT-REASON-V0`，第二行为本次 approvalSig 的 Base64 字符串，第三行为不含控制字符的 1–200 字符附言。只有原审批和附言均验签通过且选择了本机拒绝选项时，才向子进程传递附言。缺少附言签名不影响原有审批裁决。

同一投递的同一草稿在重试时复用 clientMsgId。更换投递或修改文字时换新标识。回合内重复提交同一标识与正文时复用已确认的成功结果，未确认请求不能重发给执行器。容量不足返回错误，禁止将其解释为未投递。仅当首次请求明确未消费时可自动排到下一轮。

## 项目接力

项目元数据可选字段 `handoffKey` 是设备对域分离的设备标识和规范化项目目录签名后得到的 SHA-256 十六进制摘要。接力前重新读取双方上下文，要求项目 ID 相同、双方凭据均为 64 位十六进制且相同。缺失时禁用接力。凭据仅供比较，不能替代项目授权。

常驻服务主进程为每个实例的授权目录派生凭据，工作进程只接收项目标识、目录摘要和派生结果。工作进程按当前授权和规范化目录再次检查，不加载设备登记私钥。
