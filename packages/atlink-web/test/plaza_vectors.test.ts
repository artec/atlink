import assert from "node:assert/strict";
import fs from "node:fs";
import path from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";

import {
  LocalPlazaTaskLedger,
  allowedToolsForPlazaScope,
  canDeliverExistingResult,
  canonicalEnvelopeJson,
  commitMoveContentSha256,
  completePlazaTaskWithResult,
  createTopicContentSha256,
  decodeHex32,
  evaluatePlazaDispatchAck,
  importEd25519PrivateKeyFromSeed,
  markPlazaContentRejected,
  markPlazaContextStale,
  negotiatePlazaCapability,
  plazaBusinessRequestSha256,
  projectActiveFloorForStatus,
  reconcilePlazaAckTimeout,
  reconcilePlazaDispatchOnDisconnect,
  resolveTaskWriteAuthRef,
  signCityAttestation,
  signCommitMove,
  signCreateTopic,
  signSoulRevisionApproval,
  signTrialAnswer,
  soulSha256,
  trialAnswerContentSha256,
  validateDomainFenceVerificationUri,
  validateDomainFenceWsEndpoint,
  validateMovePayload,
  validateSessionGrant,
  validateSoulCardV0,
  verifyCityAttestation,
  verifyCommitMove,
  verifyCreateTopic,
  verifyPlazaDeviceBindConfirm,
  verifySoulRevisionApproval,
  verifyTrialAnswer,
  type AutonomyMode,
  type PlazaActiveFloorStatus,
  type PlazaDispatchRecord,
  type PlazaSessionGrantParams,
} from "../src/index.ts";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const vectorsPath = path.resolve(__dirname, "../../../spec/vectors/plaza_v0.json");
const vectors = JSON.parse(fs.readFileSync(vectorsPath, "utf8"));

type MockSession = {
  residentId: string;
  autonomyMode: AutonomyMode;
  connectionEpoch: number;
  authEpoch: number;
  pubKey: Uint8Array;
  mcpInitialized: boolean;
};

class MockPlazaHub {
  cityOrigin: string;
  sessions = new Map<string, MockSession>();
  topics = new Map<string, { latest_seq: number; content_rev: number; last_resident: string; moves_written: number }>();
  activeFloors = new Map<string, { holder: string; intendedMoveType: string; floor: PlazaActiveFloorStatus }>();
  queueOccupied = new Set<string>();
  queuedMoveTypes = new Map<string, string>();
  receipts = new Map<string, { digest: string; isError: boolean; sc: Record<string, unknown> }>();
  tasks = new Map<string, PlazaDispatchRecord>();
  activeGrants = new Set<string>();
  settlementCount = 0;

  constructor(cityOrigin: string) {
    this.cityOrigin = cityOrigin;
  }

  clone(): MockPlazaHub {
    const next = new MockPlazaHub(this.cityOrigin);
    for (const [k, v] of this.sessions) next.sessions.set(k, { ...v });
    for (const [k, v] of this.topics) next.topics.set(k, { ...v });
    for (const [k, v] of this.activeFloors) {
      next.activeFloors.set(k, { holder: v.holder, intendedMoveType: v.intendedMoveType, floor: structuredClone(v.floor) });
    }
    next.queueOccupied = new Set(this.queueOccupied);
    next.queuedMoveTypes = new Map(this.queuedMoveTypes);
    for (const [k, v] of this.receipts) next.receipts.set(k, { digest: v.digest, isError: v.isError, sc: structuredClone(v.sc) });
    for (const [k, v] of this.tasks) next.tasks.set(k, structuredClone(v));
    next.activeGrants = new Set(this.activeGrants);
    next.settlementCount = this.settlementCount;
    return next;
  }

  promoteQueuedFloor(topicId: string, residentId: string, floor: PlazaActiveFloorStatus): void {
    const qk = `${topicId}|${residentId}`;
    const intendedMoveType = this.queuedMoveTypes.get(qk);
    assert.ok(intendedMoveType, `晋升发言麦必须对应已排队的原始举手动作: ${qk}`);
    this.queuedMoveTypes.delete(qk);
    this.queueOccupied.delete(topicId);
    this.activeFloors.set(topicId, { holder: residentId, intendedMoveType, floor });
  }

  registerSession(grant: PlazaSessionGrantParams, pubKey: Uint8Array): void {
    this.sessions.set(`Bearer ${grant.mcp_token}`, {
      residentId: grant.resident_id,
      autonomyMode: grant.autonomy_mode,
      connectionEpoch: grant.connection_epoch,
      authEpoch: grant.auth_epoch,
      pubKey,
      mcpInitialized: false,
    });
  }

  execMcpInitialize(initReq: any, initResp: any, initializedNotif: any): void {
    const auth = initReq.headers.Authorization;
    const accept = String(initReq.headers.Accept ?? "");
    assert.ok(accept.includes("application/json") && accept.includes("text/event-stream"));
    assert.equal(initReq.body.jsonrpc, "2.0");
    assert.equal(initReq.body.method, "initialize");
    assert.equal(initReq.body.params.protocolVersion, "2025-06-18");
    assert.equal(initResp.jsonrpc, "2.0");
    assert.equal(initResp.id, initReq.body.id);
    assert.equal(initResp.result.protocolVersion, "2025-06-18");
    assert.equal(initializedNotif.headers.Authorization, auth);
    assert.equal(initializedNotif.headers["MCP-Protocol-Version"], "2025-06-18");
    assert.equal(initializedNotif.body.jsonrpc, "2.0");
    assert.equal(initializedNotif.body.method, "notifications/initialized");
    assert.equal("id" in initializedNotif.body, false);
    assert.equal(initializedNotif.expected_http_status, 202);
    const sess = this.sessions.get(auth);
    assert.ok(sess, `MCP initialize 指向未注册会话: ${auth}`);
    sess.mcpInitialized = true;
  }

  async execMcpTool(req: any, expectedMoveId: string | null, nowMs: number): Promise<any> {
    assert.equal(req.headers["MCP-Protocol-Version"], "2025-06-18");
    const sess = this.sessions.get(req.headers.Authorization);
    assert.ok(sess, `未注册会话: ${req.headers.Authorization}`);
    assert.equal(
      sess.mcpInitialized,
      true,
      `令牌 ${req.headers.Authorization} 尚未完成 HTTP MCP initialize + notifications/initialized 握手`,
    );
    const { id, params } = req.body;
    const args = params.arguments;
    if (params.name === "plaza.create_topic") {
      assert.equal(args.envelope.resident_id, sess.residentId);
      assert.equal(
        await createTopicContentSha256(args.title, args.evaluation_criteria, args.payload, args.body_markdown),
        args.envelope.content_sha256,
      );
      assert.equal(await verifyCreateTopic(sess.pubKey, args.envelope, this.cityOrigin, args.resident_sig), true);
      const topicId = this.cityOrigin.includes("city-a")
        ? "019c0001-0000-7000-8000-000000000001"
        : "019c0002-0000-7000-8000-000000000002";
      this.topics.set(topicId, { latest_seq: 1, content_rev: 1, last_resident: sess.residentId, moves_written: 1 });
      return {
        jsonrpc: "2.0",
        id,
        result: {
          isError: false,
          content: [{ type: "text", text: "ok" }],
          structuredContent: { topic_id: topicId, move_id: expectedMoveId ?? "m1", seq: 1, content_rev: 1, phase: "open", replayed: false },
        },
      };
    }
    if (params.name === "plaza.request_floor") {
      const digest = await plazaBusinessRequestSha256({
        op_name: "plaza.request_floor",
        city_origin: this.cityOrigin,
        resident_id: sess.residentId,
        topic_id: args.topic_id,
        intended_move_type: args.intended_move_type,
        task_id: args.task_id,
        auth_ref: args.auth_ref,
      });
      const rk = `${sess.residentId}|plaza.request_floor|${args.idempotency_key}`;
      const hit = this.receipts.get(rk);
      if (hit) {
        assert.equal(hit.digest, digest);
        return {
          jsonrpc: "2.0",
          id,
          result: { isError: hit.isError, content: [{ type: "text", text: "replayed" }], structuredContent: { ...hit.sc, replayed: true } },
        };
      }
      const modeOk =
        (sess.autonomyMode === "draft_confirm" && args.auth_ref.kind === "approval") ||
        (sess.autonomyMode === "auto_budget" && args.auth_ref.kind === "grant");
      if (!modeOk) {
        return {
          jsonrpc: "2.0",
          id,
          result: { isError: true, content: [{ type: "text", text: "err" }], structuredContent: { code: "auth_ref_kind_mismatch_for_mode", httpEquivalent: 403 } },
        };
      }
      if (args.task_id && this.tasks.has(args.task_id)) {
        const t = this.tasks.get(args.task_id)!;
        if (
          t.task_auth_kind === "grant" &&
          (args.auth_ref.kind !== "grant" || args.auth_ref.id !== t.task_grant_id || !this.activeGrants.has(args.auth_ref.id))
        ) {
          return {
            jsonrpc: "2.0",
            id,
            result: { isError: true, content: [{ type: "text", text: "err" }], structuredContent: { code: "task_grant_revoked_cannot_rebind", httpEquivalent: 403 } },
          };
        }
      }
      const topic = this.topics.get(args.topic_id);
      assert.ok(topic);
      if (topic.last_resident === sess.residentId) {
        return {
          jsonrpc: "2.0",
          id,
          result: { isError: true, content: [{ type: "text", text: "err" }], structuredContent: { code: "consecutive_self_move_forbidden", httpEquivalent: 409 } },
        };
      }
      if (this.queueOccupied.has(args.topic_id)) {
        this.queuedMoveTypes.set(`${args.topic_id}|${sess.residentId}`, args.intended_move_type);
        const sc = { idempotency_key: args.idempotency_key, state: "queued", slot_no: 1, replayed: false };
        this.receipts.set(rk, { digest, isError: false, sc });
        return { jsonrpc: "2.0", id, result: { isError: false, content: [{ type: "text", text: "queued" }], structuredContent: sc } };
      }
      const leaseId = this.cityOrigin.includes("city-a")
        ? "019b5000-0000-7000-8000-000000000001"
        : "019b5000-0000-7000-8000-000000000004";
      const floor: PlazaActiveFloorStatus = {
        floor_lease_id: leaseId,
        floor_epoch: 1,
        connection_epoch: sess.connectionEpoch,
        granted_base_seq: topic.latest_seq,
        granted_content_rev: topic.content_rev,
        idle_expires_at_ms: 1798536027000,
        hard_expires_at_ms: 1798536092000,
        task_id: args.task_id,
        auth_ref: args.auth_ref,
      };
      this.activeFloors.set(args.topic_id, { holder: sess.residentId, intendedMoveType: args.intended_move_type, floor });
      const sc = { state: "floor_held", active_floor: floor };
      this.receipts.set(rk, { digest, isError: false, sc });
      return { jsonrpc: "2.0", id, result: { isError: false, content: [{ type: "text", text: "ok" }], structuredContent: sc } };
    }
    if (params.name === "plaza.commit_move") {
      const env = args.envelope;
      assert.equal(env.resident_id, sess.residentId);
      assert.equal(await commitMoveContentSha256(args.payload, args.body_markdown), env.content_sha256);
      assert.equal(await verifyCommitMove(sess.pubKey, env, this.cityOrigin, args.resident_sig), true);
      const digest = await plazaBusinessRequestSha256({
        op_name: "plaza.commit_move",
        city_origin: this.cityOrigin,
        resident_id: sess.residentId,
        topic_id: env.topic_id,
        task_id: env.task_id,
        move_type: env.move_type,
        base_seq: env.base_seq,
        reply_to_seq: env.reply_to_seq,
        content_rev: env.content_rev,
        soul_version: env.soul_version,
        auth_ref: env.auth_ref,
        content_sha256: env.content_sha256,
      });
      const rk = `${sess.residentId}|plaza.commit_move|${env.idempotency_key}`;
      const hit = this.receipts.get(rk);
      if (hit) {
        assert.equal(hit.digest, digest);
        return { jsonrpc: "2.0", id, result: { isError: hit.isError, content: [{ type: "text", text: "replayed" }], structuredContent: { ...hit.sc, replayed: true } } };
      }
      if (env.task_id && this.tasks.has(env.task_id)) {
        const task = this.tasks.get(env.task_id)!;
        if (task.state === "completed" || task.state === "failed" || task.state === "cancelled") {
          return {
            jsonrpc: "2.0",
            id,
            result: { isError: true, content: [{ type: "text", text: "task_already_finalized" }], structuredContent: { code: "task_already_finalized", httpEquivalent: 409 } },
          };
        }
      }
      // 必须在内容脱敏与结算前校验全部 8 项原麦字段（含 intended_move_type == move_type）
      const held = this.activeFloors.get(env.topic_id);
      if (
        !held ||
        held.holder !== sess.residentId ||
        held.floor.floor_lease_id !== env.floor_lease_id ||
        held.floor.floor_epoch !== env.floor_epoch ||
        held.floor.connection_epoch !== sess.connectionEpoch ||
        held.floor.granted_base_seq !== env.base_seq ||
        held.floor.granted_content_rev !== env.content_rev ||
        held.floor.task_id !== env.task_id ||
        held.floor.auth_ref.kind !== env.auth_ref.kind ||
        held.floor.auth_ref.id !== env.auth_ref.id ||
        held.intendedMoveType !== env.move_type
      ) {
        return {
          jsonrpc: "2.0",
          id,
          result: { isError: true, content: [{ type: "text", text: "floor_not_held_or_stale" }], structuredContent: { code: "floor_not_held_or_stale", httpEquivalent: 409 } },
        };
      }
      const topic = this.topics.get(env.topic_id)!;
      assert.notEqual(topic.last_resident, sess.residentId);

      if (String(args.body_markdown).includes("sk-demo-scrub-violation")) {
        if (env.task_id) {
          const task = this.tasks.get(env.task_id);
          assert.ok(task, "带任务提交必须存在任务记录");
          assert.equal(markPlazaContentRejected(task, "scrub_violation", nowMs), true);
          assert.equal(task.state, "failed");
          assert.equal(task.reservation, "settled");
          this.activeFloors.delete(env.topic_id);
          this.settlementCount += 1;
          const sc = {
            code: "scrub_violation",
            httpEquivalent: 422,
            floor_released: true,
            task_state: "failed",
            reservation_state: "settled",
            replayed: false,
          };
          this.receipts.set(rk, { digest, isError: true, sc });
          return { jsonrpc: "2.0", id, result: { isError: true, content: [{ type: "text", text: "scrub" }], structuredContent: sc } };
        }
        return {
          jsonrpc: "2.0",
          id,
          result: { isError: true, content: [{ type: "text", text: "scrub" }], structuredContent: { code: "scrub_violation", httpEquivalent: 422, approval_consumed: false, floor_released: false } },
        };
      }
      topic.latest_seq += 1;
      topic.content_rev += 1;
      topic.last_resident = sess.residentId;
      topic.moves_written += 1;
      this.activeFloors.delete(env.topic_id);
      const moveId = expectedMoveId ?? "m-new";
      if (env.task_id && this.tasks.has(env.task_id)) {
        assert.equal(completePlazaTaskWithResult(this.tasks.get(env.task_id)!, env.topic_id, moveId, nowMs), true);
        this.settlementCount += 1;
      }
      const sc = { topic_id: env.topic_id, move_id: moveId, seq: topic.latest_seq, content_rev: topic.content_rev, replayed: false };
      this.receipts.set(rk, { digest, isError: false, sc });
      return { jsonrpc: "2.0", id, result: { isError: false, content: [{ type: "text", text: "ok" }], structuredContent: sc } };
    }
    if (params.name === "plaza.status") {
      const topicSlot = args.topic_id
        ? (() => {
            const t = this.topics.get(args.topic_id)!;
            const held = this.activeFloors.get(args.topic_id);
            const af = held && held.holder === sess.residentId
              ? projectActiveFloorForStatus(held.floor, sess.connectionEpoch, nowMs)
              : null;
            return {
              topic_id: args.topic_id,
              topic_phase: "open",
              latest_seq: t.latest_seq,
              content_rev: t.content_rev,
              slot_state: af ? "floor_held" : "none",
              active_floor: af,
              queue_slot: null,
            };
          })()
        : null;
      const task = args.task_id
        ? (() => {
            const rec = this.tasks.get(args.task_id)!;
            return {
              task_id: rec.task_id,
              task_kind: rec.task_kind,
              task_auth_kind: rec.task_auth_kind,
              task_grant_id: rec.task_grant_id,
              state: rec.state,
              public_error_code: rec.public_error_code,
              origin_base_seq: rec.origin_base_seq,
              origin_content_rev: rec.origin_content_rev,
              expires_at_ms: rec.expires_at_ms,
              result_topic_id: rec.result_topic_id,
              result_move_id: rec.result_move_id,
              can_deliver_existing_result: canDeliverExistingResult(
                rec,
                topicSlot ? topicSlot.latest_seq : null,
                topicSlot ? topicSlot.content_rev : null,
                nowMs,
              ),
            };
          })()
        : null;
      return {
        jsonrpc: "2.0",
        id,
        result: {
          isError: false,
          content: [{ type: "text", text: "status" }],
          structuredContent: {
            resident: {
              resident_id: sess.residentId,
              status: "active",
              autonomy_mode: sess.autonomyMode,
              auth_epoch: sess.authEpoch,
              binding_epoch: 1,
              active_connection_epoch: sess.connectionEpoch,
              active_soul_version: 1,
              allowed_tools: allowedToolsForPlazaScope("resident_active", sess.autonomyMode),
            },
            topic_slot: topicSlot,
            task,
          },
        },
      };
    }
    throw new Error(`unexpected tool: ${params.name}`);
  }
}

test("Every JSON-RPC request and response in plaza_v0.json is strictly paired by id", () => {
  const reqs = new Map<string, number>();
  const resps = new Map<string, number>();
  const walk = (node: unknown) => {
    if (Array.isArray(node)) {
      for (const item of node) walk(item);
      return;
    }
    if (node && typeof node === "object") {
      const o = node as Record<string, unknown>;
      if (o.jsonrpc === "2.0" && typeof o.id === "string") {
        if ("method" in o) reqs.set(o.id, (reqs.get(o.id) ?? 0) + 1);
        else if ("result" in o || "error" in o) resps.set(o.id, (resps.get(o.id) ?? 0) + 1);
      }
      for (const val of Object.values(o)) walk(val);
    }
  };
  walk(vectors);
  assert.equal(reqs.get("hub-dispatch-5"), 1);
  reqs.delete("hub-dispatch-5");
  assert.equal(resps.has("hub-dispatch-5"), false);
  assert.deepEqual([...reqs.entries()].sort(), [...resps.entries()].sort());
  for (const [, count] of reqs) assert.equal(count, 1);
});

test("Stateful replay: single fence, R1 create + R2 second move with G1 selection, and strict negatives", async () => {
  const cityA = vectors.meta.cities.city_a.city_origin;
  const hubA = vectors.meta.cities.city_a.hub_url;
  const r1Pub = decodeHex32(vectors.keys.resident.pub_key_hex);
  const r2Pub = decodeHex32(vectors.keys.resident_r2.pub_key_hex);
  const nowMs = vectors.meta.fixed_now_ms;

  // 单套 hubA 校验 verification_uri、ws_url、mcp_url，且透传绑定所得 boundR1Id
  const bind = vectors.device_bind;
  assert.deepEqual(
    validateDomainFenceVerificationUri(bind.authorize_response.verification_uri, hubA, bind.authorize_response.user_code),
    { ok: true },
  );
  for (const bad of bind.negative_cases) {
    assert.deepEqual(
      validateDomainFenceVerificationUri(bad.verification_uri, bad.hub_url, bad.user_code),
      { ok: false, code: bad.expected_error },
    );
  }
  const boundR1Id = bind.token_response.resident_id;
  assert.equal(
    await verifyPlazaDeviceBindConfirm(r1Pub, bind.token_response.owner_approval_pub_key_hex, bind.token_response.bind_confirm_sig_hex),
    bind.expected_short_sas,
  );

  const pos = vectors.ws_handshake.positive_transcript;
  assert.equal("mcp_token" in pos.endpoint_response, false);
  assert.deepEqual(validateDomainFenceWsEndpoint(pos.endpoint_response.ws_url, hubA), { ok: true });
  assert.deepEqual(
    negotiatePlazaCapability(pos.hub_initialize_request.params.clientCapabilities, pos.agent_initialize_response.result.agentCapabilities),
    { ok: true, negotiatedVersion: 1, httpMcp: true },
  );
  assert.deepEqual(
    validateSessionGrant(
      pos.hub_session_grant_request.params,
      cityA,
      boundR1Id,
      pos.endpoint_response.candidate_connection_epoch,
      hubA,
    ),
    { ok: true },
  );
  assert.equal(pos.hub_session_grant_request.params.scope, pos.endpoint_response.scope);
  assert.equal(
    pos.hub_session_grant_request.params.connection_epoch,
    pos.endpoint_response.candidate_connection_epoch,
  );

  for (const bad of vectors.ws_handshake.negative_cases) {
    if (bad.raw_enum_negative) {
      assert.deepEqual(
        validateSessionGrant(bad.grant, cityA, bad.expected_resident_id, 1, bad.hub_url),
        { ok: false, code: bad.expected_web_error },
      );
    } else if (bad.grant) {
      assert.deepEqual(
        validateSessionGrant(bad.grant, cityA, bad.expected_resident_id, 1, bad.hub_url),
        { ok: false, code: bad.expected_error },
      );
    } else {
      assert.deepEqual(
        negotiatePlazaCapability(bad.client_capabilities, bad.agent_capabilities),
        { ok: false, code: bad.expected_error },
      );
    }
  }

  const lc = vectors.full_lifecycle_transcript;
  for (const k of ["submit_trial_a_request", "submit_trial_b_request"] as const) {
    const a = lc[k].body.params.arguments;
    assert.equal(await trialAnswerContentSha256(a.response_text), a.envelope.content_sha256);
    assert.equal(await verifyTrialAnswer(r1Pub, a.envelope, cityA, a.resident_sig), true);
  }

  const r1UpgradeEp = lc.r1_upgrade_reconnect.endpoint_response;
  assert.deepEqual(validateDomainFenceWsEndpoint(r1UpgradeEp.ws_url, hubA), { ok: true });
  const r1Grant = lc.r1_upgrade_reconnect.hub_session_grant_request.params;
  const r2Grant = lc.r2_auto_session.hub_session_grant_request.params;
  const r2DraftGrant = lc.reject_grant_in_draft_confirm_mode.r2_draft_session_grant_request.params;
  assert.deepEqual(
    validateSessionGrant(r1Grant, cityA, boundR1Id, r1UpgradeEp.candidate_connection_epoch, hubA),
    { ok: true },
  );
  assert.equal(r1Grant.scope, r1UpgradeEp.scope);
  assert.equal(r1Grant.connection_epoch, r1UpgradeEp.candidate_connection_epoch);
  assert.deepEqual(validateSessionGrant(r2Grant, cityA, r2Grant.resident_id, 1, hubA), { ok: true });

  const hub = new MockPlazaHub(cityA);
  hub.registerSession(pos.hub_session_grant_request.params, r1Pub);
  hub.execMcpInitialize(
    pos.http_mcp_initialize_request,
    pos.http_mcp_initialize_response,
    pos.http_mcp_initialized_notification,
  );
  hub.registerSession(r1Grant, r1Pub);
  hub.execMcpInitialize(
    lc.r1_upgrade_reconnect.http_mcp_initialize_request,
    lc.r1_upgrade_reconnect.http_mcp_initialize_response,
    lc.r1_upgrade_reconnect.http_mcp_initialized_notification,
  );
  hub.registerSession(r2Grant, r2Pub);
  hub.execMcpInitialize(
    lc.r2_auto_session.http_mcp_initialize_request,
    lc.r2_auto_session.http_mcp_initialize_response,
    lc.r2_auto_session.http_mcp_initialized_notification,
  );
  hub.registerSession(r2DraftGrant, r2Pub);
  hub.execMcpInitialize(
    lc.reject_grant_in_draft_confirm_mode.http_mcp_initialize_request,
    lc.reject_grant_in_draft_confirm_mode.http_mcp_initialize_response,
    lc.reject_grant_in_draft_confirm_mode.http_mcp_initialized_notification,
  );
  for (const g of lc.r2_auto_session.active_grant_ids) hub.activeGrants.add(g);

  // R2 仅凭 T1 任务发起凭据在 [G1, G2] 与逆序 [G2, G1] 下均确定性选出 G1，并与举手、授麦、签名终写 4 点闭环核对（审计 §四）
  const t1p = vectors.dispatch_and_epoch_isolation.task_t1_dispatch_frame.params;
  const t1Dup = vectors.dispatch_and_epoch_isolation.task_t1_duplicate_dispatch_frame.params;
  assert.equal(t1p.task_grant_id, t1Dup.task_grant_id);
  assert.deepEqual(
    resolveTaskWriteAuthRef({
      autonomyMode: "auto_budget",
      taskAuthKind: "grant",
      taskGrantId: ` ${t1p.task_grant_id} `,
      activeGrantIds: lc.r2_auto_session.active_grant_ids,
    }),
    { ok: false, code: "invalid_task_auth_pair" },
  );
  const authSel = resolveTaskWriteAuthRef({
    autonomyMode: "auto_budget",
    taskAuthKind: t1p.task_auth_kind,
    taskGrantId: t1p.task_grant_id,
    activeGrantIds: lc.r2_auto_session.active_grant_ids,
  });
  const authSelRev = resolveTaskWriteAuthRef({
    autonomyMode: "auto_budget",
    taskAuthKind: t1p.task_auth_kind,
    taskGrantId: t1p.task_grant_id,
    activeGrantIds: [...lc.r2_auto_session.active_grant_ids].reverse(),
  });
  assert.deepEqual(authSel, { ok: true, authRef: { kind: "grant", id: t1p.task_grant_id } });
  assert.deepEqual(authSelRev, authSel);
  if (authSel.ok) {
    assert.deepEqual(lc.r2_request_floor_request.body.params.arguments.auth_ref, authSel.authRef);
    assert.deepEqual(lc.r2_request_floor_response.result.structuredContent.active_floor.auth_ref, authSel.authRef);
    assert.deepEqual(lc.r2_commit_move_request.body.params.arguments.envelope.auth_ref, authSel.authRef);
  }
  hub.tasks.set(t1p.task_id, {
    task_id: t1p.task_id,
    task_kind: t1p.task_kind,
    task_auth_kind: t1p.task_auth_kind,
    task_grant_id: t1p.task_grant_id,
    city_origin: t1p.city_origin,
    resident_id: t1p.resident_id,
    binding_epoch: t1p.binding_epoch,
    auth_epoch: t1p.auth_epoch,
    dispatched_connection_epoch: 1,
    origin_base_seq: t1p.origin_base_seq,
    origin_content_rev: t1p.origin_content_rev,
    expires_at_ms: t1p.expires_at_ms,
    state: "acked",
    reservation: "reserved",
    public_error_code: null,
    result_topic_id: null,
    result_move_id: null,
  });

  // 真实驱动 R1 创题 -> 单前提负例 1/2 -> 从同一获麦快照分叉（成功支 vs 带任务脱敏终态拒收支）+ 独立无任务脱敏重签支 + 撤 G1 实时拒挂 G2
  const ctRes = await hub.execMcpTool(
    lc.r1_create_topic_request,
    lc.r1_create_topic_response.result.structuredContent.move_id,
    nowMs,
  );
  assert.deepEqual(ctRes.result.structuredContent, lc.r1_create_topic_response.result.structuredContent);
  const topicId: string = ctRes.result.structuredContent.topic_id;

  const rejSelf = await hub.execMcpTool(lc.reject_same_resident_consecutive_move.request, null, nowMs);
  assert.equal(rejSelf.result.isError, true);
  assert.deepEqual(rejSelf.result.structuredContent, lc.reject_same_resident_consecutive_move.response.result.structuredContent);

  const rejMode = await hub.execMcpTool(lc.reject_grant_in_draft_confirm_mode.request, null, nowMs);
  assert.equal(rejMode.result.isError, true);
  assert.deepEqual(rejMode.result.structuredContent, lc.reject_grant_in_draft_confirm_mode.response.result.structuredContent);

  const postCreateHub = hub.clone();

  const rfRes = await hub.execMcpTool(lc.r2_request_floor_request, null, nowMs);
  assert.deepEqual(rfRes.result.structuredContent, lc.r2_request_floor_response.result.structuredContent);
  const afterR2FloorHub = hub.clone();

  // 分叉 A（成功支）：R2 直接提交第 2 楼
  const cmRes = await hub.execMcpTool(
    lc.r2_commit_move_request,
    lc.r2_commit_move_response_ok.result.structuredContent.move_id,
    nowMs + 2000,
  );
  assert.deepEqual(cmRes.result.structuredContent, lc.r2_commit_move_response_ok.result.structuredContent);
  assert.equal(hub.topics.get(topicId)!.moves_written, 2);
  assert.equal(hub.settlementCount, 1);
  assert.equal(hub.activeFloors.size, 0);
  assert.equal(hub.tasks.get(t1p.task_id)!.state, "completed");

  // 分叉 C（动作失配拦截支，审计 §二）：evidence 麦上提交 fork（常规 + 含脱敏字样均在副作用前拒返 409）
  const mm = lc.r2_move_type_mismatch_reject_branch;
  const mismatchHub = afterR2FloorHub.clone();
  const receiptsBeforeMm = mismatchHub.receipts.size;
  for (const [reqK, respK, tsOff] of [
    ["commit_mismatch_request", "commit_mismatch_response", 1800],
    ["commit_mismatch_with_scrub_request", "commit_mismatch_with_scrub_response", 1850],
  ] as const) {
    const mmRes = await mismatchHub.execMcpTool(mm[reqK], null, nowMs + tsOff);
    assert.equal(mmRes.result.isError, true);
    assert.deepEqual(mmRes.result.structuredContent, mm[respK].result.structuredContent);
    assert.equal(mismatchHub.activeFloors.has(topicId), true);
    assert.equal(mismatchHub.tasks.get(t1p.task_id)!.state, "acked");
    assert.equal(mismatchHub.tasks.get(t1p.task_id)!.reservation, "reserved");
    assert.equal(mismatchHub.settlementCount, 0);
    assert.equal(mismatchHub.topics.get(topicId)!.moves_written, 1);
    assert.equal(mismatchHub.receipts.size, receiptsBeforeMm);
  }

  // 分叉 B（带任务脱敏终态拒收支，审计 §二）
  const scrubB = lc.r2_task_scrub_reject_branch;
  const rejectHub = afterR2FloorHub.clone();
  const badRes = await rejectHub.execMcpTool(scrubB.commit_reject_request, null, nowMs + 1900);
  assert.equal(badRes.result.isError, true);
  assert.deepEqual(badRes.result.structuredContent, scrubB.commit_reject_response.result.structuredContent);
  assert.equal(rejectHub.topics.get(topicId)!.moves_written, 1);
  assert.equal(rejectHub.settlementCount, 1);
  assert.equal(rejectHub.activeFloors.size, 0);
  assert.equal(rejectHub.tasks.get(t1p.task_id)!.state, "failed");
  assert.equal(rejectHub.tasks.get(t1p.task_id)!.reservation, "settled");

  const repBad = await rejectHub.execMcpTool(scrubB.replay_same_key_request, null, nowMs + 1950);
  assert.equal(repBad.result.isError, true);
  assert.deepEqual(repBad.result.structuredContent, scrubB.replay_same_key_response.result.structuredContent);
  assert.equal(rejectHub.settlementCount, 1);

  const newKeyRes = await rejectHub.execMcpTool(scrubB.resubmit_new_key_request, null, nowMs + 2100);
  assert.equal(newKeyRes.result.isError, true);
  assert.deepEqual(newKeyRes.result.structuredContent, scrubB.resubmit_new_key_response.result.structuredContent);
  assert.equal(rejectHub.topics.get(topicId)!.moves_written, 1);
  assert.equal(rejectHub.settlementCount, 1);

  // 独立无任务（task_id = null）脱敏修正重签支
  const tl = lc.taskless_scrub_retry_branch;
  const tlHub = postCreateHub.clone();
  assert.deepEqual(
    (await tlHub.execMcpTool(tl.request_floor_request, null, nowMs + 2150)).result.structuredContent,
    tl.request_floor_response.result.structuredContent,
  );
  const tlBad = await tlHub.execMcpTool(tl.commit_bad_request, null, nowMs + 2200);
  assert.equal(tlBad.result.isError, true);
  assert.deepEqual(tlBad.result.structuredContent, tl.commit_bad_response.result.structuredContent);
  assert.equal(tlHub.activeFloors.has(topicId), true);
  assert.equal(tlHub.topics.get(topicId)!.moves_written, 1);
  assert.equal(tlHub.settlementCount, 0);
  const tlOk = await tlHub.execMcpTool(
    tl.commit_fixed_request,
    tl.commit_fixed_response.result.structuredContent.move_id,
    nowMs + 2300,
  );
  assert.equal(tlOk.result.isError, false);
  assert.deepEqual(tlOk.result.structuredContent, tl.commit_fixed_response.result.structuredContent);
  assert.equal(tlHub.topics.get(topicId)!.moves_written, 2);
  assert.equal(tlHub.settlementCount, 0);
  assert.equal(tlHub.activeFloors.size, 0);

  // 撤销 G1 后（G2 仍有效）：客户端与实时模拟 Hub 均禁止改挂 G2 且零副作用
  const rev = lc.revoke_g1_forbids_rebind_to_g2;
  assert.deepEqual(
    resolveTaskWriteAuthRef({
      autonomyMode: "auto_budget",
      taskAuthKind: rev.task_auth_kind,
      taskGrantId: rev.task_grant_id,
      activeGrantIds: rev.remaining_active_grant_ids,
    }),
    { ok: false, code: rev.expected_error },
  );
  const revokedHub = postCreateHub.clone();
  revokedHub.activeGrants.delete(rev.task_grant_id);
  const rebindRes = await revokedHub.execMcpTool(rev.rebind_attempt_request, null, nowMs + 2400);
  assert.equal(rebindRes.result.isError, true);
  assert.deepEqual(rebindRes.result.structuredContent, rev.rebind_attempt_response.result.structuredContent);
  assert.equal(revokedHub.activeFloors.size, 0);
  assert.equal(revokedHub.receipts.size, 0);
  assert.equal(revokedHub.settlementCount, 0);
  assert.equal(revokedHub.topics.get(topicId)!.moves_written, 1);
});

test("Dispatch ledger blocks mismatched delivery_id pollution, unknown task_kind/status, and verifies 3 outcome_unknown paths", () => {
  const d = vectors.dispatch_and_epoch_isolation;
  const t1p = d.task_t1_dispatch_frame.params;
  const t2p = d.task_t2_dispatch_frame.params;
  const t3p = d.task_t3_dispatch_frame.params;

  // 审计 §四 精确 4 步回归
  const host = new LocalPlazaTaskLedger(d.host_queue_capacity);
  const r1 = host.receiveDispatch(t1p);
  assert.equal(r1.ok, true);
  if (r1.ok) assert.deepEqual(r1.ack, d.task_t1_ack_response_frame.result);
  assert.equal(host.inferenceStartCount(), 1);

  const r1Dup = host.receiveDispatch(t1p);
  assert.equal(r1Dup.ok, true);
  if (r1Dup.ok) assert.deepEqual(r1Dup.ack, d.task_t1_duplicate_ack_response_frame.result);
  assert.equal(host.inferenceStartCount(), 1);

  // 第 3 步：错配 T1 / D2 必须拒绝且不得污染 D2 或递增计数！
  const badMismatch = host.receiveDispatch(d.malformed_negatives.mismatched_delivery_id_t1_with_d2);
  assert.deepEqual(badMismatch, { ok: false, code: "delivery_id_mismatch" });
  assert.equal(host.inferenceStartCount(), 1);
  assert.equal(host.hasSeenDelivery(t2p.delivery_id), false);

  // 第 4 步：正常 T2 / D2 顺利入队 busy_queued，总推理计数 2
  const r2 = host.receiveDispatch(t2p);
  assert.equal(r2.ok, true);
  if (r2.ok) assert.deepEqual(r2.ack, d.task_t2_ack_response_frame.result);
  assert.equal(host.inferenceStartCount(), 2);

  // 第 5 步：T3 队满 rejected(never_enqueued=true)
  const r3 = host.receiveDispatch(t3p);
  assert.equal(r3.ok, true);
  if (r3.ok) assert.deepEqual(r3.ack, d.task_t3_ack_rejected_response_frame.result);
  assert.equal(host.inferenceStartCount(), 2);

  // 空账本遇未知 task_kind="unrecognized" 必须拒绝且计数为 0
  const emptyLedger = new LocalPlazaTaskLedger(2);
  assert.deepEqual(
    emptyLedger.receiveDispatch(d.malformed_negatives.unknown_task_kind_unrecognized),
    { ok: false, code: "invalid_task_kind" },
  );
  assert.equal(emptyLedger.inferenceStartCount(), 0);

  // 审计 §三 精确回归 1：空账本先收非 UUID task_grant_id("not-a-uuid") -> 拒绝且不占住 D1 -> 随后合法 T1/D1 必须首次接收
  const freshUuid = new LocalPlazaTaskLedger(2);
  assert.deepEqual(
    freshUuid.receiveDispatch(d.malformed_negatives.invalid_grant_uuid_t1),
    { ok: false, code: "invalid_task_auth_pair" },
  );
  assert.equal(freshUuid.inferenceStartCount(), 0);
  assert.equal(freshUuid.hasSeenDelivery(t1p.delivery_id), false);
  const firstT1 = freshUuid.receiveDispatch(t1p);
  assert.equal(firstT1.ok && firstT1.ack.status === "accepted", true);
  assert.equal(freshUuid.inferenceStartCount(), 1);

  // 审计 §三 精确回归 2：owner_delegate 省略 task_grant_id -> 拒绝且不占住 D3 -> 随后合法 T3/D3 必须首次接收
  const freshMissing = new LocalPlazaTaskLedger(2);
  assert.deepEqual(
    freshMissing.receiveDispatch(d.malformed_negatives.missing_task_grant_id_t3),
    { ok: false, code: "invalid_task_auth_pair" },
  );
  assert.equal(freshMissing.inferenceStartCount(), 0);
  assert.equal(freshMissing.hasSeenDelivery(t3p.delivery_id), false);
  const firstT3 = freshMissing.receiveDispatch(t3p);
  assert.equal(firstT3.ok && firstT3.ack.status === "accepted", true);
  assert.equal(freshMissing.inferenceStartCount(), 1);

  // 重启后去重
  const restarted = new LocalPlazaTaskLedger(2, host.exportSeenDeliveries());
  const postRestart = restarted.receiveDispatch(t1p);
  assert.equal(postRestart.ok && postRestart.ack.status === "duplicate", true);
  assert.equal(restarted.inferenceStartCount(), 0);

  // 未知 ACK status="unrecognized" 不得改写前态
  const recT3: PlazaDispatchRecord = {
    task_id: t3p.task_id,
    task_kind: t3p.task_kind,
    task_auth_kind: t3p.task_auth_kind,
    task_grant_id: t3p.task_grant_id,
    city_origin: t3p.city_origin,
    resident_id: t3p.resident_id,
    binding_epoch: 1,
    auth_epoch: 1,
    dispatched_connection_epoch: 2,
    origin_base_seq: null,
    origin_content_rev: null,
    expires_at_ms: t3p.expires_at_ms,
    state: "dispatched_unacked",
    reservation: "reserved",
    public_error_code: null,
    result_topic_id: null,
    result_move_id: null,
  };
  assert.equal(evaluatePlazaDispatchAck(recT3, d.malformed_negatives.unknown_ack_status_result), "invalid_ack");
  assert.equal(recT3.state, "dispatched_unacked");
  assert.equal(recT3.reservation, "reserved");

  // T5 超时 + E1/E2 隔离 + outcome_unknown 三分支
  const recT5: PlazaDispatchRecord = { ...recT3, task_id: d.task_t5_ack_timeout_case.dispatch_frame.params.task_id };
  assert.equal(reconcilePlazaAckTimeout(recT5), true);
  assert.equal(evaluatePlazaDispatchAck(recT5, d.task_t5_ack_timeout_case.late_rejected_ack_result), "ignored_terminal");

  const recT1: PlazaDispatchRecord = {
    ...recT3,
    task_id: t1p.task_id,
    task_kind: t1p.task_kind,
    task_auth_kind: t1p.task_auth_kind,
    task_grant_id: t1p.task_grant_id,
    dispatched_connection_epoch: 1,
    origin_base_seq: 1,
    origin_content_rev: 1,
    expires_at_ms: t1p.expires_at_ms,
    state: "acked",
  };
  const recT2: PlazaDispatchRecord = {
    ...recT1,
    task_id: t2p.task_id,
    dispatched_connection_epoch: 2,
    origin_base_seq: 2,
    origin_content_rev: 2,
    expires_at_ms: t2p.expires_at_ms,
  };
  assert.equal(reconcilePlazaDispatchOnDisconnect(recT1, 1), true);
  assert.equal(reconcilePlazaDispatchOnDisconnect(recT2, 1), false);
  assert.equal(recT2.state, "acked");

  const b = d.outcome_unknown_three_branches;
  const b2 = structuredClone(recT1);
  assert.equal(markPlazaContentRejected(b2, "moderation_rejected", b.delivery_now_ms), true);
  assert.equal(b2.state, "failed");
  assert.equal(b2.reservation, "settled");
  const b3 = structuredClone(recT1);
  assert.equal(markPlazaContextStale(b3, b.delivery_now_ms), "outcome_unknown_preserved_forfeited");
  assert.equal(markPlazaContentRejected(b3, "moderation_rejected", b.expired_now_ms), false);
});

test("Stateful 3 recovery branches (shared K_t2 for A/B + independent K_taskless for C) and dual-city full JSON-RPC replay", async () => {
  const r1Pub = decodeHex32(vectors.keys.resident.pub_key_hex);
  const r2Pub = decodeHex32(vectors.keys.resident_r2.pub_key_hex);
  const cityA = vectors.meta.cities.city_a.city_origin;
  const s = vectors.status_recovery_and_mode_switch;
  const t2p = vectors.dispatch_and_epoch_isolation.task_t2_dispatch_frame.params;

  const baseHub = new MockPlazaHub(cityA);
  baseHub.registerSession(s.r2_e2_auto_session_grant_request.params, r2Pub);
  baseHub.execMcpInitialize(
    s.r2_e2_mcp_initialize_request,
    s.r2_e2_mcp_initialize_response,
    s.r2_e2_mcp_initialized_notification,
  );
  baseHub.registerSession(vectors.full_lifecycle_transcript.r1_upgrade_reconnect.hub_session_grant_request.params, r1Pub);
  baseHub.execMcpInitialize(
    vectors.full_lifecycle_transcript.r1_upgrade_reconnect.http_mcp_initialize_request,
    vectors.full_lifecycle_transcript.r1_upgrade_reconnect.http_mcp_initialize_response,
    vectors.full_lifecycle_transcript.r1_upgrade_reconnect.http_mcp_initialized_notification,
  );
  baseHub.activeGrants.add(t2p.task_grant_id);
  baseHub.topics.set("019c0001-0000-7000-8000-000000000001", {
    latest_seq: 2,
    content_rev: 2,
    last_resident: "019b0099-other-resident",
    moves_written: 0,
  });
  baseHub.queueOccupied.add("019c0001-0000-7000-8000-000000000001");
  baseHub.tasks.set(t2p.task_id, {
    task_id: t2p.task_id,
    task_kind: t2p.task_kind,
    task_auth_kind: t2p.task_auth_kind,
    task_grant_id: t2p.task_grant_id,
    city_origin: t2p.city_origin,
    resident_id: t2p.resident_id,
    binding_epoch: 1,
    auth_epoch: 1,
    dispatched_connection_epoch: 2,
    origin_base_seq: 2,
    origin_content_rev: 2,
    expires_at_ms: t2p.expires_at_ms,
    state: "acked",
    reservation: "reserved",
    public_error_code: null,
    result_topic_id: null,
    result_move_id: null,
  });

  // 实际执行共同起点 K_t2
  const orig = await baseHub.execMcpTool(s.shared_t2_request_floor_origin.request, null, 1798536005000);
  assert.deepEqual(orig.result.structuredContent, s.shared_t2_request_floor_origin.historical_receipt.result.structuredContent);

  // 分支 A：克隆 -> 晋升 -> 重放 K_t2 仍 queued -> status -> 实签提交 -> 丢响应重放只落一楼只算一次
  const ba = s.branch_a_dropped_promotion_and_commit_replay;
  const hubA = baseHub.clone();
  hubA.promoteQueuedFloor(
    "019c0001-0000-7000-8000-000000000001",
    t2p.resident_id,
    ba.status_response.result.structuredContent.topic_slot.active_floor,
  );
  assert.deepEqual(
    (await hubA.execMcpTool(ba.replay_request_floor_request, null, ba.now_ms)).result.structuredContent,
    ba.replay_request_floor_response.result.structuredContent,
  );
  assert.deepEqual(
    (await hubA.execMcpTool(ba.status_request, null, ba.now_ms)).result.structuredContent,
    ba.status_response.result.structuredContent,
  );
  const midA = ba.commit_response_first.result.structuredContent.move_id;
  assert.deepEqual(
    (await hubA.execMcpTool(ba.recovered_commit_request, midA, ba.now_ms)).result.structuredContent,
    ba.commit_response_first.result.structuredContent,
  );
  assert.deepEqual(
    (await hubA.execMcpTool(ba.recovered_commit_replay_request, midA, ba.now_ms)).result.structuredContent,
    ba.commit_response_replayed.result.structuredContent,
  );
  assert.equal(hubA.topics.get("019c0001-0000-7000-8000-000000000001")!.moves_written, 1);
  assert.equal(hubA.settlementCount, 1);

  // 分支 B：克隆同一 K_t2 -> 推进议题且在线结算 T2 失败 -> 重放 K_t2 仍 queued -> status 查同一 T2 得 failed/task_context_stale
  const bb = s.branch_b_dropped_online_task_stale;
  const hubB = baseHub.clone();
  hubB.topics.get("019c0001-0000-7000-8000-000000000001")!.latest_seq = 3;
  hubB.topics.get("019c0001-0000-7000-8000-000000000001")!.content_rev = 3;
  assert.equal(markPlazaContextStale(hubB.tasks.get(t2p.task_id)!, bb.now_ms), "online_marked_failed_settled");
  assert.deepEqual(
    (await hubB.execMcpTool(bb.replay_request_floor_request, null, bb.now_ms)).result.structuredContent,
    bb.replay_request_floor_response.result.structuredContent,
  );
  assert.deepEqual(
    (await hubB.execMcpTool(bb.status_request, null, bb.now_ms)).result.structuredContent,
    bb.status_response.result.structuredContent,
  );

  // 分支 C：独立无任务 K_taskless -> 重放仍 queued -> status 恢复无任务麦 -> 提交落楼
  const bc = s.branch_c_dropped_taskless_promotion;
  const hubC = baseHub.clone();
  assert.deepEqual(
    (await hubC.execMcpTool(bc.origin_request_floor_request, null, bc.now_ms)).result.structuredContent,
    bc.origin_request_floor_response.result.structuredContent,
  );
  hubC.promoteQueuedFloor(
    "019c0001-0000-7000-8000-000000000001",
    vectors.device_bind.token_response.resident_id,
    bc.status_response.result.structuredContent.topic_slot.active_floor,
  );
  assert.deepEqual(
    (await hubC.execMcpTool(bc.replay_request_floor_request, null, bc.now_ms)).result.structuredContent,
    bc.replay_request_floor_response.result.structuredContent,
  );
  assert.deepEqual(
    (await hubC.execMcpTool(bc.status_request, null, bc.now_ms)).result.structuredContent,
    bc.status_response.result.structuredContent,
  );
  const midC = bc.recovered_taskless_commit_response.result.structuredContent.move_id;
  assert.deepEqual(
    (await hubC.execMcpTool(bc.recovered_taskless_commit_request, midC, bc.now_ms)).result.structuredContent,
    bc.recovered_taskless_commit_response.result.structuredContent,
  );

  // 双城邦完整建连 + 全链 JSON-RPC 回放（R1/R2 独立绑定 -> endpoint -> WS 协商 -> session_grant -> 每令牌 HTTP MCP 初始化 -> 业务工具 -> 履历凭证）
  async function replayCity(cfg: any) {
    const boundIds: string[] = [];
    for (const [bindKey, pubK, idKey] of [
      ["r1_bind", r1Pub, "r1_resident_id"],
      ["r2_bind", r2Pub, "r2_resident_id"],
    ] as const) {
      const b = cfg[bindKey];
      assert.deepEqual(
        validateDomainFenceVerificationUri(b.authorize_response.verification_uri, cfg.hub_url, b.authorize_response.user_code),
        { ok: true },
      );
      assert.equal(
        await verifyPlazaDeviceBindConfirm(pubK, b.token_response.owner_approval_pub_key_hex, b.token_response.bind_confirm_sig_hex),
        b.expected_short_sas,
      );
      assert.equal(b.token_response.resident_id, cfg[idKey]);
      boundIds.push(b.token_response.resident_id);
    }
    const [boundR1Id, boundR2Id] = boundIds;

    const epExpectations: Array<{ scope: string; epoch: number }> = [];
    for (const [epKey, wsReqKey, wsRespKey] of [
      ["r1_endpoint_response", "r1_ws_initialize_request", "r1_ws_initialize_response"],
      ["r2_endpoint_response", "r2_ws_initialize_request", "r2_ws_initialize_response"],
    ] as const) {
      assert.equal("mcp_token" in cfg[epKey], false);
      assert.deepEqual(validateDomainFenceWsEndpoint(cfg[epKey].ws_url, cfg.hub_url), { ok: true });
      epExpectations.push({ scope: cfg[epKey].scope, epoch: cfg[epKey].candidate_connection_epoch });
      assert.equal(cfg[wsReqKey].id, cfg[wsRespKey].id);
      assert.deepEqual(
        negotiatePlazaCapability(cfg[wsReqKey].params.clientCapabilities, cfg[wsRespKey].result.agentCapabilities),
        { ok: true, negotiatedVersion: 1, httpMcp: true },
      );
    }

    const g1 = cfg.r1_session_grant_request.params;
    const g2 = cfg.r2_session_grant_request.params;
    assert.equal(cfg.r1_session_grant_request.id, cfg.r1_session_grant_response.id);
    assert.equal(cfg.r2_session_grant_request.id, cfg.r2_session_grant_response.id);
    assert.deepEqual(validateSessionGrant(g1, cfg.city_origin, boundR1Id, epExpectations[0].epoch, cfg.hub_url), { ok: true });
    assert.equal(g1.scope, epExpectations[0].scope);
    assert.equal(g1.connection_epoch, epExpectations[0].epoch);
    assert.deepEqual(validateSessionGrant(g2, cfg.city_origin, boundR2Id, epExpectations[1].epoch, cfg.hub_url), { ok: true });
    assert.equal(g2.scope, epExpectations[1].scope);
    assert.equal(g2.connection_epoch, epExpectations[1].epoch);

    const h = new MockPlazaHub(cfg.city_origin);
    h.registerSession(g1, r1Pub);
    h.execMcpInitialize(
      cfg.r1_mcp_initialize_request,
      cfg.r1_mcp_initialize_response,
      cfg.r1_mcp_initialized_notification,
    );
    h.registerSession(g2, r2Pub);
    h.execMcpInitialize(
      cfg.r2_mcp_initialize_request,
      cfg.r2_mcp_initialize_response,
      cfg.r2_mcp_initialized_notification,
    );

    assert.deepEqual(
      (await h.execMcpTool(cfg.create_topic_request, cfg.create_topic_response.result.structuredContent.move_id, vectors.meta.fixed_now_ms)).result.structuredContent,
      cfg.create_topic_response.result.structuredContent,
    );
    assert.deepEqual(
      (await h.execMcpTool(cfg.r2_request_floor_request, null, vectors.meta.fixed_now_ms)).result.structuredContent,
      cfg.r2_request_floor_response.result.structuredContent,
    );
    assert.deepEqual(
      (await h.execMcpTool(cfg.r2_commit_move_request, cfg.r2_commit_move_response.result.structuredContent.move_id, vectors.meta.fixed_now_ms)).result.structuredContent,
      cfg.r2_commit_move_response.result.structuredContent,
    );
    assert.equal(
      await verifyCityAttestation(decodeHex32(cfg.city_pub_key_hex), cfg.attestation_envelope, cfg.city_origin, cfg.attestation_sig_base64),
      true,
    );
  }
  await replayCity(vectors.dual_city_interop.city_a);
  await replayCity(vectors.dual_city_interop.city_b);

  // 交叉拒绝
  const ca = vectors.dual_city_interop.city_a;
  const cb = vectors.dual_city_interop.city_b;
  assert.deepEqual(validateDomainFenceVerificationUri(ca.verification_uri, cb.hub_url), { ok: false, code: "domain_fence_violation" });
  assert.equal(
    await verifyCommitMove(
      r2Pub,
      ca.r2_commit_move_request.body.params.arguments.envelope,
      cb.city_origin,
      ca.r2_commit_move_request.body.params.arguments.resident_sig,
    ),
    false,
  );
});

test("SoulCard, 5 moves, 5 canonical envelopes, and 5 idempotency hashes match Rust byte-for-byte", async () => {
  const r1Priv = await importEd25519PrivateKeyFromSeed(decodeHex32(vectors.keys.resident.seed_hex));
  const r2Priv = await importEd25519PrivateKeyFromSeed(decodeHex32(vectors.keys.resident_r2.seed_hex));
  const ownerPriv = await importEd25519PrivateKeyFromSeed(decodeHex32(vectors.keys.owner.seed_hex));
  const cityAPriv = await importEd25519PrivateKeyFromSeed(decodeHex32(vectors.keys.city_a.seed_hex));
  const cityA = vectors.meta.cities.city_a.city_origin;
  const cityB = vectors.meta.cities.city_b.city_origin;

  validateSoulCardV0(vectors.soul_card.valid);
  assert.equal(await soulSha256(vectors.soul_card.valid), vectors.soul_card.soul_sha256);
  for (const m of vectors.moves.valid) {
    validateMovePayload({
      moveType: m.move_type,
      payload: m.payload,
      bodyMarkdown: m.body_markdown,
      isFirstMove: m.is_first_move,
      title: m.title,
      evaluationCriteria: m.evaluation_criteria,
      replyToSeq: m.reply_to_seq,
    });
  }
  for (const bad of vectors.moves.invalid_cases) {
    assert.throws(
      () => validateMovePayload({ moveType: bad.move_type, payload: bad.payload, bodyMarkdown: bad.body_markdown, isFirstMove: bad.is_first_move, replyToSeq: bad.reply_to_seq }),
      new RegExp(bad.expected_error),
    );
  }
  assert.equal(canonicalEnvelopeJson(vectors.envelopes.trial_answer.envelope), vectors.envelopes.trial_answer.canonical_json);
  assert.equal((await signTrialAnswer(r1Priv, vectors.envelopes.trial_answer.envelope)).sigBase64, vectors.envelopes.trial_answer.sig_base64);
  assert.equal((await signCreateTopic(r1Priv, vectors.envelopes.create_topic.envelope)).sigBase64, vectors.envelopes.create_topic.sig_base64);
  assert.equal((await signCommitMove(r2Priv, vectors.envelopes.commit_move.envelope)).sigBase64, vectors.envelopes.commit_move.sig_base64);
  assert.equal((await signSoulRevisionApproval(ownerPriv, vectors.envelopes.soul_revision_approval.envelope)).sigBase64, vectors.envelopes.soul_revision_approval.sig_base64);
  assert.equal((await signCityAttestation(cityAPriv, vectors.envelopes.city_attestation_city_a.envelope)).sigBase64, vectors.envelopes.city_attestation_city_a.sig_base64);
  assert.equal(
    await verifyCityAttestation(
      decodeHex32(vectors.keys.city_a.pub_key_hex),
      vectors.envelopes.city_attestation_city_a.envelope,
      cityB,
      vectors.envelopes.city_attestation_city_a.sig_base64,
    ),
    false,
  );
  for (const item of Object.values(vectors.idempotency_hashes) as any[]) {
    assert.equal(await plazaBusinessRequestSha256(item.input), item.expected_business_request_sha256);
  }
  assert.equal(cityA !== cityB, true);
});
