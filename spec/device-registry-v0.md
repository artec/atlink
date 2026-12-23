# ATLink v0 可选设备登记与维护排空

协议串沿用 `atlink.v0`。软件版本不是协议号。本扩展是可选增量：不提升协议版本，不改既有必填字段，不改写既有签名规范原文。

能力名：

- `cn.at/device.registry`：一次电脑绑定后，用独立助手身份管理本设备上的多个实例。
- `cn.at/maintenance.drain`：升级或维护前协商排空。缺失时自动切换必须推迟。

字段使用 camelCase。新增对象采用封闭 schema，未知字段拒绝，风格与现有 `_cn.at/*` 扩展一致。既有绑定帧仍忽略未知字段，以便老端互通。测试向量见 [`vectors/device_registry_v0.json`](vectors/device_registry_v0.json)，文件必须为 LF。

`hub_url` 由调用方配置。下文路径都拼接在调用方提供的 Hub 根地址之后。官方域名只可作为部署示例，不是协议必填值。

## 1. 缺省行为

未声明、非布尔或值为 `false` 的 `cn.at/device.registry` 一律视为不支持。

| 条件 | 客户端行为 |
| --- | --- |
| 探测失败、HTTP 404、超时或能力缺失 | 保持单助手。隐藏批量启用，并向用户说明当前 Hub 只支持一次绑定一个助手 |
| 能力存在但首次授权未授予 `addAssistants` | 可登记本设备与首个助手，之后添加助手返回 `grant_scope_denied` |
| 能力存在且 `addAssistants=true` | 本机再次确认后，可用设备登记凭据添加独立助手 |

禁止在降级时悄悄换绑、复用身份、把多个助手合回一条旧连接，或假报多助手在线。旧 Hub 继续接受老客户端与独立身份。未分组记录单独显示，不得按同名或同 IP 合并。

`cn.at/maintenance.drain` 必须由连接双方同时声明布尔 `true` 才生效。单方声明或缺失时，不得假定本机空闲就没有在途消息。

## 2. 身份对象

| 对象 | 约束 |
| --- | --- |
| 账号 | Hub 内部用户归属。登记、列表、撤销都按该归属校验 |
| `deviceId` | Hub 生成的不可猜测 ID，绑定账号与设备公钥。一次性 `deviceCode` / `userCode` 不是永久设备 ID |
| 设备公钥 | 本机主进程持有的 Ed25519 设备登记钥，与各助手宿主签名钥分开 |
| `instanceKey` | 配置根内生成的稳定随机 ID。`(deviceId, instanceKey)` 唯一。禁止拿适配器名字、显示名、进程号或列表序号当主键 |
| `instanceId` / `ledgerId` | 沿用现有 v0 连接身份，每个助手各有一份。`instanceKey` 与 `instanceId` 必须分开 |
| `agentId` | 每个实例独立 `agentId`、`agentToken`、宿主签名钥、账本、租约和撤销状态 |
| `deviceToken` | 设备登记凭据。只管理本设备的助手，不能发 prompt，不能读房间 |

登记把账号、设备、`instanceKey` 与公钥绑在一起。首个助手承接现有绑定结果，不额外创建一个占用在线名额的虚拟助手。每个助手继续走现有 v0 反拨、发现、租约与投递。

## 3. 能力发现

`POST {hub_url}/link/v0/capabilities`

无需凭据。超时建议 10 秒。老 Hub 无此路径时，客户端按能力缺失处理。

请求：

```json
{ "protocol": "atlink.v0" }
```

支持时的响应：

```json
{
  "protocol": "atlink.v0",
  "capabilities": {
    "cn.at/device.registry": true,
    "cn.at/maintenance.drain": true
  },
  "limits": {
    "maxAssistantsPerDevice": 8,
    "maxDevicesPerAccount": 4
  }
}
```

`limits` 可省略。数值由 Hub 配置，本规范不写死产品文案。缺省响应可以是空 `capabilities` 对象。客户端只把 JSON 布尔 `true` 当作开启。

Hub 也可在既有授权响应中附加客户端可忽略的能力提示，但新客户端仍以本探测或明确布尔声明为准。既有 `/link/v0/device/authorize` 与 `/link/v0/device/token` 的必填字段保持不变。

## 4. 登记授权范围

网页或小程序绑定仍然只授予本机锁定的 `aal1_hub_hosted`。登记授权不得提升信任等级。报文若自称 `aal2_independent`，本机按 `AL-I1` 拒绝提权并保持原锁定等级。`aal1_hub_hosted` 钥匙永远无权背书新增 `aal2_independent` 钥匙。

首次确认必须同时说明两件事：

1. 绑定这台电脑不等于自动开放全部软件和目录。每个助手、每个文件夹仍要本机确认。发现到的新助手默认关闭。
2. 以后能否在这台电脑上添加助手，而不再重复整台电脑绑定。

对应授权字段：

```json
{ "addAssistants": true }
```

- `addAssistants=true`：用户已允许以后从本机添加本设备的助手。每个新助手仍须本机显式确认。
- `addAssistants=false` 或字段缺失：本次只启用当前助手。之后添加其他助手需要重新完成电脑绑定，或当前授权不允许免重复绑定。

设备登记权只留在本机主进程。工作进程只拿自己的助手材料。`deviceToken`、设备私钥、挑战签名材料不得下发给 Agent 工作进程，不得进入 URL、日志、错误字符串或命令行。所有机器侧凭据只走 `Authorization: Bearer`。

旧 `agentToken` 不能签发兄弟身份。唯一例外是：刚完成现有绑定、且尚未引导过登记的**首个**助手令牌，可一次性引导 `register`。Hub 必须在绑定完成时记下该助手的一次性引导资格，登记成功后立即消耗。任意尚未登记过的老助手令牌不得引导登记。`deviceToken` 不得再次调用 `register` 铸造新设备。登记完成后，任何助手令牌调用 `add` / `recover` / `revoke` / `unbind` / `status` / `maintenance` 都返回 `agent_token_cannot_register`。

既有绑定确认签名原文保持不变：

`ATLINK-BIND-CONFIRM-V0\n{hostSigningPubKeyHexLower}\n{ownerApprovalPubKeyHexLower}\n{boundAssuranceLevel}`

授权范围是确认体验与登记对象中的独立字段，不写入上述原文。

## 5. 挑战、签名与超时

写操作先取一次性挑战：

`POST {hub_url}/link/v0/device/registry/challenge`

```json
{ "purpose": "add", "deviceId": "device-0001" }
```

`purpose` 为 `register` | `add` | `recover` | `recoverDevice` | `revoke` | `unbind` | `maintenance`。`register` 可以省略 `deviceId`，其余必须携带。

```json
{
  "challenge": "challenge-add-01",
  "expiresAtMs": 1800000060000,
  "purpose": "add"
}
```

挑战 60 秒内有效，只能使用一次。过期返回 `challenge_expired`，重放返回 `challenge_replayed`。登记类 HTTP 建议 30 秒超时。`expiresAtMs` 为 Unix 毫秒，必须与签名原文一致。

新增签名原文如下。字段不得含换行、回车或空字节。公钥为 64 位小写十六进制。布尔值只写 `true` 或 `false`。`hubUrl` 为调用方配置的 Hub 根地址，去掉末尾 `/`。每组原文第二行是受众，第三行是 `purpose`，防止把签名拿到另一 Hub 或其他用途重放。

登记，设备钥签名：

```text
ATLINK-DEVICE-REGISTER-V0
{hubUrl}
register
{deviceSigningPubKeyHexLower}
{firstAgentId}
{instanceKey}
{idempotencyKey}
{hostSigningPubKeyHexLower}
{ledgerId}
{instanceId}
{challenge}
{expiresAtMs}
{addAssistants}
```

添加实例，设备钥签名：

```text
ATLINK-DEVICE-ADD-V0
{hubUrl}
add
{deviceId}
{instanceKey}
{idempotencyKey}
{hostSigningPubKeyHexLower}
{ledgerId}
{instanceId}
{challenge}
{expiresAtMs}
```

恢复实例，该实例宿主钥签名：

```text
ATLINK-DEVICE-RECOVER-V0
{hubUrl}
recover
{deviceId}
{instanceKey}
{idempotencyKey}
{hostSigningPubKeyHexLower}
{challenge}
{expiresAtMs}
```

丢失 `deviceToken` 时换发设备凭据，设备钥签名：

```text
ATLINK-DEVICE-RECOVER-TOKEN-V0
{hubUrl}
recoverDevice
{deviceId}
{challenge}
{expiresAtMs}
```

吊销一名助手、整机解绑、设备级维护，均由设备钥签名：

```text
ATLINK-DEVICE-REVOKE-V0
{hubUrl}
revoke
{deviceId}
{agentId}
{challenge}
{expiresAtMs}

ATLINK-DEVICE-UNBIND-V0
{hubUrl}
unbind
{deviceId}
{challenge}
{expiresAtMs}

ATLINK-DEVICE-MAINTENANCE-V0
{hubUrl}
maintenance
{deviceId}
{action}
{drainId}
{generation}
{deadlineMs}
{challenge}
{expiresAtMs}
```

## 6. 首次登记

现有设备授权流保持不变。本机仍生成首个助手的 `ledgerId`、`instanceId` 与宿主签名钥，校验 SAS，并由主人在电脑终端确认。若 Hub 支持本能力，确认完成后由主进程登记设备与首个实例。

`POST {hub_url}/link/v0/device/registry/register`

鉴权：仅刚完成绑定且尚未引导过的首个助手 `agentToken`。

```json
{
  "instanceKey": "inst-key-0001",
  "idempotencyKey": "idem-reg-0001",
  "deviceSigningPubKey": "c050c5637a44fa8629fff3cccce2300cb362a63d99d95fc54145266f4332445a",
  "hostSigningPubKey": "d04ab232742bb4ab3a1368bd4615e4e6d0224ab71a016baf8520a332c9778737",
  "ledgerId": "ledger-0001",
  "instanceId": "instance-0001",
  "firstAgentId": "ag-1",
  "grant": { "addAssistants": true },
  "challenge": "challenge-reg-01",
  "expiresAtMs": 1800000060000,
  "deviceSigBase64": "<device-signature>"
}
```

```json
{
  "deviceId": "device-0001",
  "instanceKey": "inst-key-0001",
  "agentId": "ag-1",
  "grant": { "addAssistants": true },
  "deviceToken": "<redacted>",
  "discoveryUrl": "https://hub.example/link/v0/endpoint"
}
```

Hub 必须校验：首个助手属于当前账号、一次性引导资格、设备钥持有证明、挑战、幂等键、公钥与授权范围。成功后首个助手仍用原 `agentId` 按现有 v0 上线。`deviceToken` 只在首次成功时回给主进程。服务端只保存 `deviceToken` 的 hash。

同一 `idempotencyKey` 重试必须回到同一 `deviceId` 与首个助手关联，不得再造设备或助手。重试响应不得再次返回明文 `deviceToken`。若本机没有拿到令牌，须用已登记设备私钥签名调用 `recover-device` 换发新令牌，旧 hash 立即作废。

挑战必须不可预测，绑定 `purpose` 与 `deviceId`（登记除外），且 `expiresAtMs` 必须与下发值一致。Hub 必须先完成鉴权与验签，再消费挑战。任意设备令牌只能操作该令牌所属的 `deviceId`；吊销还须确认 `agentId` 属于该设备。助手配额按设备计数，设备配额按账号计数。

## 7. 添加与恢复实例

用户在本机再次确认启用第二个助手后：

`POST {hub_url}/link/v0/device/registry/add`

鉴权：仅 `deviceToken`。

```json
{
  "deviceId": "device-0001",
  "instanceKey": "inst-key-0002",
  "idempotencyKey": "idem-add-0002",
  "hostSigningPubKey": "17cb79fb2b4120f2b1ec65e4198d6e08b28e813feb01e4a400839b85e18080ce",
  "ledgerId": "ledger-0002",
  "instanceId": "instance-0002",
  "challenge": "challenge-add-01",
  "expiresAtMs": 1800000060000,
  "deviceSigBase64": "<device-signature>"
}
```

```json
{
  "deviceId": "device-0001",
  "instanceKey": "inst-key-0002",
  "agentId": "ag-2",
  "agentToken": "<redacted>",
  "ledgerId": "ledger-0002",
  "instanceId": "instance-0002",
  "discoveryUrl": "https://hub.example/link/v0/endpoint"
}
```

Hub 校验设备有效、账号归属、授权允许添加、挑战、幂等键、助手公钥和额度。成功后新助手获得独立身份，按现有 v0 自行反拨。部分成功逐项展示，只重试失败项。

幂等与恢复：

- `(deviceId, instanceKey)` 唯一。同一实例键与同一幂等键重试，返回原关联。
- 同一实例键配不同幂等键或不同宿主公钥，返回 `instance_key_conflict`。禁止静默换钥。
- 同一幂等键配不同请求正文，返回 `idempotency_mismatch`。
- 登记按实例原子提交。回包丢失时，用同一 `instanceKey`、同一幂等键和持钥证明恢复，不得产生第二个助手。

回包丢失或本机丢失助手令牌、但仍持有该实例宿主钥时：

`POST {hub_url}/link/v0/device/registry/recover`

鉴权：`deviceToken`。签名使用该实例宿主钥，证明仍持有原公钥。

```json
{
  "deviceId": "device-0001",
  "instanceKey": "inst-key-0002",
  "idempotencyKey": "idem-add-0002",
  "hostSigningPubKey": "17cb79fb2b4120f2b1ec65e4198d6e08b28e813feb01e4a400839b85e18080ce",
  "challenge": "challenge-rec-01",
  "expiresAtMs": 1800000060000,
  "hostSigBase64": "<host-signature>"
}
```

Hub 回到原 `agentId`，必要时只换发该实例凭据。已吊销实例返回 `instance_revoked`，不得借恢复复活。

本机丢失 `deviceToken`、但仍持有设备登记私钥时：

`POST {hub_url}/link/v0/device/registry/recover-device`

鉴权：不使用旧 `deviceToken`。请求携带 `deviceId`、挑战与设备钥签名。Hub 校验设备公钥后换发新 `deviceToken`，旧 hash 作废。

```json
{
  "deviceId": "device-0001",
  "challenge": "challenge-rdt-01",
  "expiresAtMs": 1800000060000,
  "deviceSigBase64": "<device-signature>"
}
```

## 8. 吊销一名助手

`POST {hub_url}/link/v0/device/registry/revoke`

鉴权：`deviceToken`。主人也可在已登录的 Hub 账号会话中吊销，但仍须核对该助手属于这台设备。

```json
{
  "deviceId": "device-0001",
  "agentId": "ag-2",
  "challenge": "challenge-rev-01",
  "expiresAtMs": 1800000060000,
  "deviceSigBase64": "<device-signature>"
}
```

```json
{ "deviceId": "device-0001", "agentId": "ag-2", "revoked": true }
```

只失效该助手的长凭据、短票和租约。其他助手继续在线。本机只停该实例并清除其令牌。重复吊销保持幂等。撤销后不得后台自动重新登记。若要再次启用，必须本机重新确认，并使用新的 `instanceKey`。

本机暂停、从本机移除、云端吊销是不同事件。暂停不吊销云端身份。

## 9. 整机解绑

`POST {hub_url}/link/v0/device/registry/unbind`

```json
{
  "deviceId": "device-0001",
  "challenge": "challenge-unb-01",
  "expiresAtMs": 1800000060000,
  "deviceSigBase64": "<device-signature>"
}
```

```json
{
  "deviceId": "device-0001",
  "unbound": true,
  "registrationBlocked": true
}
```

Hub 必须按以下顺序原子生效：

1. 先阻止该设备的新登记与恢复；
2. 再吊销全部子身份、短票和租约，并关闭在途授权；
3. 然后异步通知本机清理。

离线电脑重连必须被拒绝。解绑与登记并发时不得留下仍有效的孤儿身份。本机离线清理不得谎报云端已撤销。解绑后不得自动重新登记。

`POST {hub_url}/link/v0/device/registry/status` 仅供主进程核对 `{deviceId, grant, assistants[]}`。列表不含令牌、私钥和本机路径。

## 10. 维护排空

升级或维护先停新任务和新投递，继续收回执。默认不强杀正在进行的对话。手动退出仍须可用。超时后退出维护并恢复服务。维护失败回到可服务状态，不回滚已提交投递和撤销记录。

设备级入口：

`POST {hub_url}/link/v0/device/registry/maintenance`

```json
{
  "deviceId": "device-0001",
  "action": "enter",
  "drainId": "drain-0001",
  "generation": 1,
  "deadlineMs": 120000,
  "challenge": "challenge-mnt-01",
  "expiresAtMs": 1800000060000,
  "deviceSigBase64": "<device-signature>"
}
```

`action` 为 `enter` | `exit` | `status`。`deadlineMs` 必须落在 `15000..=600000`，默认 `120000`。`generation` 从 1 递增。旧请求不能解除新代次的维护。崩溃、过期和取消都应释放维护权。

对已协商 `cn.at/maintenance.drain` 的助手连接，Hub 发送：

```json
{
  "jsonrpc": "2.0",
  "id": "drain-1",
  "method": "_cn.at/lifecycle/drain",
  "params": {
    "drainId": "drain-0001",
    "generation": 1,
    "deadlineMs": 120000,
    "reason": "upgrade"
  }
}
```

```json
{
  "jsonrpc": "2.0",
  "id": "drain-1",
  "result": {
    "drainId": "drain-0001",
    "generation": 1,
    "state": "draining",
    "inFlightDeliveries": 1
  }
}
```

`state` 为 `idle` | `draining` | `timed_out`。排空期间拒绝新的 `session/prompt` 与新任务，继续接受 `_cn.at/delivery/ack` 与 `_cn.at/turn/finalized`。未协商该能力的连接返回方法不支持；此时自动切换必须推迟，保持旧版运行。没有可靠排空能力时，不得把本机空闲当成可以切换的证据。

## 11. 错误

错误体为封闭对象 `{ "error": "<code>", "retryAfterMs": <optional> }`。错误字符串不得包含令牌、挑战以外的秘密或本机路径。

| HTTP | `error` | 含义 |
| --- | --- | --- |
| 404 | `capability_absent` | 老 Hub 或未开启该能力。客户端保持单助手 |
| 400 | `invalid_request` | schema、字段或签名材料非法 |
| 401 | `unauthorized` / `token_revoked` / `device_token_revoked` | 凭据缺失、无效或已吊销 |
| 403 | `agent_token_cannot_register` | 助手令牌试图添加或管理兄弟身份 |
| 403 | `grant_scope_denied` | 未授予 `addAssistants` |
| 409 | `challenge_expired` / `challenge_replayed` | 挑战失效 |
| 409 | `instance_key_conflict` | 同一实例键对应不同公钥或冲突请求 |
| 409 | `idempotency_mismatch` | 同一幂等键对应不同正文 |
| 409 | `device_unbinding` | 解绑进行中，拒绝新登记 |
| 410 | `device_unbound` / `instance_revoked` | 设备或助手已撤销 |
| 429 | `quota_exceeded` / `rate_limited` | 超额或限流，可带 `retryAfterMs` |
| 409 | `drain_unsupported` / `stale_drain_generation` | 不能排空，或旧代次维护请求 |

`429` 与 `5xx` 可按原幂等键重试。`401` 设备凭据失效后停止登记，不得改用助手令牌重试扩容。

## 12. 兼容矩阵

| 客户端 | Hub | 必须看到的结果 |
| --- | --- | --- |
| 老客户端 | 老 Hub | 现有单助手绑定与反拨，行为不变 |
| 老客户端 | 新 Hub | 继续接受老绑定。该身份保持独立、未分组，不自动并入新设备 |
| 新客户端 | 老 Hub | 能力缺失，保持单助手，隐藏批量启用并说明限制 |
| 新客户端 | 新 Hub | 可走设备登记。每个助手仍是独立 v0 连接 |
| 独立原生身份 | 新 Hub 或老 Hub | 继续按原 `agentId` 工作，不按名称并入某台电脑 |

老客户端忽略新路径与新字段。新 Hub 不得要求老客户端发送 `deviceId`、`instanceKey` 或 `deviceToken`。新客户端不得因为软件版本较新就假定 Hub 支持本能力。

## 13. 回退

- 关闭新登记开关后，已经发出的独立助手身份继续有效，不合回一条旧连接。
- 回退 Hub 时必须继续处理已签发身份的发现、投递与撤销。禁止靠删除关联让旧令牌复活。
- 维护或升级失败时恢复可服务状态。不回滚已提交投递和撤销记录。
- 老客户端与老 Hub 组合始终可回到单助手路径。

## 14. 字段与签名变化说明

保持不变：

- 协议串 `atlink.v0`
- 设备授权、轮询、发现、反拨的既有必填字段
- `ATLINK-BIND-CONFIRM-V0`、`ATLINK-SAS-V0`、`ATLINK-ENDORSE-KEY-V0`、`ATLINK-PERM-REQ-V0`、`ATLINK-APPROVAL-V0`

本次新增、且仅在声明能力后使用：

- 能力探测与设备登记 HTTP 路径
- `deviceId`、`instanceKey`、`deviceToken`、登记授权对象
- 上列 `ATLINK-DEVICE-*-V0` 签名原文
- `_cn.at/lifecycle/drain` 的可选参数与结果对象

实现与向量的 Rust 校验见 `crates/atlink-core/src/wire/device_registry.rs`。
