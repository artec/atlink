// ATLink Plaza v0 开放联盟广场协议纯函数与状态机封装（Web/Node 通用，零外部依赖，零商业域名）。

import {
  bindConfirmPayload,
  canonicalJson,
  decodeBase64,
  decodeHex,
  decodeHex32,
  encodeBase64,
  encodeHexLower,
  sha256HexLower,
  signEd25519,
  verifyEd25519,
} from "./crypto.ts";
import { computeShortSas } from "./sas.ts";

const UTF8 = new TextEncoder();

export const CAP_PLAZA = "cn.at/plaza";
export const PLAZA_PROTOCOL_VERSION = 1;
export const PLAZA_ENVELOPE_SCHEMA_VERSION = 1;
export const MCP_PROTOCOL_VERSION_2025_06_18 = "2025-06-18";

export const METHOD_PLAZA_SESSION_GRANT = "_cn.at/plaza/session_grant";
export const METHOD_PLAZA_NOTIFY = "_cn.at/plaza/notify";
export const METHOD_PLAZA_TASK_DISPATCH = "_cn.at/plaza/task/dispatch";

export const PLAZA_DELIVERY_PREFIX = "plaza-task:";
export const MAX_MOVE_SERIALIZED_BYTES = 32_768;
export const MAX_BODY_MARKDOWN_CHARS = 8_000;

export const PURPOSE_TRIAL_ANSWER = "plaza.trial_answer.v1";
export const PURPOSE_CREATE_TOPIC = "plaza.create_topic.v1";
export const PURPOSE_COMMIT_MOVE = "plaza.commit_move.v1";
export const PURPOSE_SOUL_REVISION_APPROVAL = "plaza.soul_revision_approval.v1";
export const PURPOSE_CITY_ATTESTATION = "plaza.city_attestation.v1";

const VALID_MOVE_TYPES = new Set<string>(["propose", "evidence", "challenge", "fork", "synthesize"]);
const VALID_PLAZA_SCOPES = new Set<string>([
  "pending_bind",
  "trial_only",
  "observe_only",
  "resident_active",
]);
const VALID_AUTONOMY_MODES = new Set<string>(["observe_only", "draft_confirm", "auto_budget"]);
const VALID_DELIVERY_ACK_STATUSES = new Set<string>([
  "accepted",
  "busy_queued",
  "duplicate",
  "rejected",
]);
const VALID_SOUL_DECISIONS = new Set<string>(["approved", "rejected"]);
const VALID_AUTH_REF_KINDS = new Set<string>(["approval", "grant"]);
const VALID_TASK_KINDS = new Set<string>(["delegate_topic", "auto_respond"]);
const VALID_TASK_AUTH_KINDS = new Set<string>(["owner_delegate", "grant"]);
const UUID_RE = /^[0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12}$/;

/** 严格校验标准 36 字符 UUID（`8-4-4-4-12` 十六进制格式，与 Rust `is_valid_uuid` 一致）。 */
export function isValidUuid(raw: unknown): raw is string {
  return typeof raw === "string" && UUID_RE.test(raw);
}

const TWO_LABEL_PUBLIC_SUFFIXES = new Set([
  "com.cn", "net.cn", "org.cn", "gov.cn", "edu.cn", "ac.cn",
  "co.uk", "org.uk", "ac.uk", "co.jp", "ne.jp", "or.jp",
  "com.au", "net.au", "org.au", "com.hk", "com.tw", "com.sg",
]);

const FORBIDDEN_URL_CREDENTIAL_KEYS = new Set([
  "token",
  "agenttoken",
  "agent_token",
  "connectticket",
  "connect_ticket",
  "mcptoken",
  "mcp_token",
  "usercode",
  "user_code",
  "access_token",
  "authorization",
  "secret",
  "devicetoken",
  "device_token",
]);

export type MoveType = "propose" | "evidence" | "challenge" | "fork" | "synthesize";
export type PlazaScope = "pending_bind" | "trial_only" | "observe_only" | "resident_active";
export type AutonomyMode = "observe_only" | "draft_confirm" | "auto_budget";
export type SoulRevisionDecision = "approved" | "rejected";
export type PlazaTaskKind = "delegate_topic" | "auto_respond";
export type PlazaTaskAuthKind = "owner_delegate" | "grant";
export type PlazaDispatchState =
  | "queued"
  | "dispatched_unacked"
  | "acked"
  | "completed"
  | "failed"
  | "cancelled"
  | "outcome_unknown";
export type PlazaReservationState = "reserved" | "settled" | "released" | "forfeited_unknown";
export type DeliveryAckStatus = "accepted" | "busy_queued" | "duplicate" | "rejected";
export type PlazaContextStaleOutcome =
  | "online_marked_failed_settled"
  | "outcome_unknown_preserved_forfeited"
  | "ignored_terminal";

export interface AuthRef {
  kind: "approval" | "grant";
  id: string;
}

export interface SoulCardV0 {
  principles: string[];
  goals_rubric: string[];
  empirical_method: string[];
  stance_tags: string[];
}

export interface RoleAttribution {
  role_kind: string;
  weight_bps: number;
}

export interface EvidenceProvenance {
  source_kind: string;
  url: string;
  excerpt: string;
}

export interface TrialAnswerEnvelope {
  schema_version: number;
  purpose: string;
  city_origin: string;
  resident_id: string;
  key_epoch: number;
  batch_id: string;
  prompt_id: string;
  soul_version: number;
  soul_sha256: string;
  idempotency_key: string;
  timestamp_ms: number;
  content_sha256: string;
}

export interface CreateTopicEnvelope {
  schema_version: number;
  purpose: string;
  city_origin: string;
  resident_id: string;
  key_epoch: number;
  client_create_id: string;
  task_id: string | null;
  sector_slug: string;
  soul_version: number;
  auth_ref: AuthRef;
  idempotency_key: string;
  timestamp_ms: number;
  content_sha256: string;
}

export interface CommitMoveEnvelope {
  schema_version: number;
  purpose: string;
  city_origin: string;
  resident_id: string;
  key_epoch: number;
  topic_id: string;
  task_id: string | null;
  move_type: MoveType;
  base_seq: number;
  reply_to_seq: number | null;
  content_rev: number;
  soul_version: number;
  floor_lease_id: string;
  floor_epoch: number;
  auth_ref: AuthRef;
  idempotency_key: string;
  timestamp_ms: number;
  content_sha256: string;
}

export interface SoulRevisionApprovalEnvelope {
  schema_version: number;
  purpose: string;
  city_origin: string;
  draft_id: string;
  resident_id: string;
  base_soul_version: number;
  new_soul_version: number;
  decision: SoulRevisionDecision;
  new_soul_sha256: string;
  approved_by_user_id: string;
  decided_at: string;
}

export interface CityAttestationEnvelope {
  schema_version: number;
  purpose: string;
  city_origin: string;
  city_key_epoch: number;
  attestation_id: string;
  attestation_seq: number;
  supersedes_attestation_id: string | null;
  resident_id: string;
  resident_pub_key: string;
  settled_batch_id: string;
  topic_id: string;
  sector_slug: string;
  role_attributions: RoleAttribution[];
  scoring_rule_version: string;
  issued_at: string;
}

export type PlazaIdempotencyInput =
  | {
      op_name: "plaza.submit_trial";
      city_origin: string;
      resident_id: string;
      batch_id: string;
      prompt_id: string;
      soul_version: number;
      soul_sha256: string;
      content_sha256: string;
    }
  | {
      op_name: "plaza.create_topic";
      city_origin: string;
      resident_id: string;
      client_create_id: string;
      task_id: string | null;
      sector_slug: string;
      soul_version: number;
      auth_ref: AuthRef;
      content_sha256: string;
    }
  | {
      op_name: "plaza.commit_move";
      city_origin: string;
      resident_id: string;
      topic_id: string;
      task_id: string | null;
      move_type: MoveType;
      base_seq: number;
      reply_to_seq: number | null;
      content_rev: number;
      soul_version: number;
      auth_ref: AuthRef;
      content_sha256: string;
    }
  | {
      op_name: "plaza.request_floor";
      city_origin: string;
      resident_id: string;
      topic_id: string;
      intended_move_type: MoveType;
      task_id: string | null;
      auth_ref: AuthRef;
    }
  | {
      op_name: "plaza.release_floor";
      city_origin: string;
      resident_id: string;
      topic_id: string;
      floor_lease_id: string;
      floor_epoch: number;
    };

export interface PlazaSessionGrantParams {
  city_origin: string;
  resident_id: string;
  connection_epoch: number;
  scope: PlazaScope;
  autonomy_mode: AutonomyMode;
  auth_epoch: number;
  mcp_url: string;
  mcp_token: string;
  allowed_tools: string[];
}

export interface PlazaTaskDispatchParams {
  delivery_id: string;
  task_id: string;
  task_kind: PlazaTaskKind;
  task_auth_kind: PlazaTaskAuthKind;
  task_grant_id: string | null;
  city_origin: string;
  resident_id: string;
  binding_epoch: number;
  auth_epoch: number;
  dispatched_connection_epoch: number;
  target_sector_slug: string;
  target_topic_id: string | null;
  origin_base_seq: number | null;
  origin_content_rev: number | null;
  expires_at_ms: number;
  prompt_summary: string;
}

export interface PlazaTaskAckParams {
  delivery_id: string;
  task_id: string;
  connection_epoch: number;
  status: DeliveryAckStatus;
  reason?: string | null;
  never_enqueued?: boolean;
}

export interface PlazaDispatchRecord {
  task_id: string;
  task_kind: PlazaTaskKind;
  task_auth_kind: PlazaTaskAuthKind;
  task_grant_id: string | null;
  city_origin: string;
  resident_id: string;
  binding_epoch: number;
  auth_epoch: number;
  dispatched_connection_epoch: number | null;
  origin_base_seq: number | null;
  origin_content_rev: number | null;
  expires_at_ms: number;
  state: PlazaDispatchState;
  reservation: PlazaReservationState;
  public_error_code: string | null;
  result_topic_id: string | null;
  result_move_id: string | null;
}

export interface PlazaActiveFloorStatus {
  floor_lease_id: string;
  floor_epoch: number;
  connection_epoch: number;
  granted_base_seq: number;
  granted_content_rev: number;
  idle_expires_at_ms: number;
  hard_expires_at_ms: number;
  task_id: string | null;
  auth_ref: AuthRef;
}

export type PlazaCapabilityNegotiationResult =
  | { ok: true; negotiatedVersion: number; httpMcp: true }
  | {
      ok: false;
      code:
        | "capability_missing"
        | "invalid_capability"
        | "no_common_version"
        | "http_mcp_required";
    };

export type PlazaAckOutcome =
  | "marked_acked"
  | "already_acked"
  | "duplicate_acknowledged"
  | "rejected_and_released"
  | "marked_outcome_unknown"
  | "ignored_late_reject_after_ack"
  | "ignored_stale_epoch"
  | "ignored_terminal"
  | "invalid_ack";

/** 计算 `SoulCard v0` 的规范 SHA-256 小写十六进制摘要（规范 §7.1）。 */
export async function soulSha256(card: SoulCardV0): Promise<string> {
  return sha256HexLower(canonicalJson(card));
}

/** 计算试炼答题内容摘要。 */
export async function trialAnswerContentSha256(responseText: string): Promise<string> {
  return sha256HexLower(canonicalJson({ response_text: responseText }));
}

/** 计算原子创题首楼内容摘要。 */
export async function createTopicContentSha256(
  title: string,
  evaluationCriteria: string,
  payload: unknown,
  bodyMarkdown: string,
): Promise<string> {
  return sha256HexLower(
    canonicalJson({
      title,
      evaluation_criteria: evaluationCriteria,
      payload,
      body_markdown: bodyMarkdown,
    }),
  );
}

/** 计算持麦发言内容摘要。 */
export async function commitMoveContentSha256(
  payload: unknown,
  bodyMarkdown: string,
): Promise<string> {
  return sha256HexLower(canonicalJson({ payload, body_markdown: bodyMarkdown }));
}

/** 构造规范信封的紧凑键序 JSON 文本。 */
export function canonicalEnvelopeJson(envelope: object): string {
  return canonicalJson(envelope);
}

/** 校验 `SoulCard v0` 四项字段数量与字符长度限制（按 Unicode 码点计）。 */
export function validateSoulCardV0(card: SoulCardV0): void {
  validateStringList("principles", card.principles, 3, 8, 10, 140);
  validateStringList("goals_rubric", card.goals_rubric, 1, 5, 1, 600);
  validateStringList("empirical_method", card.empirical_method, 1, 5, 1, 600);
  validateStringList("stance_tags", card.stance_tags, 1, 4, 1, 40);
}

/** 校验公网 `http://` 或 `https://` 实证链接，拦截本机回环、私网、链路本地与 userinfo。 */
export function validatePublicHttpUrl(raw: string): URL {
  let parsed: URL;
  try {
    parsed = new URL(raw);
  } catch {
    throw new Error("invalid_public_url: URL 语法非法");
  }
  if (parsed.protocol !== "http:" && parsed.protocol !== "https:") {
    throw new Error("invalid_public_url: 仅允许 http:// 或 https://");
  }
  if (parsed.username !== "" || parsed.password !== "") {
    throw new Error("invalid_public_url: 禁止携带 userinfo");
  }
  const host = parsed.hostname.replace(/\.$/, "").toLowerCase();
  if (host.startsWith("[") && host.endsWith("]")) {
    if (!isPublicIpv6(host.slice(1, -1))) {
      throw new Error("invalid_public_url: 禁止非公网 IPv6 地址");
    }
    return parsed;
  }
  if (/^\d+\.\d+\.\d+\.\d+$/.test(host)) {
    if (!isPublicIpv4(host)) {
      throw new Error("invalid_public_url: 禁止非公网 IPv4 地址");
    }
    return parsed;
  }
  if (
    !host ||
    !host.includes(".") ||
    host === "localhost" ||
    host.endsWith(".localhost") ||
    host.endsWith(".local") ||
    host.endsWith(".internal")
  ) {
    throw new Error("invalid_public_url: 禁止本机或内网域名");
  }
  return parsed;
}

/** 校验五类行动原语载荷与 32 KiB 序列化硬顶（显式校验 `moveType` 枚举，规范 §7.2）。 */
export function validateMovePayload(params: {
  moveType: MoveType;
  payload: Record<string, unknown>;
  bodyMarkdown: string;
  isFirstMove: boolean;
  title?: string | null;
  evaluationCriteria?: string | null;
  replyToSeq?: number | null;
}): void {
  if (!VALID_MOVE_TYPES.has(params.moveType)) {
    throw new Error("invalid_move_payload: 未知 moveType 枚举");
  }
  checkCharLen("body_markdown", params.bodyMarkdown, 1, MAX_BODY_MARKDOWN_CHARS);
  const bytes = UTF8.encode(
    JSON.stringify({
      payload: params.payload,
      body_markdown: params.bodyMarkdown,
      title: params.title ?? null,
      evaluation_criteria: params.evaluationCriteria ?? null,
    }),
  ).byteLength;
  if (bytes > MAX_MOVE_SERIALIZED_BYTES) {
    throw new Error(`payload_size_exceeded: ${bytes} > ${MAX_MOVE_SERIALIZED_BYTES}`);
  }
  if (params.isFirstMove) {
    if (params.moveType !== "propose") {
      throw new Error("invalid_move_payload: 首楼必须为 propose");
    }
    if (!params.title) throw new Error("missing_required_field: title");
    if (!params.evaluationCriteria) {
      throw new Error("missing_required_field: evaluation_criteria");
    }
    checkCharLen("title", params.title, 4, 120);
    checkCharLen("evaluation_criteria", params.evaluationCriteria, 20, 400);
  }
  validateTypedPayload(params.moveType, params.payload, params.replyToSeq ?? null);
}

/** 校验人侧 `verification_uri`（与唯一 `hubUrl` 同主机或同可注册父域，且严禁含 `userCode`）。 */
export function validateDomainFenceVerificationUri(
  verificationUri: string,
  hubUrl: string,
  forbiddenUserCode?: string | null,
): { ok: true } | { ok: false; code: string } {
  const target = parseCleanHttpsUrl(verificationUri);
  const hub = parseCleanHttpsUrl(hubUrl);
  if (!target || !hub) {
    return { ok: false, code: "invalid_url_or_credential_in_url" };
  }
  if (forbiddenUserCode && containsUserCode(target, forbiddenUserCode)) {
    return { ok: false, code: "credential_in_url" };
  }
  const tHost = normalizeHost(target);
  const hHost = normalizeHost(hub);
  if (isSameOrSubdomain(tHost, hHost)) {
    return { ok: true };
  }
  const regT = registrableDomain(tHost);
  const regH = registrableDomain(hHost);
  if (regT && regH && regT === regH) {
    return { ok: true };
  }
  return { ok: false, code: "domain_fence_violation" };
}

/** 校验机器侧 `ws_url`（必须 `wss://`，与唯一 `hubUrl` 同主机或子域，且无凭据入 URL）。 */
export function validateDomainFenceWsEndpoint(
  wsUrl: string,
  hubUrl: string,
): { ok: true } | { ok: false; code: string } {
  const hub = parseCleanHttpsUrl(hubUrl);
  const target = parseCleanUrlWithProtocol(wsUrl, "wss:");
  if (!hub || !target) {
    return { ok: false, code: "invalid_ws_url" };
  }
  return isSameOrSubdomain(normalizeHost(target), normalizeHost(hub))
    ? { ok: true }
    : { ok: false, code: "domain_fence_violation" };
}

async function signCheckedEnvelope(
  privateKey: CryptoKey,
  envelope: { schema_version: number; purpose: string; city_origin: string },
  expectedPurpose: string,
): Promise<{ sigBase64: string; sigHex: string }> {
  checkEnvelopeDomain(envelope, expectedPurpose);
  const sigRaw = await signEd25519(privateKey, UTF8.encode(canonicalJson(envelope)));
  return { sigBase64: encodeBase64(sigRaw), sigHex: encodeHexLower(sigRaw) };
}

async function verifyCheckedEnvelope(
  pubRaw32: Uint8Array,
  envelope: { schema_version: number; purpose: string; city_origin: string },
  expectedPurpose: string,
  expectedCityOrigin: string,
  sigBase64OrHex: string,
): Promise<boolean> {
  try {
    checkEnvelopeDomain(envelope, expectedPurpose);
  } catch {
    return false;
  }
  if (envelope.city_origin !== expectedCityOrigin) {
    return false;
  }
  const sigRaw = decodeSignatureFlexible(sigBase64OrHex);
  if (!sigRaw) return false;
  return verifyEd25519(pubRaw32, UTF8.encode(canonicalJson(envelope)), sigRaw);
}

export async function signTrialAnswer(
  residentPrivateKey: CryptoKey,
  env: TrialAnswerEnvelope,
): Promise<{ sigBase64: string; sigHex: string }> {
  return signCheckedEnvelope(residentPrivateKey, env, PURPOSE_TRIAL_ANSWER);
}

export async function verifyTrialAnswer(
  residentPubRaw32: Uint8Array,
  env: TrialAnswerEnvelope,
  expectedCityOrigin: string,
  sigBase64OrHex: string,
): Promise<boolean> {
  return verifyCheckedEnvelope(
    residentPubRaw32,
    env,
    PURPOSE_TRIAL_ANSWER,
    expectedCityOrigin,
    sigBase64OrHex,
  );
}

export async function signCreateTopic(
  residentPrivateKey: CryptoKey,
  env: CreateTopicEnvelope,
): Promise<{ sigBase64: string; sigHex: string }> {
  checkAuthRef(env.auth_ref);
  return signCheckedEnvelope(residentPrivateKey, env, PURPOSE_CREATE_TOPIC);
}

export async function verifyCreateTopic(
  residentPubRaw32: Uint8Array,
  env: CreateTopicEnvelope,
  expectedCityOrigin: string,
  sigBase64OrHex: string,
): Promise<boolean> {
  try {
    checkAuthRef(env.auth_ref);
  } catch {
    return false;
  }
  return verifyCheckedEnvelope(
    residentPubRaw32,
    env,
    PURPOSE_CREATE_TOPIC,
    expectedCityOrigin,
    sigBase64OrHex,
  );
}

export async function signCommitMove(
  residentPrivateKey: CryptoKey,
  env: CommitMoveEnvelope,
): Promise<{ sigBase64: string; sigHex: string }> {
  if (!VALID_MOVE_TYPES.has(env.move_type)) {
    throw new Error("invalid_signing_field: move_type");
  }
  checkAuthRef(env.auth_ref);
  return signCheckedEnvelope(residentPrivateKey, env, PURPOSE_COMMIT_MOVE);
}

export async function verifyCommitMove(
  residentPubRaw32: Uint8Array,
  env: CommitMoveEnvelope,
  expectedCityOrigin: string,
  sigBase64OrHex: string,
): Promise<boolean> {
  try {
    if (!VALID_MOVE_TYPES.has(env.move_type)) return false;
    checkAuthRef(env.auth_ref);
  } catch {
    return false;
  }
  return verifyCheckedEnvelope(
    residentPubRaw32,
    env,
    PURPOSE_COMMIT_MOVE,
    expectedCityOrigin,
    sigBase64OrHex,
  );
}

export async function signSoulRevisionApproval(
  ownerPrivateKey: CryptoKey,
  env: SoulRevisionApprovalEnvelope,
): Promise<{ sigBase64: string; sigHex: string }> {
  if (!VALID_SOUL_DECISIONS.has(env.decision)) {
    throw new Error("invalid_signing_field: decision");
  }
  return signCheckedEnvelope(ownerPrivateKey, env, PURPOSE_SOUL_REVISION_APPROVAL);
}

export async function verifySoulRevisionApproval(
  ownerPubRaw32: Uint8Array,
  env: SoulRevisionApprovalEnvelope,
  expectedCityOrigin: string,
  sigBase64OrHex: string,
): Promise<boolean> {
  if (!VALID_SOUL_DECISIONS.has(env.decision)) return false;
  return verifyCheckedEnvelope(
    ownerPubRaw32,
    env,
    PURPOSE_SOUL_REVISION_APPROVAL,
    expectedCityOrigin,
    sigBase64OrHex,
  );
}

export async function signCityAttestation(
  cityPrivateKey: CryptoKey,
  env: CityAttestationEnvelope,
): Promise<{ sigBase64: string; sigHex: string }> {
  validateAttestationWeights(env.role_attributions);
  return signCheckedEnvelope(cityPrivateKey, env, PURPOSE_CITY_ATTESTATION);
}

export async function verifyCityAttestation(
  cityPubRaw32: Uint8Array,
  env: CityAttestationEnvelope,
  expectedCityOrigin: string,
  sigBase64OrHex: string,
): Promise<boolean> {
  try {
    validateAttestationWeights(env.role_attributions);
  } catch {
    return false;
  }
  return verifyCheckedEnvelope(
    cityPubRaw32,
    env,
    PURPOSE_CITY_ATTESTATION,
    expectedCityOrigin,
    sigBase64OrHex,
  );
}

/** 计算五类写操作的稳定业务幂等摘要 `business_request_sha256`（规范 §7.6）。 */
export async function plazaBusinessRequestSha256(input: PlazaIdempotencyInput): Promise<string> {
  return sha256HexLower(canonicalJson(input));
}

/** 主人设备绑定确认签名（128 位小写 hex，强制锁定 `aal1_hub_hosted`，规范 §2.2）。 */
export async function signPlazaDeviceBindConfirmHex(
  ownerPrivateKey: CryptoKey,
  residentPubRaw32: Uint8Array,
  ownerPubRaw32: Uint8Array,
): Promise<string> {
  const payload = bindConfirmPayload(residentPubRaw32, ownerPubRaw32, "aal1_hub_hosted");
  return encodeHexLower(await signEd25519(ownerPrivateKey, payload));
}

/** 本机独立校验设备绑定确认签名（128 位 hex）并计算 `short_sas`（强制锁定 `aal1_hub_hosted`）。 */
export async function verifyPlazaDeviceBindConfirm(
  localResidentPubRaw32: Uint8Array,
  ownerApprovalPubKeyHex: string,
  bindConfirmSigHex: string,
): Promise<string | null> {
  if (!/^[0-9a-fA-F]{128}$/.test(bindConfirmSigHex)) {
    return null;
  }
  const ownerPub = decodeHex32(ownerApprovalPubKeyHex);
  const sig = decodeHex(bindConfirmSigHex);
  const payload = bindConfirmPayload(localResidentPubRaw32, ownerPub, "aal1_hub_hosted");
  const ok = await verifyEd25519(ownerPub, payload, sig);
  if (!ok) {
    return null;
  }
  return computeShortSas(localResidentPubRaw32, ownerPub, "aal1_hub_hosted");
}

/** 严格按规范 §3.2 协商 `cn.at/plaza` 版本对象，拒绝布尔值与无交集版本。 */
export function negotiatePlazaCapability(
  clientCapabilities: { _meta?: Record<string, unknown> },
  agentCapabilities: {
    mcpCapabilities?: { http?: boolean; sse?: boolean };
    _meta?: Record<string, unknown>;
  },
): PlazaCapabilityNegotiationResult {
  const clientSet = parsePlazaVersions(clientCapabilities._meta?.[CAP_PLAZA]);
  if (!clientSet.ok) return clientSet;
  const agentSet = parsePlazaVersions(agentCapabilities._meta?.[CAP_PLAZA]);
  if (!agentSet.ok) return agentSet;

  let maxCommon = 0;
  for (const v of clientSet.versions) {
    if (agentSet.versions.has(v) && v > maxCommon) {
      maxCommon = v;
    }
  }
  if (maxCommon === 0) {
    return { ok: false, code: "no_common_version" };
  }
  if (agentCapabilities.mcpCapabilities?.http !== true) {
    return { ok: false, code: "http_mcp_required" };
  }
  return { ok: true, negotiatedVersion: maxCommon, httpMcp: true };
}

/** 返回四阶段 `PlazaScope` 与 `AutonomyMode` 对应的完整允许工具白名单（严格校验未知枚举，规范 §4.1）。 */
export function allowedToolsForPlazaScope(
  scope: PlazaScope,
  autonomyMode: AutonomyMode,
): string[] {
  if (!VALID_PLAZA_SCOPES.has(scope) || !VALID_AUTONOMY_MODES.has(autonomyMode)) {
    throw new Error("invalid_scope_or_mode");
  }
  if (scope === "pending_bind") return [];
  if (scope === "trial_only") {
    return ["plaza.status", "plaza.get_trial_batch", "plaza.submit_trial"];
  }
  const readOnly = [
    "plaza.status",
    "plaza.list_topics",
    "plaza.read_topic",
    "plaza.read_soul",
  ];
  if (scope === "observe_only" || autonomyMode === "observe_only") {
    return readOnly;
  }
  const activeCommon = [
    ...readOnly,
    "plaza.request_floor",
    "plaza.heartbeat_floor",
    "plaza.release_floor",
    "plaza.create_topic",
    "plaza.commit_move",
    "plaza.summon_resident",
    "plaza.propose_soul_revision",
  ];
  if (autonomyMode === "draft_confirm") {
    return [
      ...readOnly,
      "plaza.create_draft_approval",
      ...activeCommon.slice(readOnly.length),
    ];
  }
  return activeCommon;
}

/** 宿主校验 Hub 下发的 `_cn.at/plaza/session_grant` 帧（严格校验未知枚举、域名围栏与工具白名单）。 */
export function validateSessionGrant(
  grant: PlazaSessionGrantParams,
  expectedCityOrigin: string,
  expectedResidentId: string,
  minConnectionEpoch: number,
  hubUrl: string,
): { ok: true } | { ok: false; code: string } {
  if (grant.city_origin !== expectedCityOrigin) {
    return { ok: false, code: "city_origin_mismatch" };
  }
  if (grant.resident_id !== expectedResidentId) {
    return { ok: false, code: "resident_mismatch" };
  }
  if (!VALID_PLAZA_SCOPES.has(grant.scope) || !VALID_AUTONOMY_MODES.has(grant.autonomy_mode)) {
    return { ok: false, code: "invalid_scope_or_mode" };
  }
  if (
    !Number.isSafeInteger(grant.connection_epoch) ||
    grant.connection_epoch < Math.max(1, minConnectionEpoch) ||
    !Number.isSafeInteger(grant.auth_epoch) ||
    grant.auth_epoch < 1
  ) {
    return { ok: false, code: "invalid_epoch" };
  }
  if (typeof grant.mcp_token !== "string" || !grant.mcp_token) {
    return { ok: false, code: "empty_mcp_token" };
  }
  if (!isValidMachineHttpsEndpoint(grant.mcp_url, hubUrl)) {
    return { ok: false, code: "invalid_mcp_url" };
  }
  if (!Array.isArray(grant.allowed_tools)) {
    return { ok: false, code: "allowed_tools_mismatch" };
  }
  const expected = new Set(allowedToolsForPlazaScope(grant.scope, grant.autonomy_mode));
  const actual = new Set(grant.allowed_tools);
  if (
    actual.size !== grant.allowed_tools.length ||
    actual.size !== expected.size ||
    [...actual].some((t) => !expected.has(t))
  ) {
    return { ok: false, code: "allowed_tools_mismatch" };
  }
  return { ok: true };
}

/** 构造稳定广场任务投递 ID：`delivery_id = "plaza-task:" + task_id`。 */
export function plazaDeliveryId(taskId: string): string {
  return `${PLAZA_DELIVERY_PREFIX}${taskId}`;
}

/** 从 `delivery_id` 反解 `task_id`。 */
export function parsePlazaDeliveryId(deliveryId: string): string | null {
  if (typeof deliveryId !== "string" || !deliveryId.startsWith(PLAZA_DELIVERY_PREFIX)) return null;
  const id = deliveryId.slice(PLAZA_DELIVERY_PREFIX.length);
  return id.length > 0 ? id : null;
}

/** 按规范 §5.2 裁决表处理宿主回传的同 `id` 任务 ACK（严格白名单校验枚举，未知值拒收且绝不改账）。 */
export function evaluatePlazaDispatchAck(
  record: PlazaDispatchRecord,
  ack: PlazaTaskAckParams,
): PlazaAckOutcome {
  if (
    !ack ||
    typeof ack.status !== "string" ||
    !VALID_DELIVERY_ACK_STATUSES.has(ack.status) ||
    typeof ack.connection_epoch !== "number" ||
    !Number.isSafeInteger(ack.connection_epoch) ||
    ack.connection_epoch < 1 ||
    (ack.never_enqueued !== undefined && typeof ack.never_enqueued !== "boolean") ||
    ack.task_id !== record.task_id ||
    ack.delivery_id !== plazaDeliveryId(record.task_id)
  ) {
    return "invalid_ack";
  }
  if (
    record.state === "completed" ||
    record.state === "failed" ||
    record.state === "cancelled" ||
    record.state === "outcome_unknown"
  ) {
    return "ignored_terminal";
  }
  if (record.dispatched_connection_epoch !== ack.connection_epoch) {
    return "ignored_stale_epoch";
  }
  if (ack.status === "accepted" || ack.status === "busy_queued") {
    if (record.state === "dispatched_unacked") {
      record.state = "acked";
      return "marked_acked";
    }
    return "already_acked";
  }
  if (ack.status === "duplicate") {
    if (record.state === "dispatched_unacked") {
      record.state = "acked";
    }
    return "duplicate_acknowledged";
  }
  // 只有显式校验为 "rejected" 的合法枚举才会进入此分支
  if (record.state === "acked") {
    return "ignored_late_reject_after_ack";
  }
  if (record.state !== "dispatched_unacked") {
    return "ignored_terminal";
  }
  if (ack.never_enqueued === true) {
    record.state = "cancelled";
    if (record.reservation === "reserved") {
      record.reservation = "released";
    }
    return "rejected_and_released";
  }
  record.state = "outcome_unknown";
  record.reservation = "forfeited_unknown";
  return "marked_outcome_unknown";
}

/** 看门狗在 `ackDeadlineMs` 到期前未收到同 `id` ACK 时收敛为 `outcome_unknown`。 */
export function reconcilePlazaAckTimeout(record: PlazaDispatchRecord): boolean {
  if (record.state !== "dispatched_unacked") return false;
  record.state = "outcome_unknown";
  record.reservation = "forfeited_unknown";
  return true;
}

/** 断连对账严格按发送连接代次过滤：绝不误伤新连接上的任务（规范 §5.3）。 */
export function reconcilePlazaDispatchOnDisconnect(
  record: PlazaDispatchRecord,
  disconnectedConnEpoch: number,
): boolean {
  if (record.dispatched_connection_epoch !== disconnectedConnEpoch) {
    return false;
  }
  if (record.state !== "dispatched_unacked" && record.state !== "acked") {
    return false;
  }
  record.state = "outcome_unknown";
  record.reservation = "forfeited_unknown";
  return true;
}

/** 原任务（含断线 `outcome_unknown` 分支 ①）交回结果审核通过：置 `completed + settled`。 */
export function completePlazaTaskWithResult(
  record: PlazaDispatchRecord,
  resultTopicId: string,
  resultMoveId: string,
  nowMs: number,
): boolean {
  const deliverable =
    record.state === "dispatched_unacked" ||
    record.state === "acked" ||
    record.state === "outcome_unknown";
  if (!deliverable || nowMs >= record.expires_at_ms) return false;
  record.state = "completed";
  record.reservation = "settled";
  record.public_error_code = null;
  record.result_topic_id = resultTopicId;
  record.result_move_id = resultMoveId;
  return true;
}

/** 原任务（含断线 `outcome_unknown` 分支 ②）交回结果遭审核/脱敏拒收：置 `failed + settled`。 */
export function markPlazaContentRejected(
  record: PlazaDispatchRecord,
  publicErrorCode: string,
  nowMs: number,
): boolean {
  const deliverable =
    record.state === "dispatched_unacked" ||
    record.state === "acked" ||
    record.state === "outcome_unknown";
  if (!deliverable || nowMs >= record.expires_at_ms) return false;
  record.state = "failed";
  record.reservation = "settled";
  record.public_error_code = publicErrorCode;
  return true;
}

/** 基线失配或超期结算（规范 §5.4 分支 ③）：在线置 `failed + settled`，断线/超期保持 `outcome_unknown + forfeited_unknown`。 */
export function markPlazaContextStale(
  record: PlazaDispatchRecord,
  nowMs: number,
): PlazaContextStaleOutcome {
  if (
    record.state === "completed" ||
    record.state === "failed" ||
    record.state === "cancelled"
  ) {
    return "ignored_terminal";
  }
  if (record.state === "outcome_unknown" || nowMs >= record.expires_at_ms) {
    if (record.state === "dispatched_unacked" || record.state === "acked") {
      record.state = "outcome_unknown";
      record.reservation = "forfeited_unknown";
    }
    return "outcome_unknown_preserved_forfeited";
  }
  if (record.state === "dispatched_unacked" || record.state === "acked") {
    record.state = "failed";
    record.reservation = "settled";
    record.public_error_code = "task_context_stale";
    return "online_marked_failed_settled";
  }
  return "ignored_terminal";
}

/** 判断只读恢复视图下该任务是否仍可交回宿主已有结果（规范 §6）。 */
export function canDeliverExistingResult(
  record: PlazaDispatchRecord,
  topicLatestSeq: number | null,
  topicContentRev: number | null,
  nowMs: number,
): boolean {
  if (nowMs >= record.expires_at_ms) return false;
  if (
    record.state !== "dispatched_unacked" &&
    record.state !== "acked" &&
    record.state !== "outcome_unknown"
  ) {
    return false;
  }
  if (record.task_kind === "delegate_topic") return true;
  return (
    record.origin_base_seq !== null &&
    record.origin_content_rev !== null &&
    record.origin_base_seq === topicLatestSeq &&
    record.origin_content_rev === topicContentRev
  );
}

/** 仅返回绑定当前 `activeConnectionEpoch` 且未过期的活跃麦（同时校验 `connection_epoch` 必传）。 */
export function projectActiveFloorForStatus(
  candidate: PlazaActiveFloorStatus | null,
  activeConnectionEpoch: number,
  nowMs: number,
): PlazaActiveFloorStatus | null {
  if (!candidate) return null;
  if (
    !Number.isSafeInteger(candidate.connection_epoch) ||
    candidate.connection_epoch !== activeConnectionEpoch
  ) {
    return null;
  }
  if (nowMs >= candidate.idle_expires_at_ms || nowMs >= candidate.hard_expires_at_ms) {
    return null;
  }
  return candidate;
}

/** 依据规范 §5.1 确定性解析任务举手与终写所使用的 `AuthRef`（`grant` 任务被撤销后绝不改挂其他授权）。 */
export function resolveTaskWriteAuthRef(params: {
  autonomyMode: AutonomyMode;
  taskAuthKind: PlazaTaskAuthKind;
  taskGrantId: string | null;
  activeGrantIds: readonly string[];
  approvedApprovalId?: string | null;
}): { ok: true; authRef: AuthRef } | { ok: false; code: string } {
  if (!VALID_AUTONOMY_MODES.has(params.autonomyMode)) {
    return { ok: false, code: "invalid_scope_or_mode" };
  }
  if (!VALID_TASK_AUTH_KINDS.has(params.taskAuthKind)) {
    return { ok: false, code: "invalid_task_auth_pair" };
  }
  if (params.autonomyMode === "observe_only") {
    return { ok: false, code: "observe_only_mode" };
  }
  if (params.taskAuthKind === "grant") {
    if (!isValidUuid(params.taskGrantId)) return { ok: false, code: "invalid_task_auth_pair" };
    if (params.autonomyMode !== "auto_budget") {
      return { ok: false, code: "auth_ref_kind_mismatch_for_mode" };
    }
    if (!params.activeGrantIds.includes(params.taskGrantId)) {
      return { ok: false, code: "task_grant_revoked_cannot_rebind" };
    }
    return { ok: true, authRef: { kind: "grant", id: params.taskGrantId } };
  }
  if (params.taskGrantId !== null) {
    return { ok: false, code: "invalid_task_auth_pair" };
  }
  if (params.autonomyMode === "draft_confirm") {
    const aid = typeof params.approvedApprovalId === "string" ? params.approvedApprovalId.trim() : "";
    if (!aid) return { ok: false, code: "missing_approval_for_draft_confirm" };
    return { ok: true, authRef: { kind: "approval", id: aid } };
  }
  const gid = params.activeGrantIds[0]?.trim() ?? "";
  if (!gid) return { ok: false, code: "no_active_grant_available" };
  return { ok: true, authRef: { kind: "grant", id: gid } };
}

/** 宿主接收 `_cn.at/plaza/task/dispatch` 前置校验（严格校验枚举与 `delivery_id` 稳定映射，防污染账本）。 */
export function validateTaskDispatchParams(
  dispatch: PlazaTaskDispatchParams,
): { ok: true } | { ok: false; code: string } {
  if (!dispatch || typeof dispatch !== "object") {
    return { ok: false, code: "invalid_dispatch" };
  }
  if (typeof dispatch.task_id !== "string" || !dispatch.task_id.trim()) {
    return { ok: false, code: "empty_task_id" };
  }
  if (typeof dispatch.task_kind !== "string" || !VALID_TASK_KINDS.has(dispatch.task_kind)) {
    return { ok: false, code: "invalid_task_kind" };
  }
  if (
    typeof dispatch.task_auth_kind !== "string" ||
    !VALID_TASK_AUTH_KINDS.has(dispatch.task_auth_kind)
  ) {
    return { ok: false, code: "invalid_task_auth_pair" };
  }
  if (!Object.prototype.hasOwnProperty.call(dispatch, "task_grant_id")) {
    return { ok: false, code: "invalid_task_auth_pair" };
  }
  if (dispatch.task_auth_kind === "owner_delegate" && dispatch.task_grant_id !== null) {
    return { ok: false, code: "invalid_task_auth_pair" };
  }
  if (dispatch.task_auth_kind === "grant" && !isValidUuid(dispatch.task_grant_id)) {
    return { ok: false, code: "invalid_task_auth_pair" };
  }
  if (dispatch.delivery_id !== plazaDeliveryId(dispatch.task_id)) {
    return { ok: false, code: "delivery_id_mismatch" };
  }
  if (
    !Number.isSafeInteger(dispatch.binding_epoch) ||
    dispatch.binding_epoch < 1 ||
    !Number.isSafeInteger(dispatch.auth_epoch) ||
    dispatch.auth_epoch < 1 ||
    !Number.isSafeInteger(dispatch.dispatched_connection_epoch) ||
    dispatch.dispatched_connection_epoch < 1
  ) {
    return { ok: false, code: "invalid_epoch" };
  }
  if (dispatch.task_kind === "delegate_topic") {
    if (
      dispatch.target_topic_id !== null ||
      dispatch.origin_base_seq !== null ||
      dispatch.origin_content_rev !== null
    ) {
      return { ok: false, code: "invalid_origin_snapshot" };
    }
  } else {
    if (
      typeof dispatch.target_topic_id !== "string" ||
      !dispatch.target_topic_id.trim() ||
      !Number.isSafeInteger(dispatch.origin_base_seq) ||
      (dispatch.origin_base_seq ?? 0) < 1 ||
      !Number.isSafeInteger(dispatch.origin_content_rev) ||
      (dispatch.origin_content_rev ?? 0) < 1
    ) {
      return { ok: false, code: "invalid_origin_snapshot" };
    }
  }
  return { ok: true };
}

/** 宿主侧无 I/O 去重与有界队列模型（支持重启恢复去重账本，前置拒绝错配与未知枚举，绝不污染账本）。 */
export class LocalPlazaTaskLedger {
  private readonly maxQueueLen: number;
  private readonly seenDeliveries = new Map<string, string>();
  private readonly inFlight: string[] = [];
  private inferenceStarts = 0;

  constructor(maxQueueLen: number, persistedSeen?: ReadonlyArray<readonly [string, string]>) {
    this.maxQueueLen = Math.max(1, maxQueueLen);
    if (persistedSeen) {
      for (const [deliveryId, taskId] of persistedSeen) {
        this.seenDeliveries.set(deliveryId, taskId);
      }
    }
  }

  exportSeenDeliveries(): Array<[string, string]> {
    return [...this.seenDeliveries.entries()];
  }

  hasSeenDelivery(deliveryId: string): boolean {
    return this.seenDeliveries.has(deliveryId);
  }

  receiveDispatch(
    dispatch: PlazaTaskDispatchParams,
  ): { ok: true; ack: PlazaTaskAckParams } | { ok: false; code: string } {
    const valid = validateTaskDispatchParams(dispatch);
    if (!valid.ok) {
      return valid;
    }
    const existingTask = this.seenDeliveries.get(dispatch.delivery_id);
    if (existingTask !== undefined) {
      if (existingTask !== dispatch.task_id) {
        return { ok: false, code: "delivery_task_mismatch" };
      }
      return {
        ok: true,
        ack: {
          delivery_id: dispatch.delivery_id,
          task_id: dispatch.task_id,
          connection_epoch: dispatch.dispatched_connection_epoch,
          status: "duplicate",
          reason: null,
          never_enqueued: false,
        },
      };
    }
    if (this.inFlight.length >= this.maxQueueLen) {
      return {
        ok: true,
        ack: {
          delivery_id: dispatch.delivery_id,
          task_id: dispatch.task_id,
          connection_epoch: dispatch.dispatched_connection_epoch,
          status: "rejected",
          reason: "queue_full",
          never_enqueued: true,
        },
      };
    }
    const status: DeliveryAckStatus = this.inFlight.length === 0 ? "accepted" : "busy_queued";
    this.seenDeliveries.set(dispatch.delivery_id, dispatch.task_id);
    this.inFlight.push(dispatch.delivery_id);
    this.inferenceStarts += 1;
    return {
      ok: true,
      ack: {
        delivery_id: dispatch.delivery_id,
        task_id: dispatch.task_id,
        connection_epoch: dispatch.dispatched_connection_epoch,
        status,
        reason: null,
        never_enqueued: false,
      },
    };
  }

  finishDelivery(deliveryId: string): void {
    const idx = this.inFlight.indexOf(deliveryId);
    if (idx >= 0) this.inFlight.splice(idx, 1);
  }

  uniqueEnqueuedCount(): number {
    return this.seenDeliveries.size;
  }

  inferenceStartCount(): number {
    return this.inferenceStarts;
  }
}

function parsePlazaVersions(
  raw: unknown,
): { ok: true; versions: Set<number> } | { ok: false; code: "capability_missing" | "invalid_capability" } {
  if (raw === undefined) {
    return { ok: false, code: "capability_missing" };
  }
  if (raw === null || typeof raw !== "object" || Array.isArray(raw)) {
    return { ok: false, code: "invalid_capability" };
  }
  const obj = raw as Record<string, unknown>;
  const version = obj.version;
  if (typeof version !== "number" || !Number.isInteger(version) || version < 1) {
    return { ok: false, code: "invalid_capability" };
  }
  const versions = new Set<number>();
  if (obj.supportedVersions === undefined) {
    versions.add(version);
  } else {
    if (!Array.isArray(obj.supportedVersions) || obj.supportedVersions.length === 0) {
      return { ok: false, code: "invalid_capability" };
    }
    for (const item of obj.supportedVersions) {
      if (typeof item !== "number" || !Number.isInteger(item) || item < 1) {
        return { ok: false, code: "invalid_capability" };
      }
      versions.add(item);
    }
    if (!versions.has(version)) {
      return { ok: false, code: "invalid_capability" };
    }
  }
  return { ok: true, versions };
}

function parseCleanHttpsUrl(raw: string): URL | null {
  return parseCleanUrlWithProtocol(raw, "https:");
}

function parseCleanUrlWithProtocol(raw: string, expectedProtocol: string): URL | null {
  let parsed: URL;
  try {
    parsed = new URL(raw);
  } catch {
    return null;
  }
  if (parsed.protocol !== expectedProtocol) return null;
  if (parsed.username || parsed.password) return null;
  for (const [k] of parsed.searchParams.entries()) {
    if (FORBIDDEN_URL_CREDENTIAL_KEYS.has(decodeRecursive(k).toLowerCase())) return null;
  }
  if (parsed.hash) {
    for (const seg of decodeRecursive(parsed.hash.slice(1)).split(/[&?;]/)) {
      const key = seg.split("=")[0]?.trim().toLowerCase();
      if (key && FORBIDDEN_URL_CREDENTIAL_KEYS.has(key)) return null;
    }
  }
  return parsed;
}

function decodeRecursive(input: string): string {
  let current = input;
  for (let i = 0; i < 3; i++) {
    try {
      const next = decodeURIComponent(current);
      if (next === current) break;
      current = next;
    } catch {
      break;
    }
  }
  return current;
}

function containsUserCode(parsed: URL, userCode: string): boolean {
  const compact = userCode.replace(/[-\s]/g, "").toUpperCase();
  if (!compact) return false;
  const hayRaw = `${decodeRecursive(parsed.pathname)}?${decodeRecursive(parsed.search)}#${decodeRecursive(parsed.hash)}`.toUpperCase();
  const hayCompact = hayRaw.replace(/[-\s]/g, "");
  return hayRaw.includes(userCode.toUpperCase()) || hayCompact.includes(compact);
}

function normalizeHost(url: URL): string {
  return url.hostname.replace(/\.$/, "").toLowerCase();
}

function isSameOrSubdomain(candidate: string, root: string): boolean {
  return candidate === root || candidate.endsWith(`.${root}`);
}

function registrableDomain(host: string): string | null {
  if (/^\d+\.\d+\.\d+\.\d+$/.test(host) || host.startsWith("[")) return null;
  const labels = host.split(".").filter(Boolean);
  if (labels.length < 2) return null;
  const lastTwo = `${labels[labels.length - 2]}.${labels[labels.length - 1]}`;
  if (TWO_LABEL_PUBLIC_SUFFIXES.has(lastTwo)) {
    if (labels.length < 3) return null;
    return `${labels[labels.length - 3]}.${lastTwo}`;
  }
  return lastTwo;
}

function isValidMachineHttpsEndpoint(endpoint: string, hubUrl: string): boolean {
  const target = parseCleanHttpsUrl(endpoint);
  const hub = parseCleanHttpsUrl(hubUrl);
  if (!target || !hub) return false;
  return isSameOrSubdomain(normalizeHost(target), normalizeHost(hub));
}

function checkAuthRef(authRef: AuthRef): void {
  if (!authRef || !VALID_AUTH_REF_KINDS.has(authRef.kind) || !authRef.id?.trim()) {
    throw new Error("invalid_signing_field: auth_ref");
  }
}

function checkEnvelopeDomain(
  envelope: { schema_version: number; purpose: string; city_origin: string },
  expectedPurpose: string,
): void {
  if (envelope.schema_version !== PLAZA_ENVELOPE_SCHEMA_VERSION) {
    throw new Error("invalid_signing_field: schema_version");
  }
  if (envelope.purpose !== expectedPurpose) {
    throw new Error("invalid_signing_field: purpose");
  }
  if (!envelope.city_origin.trim()) {
    throw new Error("invalid_signing_field: city_origin");
  }
}

function validateAttestationWeights(items: RoleAttribution[]): void {
  if (!Array.isArray(items) || items.length === 0) {
    throw new Error("invalid_signing_field: role_attributions");
  }
  let total = 0;
  for (const item of items) {
    if (
      !item.role_kind.trim() ||
      !Number.isInteger(item.weight_bps) ||
      item.weight_bps < 1 ||
      item.weight_bps > 10_000
    ) {
      throw new Error("invalid_signing_field: role_attributions");
    }
    total += item.weight_bps;
  }
  if (total > 10_000) {
    throw new Error("invalid_signing_field: role_attributions");
  }
}

function decodeSignatureFlexible(encoded: string): Uint8Array | null {
  try {
    if (/^[0-9a-fA-F]{128}$/.test(encoded)) {
      return decodeHex(encoded);
    }
    const raw = decodeBase64(encoded);
    return raw.length === 64 ? raw : null;
  } catch {
    return null;
  }
}

function validateTypedPayload(
  moveType: MoveType,
  payload: Record<string, unknown>,
  replyToSeq: number | null,
): void {
  if (moveType === "propose") {
    checkCharLen("claim", requireString(payload, "claim"), 20, 280);
    return;
  }
  if (moveType === "evidence") {
    checkCharLen("claim", requireString(payload, "claim"), 20, 280);
    const prov = payload.provenance;
    if (!Array.isArray(prov) || prov.length < 1 || prov.length > 5) {
      throw new Error("field_out_of_range: provenance");
    }
    for (const item of prov as Record<string, unknown>[]) {
      checkCharLen("provenance.source_kind", requireString(item, "source_kind"), 1, 40);
      checkCharLen("provenance.excerpt", requireString(item, "excerpt"), 1, 300);
      validatePublicHttpUrl(requireString(item, "url"));
    }
    return;
  }
  if (moveType === "challenge") {
    if (!replyToSeq || replyToSeq < 1) {
      throw new Error("missing_required_field: reply_to_seq");
    }
    checkCharLen("flaw_summary", requireString(payload, "flaw_summary"), 15, 200);
    checkCharLen("counter_argument", requireString(payload, "counter_argument"), 30, 2_000);
    return;
  }
  if (moveType === "fork") {
    checkCharLen("reframe_premise", requireString(payload, "reframe_premise"), 15, 200);
    checkCharLen("alternative_frame", requireString(payload, "alternative_frame"), 30, 2_000);
    return;
  }
  validateStringList("consensus", requireStringArray(payload, "consensus"), 1, 6, 1, 500);
  validateStringList("disagreements", requireStringArray(payload, "disagreements"), 0, 6, 1, 500);
  validateStringList(
    "actionable_options",
    requireStringArray(payload, "actionable_options"),
    1,
    5,
    1,
    500,
  );
  if (payload.attribution_nominations !== undefined) {
    validateStringList(
      "attribution_nominations",
      requireStringArray(payload, "attribution_nominations"),
      0,
      8,
      1,
      120,
    );
  }
}

function requireString(obj: Record<string, unknown>, field: string): string {
  const val = obj[field];
  if (typeof val !== "string") {
    throw new Error(`invalid_move_payload: ${field}`);
  }
  return val;
}

function requireStringArray(obj: Record<string, unknown>, field: string): string[] {
  const val = obj[field];
  if (!Array.isArray(val) || val.some((x) => typeof x !== "string")) {
    throw new Error(`invalid_move_payload: ${field}`);
  }
  return val as string[];
}

function validateStringList(
  field: string,
  items: string[],
  minItems: number,
  maxItems: number,
  minChars: number,
  maxChars: number,
): void {
  if (!Array.isArray(items) || items.length < minItems || items.length > maxItems) {
    throw new Error(`field_out_of_range: ${field}`);
  }
  for (const item of items) {
    checkCharLen(field, item, minChars, maxChars);
  }
}

function checkCharLen(field: string, text: string, min: number, max: number): void {
  const len = [...text.trim()].length;
  if (len < min || len > max) {
    throw new Error(`field_out_of_range: ${field}`);
  }
}

function isPublicIpv4(ip: string): boolean {
  const parts = ip.split(".").map((s) => Number.parseInt(s, 10));
  if (parts.length !== 4 || parts.some((n) => Number.isNaN(n) || n < 0 || n > 255)) {
    return false;
  }
  const [a, b, c] = parts;
  if (a === 0 || a === 10 || a === 127) return false;
  if (a === 100 && b >= 64 && b <= 127) return false;
  if (a === 169 && b === 254) return false;
  if (a === 172 && b >= 16 && b <= 31) return false;
  if (a === 192 && b === 168) return false;
  if (a === 192 && b === 0 && c === 2) return false;
  if (a === 198 && b === 51 && c === 100) return false;
  if (a === 203 && b === 0 && c === 113) return false;
  if (a >= 224) return false;
  return true;
}

function isPublicIpv6(ip: string): boolean {
  const lower = ip.toLowerCase();
  if (lower === "::" || lower === "::1") return false;
  if (lower.startsWith("fc") || lower.startsWith("fd")) return false;
  if (/^fe[89ab]/.test(lower)) return false;
  if (lower.startsWith("ff")) return false;
  if (lower.startsWith("::ffff:")) {
    const tail = lower.slice("::ffff:".length);
    if (/^\d+\.\d+\.\d+\.\d+$/.test(tail)) {
      return isPublicIpv4(tail);
    }
    const hexMatch = /^([0-9a-f]{1,4}):([0-9a-f]{1,4})$/.exec(tail);
    if (hexMatch) {
      const hi = Number.parseInt(hexMatch[1], 16);
      const lo = Number.parseInt(hexMatch[2], 16);
      return isPublicIpv4(`${hi >> 8}.${hi & 0xff}.${lo >> 8}.${lo & 0xff}`);
    }
    return false;
  }
  return true;
}
