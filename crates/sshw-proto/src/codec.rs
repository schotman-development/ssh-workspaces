//! Newline-delimited JSON framing, and the byte payload type that survives it.
//!
//! The client and server talk over a unix socket. Framing is one compact JSON
//! document per line: trivially debuggable with `nc`, no length prefixes to get
//! wrong, and safe because `serde_json` escapes every newline inside strings —
//! so a `\n` in the byte stream can only ever be a frame boundary.
//!
//! This module does no I/O. [`LineDecoder`] takes whatever bytes a caller
//! managed to read and hands back complete frames, which keeps the protocol
//! testable without a socket and lets the caller choose blocking, async, or a
//! channel.

use std::fmt;

use serde::de::DeserializeOwned;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// Refuse frames larger than this. A frame is a control message or one chunk of
/// PTY output; anything past a few megabytes means the peer is confused or
/// hostile, and buffering it unboundedly is how a terminal multiplexer gets
/// OOM-killed by a `cat /dev/urandom`.
pub const MAX_FRAME: usize = 8 * 1024 * 1024;

/// A byte payload carried inside JSON.
///
/// PTY traffic is arbitrary bytes — half a UTF-8 sequence, or none at all — but
/// JSON strings must be valid UTF-8. Base64 costs 33% and stays on one line;
/// a JSON array of numbers would cost about 400% for the same data, on the
/// hottest path in the protocol.
#[derive(Clone, Default, PartialEq, Eq, Hash)]
pub struct Bytes(pub Vec<u8>);

impl Bytes {
    pub fn new(data: impl Into<Vec<u8>>) -> Self {
        Bytes(data.into())
    }

    pub fn as_slice(&self) -> &[u8] {
        &self.0
    }

    pub fn into_vec(self) -> Vec<u8> {
        self.0
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl fmt::Debug for Bytes {
    /// Never dump terminal output into a log: it is huge and full of escapes.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Bytes({} bytes)", self.0.len())
    }
}

impl From<Vec<u8>> for Bytes {
    fn from(v: Vec<u8>) -> Self {
        Bytes(v)
    }
}

impl From<&[u8]> for Bytes {
    fn from(v: &[u8]) -> Self {
        Bytes(v.to_vec())
    }
}

impl AsRef<[u8]> for Bytes {
    fn as_ref(&self) -> &[u8] {
        &self.0
    }
}

impl Serialize for Bytes {
    fn serialize<S: Serializer>(&self, ser: S) -> Result<S::Ok, S::Error> {
        ser.serialize_str(&base64_encode(&self.0))
    }
}

impl<'de> Deserialize<'de> for Bytes {
    fn deserialize<D: Deserializer<'de>>(de: D) -> Result<Self, D::Error> {
        let s = String::deserialize(de)?;
        base64_decode(&s)
            .map(Bytes)
            .map_err(serde::de::Error::custom)
    }
}

const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

fn base64_encode(data: &[u8]) -> String {
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        out.push(ALPHABET[(n >> 18) as usize & 63] as char);
        out.push(ALPHABET[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 {
            ALPHABET[(n >> 6) as usize & 63] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            ALPHABET[n as usize & 63] as char
        } else {
            '='
        });
    }
    out
}

fn base64_value(c: u8) -> Option<u32> {
    match c {
        b'A'..=b'Z' => Some(u32::from(c - b'A')),
        b'a'..=b'z' => Some(u32::from(c - b'a') + 26),
        b'0'..=b'9' => Some(u32::from(c - b'0') + 52),
        b'+' => Some(62),
        b'/' => Some(63),
        _ => None,
    }
}

fn base64_decode(s: &str) -> Result<Vec<u8>, CodecError> {
    let raw = s.as_bytes();
    if !raw.len().is_multiple_of(4) {
        return Err(CodecError::Base64);
    }
    let mut out = Vec::with_capacity(raw.len() / 4 * 3);
    for chunk in raw.chunks(4) {
        let pad = chunk.iter().filter(|c| **c == b'=').count();
        if pad > 2 || (pad > 0 && chunk[..4 - pad].contains(&b'=')) {
            return Err(CodecError::Base64);
        }
        let mut n = 0u32;
        for &c in &chunk[..4 - pad] {
            n = (n << 6) | base64_value(c).ok_or(CodecError::Base64)?;
        }
        n <<= 6 * pad as u32;
        out.push((n >> 16) as u8);
        if pad < 2 {
            out.push((n >> 8) as u8);
        }
        if pad < 1 {
            out.push(n as u8);
        }
    }
    Ok(out)
}

/// Something went wrong turning bytes into a message or back.
#[derive(Debug)]
pub enum CodecError {
    /// A frame exceeded [`MAX_FRAME`]. The stream is unrecoverable after this:
    /// we no longer know where the next boundary is.
    FrameTooLong,
    /// A frame was not valid UTF-8, so it was not JSON either.
    NotUtf8,
    Base64,
    Json(serde_json::Error),
}

impl fmt::Display for CodecError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CodecError::FrameTooLong => write!(f, "frame exceeds {MAX_FRAME} bytes"),
            CodecError::NotUtf8 => write!(f, "frame is not valid utf-8"),
            CodecError::Base64 => write!(f, "invalid base64 payload"),
            CodecError::Json(e) => write!(f, "malformed frame: {e}"),
        }
    }
}

impl std::error::Error for CodecError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            CodecError::Json(e) => Some(e),
            _ => None,
        }
    }
}

impl From<serde_json::Error> for CodecError {
    fn from(e: serde_json::Error) -> Self {
        CodecError::Json(e)
    }
}

/// Encode one message as a frame, newline included.
pub fn to_line<T: Serialize>(value: &T) -> Result<String, CodecError> {
    let mut s = serde_json::to_string(value)?;
    debug_assert!(!s.contains('\n'), "serde_json must escape newlines");
    s.push('\n');
    Ok(s)
}

/// Decode one frame. The trailing newline is optional.
pub fn from_line<T: DeserializeOwned>(line: &str) -> Result<T, CodecError> {
    Ok(serde_json::from_str(line.trim_end_matches(['\n', '\r']))?)
}

/// Reassembles frames from arbitrarily chunked reads.
///
/// Push whatever a `read()` returned, then pull complete messages until it says
/// `None`. Partial frames stay buffered, which is the entire point: a socket
/// read splits wherever it likes, and PTY output frames are frequently larger
/// than one read.
#[derive(Debug)]
pub struct LineDecoder {
    buf: Vec<u8>,
    /// Set once a frame overruns; the stream cannot be resynchronised, so we
    /// refuse to invent boundaries afterwards.
    poisoned: bool,
    max: usize,
}

impl Default for LineDecoder {
    fn default() -> Self {
        Self::new()
    }
}

impl LineDecoder {
    pub fn new() -> Self {
        Self::with_limit(MAX_FRAME)
    }

    pub fn with_limit(max: usize) -> Self {
        LineDecoder {
            buf: Vec::new(),
            poisoned: false,
            max,
        }
    }

    pub fn push(&mut self, chunk: &[u8]) {
        if self.poisoned {
            return;
        }
        self.buf.extend_from_slice(chunk);
    }

    /// Bytes held for an incomplete frame.
    pub fn pending(&self) -> usize {
        self.buf.len()
    }

    /// The next complete frame as text, or `None` if more bytes are needed.
    pub fn next_frame(&mut self) -> Option<Result<String, CodecError>> {
        loop {
            if self.poisoned {
                return None;
            }
            let Some(nl) = self.buf.iter().position(|b| *b == b'\n') else {
                if self.buf.len() > self.max {
                    self.poisoned = true;
                    self.buf.clear();
                    return Some(Err(CodecError::FrameTooLong));
                }
                return None;
            };
            if nl > self.max {
                self.poisoned = true;
                self.buf.clear();
                return Some(Err(CodecError::FrameTooLong));
            }
            let rest = self.buf.split_off(nl + 1);
            let mut line = std::mem::replace(&mut self.buf, rest);
            line.pop(); // the '\n'
            if line.last() == Some(&b'\r') {
                line.pop();
            }
            // Blank lines are keepalive padding, not frames.
            if line.is_empty() {
                continue;
            }
            return Some(String::from_utf8(line).map_err(|_| CodecError::NotUtf8));
        }
    }

    /// The next complete frame, decoded.
    pub fn next_message<T: DeserializeOwned>(&mut self) -> Option<Result<T, CodecError>> {
        match self.next_frame()? {
            Ok(line) => Some(from_line(&line)),
            Err(e) => Some(Err(e)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::{Deserialize, Serialize};

    #[derive(Debug, PartialEq, Serialize, Deserialize)]
    struct Msg {
        text: String,
        data: Bytes,
    }

    #[test]
    fn base64_round_trips_every_byte_value() {
        for len in 0..=64usize {
            let data: Vec<u8> = (0..len).map(|i| (i * 7 % 256) as u8).collect();
            let enc = base64_encode(&data);
            assert_eq!(base64_decode(&enc).unwrap(), data, "len {len}");
        }
        let all: Vec<u8> = (0..=255u8).collect();
        assert_eq!(base64_decode(&base64_encode(&all)).unwrap(), all);
    }

    #[test]
    fn base64_matches_known_vectors() {
        assert_eq!(base64_encode(b""), "");
        assert_eq!(base64_encode(b"f"), "Zg==");
        assert_eq!(base64_encode(b"fo"), "Zm8=");
        assert_eq!(base64_encode(b"foo"), "Zm9v");
        assert_eq!(base64_encode(b"foobar"), "Zm9vYmFy");
        assert_eq!(base64_decode("Zm9vYmFy").unwrap(), b"foobar");
    }

    #[test]
    fn base64_rejects_junk() {
        for bad in ["Zg=", "Zg===", "Z===", "!!!!", "Zm9vYmF"] {
            assert!(base64_decode(bad).is_err(), "{bad} must not decode");
        }
    }

    #[test]
    fn frames_survive_arbitrary_chunking() {
        // Bytes that would break naive framing: newlines, CR, NUL, high bytes.
        let msgs: Vec<Msg> = (0..5)
            .map(|i| Msg {
                text: format!("line\n{i}\r\ttab"),
                data: Bytes::new(vec![0u8, b'\n', 0xff, b'\r', i as u8]),
            })
            .collect();
        let wire: Vec<u8> = msgs
            .iter()
            .flat_map(|m| to_line(m).unwrap().into_bytes())
            .collect();

        for chunk_size in [1, 2, 3, 7, 64, wire.len()] {
            let mut dec = LineDecoder::new();
            let mut got: Vec<Msg> = Vec::new();
            for chunk in wire.chunks(chunk_size) {
                dec.push(chunk);
                while let Some(m) = dec.next_message::<Msg>() {
                    got.push(m.unwrap());
                }
            }
            assert_eq!(got, msgs, "chunk size {chunk_size}");
            assert_eq!(dec.pending(), 0);
        }
    }

    #[test]
    fn partial_frames_are_held_not_returned() {
        let mut dec = LineDecoder::new();
        dec.push(b"{\"text\":\"hi\",\"da");
        assert!(dec.next_message::<Msg>().is_none());
        assert!(dec.pending() > 0);
        dec.push(b"ta\":\"\"}\n");
        let m = dec.next_message::<Msg>().unwrap().unwrap();
        assert_eq!(m.text, "hi");
    }

    #[test]
    fn blank_lines_are_skipped() {
        let mut dec = LineDecoder::new();
        dec.push(b"\n\r\n{\"text\":\"x\",\"data\":\"\"}\n\n");
        assert_eq!(dec.next_message::<Msg>().unwrap().unwrap().text, "x");
        assert!(dec.next_message::<Msg>().is_none());
    }

    #[test]
    fn oversized_frames_poison_the_stream() {
        let mut dec = LineDecoder::with_limit(16);
        dec.push(&[b'x'; 64]);
        assert!(matches!(
            dec.next_message::<Msg>(),
            Some(Err(CodecError::FrameTooLong))
        ));
        // No pretending we resynchronised on the next newline.
        dec.push(b"\n{\"text\":\"x\",\"data\":\"\"}\n");
        assert!(dec.next_message::<Msg>().is_none());
    }

    #[test]
    fn malformed_json_is_reported_without_losing_the_stream() {
        let mut dec = LineDecoder::new();
        dec.push(b"not json\n{\"text\":\"x\",\"data\":\"\"}\n");
        assert!(dec.next_message::<Msg>().unwrap().is_err());
        assert_eq!(dec.next_message::<Msg>().unwrap().unwrap().text, "x");
    }

    #[test]
    fn bytes_debug_does_not_dump_payloads() {
        let b = Bytes::new(vec![0u8; 4096]);
        assert_eq!(format!("{b:?}"), "Bytes(4096 bytes)");
    }
}
