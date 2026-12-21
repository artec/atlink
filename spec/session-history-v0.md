# ATLink v0 · On-demand conversation history / 按需读取问答

Optional extension for an Agent with a local conversation store. A phone can read earlier **completed questions and final answers** in the selected session, then continue via the normal prompt flow. No model call, session switch, journal write, permission decision or background upload occurs on a read. The Hub relays each page to the requesting owner and must not store the page as room messages, drafts or logs.

## 中文接入速查

1. 历史读取是独立协商的可选能力。宿主可在绑定时一并授权，协议不要求提供单独开关。绑定时应说明哪些项目可读、正文经由哪个 Hub、手机可能保留离线副本。解绑后拒绝新读取，并丢弃在途结果。
2. 在双方 `initialize` 的 `_meta` 中独立协商 `cn.at/sessions.history`。Hub 提供 `cn.at/schedules.connection` 作为连接凭据的上下文，无须开放任务管理。旧版对端未声明能力时沿用原来的对话流程。
3. 只处理已绑定连接上的 `_cn.at/sessions/history` 请求。核对当前绑定、连接、租约、一次性请求编号和有效期。按 `projectId` 和 `sessionId` 找到已授权的本地会话。读取前后都要核对权限。禁止改选桌面会话、唤起模型或写入新消息。
4. 从一致的日志快照提取用户提问与最终回答。保留时间和 Markdown，去除推理、工具、草稿、附件正文和敏感信息。远程问题带回原 `deliveryId` 供去重。相同文字可能是两次独立提问。
5. 当前页取最近一轮，历史页最多取 20 轮，按问题序号从小到大返回。下一页只取小于 `nextBeforeSeq` 的记录，游标为空时结束。单页最多 1 MiB，超出传输预算时优先减少轮数。无法完整传输一轮时显式报错。
6. Rust 宿主实现 `AgentBackend::control_handle` 和 `ControlHandle::history`。其他语言可直接参照下方 JSON-RPC 示例及[两页互操作测试向量](vectors/session_history_v0.json)。向量里的时间只供固定时钟测试，真实请求须生成新编号和有效期。

## 1. Advertise only with local consent

History is optional and independently negotiated. Agents may include access in binding without a separate switch. On unbinding, reject new reads and discard in-flight results. Explain that text passes through the bound Hub and may be cached by the owner's device. Only offer sessions the owner explicitly allows the Hub to see. Treat a new binding as a new permission decision. Omit the capability when consent, a trusted Hub or safe read access is absent.

The Hub sends these fields in `initialize.params.clientCapabilities._meta` (other fields omitted).

```json
{
  "cn.at/sessions.history": true,
  "cn.at/schedules.connection": {
    "agentId": "agent-7", "connectionId": "ws-8", "leaseEpoch": 9
  }
}
```

Return `"cn.at/sessions.history": true` in `initialize.result.agentCapabilities._meta` only if both the request and local policy allow it. The shared connection descriptor has a historical name. Scheduling, memory and other capabilities are independent. Negotiate again on reconnect. An older peer can omit the flag and keep using normal chat.

## 2. Handle one read-only RPC

Example with an illustrative clock of 1800000000000 ms. Use a fresh expiry on each call.

```json
{
  "jsonrpc": "2.0", "id": "read-1", "method": "_cn.at/sessions/history",
  "params": {
    "connection": {"agentId": "agent-7", "connectionId": "ws-8", "leaseEpoch": 9},
    "rpcId": "read-1", "expiresAtMs": 1800000012000,
    "request": {"projectId": "default", "sessionId": "s-2", "beforeSeq": null, "limit": 2}
  }
}
```

* Require a bound, authenticated, negotiated connection. Match the descriptor against the current socket and committed lease. Match `rpcId` against the JSON-RPC ID string. Reject expired, replayed or more than 30 seconds ahead requests. A read needs no `activeGrants`. Schedule grants cannot authorize history.
* The Hub checks owner, membership, current binding, selected project/session and live connection before forwarding and again before returning data. Use a new RPC ID when retrying.
* The Agent must check its own binding and local sharing policy before and after reading. Resolve **both** IDs through its trusted directory. Never interpret them as paths or fall back to the active tab. Refuse hidden, private, archived, missing or ambiguous sessions. A valid empty session yields an empty page.
* Read a consistent snapshot. Discard a partial page on source change. Never feed this request into a model, a prompt queue or a replay/resume operation.

## 3. Return a page

```json
{
  "jsonrpc": "2.0", "id": "read-1",
  "result": {
    "projectId": "default", "sessionId": "s-2",
    "turns": [
      {"seq": 17, "question": "Where did we stop?", "answer": "We finished the draft.",
       "askedAtMs": 1799999900000, "answeredAtMs": 1799999905000, "deliveryId": null},
      {"seq": 31, "question": "Next step?", "answer": "Review **section 2**.",
       "askedAtMs": 1799999950000, "answeredAtMs": 1799999958000, "deliveryId": "del-42"}
    ],
    "nextBeforeSeq": 17
  }
}
```

The request, result and turn objects have closed schemas. See [Rust types and executable validation](../crates/atlink-core/src/wire/ext/history.rs).

| Field | Contract |
| --- | --- |
| `projectId`, `sessionId` | Echo the requested virtual IDs exactly, including aliases. Project uses ASCII letters, digits, `-_.` except `.` and `..`. Session is nonblank, no control characters, at most 512 UTF-8 bytes. |
| `limit` | Required integer 1–20. Request 1 for the latest complete exchange or 20 for a history view. |
| `beforeSeq` | Absent or null for newest. Otherwise exclusive upper bound. |
| `turns` | Latest eligible suffix up to limit, returned **oldest first**. No half-turns. |
| `seq` | Stable, unique question sequence in this session, strictly increasing integer 1–9007199254740991. Gaps are allowed. No page-relative numbering or timestamp cursors. |
| `question`, `answer` | Nonblank user text and final public answer, preserving language and Markdown. Exclude drafts, interrupted turns, prompts injected by the system, reasoning, tool calls/results, file contents and attachments. Apply local secret and path redaction before sending. |
| `askedAtMs`, `answeredAtMs` | Integer Unix milliseconds, 0–8640000000000000. |
| `deliveryId` | Null or absent for local turns. For a remote turn retain the original prompt's `_meta["cn.at/deliveryId"]` or `deliveryId`, unique within the session and subject to the session ID string bounds. Merge by this identifier, never by matching text. |
| `nextBeforeSeq` | First returned `seq` if older exchanges remain, otherwise null. Empty pages must end pagination. |

For the example above, send `{"projectId":"default","sessionId":"s-2","beforeSeq":17,"limit":2}` in a new envelope. Every returned sequence must be below 17. Prepend older pages. Stop at null. Refresh from the newest page to see newly completed turns. Discard late results on session or connection change. Never advance a room synchronization cursor using a local sequence.

Keep the serialized result within 1 MiB and the negotiated frame budget including the envelope unless chunking is negotiated. Reduce page length from the oldest end when needed. If a single exchange cannot fit, fail explicitly without silently skipping or cutting it.

## 4. Errors and SDK integration

Return a JSON-RPC error with the original ID and a stable message, without paths, transcript text or local stack traces.

```json
{"jsonrpc":"2.0","id":"read-1","error":{"code":403,"message":"history_denied"}}
```

| Code | Message | Handling |
| --- | --- | --- |
| -32601 | `unsupported_capability` | Fall back to normal room messages. |
| 400 | `invalid_history` | Check schema, bounds and identifiers. |
| 403 | `history_denied` or `stale_schedule_control` | Stop reading. Check consent, binding and socket. |
| 409 | `history_unavailable` or `control_busy` | Discard partial results. Retry with a fresh request. |
| 413 | `history_too_large` | Reduce the page or negotiate chunking where possible. |

For embedded Rust Agents, implement [`AgentBackend::control_handle` and `ControlHandle::history`](../crates/atlink-client/src/backend.rs). Return a shared read-only handle, implement the required `request` method (return unsupported for unimplemented operations), and advertise `CAP_SESSION_HISTORY` in the backend's initialize result. The [client transport](../crates/atlink-client/src/transport/control.rs) handles negotiation, authority and replay checks, typed decoding, response validation and outbound scrubbing. The host still owns the directory, policy, content filtering and snapshot. Check `ScheduleAuthority::live()`, `HistoryRequest::valid()` and `HistoryPage::valid_for`. A generic stdio bridge cannot infer local history from a session name.

## 5. Interoperability checklist

Use the [two-page JSON fixtures](vectors/session_history_v0.json) for cross-language tests with a fixed clock.

1. Test missing and one-sided capabilities, revoked consent during a read, expired or replayed requests and a changed lease.
2. Keep session B active while reading A. Verify B stays selected. Reject A's ID under another project.
3. Page through more than 20 exchanges with repeated text, gaps and a concurrent append. Verify no omissions or duplicates in the older range.
4. Verify a remote exchange appears once, an incomplete answer never appears, and the Hub does not insert any messages.
5. In the repository run `cargo test -p atlink-core -p atlink-client --lib`. Also test your host's real journal adapter and a paired Hub.
