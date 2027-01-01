//! Length-delimited JSON framing (docs/04-integration/native-protocol.md §2).
//!
//! Wire format: 4-byte big-endian length, then one UTF-8 JSON object.
//! Frames are capped at 16 MiB; the buffer is allocated only after the
//! length is validated, so a hostile length prefix cannot force allocation.

use thiserror::Error;

/// Maximum frame payload: 16 MiB.
pub const MAX_FRAME_BYTES: usize = 16 * 1024 * 1024;
const HEADER_BYTES: usize = 4;

/// Framing failures. Length/JSON corruption is unrecoverable: the caller
/// must close the connection because the next message boundary is unknown.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum FrameError {
    /// Declared or actual payload exceeds the cap.
    #[error("frame of {0} bytes exceeds the 16 MiB cap")]
    TooLarge(usize),
    /// Payload is not valid UTF-8 JSON object.
    #[error("frame payload is not a valid JSON object")]
    InvalidJson,
}

/// Encodes one JSON value as a frame.
///
/// # Errors
/// [`FrameError::TooLarge`] when the serialized payload exceeds the cap.
pub fn encode_frame(value: &serde_json::Value) -> Result<Vec<u8>, FrameError> {
    if !value.is_object() {
        return Err(FrameError::InvalidJson);
    }
    let payload = serde_json::to_vec(value).map_err(|_| FrameError::InvalidJson)?;
    if payload.len() > MAX_FRAME_BYTES {
        return Err(FrameError::TooLarge(payload.len()));
    }
    let len = u32::try_from(payload.len()).map_err(|_| FrameError::TooLarge(payload.len()))?;
    let mut out = Vec::with_capacity(HEADER_BYTES + payload.len());
    out.extend_from_slice(&len.to_be_bytes());
    out.extend_from_slice(&payload);
    Ok(out)
}

/// Incremental frame decoder tolerant of partial reads.
#[derive(Debug, Default)]
pub struct FrameDecoder {
    buffer: Vec<u8>,
    poisoned: bool,
}

impl FrameDecoder {
    /// Creates an empty decoder.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Feeds bytes and returns every complete frame now available.
    ///
    /// # Errors
    /// [`FrameError::TooLarge`] as soon as an oversize length prefix is
    /// seen (before buffering the payload), [`FrameError::InvalidJson`]
    /// for a complete frame whose payload is not a JSON object.
    pub fn push(&mut self, bytes: &[u8]) -> Result<Vec<serde_json::Value>, FrameError> {
        if self.poisoned {
            return Err(FrameError::InvalidJson);
        }
        // Consume incrementally: never buffer more than one maximum frame
        // plus its header, however large the caller's chunk is.
        let mut frames = Vec::new();
        let mut rest = bytes;
        loop {
            let capacity = MAX_FRAME_BYTES + HEADER_BYTES - self.buffer.len();
            let take = capacity.min(rest.len());
            self.buffer.extend_from_slice(&rest[..take]);
            rest = &rest[take..];
            loop {
                if self.buffer.len() < HEADER_BYTES {
                    break;
                }
                let len = u32::from_be_bytes([
                    self.buffer[0],
                    self.buffer[1],
                    self.buffer[2],
                    self.buffer[3],
                ]) as usize;
                if len > MAX_FRAME_BYTES {
                    self.poisoned = true;
                    self.buffer.clear();
                    return Err(FrameError::TooLarge(len));
                }
                if self.buffer.len() < HEADER_BYTES + len {
                    break;
                }
                let payload: Vec<u8> = self
                    .buffer
                    .drain(..HEADER_BYTES + len)
                    .skip(HEADER_BYTES)
                    .collect();
                let value: serde_json::Value =
                    match serde_json::from_slice::<serde_json::Value>(&payload) {
                        Ok(value) if value.is_object() => value,
                        _ => {
                            self.poisoned = true;
                            self.buffer.clear();
                            return Err(FrameError::InvalidJson);
                        }
                    };
                frames.push(value);
            }
            if rest.is_empty() {
                break;
            }
            if take == 0 {
                // Buffer full with an incomplete frame: length prefix was
                // already validated, so this is unreachable in practice.
                self.poisoned = true;
                self.buffer.clear();
                return Err(FrameError::TooLarge(MAX_FRAME_BYTES + 1));
            }
        }
        Ok(frames)
    }

    /// Bytes currently buffered awaiting a complete frame.
    #[must_use]
    pub fn buffered(&self) -> usize {
        self.buffer.len()
    }
}
