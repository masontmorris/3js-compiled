use std::{error::Error, fmt};

/// The stream format version. It changes whenever the same bytes would replay differently.
pub const VERSION: u16 = 10;
const HEADER_LEN: usize = 20;
const RECORD_LEN: usize = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Record<'a> {
    pub opcode: u16,
    pub payload: &'a [u8],
}

/// A decoded stream. `frame` is the recorder's frame index.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Stream<'a> {
    pub frame: u32,
    pub records: Vec<Record<'a>>,
}

/// Encoded byte and record limits for all streams replayed in one frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameLimits {
    pub bytes: usize,
    pub records: usize,
}

impl Default for FrameLimits {
    fn default() -> Self {
        Self {
            bytes: 64 * 1024 * 1024,
            records: 1_000_000,
        }
    }
}

/// Checks stream budgets without allocating or reading record payloads.
#[derive(Debug, Default)]
pub struct FrameBudget {
    limits: FrameLimits,
    bytes: usize,
    records: usize,
}

impl FrameBudget {
    pub fn new(limits: FrameLimits) -> Self {
        Self {
            limits,
            ..Self::default()
        }
    }

    pub fn reset(&mut self) {
        self.bytes = 0;
        self.records = 0;
    }

    /// Charges a stream after checking its header and both cumulative limits.
    pub fn add_stream(&mut self, bytes: &[u8]) -> Result<(), DecodeError> {
        let total_bytes = bytes.len().saturating_add(self.bytes);
        if total_bytes > self.limits.bytes {
            return Err(DecodeError::ByteLimit {
                limit: self.limits.bytes,
                actual: total_bytes,
            });
        }
        let (_, count) = stream_header(bytes)?;
        let total_records = count.saturating_add(self.records);
        if total_records > self.limits.records {
            return Err(DecodeError::RecordLimit {
                limit: self.limits.records,
                actual: total_records,
            });
        }
        self.bytes = total_bytes;
        self.records = total_records;
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DecodeError {
    Truncated,
    Magic,
    Version { found: u16 },
    Flags,
    Length,
    Opcode,
    ByteLimit { limit: usize, actual: usize },
    RecordLimit { limit: usize, actual: usize },
    Allocation,
}

impl fmt::Display for DecodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Version { found } => write!(
                f,
                "GPU command stream version {found} is not supported: this host replays version {VERSION}, so build the game with the three-native package from the same release as the host"
            ),
            Self::ByteLimit { limit, actual } => write!(
                f,
                "GPU command stream exceeds the per-frame byte limit of {limit} bytes ({actual} bytes)"
            ),
            Self::RecordLimit { limit, actual } => write!(
                f,
                "GPU command stream exceeds the per-frame record limit of {limit} records ({actual} records)"
            ),
            Self::Allocation => write!(f, "could not allocate GPU command stream storage"),
            _ => write!(f, "invalid GPU command stream: {self:?}"),
        }
    }
}

impl Error for DecodeError {}

fn u16_at(bytes: &[u8], offset: usize) -> u16 {
    u16::from_le_bytes([bytes[offset], bytes[offset + 1]])
}

fn u32_at(bytes: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes([
        bytes[offset],
        bytes[offset + 1],
        bytes[offset + 2],
        bytes[offset + 3],
    ])
}

fn stream_header(bytes: &[u8]) -> Result<(u32, usize), DecodeError> {
    if bytes.len() < HEADER_LEN {
        return Err(DecodeError::Truncated);
    }
    if &bytes[..4] != b"3JSC" {
        return Err(DecodeError::Magic);
    }
    let version = u16_at(bytes, 4);
    if version != VERSION {
        return Err(DecodeError::Version { found: version });
    }
    if u16_at(bytes, 6) != 0 {
        return Err(DecodeError::Flags);
    }
    if u32_at(bytes, 8) as usize != bytes.len() {
        return Err(DecodeError::Length);
    }
    let frame = u32_at(bytes, 12);
    let count = u32_at(bytes, 16) as usize;
    if count > (bytes.len() - HEADER_LEN) / RECORD_LEN {
        return Err(DecodeError::Truncated);
    }
    Ok((frame, count))
}

pub fn decode(bytes: &[u8]) -> Result<Stream<'_>, DecodeError> {
    decode_with_limits(bytes, FrameLimits::default())
}

pub fn decode_with_limits(bytes: &[u8], limits: FrameLimits) -> Result<Stream<'_>, DecodeError> {
    FrameBudget::new(limits).add_stream(bytes)?;
    decode_records(bytes)
}

fn decode_records(bytes: &[u8]) -> Result<Stream<'_>, DecodeError> {
    let (frame, count) = stream_header(bytes)?;
    let mut records = Vec::new();
    records
        .try_reserve_exact(count)
        .map_err(|_| DecodeError::Allocation)?;
    let mut offset = HEADER_LEN;
    for _ in 0..count {
        let payload_start = offset.checked_add(RECORD_LEN).ok_or(DecodeError::Length)?;
        let header = bytes
            .get(offset..payload_start)
            .ok_or(DecodeError::Truncated)?;
        let opcode = u16_at(header, 0);
        if !(1..=56).contains(&opcode) {
            return Err(DecodeError::Opcode);
        }
        if u16_at(header, 2) != 0 {
            return Err(DecodeError::Flags);
        }
        let len = u32_at(header, 4) as usize;
        let end = payload_start.checked_add(len).ok_or(DecodeError::Length)?;
        let payload = bytes
            .get(payload_start..end)
            .ok_or(DecodeError::Truncated)?;
        records.push(Record { opcode, payload });
        offset = end;
    }
    if offset != bytes.len() {
        return Err(DecodeError::Length);
    }
    Ok(Stream { frame, records })
}

fn decode_frame<'a>(
    streams: &[&'a [u8]],
    limits: FrameLimits,
) -> Result<Vec<Stream<'a>>, DecodeError> {
    let mut budget = FrameBudget::new(limits);
    for bytes in streams {
        budget.add_stream(bytes)?;
    }
    let mut decoded = Vec::new();
    decoded
        .try_reserve_exact(streams.len())
        .map_err(|_| DecodeError::Allocation)?;
    for bytes in streams {
        decoded.push(decode_records(bytes)?);
    }
    Ok(decoded)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stream() -> Vec<u8> {
        let mut bytes = b"3JSC".to_vec();
        bytes.extend(VERSION.to_le_bytes());
        bytes.extend(0u16.to_le_bytes());
        bytes.extend(28u32.to_le_bytes());
        bytes.extend(7u32.to_le_bytes());
        bytes.extend(1u32.to_le_bytes());
        bytes.extend(26u16.to_le_bytes());
        bytes.extend([0; 6]);
        bytes
    }

    #[test]
    fn decodes_at_both_frame_limits() {
        let bytes = stream();
        let streams = [&bytes[..], &bytes[..]];
        let limits = FrameLimits {
            bytes: 56,
            records: 2,
        };
        let decoded = decode_frame(&streams, limits).unwrap();
        assert_eq!(decoded.len(), 2);
        assert_eq!(decoded[0], decode(&bytes).unwrap());
        assert_eq!(decoded[1].frame, 7);
        assert_eq!(
            decoded[1].records,
            [Record {
                opcode: 26,
                payload: &[]
            }]
        );
    }

    #[test]
    fn rejects_total_frame_bytes_above_limit() {
        let bytes = stream();
        let limits = FrameLimits {
            bytes: 55,
            records: 2,
        };
        assert_eq!(
            decode_frame(&[&bytes, &bytes], limits),
            Err(DecodeError::ByteLimit {
                limit: 55,
                actual: 56,
            }),
        );
        assert_eq!(
            decode_with_limits(
                &bytes,
                FrameLimits {
                    bytes: 27,
                    ..limits
                }
            ),
            Err(DecodeError::ByteLimit {
                limit: 27,
                actual: 28,
            }),
        );
    }

    #[test]
    fn rejects_total_frame_records_above_limit() {
        let bytes = stream();
        let limits = FrameLimits {
            bytes: 56,
            records: 1,
        };
        assert_eq!(
            decode_frame(&[&bytes, &bytes], limits),
            Err(DecodeError::RecordLimit {
                limit: 1,
                actual: 2,
            }),
        );
        assert_eq!(
            decode_with_limits(
                &bytes,
                FrameLimits {
                    records: 0,
                    ..limits
                }
            ),
            Err(DecodeError::RecordLimit {
                limit: 0,
                actual: 1,
            }),
        );
    }

    #[test]
    fn rejects_a_record_length_larger_than_its_stream() {
        let mut bytes = stream();
        bytes[24..28].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(matches!(
            decode(&bytes),
            Err(DecodeError::Truncated | DecodeError::Length)
        ));
    }
}
mod executor;
mod pipeline;
mod wait;
pub use executor::{Executor, Response, Trailer};
pub use wait::{GPU_TIMEOUT, WaitError, map_buffer, wait_for_gpu};

/// WebGPU's feature names, in the order the specification lists them.
const WEBGPU_FEATURES: [&str; 21] = [
    "core-features-and-limits",
    "depth-clip-control",
    "depth32float-stencil8",
    "texture-compression-bc",
    "texture-compression-bc-sliced-3d",
    "texture-compression-etc2",
    "texture-compression-astc",
    "texture-compression-astc-sliced-3d",
    "timestamp-query",
    "indirect-first-instance",
    "shader-f16",
    "rg11b10ufloat-renderable",
    "bgra8unorm-storage",
    "float32-filterable",
    "float32-blendable",
    "clip-distances",
    "dual-source-blending",
    "subgroups",
    "texture-formats-tier1",
    "texture-formats-tier2",
    "primitive-index",
];

/// The WebGPU features a device from an adapter with `adapter` features can be given, as a browser's `GPUAdapter`
/// reports them: those whose names wgpu parses and the adapter has, and WebGPU's core features, which every wgpu
/// device has. A `REQUEST_DEVICE` that names any other feature fails.
pub fn webgpu_features(adapter: wgpu::Features) -> Vec<&'static str> {
    WEBGPU_FEATURES
        .into_iter()
        .filter(|name| {
            *name == "core-features-and-limits"
                || name
                    .parse::<wgpu::Features>()
                    .is_ok_and(|feature| adapter.contains(feature))
        })
        .collect()
}
