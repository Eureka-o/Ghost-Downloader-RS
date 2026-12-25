use serde::{Deserialize, Serialize};

/// Half-open byte segment `[start, end)` with `pos` pointing to the next unwritten byte.
/// Encoded on disk as 24-byte little-endian `<QQQ` (`start`, `pos`, `end`).
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct SegmentState {
    pub start: u64,
    pub pos: u64,
    pub end: u64,
}

impl SegmentState {
    pub const RECORD_BYTES: usize = 24;

    pub fn new(start: u64, end: u64) -> Self {
        Self {
            start,
            pos: start,
            end,
        }
    }

    pub fn valid(self) -> bool {
        self.start <= self.pos && self.pos <= self.end
    }

    pub fn remaining(self) -> u64 {
        self.end.saturating_sub(self.pos)
    }

    pub fn completed(self) -> u64 {
        self.pos.saturating_sub(self.start)
    }

    pub fn is_done(self) -> bool {
        self.pos >= self.end
    }

    pub fn is_untouched(self) -> bool {
        self.pos == self.start
    }

    pub fn http_range(self) -> Option<String> {
        (self.pos < self.end).then(|| format!("bytes={}-{}", self.pos, self.end - 1))
    }

    pub fn encode(self) -> [u8; Self::RECORD_BYTES] {
        let mut out = [0u8; Self::RECORD_BYTES];
        out[0..8].copy_from_slice(&self.start.to_le_bytes());
        out[8..16].copy_from_slice(&self.pos.to_le_bytes());
        out[16..24].copy_from_slice(&self.end.to_le_bytes());
        out
    }

    pub fn decode(raw: &[u8; Self::RECORD_BYTES]) -> Self {
        let start = u64::from_le_bytes(raw[0..8].try_into().unwrap());
        let pos = u64::from_le_bytes(raw[8..16].try_into().unwrap());
        let end = u64::from_le_bytes(raw[16..24].try_into().unwrap());
        Self { start, pos, end }
    }
}

pub fn initial_segments(total_size: u64, workers: u16, min_segment_bytes: u64) -> Vec<SegmentState> {
    if total_size == 0 {
        return Vec::new();
    }
    let workers = workers.max(1) as u64;
    let min_seg = min_segment_bytes.max(1);
    let count = (total_size / min_seg).max(1).min(workers);
    let chunk = total_size / count;
    let mut out = Vec::with_capacity(count as usize);
    let mut offset = 0u64;
    for idx in 0..count {
        let end = if idx + 1 == count {
            total_size
        } else {
            offset + chunk
        };
        out.push(SegmentState::new(offset, end));
        offset = end;
    }
    out
}

pub fn encode_ghd(segments: &[SegmentState]) -> Vec<u8> {
    let mut buf = Vec::with_capacity(segments.len() * SegmentState::RECORD_BYTES);
    for seg in segments {
        buf.extend_from_slice(&seg.encode());
    }
    buf
}

pub fn decode_and_validate_ghd(
    bytes: &[u8],
    expected_file_size: u64,
    max_segments: usize,
) -> Result<Vec<SegmentState>, String> {
    if expected_file_size == 0 {
        return if bytes.is_empty() {
            Ok(Vec::new())
        } else {
            Err("non-empty .ghd for zero-byte file".to_string())
        };
    }
    if bytes.is_empty() || bytes.len() % SegmentState::RECORD_BYTES != 0 {
        return Err(format!("invalid .ghd length: {} bytes", bytes.len()));
    }
    let count = bytes.len() / SegmentState::RECORD_BYTES;
    if count > max_segments {
        return Err(format!("too many .ghd segments: {count} > {max_segments}"));
    }

    let mut segments = Vec::with_capacity(count);
    for chunk in bytes.chunks_exact(SegmentState::RECORD_BYTES) {
        let arr: &[u8; 24] = chunk.try_into().unwrap();
        let seg = SegmentState::decode(arr);
        if !seg.valid() {
            return Err(format!("invalid segment bounds: {seg:?}"));
        }
        segments.push(seg);
    }

    if segments[0].start != 0 {
        return Err(format!("first segment starts at {}, expected 0", segments[0].start));
    }
    if segments[segments.len() - 1].end != expected_file_size {
        return Err(format!(
            "last segment ends at {}, expected {expected_file_size}",
            segments[segments.len() - 1].end
        ));
    }
    for pair in segments.windows(2) {
        if pair[0].end != pair[1].start {
            return Err(format!(
                "non-contiguous segments: {} != {}",
                pair[0].end, pair[1].start
            ));
        }
    }
    Ok(segments)
}

pub fn total_completed_bytes(segments: &[SegmentState]) -> u64 {
    segments.iter().map(|s| s.completed()).sum()
}

pub fn merge_adjacent_empty(segments: &mut Vec<SegmentState>) {
    if segments.len() < 2 {
        return;
    }
    let mut i = 0;
    while i + 1 < segments.len() {
        let left = segments[i];
        let right = segments[i + 1];
        if left.end == right.start && left.is_untouched() && right.is_untouched() {
            segments[i].end = right.end;
            segments.remove(i + 1);
        } else {
            i += 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_ghd_and_merge() {
        let mut segs = initial_segments(20 * 1024 * 1024, 4, 2 * 1024 * 1024);
        assert_eq!(segs.len(), 4);
        segs[0].pos = segs[0].start + 1024;
        let encoded = encode_ghd(&segs);
        let decoded = decode_and_validate_ghd(&encoded, 20 * 1024 * 1024, 64).unwrap();
        assert_eq!(decoded, segs);
        assert_eq!(total_completed_bytes(&decoded), 1024);

        merge_adjacent_empty(&mut segs);
        assert_eq!(segs.len(), 2);
        assert_eq!(segs[1].start, 5 * 1024 * 1024);
        assert_eq!(segs[1].end, 20 * 1024 * 1024);
    }

    #[test]
    fn rejects_corrupt_ghd() {
        let segs = vec![SegmentState {
            start: 0,
            pos: 200,
            end: 100,
        }];
        let encoded = encode_ghd(&segs);
        assert!(decode_and_validate_ghd(&encoded, 100, 16).is_err());
    }
}
