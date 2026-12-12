// `_cn.at/frame/chunk` 分片双上限重组器与 `clientConfig` 硬 Clamp（规范 §3.2、§4.4）。
// 与 Rust `atlink-core` 保持完全一致的边界参数与防 DoS 预检顺序。

import { decodeBase64, encodeBase64 } from "./crypto.ts";

/** 默认单帧大小上限（256 KB）。 */
export const DEFAULT_MAX_FRAME_BYTES = 262_144;

/** 单帧最大分片数硬上限。 */
export const MAX_CHUNKS_PER_FRAME = 16;

/** 单连接最大并发分片重组槽数。 */
export const MAX_CONCURRENT_REASSEMBLY_SLOTS = 8;

/** 分片重组槽 TTL（5 秒）。 */
export const CHUNK_REASSEMBLY_TTL_MS = 5_000;

/** 按单帧限制计算单片原始载荷字节上限（与 Rust `chunk_payload_limit_for_frame` 一致）。 */
export function chunkPayloadLimitForFrame(maxFrameBytes: number): number {
  return Math.max(4_096, Math.floor(maxFrameBytes / 2));
}

/** 按单帧限制与 16 片上限计算逻辑消息允许的重组总字节上限。 */
export function maxReassembledBytesForFrameLimit(maxFrameBytes: number): number {
  return chunkPayloadLimitForFrame(maxFrameBytes) * MAX_CHUNKS_PER_FRAME;
}

/** 动态发现客户端配置参数。 */
export interface ClientConfig {
  pingIntervalMs: number;
  pongTimeoutMs: number;
  ackDeadlineMs: number;
  maxFrameBytes: number;
  backoffMinMs: number;
  backoffMaxMs: number;
}

/** `_cn.at/frame/chunk` 单片载荷。 */
export interface FrameChunk {
  chunkGroupId: string;
  index: number;
  total: number;
  dataBase64: string;
}

/** 按规范 §3.2 强制截断 `clientConfig` 参数。 */
export function clampClientConfig(cfg: ClientConfig): ClientConfig {
  const pingIntervalMs = clampInt(cfg.pingIntervalMs, 5_000, 120_000);
  const minPong = Math.max(15_000, pingIntervalMs * 2);
  const pongTimeoutMs = clampInt(cfg.pongTimeoutMs, minPong, 300_000);
  const ackDeadlineMs = clampInt(cfg.ackDeadlineMs, 2_000, 15_000);
  const maxFrameBytes = clampInt(cfg.maxFrameBytes, 16_384, 1_048_576);
  const backoffMinMs = clampInt(cfg.backoffMinMs, 500, 30_000);
  const backoffMaxMs = clampInt(cfg.backoffMaxMs, Math.max(5_000, backoffMinMs), 300_000);
  return {
    pingIntervalMs,
    pongTimeoutMs,
    ackDeadlineMs,
    maxFrameBytes,
    backoffMinMs,
    backoffMaxMs,
  };
}

/** 将超限帧载荷按块切分为不超过 16 片的 `FrameChunk` 列表。 */
export function splitIntoChunks(
  chunkGroupId: string,
  payload: Uint8Array,
  maxChunkPayloadBytes: number,
): FrameChunk[] {
  if (!chunkGroupId) {
    throw new Error("chunkGroupId 不能为空");
  }
  if (!Number.isSafeInteger(maxChunkPayloadBytes) || maxChunkPayloadBytes <= 0) {
    throw new Error("maxChunkPayloadBytes 必须为正整数");
  }
  const count = Math.max(1, Math.ceil(payload.length / maxChunkPayloadBytes));
  if (count > MAX_CHUNKS_PER_FRAME) {
    throw new Error(`chunk_count_exceeded: 最多 ${MAX_CHUNKS_PER_FRAME} 片，实际需要 ${count} 片`);
  }
  const chunks: FrameChunk[] = [];
  for (let i = 0; i < count; i++) {
    const start = i * maxChunkPayloadBytes;
    const end = Math.min(start + maxChunkPayloadBytes, payload.length);
    chunks.push({
      chunkGroupId,
      index: i,
      total: count,
      dataBase64: encodeBase64(payload.subarray(start, end)),
    });
  }
  return chunks;
}

interface ReassemblySlot {
  createdAtMs: number;
  total: number;
  receivedBytes: number;
  parts: Array<Uint8Array | null>;
}

/** 有界并发分片重组器（16 片上限、8 并发槽、5s TTL、解码前防内存 DoS 预检）。 */
export class ChunkReassembler {
  private readonly maxReassembledBytes: number;
  private readonly ttlMs: number;
  private readonly slots = new Map<string, ReassemblySlot>();

  constructor(
    maxReassembledBytes = DEFAULT_MAX_FRAME_BYTES,
    ttlMs = CHUNK_REASSEMBLY_TTL_MS,
  ) {
    this.maxReassembledBytes = maxReassembledBytes;
    this.ttlMs = ttlMs;
  }

  /** 清理超过 TTL 的过期重组槽并返回释放数量。 */
  sweepExpired(nowMs: number): number {
    let evicted = 0;
    for (const [id, slot] of this.slots.entries()) {
      if (nowMs - slot.createdAtMs > this.ttlMs) {
        this.slots.delete(id);
        evicted++;
      }
    }
    return evicted;
  }

  /** 当前活跃重组槽数。 */
  activeSlots(): number {
    return this.slots.size;
  }

  /** 写入一片；解码前先校验头部、槽位、冲突与编码长度上限，收齐后释放槽位并返回完整字节。 */
  pushChunk(chunk: FrameChunk, nowMs: number): Uint8Array | null {
    this.sweepExpired(nowMs);
    validateChunkHeader(chunk);
    const trimmedB64 = chunk.dataBase64.trim();

    const remainingBytes = this.precheckSlotAndBudget(chunk, trimmedB64.length);
    const decoded = decodeBase64(trimmedB64);
    if (decoded.length > remainingBytes) {
      this.slots.delete(chunk.chunkGroupId);
      throw new Error(`reassembled_size_exceeded: 超过上限 ${this.maxReassembledBytes}`);
    }

    const slot = this.ensureSlot(chunk, nowMs);
    slot.receivedBytes += decoded.length;
    slot.parts[chunk.index] = decoded;

    if (slot.parts.every((p) => p !== null)) {
      this.slots.delete(chunk.chunkGroupId);
      return combineParts(slot.parts as Uint8Array[], slot.receivedBytes);
    }
    return null;
  }

  private precheckSlotAndBudget(chunk: FrameChunk, encodedB64Len: number): number {
    const existing = this.slots.get(chunk.chunkGroupId);
    let remainingBytes: number;
    if (existing) {
      if (existing.total !== chunk.total) {
        throw new Error("invalid_chunk: 同一分片组 total 不一致");
      }
      if (existing.parts[chunk.index] !== null) {
        throw new Error("invalid_chunk: 重复分片序号");
      }
      remainingBytes = Math.max(0, this.maxReassembledBytes - existing.receivedBytes);
    } else {
      if (this.slots.size >= MAX_CONCURRENT_REASSEMBLY_SLOTS) {
        throw new Error(`reassembly_slots_full: 上限 ${MAX_CONCURRENT_REASSEMBLY_SLOTS}`);
      }
      remainingBytes = this.maxReassembledBytes;
    }

    const maxB64Len = Math.ceil(remainingBytes / 3) * 4;
    if (encodedB64Len > maxB64Len) {
      this.slots.delete(chunk.chunkGroupId);
      throw new Error(`reassembled_size_exceeded: Base64 编码长度超出上限 ${this.maxReassembledBytes}`);
    }
    return remainingBytes;
  }

  private ensureSlot(chunk: FrameChunk, nowMs: number): ReassemblySlot {
    let slot = this.slots.get(chunk.chunkGroupId);
    if (!slot) {
      slot = {
        createdAtMs: nowMs,
        total: chunk.total,
        receivedBytes: 0,
        parts: new Array<Uint8Array | null>(chunk.total).fill(null),
      };
      this.slots.set(chunk.chunkGroupId, slot);
    }
    return slot;
  }
}

function validateChunkHeader(chunk: FrameChunk): void {
  if (!chunk.chunkGroupId) {
    throw new Error("invalid_chunk: chunkGroupId 不能为空");
  }
  if (
    !Number.isSafeInteger(chunk.total) ||
    chunk.total < 1 ||
    chunk.total > MAX_CHUNKS_PER_FRAME
  ) {
    throw new Error(`chunk_count_exceeded: total 须在 1..=${MAX_CHUNKS_PER_FRAME}`);
  }
  if (!Number.isSafeInteger(chunk.index) || chunk.index < 0 || chunk.index >= chunk.total) {
    throw new Error("invalid_chunk: index 越界");
  }
}

function combineParts(parts: Uint8Array[], totalBytes: number): Uint8Array {
  const out = new Uint8Array(totalBytes);
  let offset = 0;
  for (const part of parts) {
    out.set(part, offset);
    offset += part.length;
  }
  return out;
}

function clampInt(val: number, min: number, max: number): number {
  const n = Number.isFinite(val) ? Math.trunc(val) : min;
  return Math.min(max, Math.max(min, n));
}
