//! Checked little-endian readers for the WAL entry decoder (Issue #3963).
//!
//! A reader returns an error, `None`, or an empty slice for a short buffer.
//! No reader panics. A reader that fails does not change `offset`.

use crate::core::error::{Error, Result, StorageError};

/// Return the `n` bytes at `offset` and advance `offset` past them.
///
/// Returns `None` if `buffer` is too short or `offset + n` overflows.
#[inline]
fn take<'a>(buffer: &'a [u8], offset: &mut usize, n: usize) -> Option<&'a [u8]> {
    let end = offset.checked_add(n)?;
    let bytes = buffer.get(*offset..end)?;
    *offset = end;
    Some(bytes)
}

/// Return the `n` bytes at `offset`, or `None` if `buffer` is too short.
#[inline]
pub(super) fn slice_at(buffer: &[u8], offset: usize, n: usize) -> Option<&[u8]> {
    take(buffer, &mut { offset }, n)
}

/// Return the bytes from `offset` to the end. Empty if `offset` is past the end.
#[inline]
pub(super) fn rest(buffer: &[u8], offset: usize) -> &[u8] {
    buffer.get(offset..).unwrap_or_default()
}

/// Read `N` bytes at `offset` and advance `offset` past them.
#[inline]
fn take_array<const N: usize>(buffer: &[u8], offset: &mut usize) -> Option<[u8; N]> {
    let bytes = *rest(buffer, *offset).first_chunk::<N>()?;
    // `first_chunk` found `N` bytes, so `offset + N <= buffer.len()`.
    *offset += N;
    Some(bytes)
}

/// Read the LE `u32` at `offset`. Does not advance.
#[inline]
pub(super) fn peek_u32(buffer: &[u8], offset: usize) -> Option<u32> {
    take_array(buffer, &mut { offset }).map(u32::from_le_bytes)
}

/// Build the `CorruptedData` error for a short buffer.
#[cold]
#[inline(never)]
fn insufficient(context: impl std::fmt::Display) -> Error {
    StorageError::CorruptedData(format!("Insufficient buffer size for {context}")).into()
}

/// Read `N` bytes. The error names `context`.
#[inline]
fn read_array<const N: usize>(buffer: &[u8], offset: &mut usize, context: &str) -> Result<[u8; N]> {
    take_array(buffer, offset).ok_or_else(|| insufficient(context))
}

/// Read one byte.
#[inline]
pub(super) fn read_u8(buffer: &[u8], offset: &mut usize, context: &str) -> Result<u8> {
    read_array(buffer, offset, context).map(u8::from_le_bytes)
}

/// Read a LE `u32`.
#[inline]
pub(super) fn read_u32(buffer: &[u8], offset: &mut usize, context: &str) -> Result<u32> {
    read_array(buffer, offset, context).map(u32::from_le_bytes)
}

/// Read a LE `u64`.
#[inline]
pub(super) fn read_u64(buffer: &[u8], offset: &mut usize, context: &str) -> Result<u64> {
    read_array(buffer, offset, context).map(u64::from_le_bytes)
}

/// Read a LE `f64`.
#[inline]
pub(super) fn read_f64(buffer: &[u8], offset: &mut usize, context: &str) -> Result<f64> {
    read_array(buffer, offset, context).map(f64::from_le_bytes)
}

/// Read a raw LE `u64` ID. The error names the ID `kind` and `context`.
#[inline]
pub(super) fn read_id_u64(
    buffer: &[u8],
    offset: &mut usize,
    kind: &str,
    context: &str,
) -> Result<u64> {
    take_array(buffer, offset)
        .map(u64::from_le_bytes)
        .ok_or_else(|| insufficient(format_args!("{kind} in {context}")))
}

/// Read a `[len: u32 LE][len bytes]` field and return the bytes.
#[inline]
pub(super) fn read_len_prefixed<'a>(
    buffer: &'a [u8],
    offset: &mut usize,
    context: &str,
) -> Result<&'a [u8]> {
    let mut at = *offset;
    let len = read_u32(buffer, &mut at, context)? as usize;
    let bytes = take(buffer, &mut at, len).ok_or_else(|| insufficient(context))?;
    *offset = at;
    Ok(bytes)
}

#[cfg(test)]
mod tests;
