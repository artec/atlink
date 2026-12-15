//! `_cn.at/frame/chunk` 分片双上限与重组器（规范 §4.4）。
//!
//! 硬不变量：单帧最多 16 片、单连接最多 8 组并发重组槽、单组 TTL 5 秒。

use crate::error::CoreError;
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

/// 单帧最大分片数硬上限。
pub const MAX_CHUNKS_PER_FRAME: u16 = 16;

/// 单连接最大并发分片重组槽数。
pub const MAX_CONCURRENT_REASSEMBLY_SLOTS: usize = 8;

/// 分片重组槽生存时间（5 秒）。
pub const CHUNK_REASSEMBLY_TTL_MS: u64 = 5_000;

/// 按单帧限制计算单片原始载荷字节上限（预留 Base64 4/3 膨胀与 JSON 封装余量）。
pub fn chunk_payload_limit_for_frame(max_frame_bytes: usize) -> usize {
    (max_frame_bytes / 2).max(4_096)
}

/// 按单帧限制与 16 片硬上限计算单条逻辑消息允许的重组总字节上限。
pub fn max_reassembled_bytes_for_frame_limit(max_frame_bytes: usize) -> usize {
    chunk_payload_limit_for_frame(max_frame_bytes).saturating_mul(MAX_CHUNKS_PER_FRAME as usize)
}

/// `_cn.at/frame/chunk` 单片载荷定义。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FrameChunk {
    pub chunk_group_id: String,
    pub index: u16,
    pub total: u16,
    pub data_base64: String,
}

/// 将大载荷按单块字节上限切分为不超过 16 片的 `FrameChunk` 序列。
pub fn split_into_chunks(
    chunk_group_id: impl Into<String>,
    payload: &[u8],
    max_chunk_payload_bytes: usize,
) -> Result<Vec<FrameChunk>, CoreError> {
    if max_chunk_payload_bytes == 0 {
        return Err(CoreError::InvalidChunk("单片字节上限必须大于 0"));
    }
    let group_id = chunk_group_id.into();
    if group_id.is_empty() {
        return Err(CoreError::InvalidChunk("chunkGroupId 不能为空"));
    }

    let chunks_count = payload.len().div_ceil(max_chunk_payload_bytes).max(1);
    if chunks_count > MAX_CHUNKS_PER_FRAME as usize {
        return Err(CoreError::ChunkCountExceeded {
            max: MAX_CHUNKS_PER_FRAME,
            actual: chunks_count,
        });
    }

    let total = chunks_count as u16;
    let mut out = Vec::with_capacity(chunks_count);
    for idx in 0..chunks_count {
        let start = idx * max_chunk_payload_bytes;
        let end = (start + max_chunk_payload_bytes).min(payload.len());
        out.push(FrameChunk {
            chunk_group_id: group_id.clone(),
            index: idx as u16,
            total,
            data_base64: BASE64_STANDARD.encode(&payload[start..end]),
        });
    }
    Ok(out)
}

#[derive(Debug)]
struct ReassemblySlot {
    created_at_ms: u64,
    total: u16,
    received_bytes: usize,
    parts: Vec<Option<Vec<u8>>>,
}

/// 单连接有界分片重组器（16 片上限、8 并发槽、5s TTL）。
#[derive(Debug)]
pub struct ChunkReassembler {
    max_reassembled_bytes: usize,
    ttl_ms: u64,
    slots: HashMap<String, ReassemblySlot>,
}

impl ChunkReassembler {
    /// 创建重组器并指定重组后单帧字节硬上限。
    pub fn new(max_reassembled_bytes: usize) -> Self {
        Self {
            max_reassembled_bytes,
            ttl_ms: CHUNK_REASSEMBLY_TTL_MS,
            slots: HashMap::new(),
        }
    }

    /// 清理所有已超过 TTL 的过期重组槽，返回释放槽位数。
    pub fn sweep_expired(&mut self, now_ms: u64) -> usize {
        let before = self.slots.len();
        self.slots
            .retain(|_, slot| now_ms.saturating_sub(slot.created_at_ms) <= self.ttl_ms);
        before - self.slots.len()
    }

    /// 查询当前活跃重组槽数量。
    pub fn active_slots(&self) -> usize {
        self.slots.len()
    }

    /// 写入单片数据；在调用 Base64 解码前先校验头部、槽位、冲突与编码长度上限以防内存 DoS。
    pub fn push_chunk(
        &mut self,
        chunk: &FrameChunk,
        now_ms: u64,
    ) -> Result<Option<Vec<u8>>, CoreError> {
        self.sweep_expired(now_ms);
        validate_chunk_header(chunk)?;
        let trimmed_b64 = chunk.data_base64.trim();

        let remaining_bytes = self.precheck_slot_and_budget(chunk, trimmed_b64.len())?;
        let decoded = BASE64_STANDARD
            .decode(trimmed_b64)
            .map_err(|_| CoreError::InvalidBase64)?;
        if decoded.len() > remaining_bytes {
            let actual = self
                .slots
                .remove(&chunk.chunk_group_id)
                .map_or(decoded.len(), |s| {
                    s.received_bytes.saturating_add(decoded.len())
                });
            return Err(CoreError::ReassembledSizeExceeded {
                max: self.max_reassembled_bytes,
                actual,
            });
        }

        let slot = self.ensure_slot(chunk, now_ms);
        slot.received_bytes = slot.received_bytes.saturating_add(decoded.len());
        slot.parts[chunk.index as usize] = Some(decoded);

        if slot.parts.iter().all(Option::is_some) {
            let finished = self
                .slots
                .remove(&chunk.chunk_group_id)
                .expect("已完成的槽位必定存在");
            return Ok(Some(combine_parts(finished)));
        }
        Ok(None)
    }

    fn precheck_slot_and_budget(
        &mut self,
        chunk: &FrameChunk,
        encoded_b64_len: usize,
    ) -> Result<usize, CoreError> {
        let remaining_bytes = if let Some(slot) = self.slots.get(&chunk.chunk_group_id) {
            if slot.total != chunk.total {
                return Err(CoreError::InvalidChunk("同一分片组的 total 前后不一致"));
            }
            if slot.parts[chunk.index as usize].is_some() {
                return Err(CoreError::InvalidChunk("重复分片序号"));
            }
            self.max_reassembled_bytes
                .saturating_sub(slot.received_bytes)
        } else {
            if self.slots.len() >= MAX_CONCURRENT_REASSEMBLY_SLOTS {
                return Err(CoreError::ReassemblySlotsFull {
                    max: MAX_CONCURRENT_REASSEMBLY_SLOTS,
                });
            }
            self.max_reassembled_bytes
        };

        let max_b64_len = remaining_bytes.div_ceil(3).saturating_mul(4);
        if encoded_b64_len > max_b64_len {
            let prior = self
                .slots
                .remove(&chunk.chunk_group_id)
                .map_or(0, |s| s.received_bytes);
            let estimated = prior.saturating_add((encoded_b64_len / 4).saturating_mul(3).max(1));
            return Err(CoreError::ReassembledSizeExceeded {
                max: self.max_reassembled_bytes,
                actual: estimated.max(self.max_reassembled_bytes.saturating_add(1)),
            });
        }
        Ok(remaining_bytes)
    }

    fn ensure_slot(&mut self, chunk: &FrameChunk, now_ms: u64) -> &mut ReassemblySlot {
        self.slots
            .entry(chunk.chunk_group_id.clone())
            .or_insert_with(|| ReassemblySlot {
                created_at_ms: now_ms,
                total: chunk.total,
                received_bytes: 0,
                parts: vec![None; chunk.total as usize],
            })
    }
}

fn combine_parts(finished: ReassemblySlot) -> Vec<u8> {
    let mut combined = Vec::with_capacity(finished.received_bytes);
    for part in finished.parts {
        combined.extend_from_slice(&part.expect("全部切片均已到齐"));
    }
    combined
}

fn validate_chunk_header(chunk: &FrameChunk) -> Result<(), CoreError> {
    if chunk.chunk_group_id.is_empty() {
        return Err(CoreError::InvalidChunk("chunkGroupId 不能为空"));
    }
    if chunk.total == 0 || chunk.total > MAX_CHUNKS_PER_FRAME {
        return Err(CoreError::ChunkCountExceeded {
            max: MAX_CHUNKS_PER_FRAME,
            actual: chunk.total as usize,
        });
    }
    if chunk.index >= chunk.total {
        return Err(CoreError::InvalidChunk("分片 index 越界"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_and_reassemble_out_of_order_within_limits() {
        let payload = vec![b'A'; 70_000];
        let chunks = split_into_chunks("grp-1", &payload, 16_384).unwrap();
        assert_eq!(chunks.len(), 5);

        let mut reassembler = ChunkReassembler::new(262_144);
        for chunk in chunks.iter().rev().skip(1) {
            assert_eq!(reassembler.push_chunk(chunk, 1_000).unwrap(), None);
        }
        let assembled = reassembler
            .push_chunk(&chunks[4], 1_100)
            .unwrap()
            .expect("最后一片到齐应产出完整帧");
        assert_eq!(assembled, payload);
        assert_eq!(reassembler.active_slots(), 0);
    }

    #[test]
    fn enforces_16_chunk_limit_8_slot_limit_and_5s_ttl() {
        // 超过 16 片拒切
        let too_many = vec![0u8; 17 * 1024];
        assert_eq!(
            split_into_chunks("grp-big", &too_many, 1024),
            Err(CoreError::ChunkCountExceeded {
                max: 16,
                actual: 17
            })
        );

        let mut reassembler = ChunkReassembler::new(262_144);
        // 填满 8 个并发槽
        for i in 0..MAX_CONCURRENT_REASSEMBLY_SLOTS {
            let chunk = FrameChunk {
                chunk_group_id: format!("slot-{i}"),
                index: 0,
                total: 2,
                data_base64: BASE64_STANDARD.encode(b"part0"),
            };
            assert_eq!(reassembler.push_chunk(&chunk, 1_000).unwrap(), None);
        }

        // 第 9 组被拒
        let overflow = FrameChunk {
            chunk_group_id: "slot-overflow".into(),
            index: 0,
            total: 2,
            data_base64: BASE64_STANDARD.encode(b"x"),
        };
        assert_eq!(
            reassembler.push_chunk(&overflow, 5_500),
            Err(CoreError::ReassemblySlotsFull { max: 8 })
        );

        // 超过 5s TTL 后自动清理并接收新槽位
        assert_eq!(reassembler.push_chunk(&overflow, 6_001).unwrap(), None);
        assert_eq!(reassembler.active_slots(), 1);
    }

    #[test]
    fn rejects_oversized_or_conflicting_base64_before_decoding() {
        let mut reassembler = ChunkReassembler::new(16);

        // 非法 Base64 字符但体积已超 16 字节上限 -> 应在解码前即报 ReassembledSizeExceeded（而非 InvalidBase64）
        let huge_invalid_b64 = FrameChunk {
            chunk_group_id: "dos-1".into(),
            index: 0,
            total: 1,
            data_base64: "!".repeat(64),
        };
        assert!(matches!(
            reassembler.push_chunk(&huge_invalid_b64, 1_000),
            Err(CoreError::ReassembledSizeExceeded { max: 16, .. })
        ));
        assert_eq!(reassembler.active_slots(), 0);

        // 先放一个合法分片，再发重复序号但非法 Base64 -> 解码前即被重复序号拦截
        let valid_part = FrameChunk {
            chunk_group_id: "grp-dup".into(),
            index: 0,
            total: 2,
            data_base64: BASE64_STANDARD.encode(b"abcd"),
        };
        assert_eq!(reassembler.push_chunk(&valid_part, 1_000).unwrap(), None);

        let dup_invalid_b64 = FrameChunk {
            chunk_group_id: "grp-dup".into(),
            index: 0,
            total: 2,
            data_base64: "!!!".into(),
        };
        assert_eq!(
            reassembler.push_chunk(&dup_invalid_b64, 1_010),
            Err(CoreError::InvalidChunk("重复分片序号"))
        );
    }
}
