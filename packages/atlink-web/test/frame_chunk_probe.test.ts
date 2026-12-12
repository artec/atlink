// P0 门禁 7：`packages/atlink-web` 帧长 Clamp 与 `_cn.at/frame/chunk` 分片双上限边界探针。

import assert from "node:assert/strict";
import { test } from "node:test";
import {
  CHUNK_REASSEMBLY_TTL_MS,
  ChunkReassembler,
  DEFAULT_MAX_FRAME_BYTES,
  MAX_CHUNKS_PER_FRAME,
  MAX_CONCURRENT_REASSEMBLY_SLOTS,
  chunkPayloadLimitForFrame,
  clampClientConfig,
  encodeBase64,
  maxReassembledBytesForFrameLimit,
  splitIntoChunks,
} from "../src/index.ts";

test("clampClientConfig enforces exact protocol bounds matching atlink-core", () => {
  const low = clampClientConfig({
    pingIntervalMs: 100,
    pongTimeoutMs: 1_000,
    ackDeadlineMs: 100,
    maxFrameBytes: 512,
    backoffMinMs: 10,
    backoffMaxMs: 20,
  });
  assert.deepEqual(low, {
    pingIntervalMs: 5_000,
    pongTimeoutMs: 15_000,
    ackDeadlineMs: 2_000,
    maxFrameBytes: 16_384,
    backoffMinMs: 500,
    backoffMaxMs: 5_000,
  });

  const high = clampClientConfig({
    pingIntervalMs: 999_999,
    pongTimeoutMs: 100_000,
    ackDeadlineMs: 999_999,
    maxFrameBytes: 99_999_999,
    backoffMinMs: 999_999,
    backoffMaxMs: 999_999,
  });
  assert.deepEqual(high, {
    pingIntervalMs: 120_000,
    pongTimeoutMs: 240_000,
    ackDeadlineMs: 15_000,
    maxFrameBytes: 1_048_576,
    backoffMinMs: 30_000,
    backoffMaxMs: 300_000,
  });
});

test("frame boundary probe: 64KB / 256KB / >256KB chunking and 16-chunk + 8-slot + 5s TTL limits", () => {
  // 1. 64 KB、256 KB 与 >256 KB（300 KB）跨单帧边界分片并乱序重组
  for (const size of [64 * 1024, DEFAULT_MAX_FRAME_BYTES, 300 * 1024]) {
    const payload = new Uint8Array(size);
    for (let i = 0; i < size; i++) {
      payload[i] = i & 0xff;
    }
    const maxFrame = size <= 64 * 1024 ? 65_536 : DEFAULT_MAX_FRAME_BYTES;
    const chunks = splitIntoChunks(`probe-${size}`, payload, chunkPayloadLimitForFrame(maxFrame));
    assert.ok(chunks.length <= MAX_CHUNKS_PER_FRAME);

    const reassembler = new ChunkReassembler(maxReassembledBytesForFrameLimit(maxFrame));
    let assembled: Uint8Array | null = null;
    for (let i = chunks.length - 1; i >= 0; i--) {
      assembled = reassembler.pushChunk(chunks[i], 1_000 + i);
    }
    assert.ok(assembled !== null);
    assert.deepEqual(assembled, payload);
    assert.equal(reassembler.activeSlots(), 0);
  }

  // 2. 超过 16 片拒切（17 片）
  assert.throws(
    () => splitIntoChunks("too-many", new Uint8Array(17 * 1024), 1024),
    /chunk_count_exceeded/,
  );

  // 3. 超过 8 组并发槽拒绝，超过 5s TTL 后自动释放
  const reassembler = new ChunkReassembler(DEFAULT_MAX_FRAME_BYTES);
  for (let i = 0; i < MAX_CONCURRENT_REASSEMBLY_SLOTS; i++) {
    const out = reassembler.pushChunk(
      {
        chunkGroupId: `slot-${i}`,
        index: 0,
        total: 2,
        dataBase64: encodeBase64(new Uint8Array([i])),
      },
      1_000,
    );
    assert.equal(out, null);
  }

  const ninth = {
    chunkGroupId: "slot-overflow",
    index: 0,
    total: 2,
    dataBase64: encodeBase64(new Uint8Array([9])),
  };
  assert.throws(() => reassembler.pushChunk(ninth, 1_000 + CHUNK_REASSEMBLY_TTL_MS), /reassembly_slots_full/);
  assert.equal(reassembler.pushChunk(ninth, 1_000 + CHUNK_REASSEMBLY_TTL_MS + 1), null);
  assert.equal(reassembler.activeSlots(), 1);
});

test("pre-decode DoS guard rejects oversized or duplicate base64 before decoding", () => {
  const reassembler = new ChunkReassembler(16);

  // 非法 Base64 字符但长度已超 16 字节编码上限 -> 解码前直接报 reassembled_size_exceeded
  assert.throws(
    () =>
      reassembler.pushChunk(
        {
          chunkGroupId: "dos-1",
          index: 0,
          total: 1,
          dataBase64: "!".repeat(64),
        },
        1_000,
      ),
    /reassembled_size_exceeded/,
  );
  assert.equal(reassembler.activeSlots(), 0);

  // 重复序号在解码前被拒（即使 dataBase64 含非法字符）
  assert.equal(
    reassembler.pushChunk(
      {
        chunkGroupId: "dup-1",
        index: 0,
        total: 2,
        dataBase64: encodeBase64(new Uint8Array([1, 2, 3, 4])),
      },
      1_000,
    ),
    null,
  );
  assert.throws(
    () =>
      reassembler.pushChunk(
        {
          chunkGroupId: "dup-1",
          index: 0,
          total: 2,
          dataBase64: "!!!",
        },
        1_010,
      ),
    /重复分片序号/,
  );
});
