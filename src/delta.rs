//! Reversible per-stream transforms that make payload streams more compressible.
//!
//! Fixed-size records are split into u32 columns, optionally delta-encoded
//! (zigzag, so small negative steps stay small), and written as byte planes so
//! the mostly-zero high bytes sit together. Actions keep their bodies but move
//! the trailing `world_time` into a delta-encoded column.

use crate::Error;
use crate::replay::CommandKind;

/// How a payload stream is stored.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Transform {
    /// Payloads concatenated as-is.
    Raw = 0,
    /// Fixed-size records as u32 columns in byte planes.
    Columns = 1,
    /// Action bodies followed by a delta-encoded `world_time` column.
    ActionTime = 2,
}

impl Transform {
    /// Parses the transform byte stored in the container.
    pub fn from_byte(b: u8) -> Option<Self> {
        [Self::Raw, Self::Columns, Self::ActionTime]
            .into_iter()
            .find(|t| *t as u8 == b)
    }
}

/// Column layout of a fixed-size record kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ColumnSpec {
    /// u32 words per record.
    words: usize,
    /// Store each column as zigzag deltas from the previous record.
    delta: bool,
}

fn column_spec(kind: CommandKind) -> Option<ColumnSpec> {
    match kind {
        CommandKind::Viewlock => Some(ColumnSpec {
            words: 3,
            delta: true,
        }),
        CommandKind::Checksum => Some(ColumnSpec {
            words: 89,
            delta: true,
        }),
        CommandKind::Sync => Some(ColumnSpec {
            words: 1,
            delta: false,
        }),
        _ => None,
    }
}

/// Transforms a payload stream, returning the transform used and its output.
#[cfg(feature = "delta")]
pub fn forward(kind: CommandKind, data: &[u8]) -> (Transform, Vec<u8>) {
    if let Some(spec) = column_spec(kind)
        && data.len().is_multiple_of(spec.words * 4)
    {
        return (Transform::Columns, columns_forward(spec, data));
    }
    if kind == CommandKind::Action
        && let Some(out) = action_forward(data)
    {
        return (Transform::ActionTime, out);
    }
    (Transform::Raw, data.to_vec())
}

/// Reverses `forward` (available with the `delta` feature).
///
/// # Errors
///
/// Returns an error if the transform does not apply to `kind` or `data` is
/// malformed.
pub fn inverse(kind: CommandKind, transform: Transform, data: &[u8]) -> Result<Vec<u8>, Error> {
    match transform {
        Transform::Raw => Ok(data.to_vec()),
        Transform::Columns => {
            let spec =
                column_spec(kind).ok_or(Error::Malformed("columns on a variable-size kind"))?;
            if !data.len().is_multiple_of(spec.words * 4) {
                return Err(Error::Malformed("column stream is not whole records"));
            }
            Ok(columns_inverse(spec, data))
        }
        Transform::ActionTime if kind == CommandKind::Action => action_inverse(data),
        Transform::ActionTime => Err(Error::Malformed("action transform on another kind")),
    }
}

#[cfg(feature = "delta")]
fn zigzag(v: u32) -> u32 {
    (v << 1) ^ (v as i32 >> 31) as u32
}

fn unzigzag(v: u32) -> u32 {
    (v >> 1) ^ (v & 1).wrapping_neg()
}

#[cfg(feature = "delta")]
fn word(data: &[u8], index: usize) -> u32 {
    let bytes = data[index * 4..index * 4 + 4]
        .try_into()
        .expect("slice of length 4");
    u32::from_le_bytes(bytes)
}

/// Writes `values` as four byte planes (all low bytes first).
#[cfg(feature = "delta")]
fn push_planes(out: &mut Vec<u8>, values: &[u32]) {
    for shift in [0, 8, 16, 24] {
        out.extend(values.iter().map(|v| (v >> shift) as u8));
    }
}

/// Reads `n` values written by [`push_planes`].
fn read_planes(planes: &[u8], n: usize) -> Vec<u32> {
    let mut values = vec![0u32; n];
    for (plane, shift) in planes.chunks_exact(n).zip([0, 8, 16, 24]) {
        for (v, b) in values.iter_mut().zip(plane) {
            *v |= u32::from(*b) << shift;
        }
    }
    values
}

#[cfg(feature = "delta")]
fn delta_encode(values: &mut [u32]) {
    let mut prev = 0u32;
    for v in values {
        let cur = *v;
        *v = zigzag(cur.wrapping_sub(prev));
        prev = cur;
    }
}

fn delta_decode(values: &mut [u32]) {
    let mut prev = 0u32;
    for v in values {
        prev = prev.wrapping_add(unzigzag(*v));
        *v = prev;
    }
}

#[cfg(feature = "delta")]
fn columns_forward(spec: ColumnSpec, data: &[u8]) -> Vec<u8> {
    let n = data.len() / (spec.words * 4);
    let mut out = Vec::with_capacity(data.len());
    let mut column = Vec::with_capacity(n);
    for c in 0..spec.words {
        column.clear();
        column.extend((0..n).map(|r| word(data, r * spec.words + c)));
        if spec.delta {
            delta_encode(&mut column);
        }
        push_planes(&mut out, &column);
    }
    out
}

fn columns_inverse(spec: ColumnSpec, data: &[u8]) -> Vec<u8> {
    let n = data.len() / (spec.words * 4);
    if n == 0 {
        return Vec::new();
    }
    let mut out = vec![0u8; data.len()];
    for (c, planes) in data.chunks_exact(n * 4).enumerate().take(spec.words) {
        let mut column = read_planes(planes, n);
        if spec.delta {
            delta_decode(&mut column);
        }
        for (r, v) in column.into_iter().enumerate() {
            let at = (r * spec.words + c) * 4;
            out[at..at + 4].copy_from_slice(&v.to_le_bytes());
        }
    }
    out
}

/// `u32 count`, each action without its `world_time`, then the delta column.
#[cfg(feature = "delta")]
fn action_forward(data: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(data.len() + 4);
    out.extend_from_slice(&[0; 4]);
    let mut times = Vec::new();
    let mut rest = data;
    while !rest.is_empty() {
        let len = usize::try_from(u32::from_le_bytes(*rest.first_chunk::<4>()?)).ok()?;
        let body = rest.get(..4 + len)?;
        let time = rest.get(4 + len..8 + len)?;
        out.extend_from_slice(body);
        times.push(u32::from_le_bytes(time.try_into().ok()?));
        rest = &rest[8 + len..];
    }
    out[..4].copy_from_slice(&u32::try_from(times.len()).ok()?.to_le_bytes());
    delta_encode(&mut times);
    out.extend(times.iter().flat_map(|t| t.to_le_bytes()));
    Some(out)
}

fn action_inverse(data: &[u8]) -> Result<Vec<u8>, Error> {
    let take = |rest: &mut &[u8], n: usize| -> Result<Vec<u8>, Error> {
        let (head, tail) = rest.split_at_checked(n).ok_or(Error::Truncated)?;
        *rest = tail;
        Ok(head.to_vec())
    };
    let read_u32 = |rest: &mut &[u8]| -> Result<u32, Error> {
        let bytes = take(rest, 4)?;
        Ok(u32::from_le_bytes(bytes.try_into().expect("took 4 bytes")))
    };

    let mut rest = data;
    let count = usize::try_from(read_u32(&mut rest)?).map_err(|_| Error::Truncated)?;
    let mut bodies = Vec::with_capacity(count.min(rest.len() / 4));
    for _ in 0..count {
        let len = read_u32(&mut rest)?;
        let mut body = len.to_le_bytes().to_vec();
        body.extend(take(
            &mut rest,
            usize::try_from(len).map_err(|_| Error::Truncated)?,
        )?);
        bodies.push(body);
    }
    if rest.len() != count * 4 {
        return Err(Error::Malformed("action time column has the wrong length"));
    }
    let mut times: Vec<u32> = rest
        .chunks_exact(4)
        .map(|c| u32::from_le_bytes(c.try_into().expect("chunk of 4")))
        .collect();
    delta_decode(&mut times);

    let mut out = Vec::with_capacity(data.len().saturating_sub(4));
    for (body, time) in bodies.iter().zip(times) {
        out.extend_from_slice(body);
        out.extend_from_slice(&time.to_le_bytes());
    }
    Ok(out)
}

#[cfg(all(test, feature = "delta"))]
mod tests {
    use super::*;

    fn round_trip(kind: CommandKind, data: &[u8]) -> Transform {
        let (transform, encoded) = forward(kind, data);
        assert_eq!(inverse(kind, transform, &encoded).unwrap(), data);
        transform
    }

    #[test]
    fn zigzag_round_trips() {
        for v in [0, 1, 2, u32::MAX, 0x8000_0000, 0x7FFF_FFFF, 12345] {
            assert_eq!(unzigzag(zigzag(v)), v);
        }
        assert_eq!(zigzag(u32::MAX), 1); // -1 becomes 1
    }

    #[test]
    fn viewlock_columns_round_trip() {
        let data: Vec<u8> = (0..50u32)
            .flat_map(|i| {
                let x = (10.0 + i as f32 * 0.25).to_bits();
                let y = (80.0 - i as f32).to_bits();
                [x, y, i % 2].into_iter().flat_map(u32::to_le_bytes)
            })
            .collect();
        assert_eq!(round_trip(CommandKind::Viewlock, &data), Transform::Columns);
        assert_eq!(round_trip(CommandKind::Viewlock, &[]), Transform::Columns);
    }

    #[test]
    fn checksum_and_sync_round_trip() {
        let checksum: Vec<u8> = (0..356u32 * 3).map(|i| (i * 7 % 256) as u8).collect();
        assert_eq!(
            round_trip(CommandKind::Checksum, &checksum),
            Transform::Columns
        );
        let sync: Vec<u8> = [100u32, 100, 200, 0]
            .into_iter()
            .flat_map(u32::to_le_bytes)
            .collect();
        assert_eq!(round_trip(CommandKind::Sync, &sync), Transform::Columns);
    }

    #[test]
    fn partial_records_stay_raw() {
        assert_eq!(round_trip(CommandKind::Viewlock, &[1; 13]), Transform::Raw);
    }

    #[test]
    fn actions_round_trip() {
        let mut data = Vec::new();
        for (body, time) in [
            (&b"\x03\x01\x00"[..], 500u32),
            (b"", 700),
            (b"\x0b\x01", 650),
        ] {
            data.extend_from_slice(&u32::try_from(body.len()).unwrap().to_le_bytes());
            data.extend_from_slice(body);
            data.extend_from_slice(&time.to_le_bytes());
        }
        assert_eq!(
            round_trip(CommandKind::Action, &data),
            Transform::ActionTime
        );
        assert_eq!(round_trip(CommandKind::Action, &[]), Transform::ActionTime);
        assert_eq!(
            round_trip(CommandKind::Action, &[5, 0, 0, 0, 1]),
            Transform::Raw
        );
    }

    #[test]
    fn rejects_mismatched_transforms() {
        assert!(inverse(CommandKind::Chat, Transform::Columns, &[0; 12]).is_err());
        assert!(inverse(CommandKind::Sync, Transform::ActionTime, &[0; 4]).is_err());
        assert!(inverse(CommandKind::Action, Transform::ActionTime, &[1, 0, 0, 0]).is_err());
    }
}
