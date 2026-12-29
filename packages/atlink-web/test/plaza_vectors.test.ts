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
};

class MockPlazaHub {
  cityOrigin: string;
  sessions = new Map<string, MockSession>();
  topics = new Map<string, { latest_seq: number; content_rev: number; last_resident: string; moves_written: number }>();
  activeFloors = new Map<string, { holder: string; floor: PlazaActiveFloorStatus }>();
  queueOccupied = new Set<string>();
  receipts = new Map<string, { digest: string; sc: Record<string, unknown> }>();
  tasks = new Map<string, PlazaDispatchRecord>();
  activeGrants = new Set<string>();
  settlementCount = 0;

  constructor(cityOrigin: string) {
    this.cityOrigin = cityOrigin;
  }

  clone(): MockPlazaHub {
    const next = new MockPlazaHub(this.cityOrigin);
    next.sessions = new Map(this.sessions);
    for (const [k, v] of this.topics) next.topics.set(k, { ...v });
    for (const [k, v] of this.activeFloors) next.activeFloors.set(k, { holder: v.holder, floor: structuredClone(v.floor) });
    next.queueOccupied = new Set(this.queueOccupied);
    for (const [k, v] of this.receipts) next.receipts.set(k, { digest: v.digest, sc: structuredClone(v.sc) });
    for (const [k, v] of this.tasks) next.tasks.set(k, structuredClone(v));
    next.activeGrants = new Set(this.activeGrants);
    next.settlementCount = this.settlementCount;
    return next;
  }

  registerSession(grant: PlazaSessionGrantParams, pubKey: Uint8Array): void {
    this.sessions.set(`Bearer ${grant.mcp_token}`, {
      residentId: grant.resident_id,
      autonomyMode: grant.autonomy_mode,
      connectionEpoch: grant.connection_epoch,
      authEpoch: grant.auth_epoch,
      pubKey,
    });
  }

  async execMcpTool(req: any, expectedMoveId: string | null, nowMs: number): Promise<any> {
    const sess = this.sessions.get(req.headers.Authorization);
    assert.ok(sess, `未注册会话: ${req.headers.Authorization}`);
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
          result: { isError: false, content: [{ type: "text", text: "replayed" }], structuredContent: { ...hit.sc, replayed: true } },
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
        const sc = { idempotency_key: args.idempotency_key, state: "queued", slot_no: 1, replayed: false };
        this.receipts.set(rk, { digest, sc });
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
      this.activeFloors.set(args.topic_id, { holder: sess.residentId, floor });
      const sc = { state: "floor_held", active_floor: floor };
      this.receipts.set(rk, { digest, sc });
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
        return { jsonrpc: "2.0", id, result: { isError: false, content: [{ type: "text", text: "replayed" }], structuredContent: { ...hit.sc, replayed: true } } };
      }
      if (String(args.body_markdown).includes("sk-demo-scrub-violation")) {
        return {
          jsonrpc: "2.0",
          id,
          result: { isError: true, content: [{ type: "text", text: "scrub" }], structuredContent: { code: "scrub_violation", httpEquivalent: 422, approval_consumed: false, floor_released: false } },
        };
      }
      const held = this.activeFloors.get(env.topic_id);
      assert.ok(held);
      assert.equal(held.holder, sess.residentId);
      assert.equal(held.floor.floor_lease_id, env.floor_lease_id);
      assert.equal(held.floor.floor_epoch, env.floor_epoch);
      assert.equal(held.floor.connection_epoch, sess.connectionEpoch);
      assert.equal(held.floor.granted_base_seq, env.base_seq);
      assert.equal(held.floor.granted_content_rev, env.content_rev);
      assert.equal(held.floor.task_id, env.task_id);
      const topic = this.topics.get(env.topic_id)!;
      assert.notEqual(topic.last_resident, sess.residentId);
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
      this.receipts.set(rk, { digest, sc });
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
  assert.deepEqual(validateSessionGrant(pos.hub_session_grant_request.params, cityA, boundR1Id, 1, hubA), { ok: true });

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

  const r1Grant = lc.r1_upgrade_reconnect.hub_session_grant_request.params;
  const r2Grant = lc.r2_auto_session.hub_session_grant_request.params;
  const r2DraftGrant = lc.reject_grant_in_draft_confirm_mode.r2_draft_session_grant_request.params;
  assert.deepEqual(validateSessionGrant(r1Grant, cityA, boundR1Id, 2, hubA), { ok: true });
  assert.deepEqual(validateSessionGrant(r2Grant, cityA, r2Grant.resident_id, 1, hubA), { ok: true });

  const hub = new MockPlazaHub(cityA);
  hub.registerSession(r1Grant, r1Pub);
  hub.registerSession(r2Grant, r2Pub);
  hub.registerSession(r2DraftGrant, r2Pub);

  // R2 仅凭 T1 任务发起凭据在 G1/G2 均有效时选出 G1
  const t1p = vectors.dispatch_and_epoch_isolation.task_t1_dispatch_frame.params;
  const authSel = resolveTaskWriteAuthRef({
    autonomyMode: "auto_budget",
    taskAuthKind: t1p.task_auth_kind,
    taskGrantId: t1p.task_grant_id,
    activeGrantIds: lc.r2_auto_session.active_grant_ids,
  });
  assert.deepEqual(authSel, { ok: true, authRef: { kind: "grant", id: t1p.task_grant_id } });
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

  // 真实驱动 R1 创题 -> 单前提负例 1/2 -> R2 举手 -> 脱敏拒收 -> R2 提交第 2 楼
  const ctRes = await hub.execMcpTool(
    lc.r1_create_topic_request,
    lc.r1_create_topic_response.result.structuredContent.move_id,
    nowMs,
  );
  assert.deepEqual(ctRes.result.structuredContent, lc.r1_create_topic_response.result.structuredContent);

  const rejSelf = await hub.execMcpTool(lc.reject_same_resident_consecutive_move.request, null, nowMs);
  assert.equal(rejSelf.result.isError, true);
  assert.deepEqual(rejSelf.result.structuredContent, lc.reject_same_resident_consecutive_move.response.result.structuredContent);

  const rejMode = await hub.execMcpTool(lc.reject_grant_in_draft_confirm_mode.request, null, nowMs);
  assert.equal(rejMode.result.isError, true);
  assert.deepEqual(rejMode.result.structuredContent, lc.reject_grant_in_draft_confirm_mode.response.result.structuredContent);

  const rfRes = await hub.execMcpTool(lc.r2_request_floor_request, null, nowMs);
  assert.deepEqual(rfRes.result.structuredContent, lc.r2_request_floor_response.result.structuredContent);

  const badRes = await hub.execMcpTool(lc.r2_commit_move_business_reject_request, null, nowMs);
  assert.equal(badRes.result.isError, true);
  assert.deepEqual(badRes.result.structuredContent, lc.r2_commit_move_business_reject_response.result.structuredContent);

  const cmRes = await hub.execMcpTool(
    lc.r2_commit_move_request,
    lc.r2_commit_move_response_ok.result.structuredContent.move_id,
    nowMs + 2000,
  );
  assert.deepEqual(cmRes.result.structuredContent, lc.r2_commit_move_response_ok.result.structuredContent);
  assert.equal(hub.settlementCount, 1);

  // 撤销 G1 后禁止改挂 G2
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
  baseHub.registerSession(vectors.full_lifecycle_transcript.r1_upgrade_reconnect.hub_session_grant_request.params, r1Pub);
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
  hubA.queueOccupied.delete("019c0001-0000-7000-8000-000000000001");
  hubA.activeFloors.set("019c0001-0000-7000-8000-000000000001", {
    holder: t2p.resident_id,
    floor: ba.status_response.result.structuredContent.topic_slot.active_floor,
  });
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
  hubC.activeFloors.set("019c0001-0000-7000-8000-000000000001", {
    holder: vectors.device_bind.token_response.resident_id,
    floor: bc.status_response.result.structuredContent.topic_slot.active_floor,
  });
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

  // 双城邦完整 JSON-RPC 帧全链回放（同一套函数分别注入城邦 A 与城邦 B 配置）
  async function replayCity(cfg: any) {
    assert.deepEqual(validateDomainFenceVerificationUri(cfg.verification_uri, cfg.hub_url), { ok: true });
    assert.deepEqual(validateDomainFenceWsEndpoint(cfg.ws_url, cfg.hub_url), { ok: true });
    assert.deepEqual(
      negotiatePlazaCapability(cfg.ws_initialize_request.params.clientCapabilities, cfg.ws_initialize_response.result.agentCapabilities),
      { ok: true, negotiatedVersion: 1, httpMcp: true },
    );
    const g1 = cfg.r1_session_grant_request.params;
    const g2 = cfg.r2_session_grant_request.params;
    assert.deepEqual(validateSessionGrant(g1, cfg.city_origin, cfg.r1_resident_id, 1, cfg.hub_url), { ok: true });
    assert.deepEqual(validateSessionGrant(g2, cfg.city_origin, cfg.r2_resident_id, 1, cfg.hub_url), { ok: true });
    const h = new MockPlazaHub(cfg.city_origin);
    h.registerSession(g1, r1Pub);
    h.registerSession(g2, r2Pub);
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
