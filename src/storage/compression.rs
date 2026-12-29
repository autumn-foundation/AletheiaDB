//! Compression utilities for cold storage.
//!
//! This module provides a unified interface for compressing and decompressing data
//! using various algorithms with optional CRC32 checksums. It is used by all cold
//! storage backends to ensure consistent data handling.

use crate::core::error::{Result, StorageError};
use crate::storage::redb_cold_storage::ColdStorageConfig;
use std::cell::RefCell;
use std::io::Read;

/// The largest content size of a frame header that [`decompress_frame`] trusts
/// for its allocation: 64 MiB. A larger frame goes through the streaming
/// decoder, which allocates as the data arrives.
const MAX_TRUSTED_CONTENT_SIZE: u64 = 64 * 1024 * 1024;

thread_local! {
    // Cold records are small (some hundred bytes), and the set-up of a zstd
    // context is not: a new one clears about 800 KB of match tables. So each
    // thread keeps one of each kind. zstd makes a context smaller again after
    // many records that need less.
    static COMPRESSOR: RefCell<zstd::bulk::Compressor<'static>> = RefCell::default();
    static DECOMPRESSOR: RefCell<zstd::bulk::Decompressor<'static>> = RefCell::default();
}

/// Compress `data` into one zstd frame that states its content size.
fn compress_frame(data: &[u8], level: i32) -> std::io::Result<Vec<u8>> {
    COMPRESSOR.with_borrow_mut(|compressor| {
        compressor.set_compression_level(level)?;
        compressor.compress(data)
    })
}

/// The content size of a frame, if its header states one that is small enough to
/// allocate at once.
fn trusted_content_size(frame: &[u8]) -> Option<usize> {
    let size = zstd::zstd_safe::get_frame_content_size(frame).ok()??;
    if size > MAX_TRUSTED_CONTENT_SIZE {
        return None;
    }
    usize::try_from(size).ok()
}

/// Decompress what [`compress_frame`] or an older build wrote. Older builds used
/// the streaming encoder, so their frames do not state a content size.
fn decompress_frame(frame: &[u8]) -> std::io::Result<Vec<u8>> {
    match trusted_content_size(frame) {
        Some(size) => {
            DECOMPRESSOR.with_borrow_mut(|decompressor| decompressor.decompress(frame, size))
        }
        None => zstd::decode_all(frame),
    }
}

/// Compress data according to the configuration.
///
/// If checksums are enabled, a 4-byte CRC32 checksum is prepended to the compressed data.
/// If compression is disabled (CompressionAlgorithm::None), the checksum is still added
/// if enabled, just without compression.
pub fn compress(data: &[u8], config: &ColdStorageConfig) -> Result<Vec<u8>> {
    match config.compression.zstd_level() {
        Some(level) => {
            // Compress with Zstd
            let compressed =
                compress_frame(data, level).map_err(|e| -> crate::core::error::Error {
                    StorageError::io_error(e.to_string()).into()
                })?;

            // Add checksum if enabled
            if config.enable_checksums {
                let checksum = crc32fast::hash(&compressed);
                let mut result = Vec::with_capacity(compressed.len() + 4);
                result.extend_from_slice(&checksum.to_le_bytes());
                result.extend_from_slice(&compressed);
                Ok(result)
            } else {
                Ok(compressed)
            }
        }
        None => {
            // No compression, but maybe checksum
            if config.enable_checksums {
                let checksum = crc32fast::hash(data);
                let mut result = Vec::with_capacity(data.len() + 4);
                result.extend_from_slice(&checksum.to_le_bytes());
                result.extend_from_slice(data);
                Ok(result)
            } else {
                Ok(data.to_vec())
            }
        }
    }
}

/// Decompress data using the configured algorithm.
///
/// If checksums were enabled during compression, the checksum is verified.
/// Returns an error if the checksum doesn't match or if decompression fails.
pub fn decompress(data: &[u8], config: &ColdStorageConfig) -> Result<Vec<u8>> {
    // Extract checksum if enabled
    let (data_to_decompress, expected_checksum) = if config.enable_checksums {
        if data.len() < 4 {
            return Err(StorageError::corruption("Data too short for checksum".to_string()).into());
        }
        let checksum = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
        let payload = &data[4..];
        (payload, Some(checksum))
    } else {
        (data, None)
    };

    // Verify checksum if enabled
    if let Some(expected) = expected_checksum {
        let actual = crc32fast::hash(data_to_decompress);
        if actual != expected {
            return Err(StorageError::corruption(format!(
                "Checksum mismatch: expected {expected}, got {actual}"
            ))
            .into());
        }
    }

    // Decompress based on algorithm
    match config.compression.zstd_level() {
        Some(_) => decompress_frame(data_to_decompress).map_err(|e| -> crate::core::error::Error {
            StorageError::io_error(e.to_string()).into()
        }),
        None => Ok(data_to_decompress.to_vec()),
    }
}

/// Decompress zstd data with a strict output size limit.
///
/// Uses a streaming decoder with chunked reads to prevent unbounded allocation
/// attacks (e.g., "zip bombs") where a small compressed payload expands to fill
/// all available memory. Unlike `read_to_end`, this reads in fixed-size chunks
/// and aborts as soon as the limit is exceeded.
///
/// # Arguments
///
/// * `data` - The compressed zstd data
/// * `limit` - The maximum allowed decompressed size in bytes
///
/// # Errors
///
/// Returns `StorageError::CapacityExceeded` if the decompressed size exceeds `limit`.
/// Returns `StorageError::IoError` if decompression fails.
pub fn decompress_with_limit(data: &[u8], limit: usize) -> Result<Vec<u8>> {
    let mut decoder = zstd::stream::read::Decoder::new(data).map_err(|e| {
        crate::core::error::Error::Storage(StorageError::io_error(format!(
            "Failed to create zstd decoder: {e}"
        )))
    })?;

    // Read in chunks to avoid allocating the full limit upfront.
    // 1MB chunks balance syscall overhead vs memory usage.
    const CHUNK_SIZE: usize = 1024 * 1024;
    let mut buffer = Vec::new();
    let mut chunk = vec![0u8; CHUNK_SIZE];

    loop {
        let bytes_read = decoder.read(&mut chunk).map_err(|e| {
            crate::core::error::Error::Storage(StorageError::io_error(format!(
                "Decompression failed: {e}"
            )))
        })?;

        if bytes_read == 0 {
            break;
        }

        buffer.extend_from_slice(&chunk[..bytes_read]);

        if buffer.len() > limit {
            return Err(crate::core::error::Error::Storage(
                StorageError::CapacityExceeded {
                    resource: "decompressed_size".to_string(),
                    current: buffer.len(),
                    limit,
                },
            ));
        }
    }

    Ok(buffer)
}

#[cfg(test)]
mod tests;
