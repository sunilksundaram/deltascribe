use std::collections::HashMap;

use crate::error::{DeltascribeError, Result};

const DELTA_MAGIC: &[u8; 4] = b"DSD1";
const OP_COPY: u8 = 0x01;
const OP_INSERT: u8 = 0x02;
const MATCH_WINDOW: usize = 16;

/// Write an unsigned LEB128 varint.
fn write_varint(out: &mut Vec<u8>, mut val: u64) {
    loop {
        let mut byte = (val & 0x7F) as u8;
        val >>= 7;
        if val != 0 {
            byte |= 0x80;
        }
        out.push(byte);
        if val == 0 {
            break;
        }
    }
}

/// Read an unsigned LEB128 varint.
fn read_varint(data: &[u8], cursor: &mut usize) -> Result<u64> {
    let mut result: u64 = 0;
    let mut shift = 0u32;
    loop {
        if *cursor >= data.len() {
            return Err(DeltascribeError::Delta("unexpected EOF in varint".into()));
        }
        let byte = data[*cursor];
        *cursor += 1;
        if shift >= 64 {
            return Err(DeltascribeError::Delta("varint overflow".into()));
        }
        result |= ((byte & 0x7F) as u64) << shift;
        if (byte & 0x80) == 0 {
            return Ok(result);
        }
        shift += 7;
    }
}

/// Fast 64-bit FNV-1a hash of a fixed-size slice for delta block indexing.
#[inline]
fn hash_window(slice: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for &b in slice {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

/// Encode a compact binary delta that transforms `base` into `target`.
///
/// Uses a fast O(N) hash-indexed copy/insert algorithm followed by zstd compression.
pub fn encode_delta(base: &[u8], target: &[u8]) -> Result<Vec<u8>> {
    let mut raw_ops = Vec::with_capacity(target.len().min(4096) + 16);
    raw_ops.extend_from_slice(DELTA_MAGIC);
    write_varint(&mut raw_ops, target.len() as u64);

    if base.len() < MATCH_WINDOW || target.len() < MATCH_WINDOW {
        if !target.is_empty() {
            raw_ops.push(OP_INSERT);
            write_varint(&mut raw_ops, target.len() as u64);
            raw_ops.extend_from_slice(target);
        }
        return zstd::bulk::compress(&raw_ops, 3)
            .map_err(|e| DeltascribeError::Delta(format!("zstd compress failed: {e}")));
    }

    // Index non-overlapping (or strided) windows of `base`.
    // Use stride = 8 for small/medium files, larger stride for huge files to cap memory.
    let stride = if base.len() > 4 * 1024 * 1024 {
        32
    } else if base.len() > 512 * 1024 {
        16
    } else {
        8
    };

    let mut index: HashMap<u64, usize> = HashMap::with_capacity(base.len() / stride + 1);
    let mut pos = 0;
    while pos + MATCH_WINDOW <= base.len() {
        let h = hash_window(&base[pos..pos + MATCH_WINDOW]);
        index.entry(h).or_insert(pos);
        pos += stride;
    }

    let mut t_pos = 0usize;
    let mut pending_insert_start: Option<usize> = None;

    let flush_insert = |raw_ops: &mut Vec<u8>, start: &mut Option<usize>, end: usize| {
        if let Some(s) = start.take() {
            let len = end - s;
            if len > 0 {
                raw_ops.push(OP_INSERT);
                write_varint(raw_ops, len as u64);
                raw_ops.extend_from_slice(&target[s..end]);
            }
        }
    };

    while t_pos + MATCH_WINDOW <= target.len() {
        let h = hash_window(&target[t_pos..t_pos + MATCH_WINDOW]);
        if let Some(&b_start) = index.get(&h)
            && base[b_start..b_start + MATCH_WINDOW] == target[t_pos..t_pos + MATCH_WINDOW] {
                // Extend match forward as far as possible.
                let mut match_len = MATCH_WINDOW;
                while b_start + match_len < base.len()
                    && t_pos + match_len < target.len()
                    && base[b_start + match_len] == target[t_pos + match_len]
                {
                    match_len += 1;
                }

                // Also try extending backward into pending insert bytes.
                let mut adj_b = b_start;
                let mut adj_t = t_pos;
                if let Some(ins_start) = pending_insert_start {
                    while adj_b > 0
                        && adj_t > ins_start
                        && base[adj_b - 1] == target[adj_t - 1]
                    {
                        adj_b -= 1;
                        adj_t -= 1;
                        match_len += 1;
                    }
                }

                flush_insert(&mut raw_ops, &mut pending_insert_start, adj_t);
                raw_ops.push(OP_COPY);
                write_varint(&mut raw_ops, adj_b as u64);
                write_varint(&mut raw_ops, match_len as u64);
                t_pos = adj_t + match_len;
                continue;
            }

        if pending_insert_start.is_none() {
            pending_insert_start = Some(t_pos);
        }
        t_pos += 1;
    }

    if t_pos < target.len() && pending_insert_start.is_none() {
        pending_insert_start = Some(t_pos);
    }
    flush_insert(&mut raw_ops, &mut pending_insert_start, target.len());

    zstd::bulk::compress(&raw_ops, 3)
        .map_err(|e| DeltascribeError::Delta(format!("zstd compress failed: {e}")))
}

const MAX_DECOMPRESSED_DELTA_BYTES: u64 = 256 * 1024 * 1024;

/// Apply a compressed binary delta to `base` to reconstruct `target`.
pub fn decode_delta(base: &[u8], compressed_delta: &[u8]) -> Result<Vec<u8>> {
    use std::io::Read;
    let decoder = zstd::stream::read::Decoder::new(compressed_delta)
        .map_err(|e| DeltascribeError::Delta(format!("zstd decoder init failed: {e}")))?;
    let mut raw_ops = Vec::new();
    decoder
        .take(MAX_DECOMPRESSED_DELTA_BYTES + 1)
        .read_to_end(&mut raw_ops)
        .map_err(|e| DeltascribeError::Delta(format!("zstd decompress failed: {e}")))?;
    if raw_ops.len() as u64 > MAX_DECOMPRESSED_DELTA_BYTES {
        return Err(DeltascribeError::Delta(
            "decompressed delta exceeds safety limit (256 MiB)".into(),
        ));
    }

    if raw_ops.len() < 4 || &raw_ops[..4] != DELTA_MAGIC {
        return Err(DeltascribeError::Delta("invalid delta magic header".into()));
    }

    let mut cursor = 4usize;
    let target_len = read_varint(&raw_ops, &mut cursor)? as usize;
    let mut out = Vec::with_capacity(target_len.min(16 * 1024 * 1024));

    while cursor < raw_ops.len() {
        let op = raw_ops[cursor];
        cursor += 1;
        match op {
            OP_COPY => {
                let offset = read_varint(&raw_ops, &mut cursor)? as usize;
                let len = read_varint(&raw_ops, &mut cursor)? as usize;
                let end = offset
                    .checked_add(len)
                    .ok_or_else(|| DeltascribeError::Delta("copy range overflow".into()))?;
                if end > base.len() {
                    return Err(DeltascribeError::Delta(format!(
                        "copy out of bounds: {offset}..{end} > {}",
                        base.len()
                    )));
                }
                out.extend_from_slice(&base[offset..end]);
            }
            OP_INSERT => {
                let len = read_varint(&raw_ops, &mut cursor)? as usize;
                let end = cursor
                    .checked_add(len)
                    .ok_or_else(|| DeltascribeError::Delta("insert range overflow".into()))?;
                if end > raw_ops.len() {
                    return Err(DeltascribeError::Delta("insert truncated".into()));
                }
                out.extend_from_slice(&raw_ops[cursor..end]);
                cursor = end;
            }
            other => {
                return Err(DeltascribeError::Delta(format!("unknown delta op: {other:#x}")));
            }
        }
    }

    if out.len() != target_len {
        return Err(DeltascribeError::Delta(format!(
            "reconstructed size mismatch: expected {target_len}, got {}",
            out.len()
        )));
    }

    Ok(out)
}

/// Content-defined chunking (FastCDC-inspired Gear hash) for generic binary files
/// and large opaque payloads. Returns byte ranges `(start, end)` covering `0..data.len()`.
pub fn chunk_bytes(data: &[u8]) -> Vec<(usize, usize)> {
    const MIN_CHUNK: usize = 16 * 1024;
    const AVG_CHUNK: usize = 64 * 1024;
    const MAX_CHUNK: usize = 256 * 1024;
    // Mask for ~64KB average chunk size (16 bits)
    const MASK_SMALL: u64 = 0x0000_D903_0353_0000;
    const MASK_LARGE: u64 = 0x0000_D900_0353_0000;

    if data.is_empty() {
        return Vec::new();
    }
    if data.len() <= MIN_CHUNK {
        return vec![(0, data.len())];
    }

    let gear = gear_table();
    let mut chunks = Vec::new();
    let mut start = 0usize;

    while start < data.len() {
        let remaining = data.len() - start;
        if remaining <= MIN_CHUNK {
            chunks.push((start, data.len()));
            break;
        }

        let normal_end = (start + AVG_CHUNK).min(data.len());
        let max_end = (start + MAX_CHUNK).min(data.len());
        let mut fp: u64 = 0;
        let mut cut = max_end;

        let mut i = start + MIN_CHUNK;
        while i < normal_end {
            fp = (fp << 1).wrapping_add(gear[data[i] as usize]);
            if (fp & MASK_SMALL) == 0 {
                cut = i + 1;
                break;
            }
            i += 1;
        }

        if cut == max_end {
            while i < max_end {
                fp = (fp << 1).wrapping_add(gear[data[i] as usize]);
                if (fp & MASK_LARGE) == 0 {
                    cut = i + 1;
                    break;
                }
                i += 1;
            }
        }

        chunks.push((start, cut));
        start = cut;
    }

    chunks
}

/// Deterministic pseudo-random 256-entry Gear hash table.
fn gear_table() -> [u64; 256] {
    let mut table = [0u64; 256];
    let mut state: u64 = 0x9e37_79b9_7f4a_7c15;
    for entry in &mut table {
        // SplitMix64
        state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = state;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        *entry = z ^ (z >> 31);
    }
    table
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn delta_roundtrip_small_edit() {
        let base = b"Hello world! ".repeat(500);
        let mut target = base.clone();
        target.splice(1000..1010, b"DELTASCRIBE_EDIT".iter().copied());

        let delta = encode_delta(&base, &target).unwrap();
        assert!(delta.len() < 200, "expected tiny delta, got {} bytes", delta.len());

        let reconstructed = decode_delta(&base, &delta).unwrap();
        assert_eq!(reconstructed, target);
    }

    #[test]
    fn fastcdc_covers_entire_input() {
        let data: Vec<u8> = (0..300_000u32).map(|i| (i.wrapping_mul(31) & 0xFF) as u8).collect();
        let ranges = chunk_bytes(&data);
        assert!(ranges.len() >= 2);
        let mut prev_end = 0;
        for (s, e) in ranges {
            assert_eq!(s, prev_end);
            assert!(e > s);
            prev_end = e;
        }
        assert_eq!(prev_end, data.len());
    }

    #[test]
    fn delta_edge_cases_and_errors() {
        // Empty and tiny payloads
        let d_empty = encode_delta(b"", b"").unwrap();
        assert_eq!(decode_delta(b"", &d_empty).unwrap(), b"");

        let d_tiny = encode_delta(b"abc", b"xyz").unwrap();
        assert_eq!(decode_delta(b"abc", &d_tiny).unwrap(), b"xyz");

        // Corrupt delta fails cleanly
        assert!(decode_delta(b"base", b"not-zstd").is_err());
        let bad_magic = zstd::bulk::compress(b"XXXX", 1).unwrap();
        assert!(decode_delta(b"base", &bad_magic).is_err());

        // FastCDC empty & small
        assert!(chunk_bytes(&[]).is_empty());
        assert_eq!(chunk_bytes(b"small"), vec![(0, 5)]);
    }
}
