//! Removing an HTTP message's content encodings.

use std::io::{Read, Write};
use std::process::{Command, Stdio};

use miniz_oxide::inflate::stream::{InflateState, inflate};
use miniz_oxide::{DataFormat, MZError, MZFlush, MZStatus};

/// The bytes a gzip member holds before its deflate stream when no optional field is set.
const GZIP_HEADER: usize = 10;
/// The CRC-32 and length that follow a member's deflate stream.
const GZIP_TRAILER: usize = 8;
/// How many bytes of output each step of the inflater is given.
const CHUNK: usize = 32 * 1024;

/// Feeds `input` to `state` and appends what it yields to `out`: the number of input bytes consumed, and whether the stream reached its final block.
pub fn inflate_into(
    state: &mut InflateState,
    input: &[u8],
    out: &mut Vec<u8>,
) -> Result<(usize, bool), String> {
    let mut consumed = 0;
    let mut chunk = vec![0; CHUNK];
    loop {
        let result = inflate(state, &input[consumed..], &mut chunk, MZFlush::None);
        consumed += result.bytes_consumed;
        out.extend_from_slice(&chunk[..result.bytes_written]);
        match result.status {
            Ok(MZStatus::StreamEnd) => return Ok((consumed, true)),
            // Buf says no further progress is possible with what was given, which is the end of this input rather than a fault.
            Ok(_) | Err(MZError::Buf) => {
                if result.bytes_written < chunk.len() && consumed == input.len() {
                    return Ok((consumed, false));
                }
                if result.bytes_consumed == 0 && result.bytes_written == 0 {
                    return Err("invalid compressed data".to_owned());
                }
            }
            Err(error) => return Err(format!("invalid compressed data: {error:?}")),
        }
    }
}

/// The CRC-32 gzip records over a member's content.
fn crc32(bytes: &[u8]) -> u32 {
    !bytes.iter().fold(!0u32, |crc, &byte| {
        (0..8).fold(crc ^ u32::from(byte), |crc, _| {
            (crc >> 1) ^ (0xedb8_8320 & (crc & 1).wrapping_neg())
        })
    })
}

/// The length of a gzip member's header.
fn gzip_header(input: &[u8]) -> Option<usize> {
    let flags = *input.get(3)?;
    if input.get(..3)? != [0x1f, 0x8b, 8] {
        return None;
    }
    let mut at = GZIP_HEADER;
    if flags & 4 != 0 {
        let extra = input.get(at..at + 2)?;
        at += 2 + usize::from(u16::from_le_bytes([extra[0], extra[1]]));
    }
    for flag in [8, 16] {
        if flags & flag != 0 {
            at += input.get(at..)?.iter().position(|&byte| byte == 0)? + 1;
        }
    }
    if flags & 2 != 0 {
        at += 2;
    }
    (at <= input.len()).then_some(at)
}

/// Every member of a gzip stream, joined, as `zlib.gunzipSync` reads them.
fn gunzip(input: &[u8]) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    let mut rest = input;
    loop {
        let header = gzip_header(rest).ok_or("incorrect gzip header")?;
        let start = out.len();
        let mut state = InflateState::new_boxed(DataFormat::Raw);
        let (consumed, ended) = inflate_into(&mut state, &rest[header..], &mut out)?;
        let trailer = rest
            .get(header + consumed..header + consumed + GZIP_TRAILER)
            .filter(|_| ended)
            .ok_or("unexpected end of gzip data")?;
        let member = &out[start..];
        // The trailer holds the length modulo 2^32.
        if trailer[..4] != crc32(member).to_le_bytes()
            || trailer[4..] != (member.len() as u32).to_le_bytes()
        {
            return Err("incorrect gzip data check".to_owned());
        }
        rest = &rest[header + consumed + GZIP_TRAILER..];
        if !rest.starts_with(&[0x1f, 0x8b]) {
            return Ok(out);
        }
    }
}

/// Runs `zstd -dc` over `input`: the workspace holds no Zstandard decoder, and this is the one tool here that needs one.
fn unzstd(input: &[u8]) -> Result<Vec<u8>, String> {
    let mut child = Command::new("zstd")
        .args(["-d", "-c"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| format!("decoding a zstd body needs the zstd command on PATH: {error}"))?;
    let mut stdin = child.stdin.take().ok_or("zstd has no standard input")?;
    let body = input.to_vec();
    // Written from a thread of its own, so a body larger than the pipe cannot leave both sides waiting.
    let writer = std::thread::spawn(move || stdin.write_all(&body));
    let output = child
        .wait_with_output()
        .map_err(|error| error.to_string())?;
    let written = writer.join().map_err(|_| "writing to zstd panicked")?;
    if !output.status.success() {
        return Err(format!(
            "zstd could not decode the body: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    written.map_err(|error| error.to_string())?;
    Ok(output.stdout)
}

fn decode(encoding: &str, body: &[u8]) -> Result<Vec<u8>, String> {
    match encoding {
        "gzip" | "x-gzip" => gunzip(body),
        "deflate" => {
            let mut out = Vec::new();
            let mut state = InflateState::new_boxed(DataFormat::Zlib);
            let (_, ended) = inflate_into(&mut state, body, &mut out)?;
            ended
                .then_some(out)
                .ok_or_else(|| "unexpected end of deflate data".to_owned())
        }
        "br" => {
            let mut out = Vec::new();
            brotli_decompressor::Decompressor::new(body, CHUNK)
                .read_to_end(&mut out)
                .map_err(|error| format!("invalid brotli data: {error}"))?;
            Ok(out)
        }
        "zstd" => unzstd(body),
        other => Err(format!("unsupported content-encoding: {other}")),
    }
}

/// `body` with the encodings a `content-encoding` header value names removed, a list in reverse of how they were applied. An unsupported encoding is an error, not a pass-through, so an unreadable body is never mistaken for an empty one.
pub fn decode_content(header: &str, body: &[u8]) -> Result<Vec<u8>, String> {
    let encodings: Vec<String> = header
        .split(',')
        .map(|encoding| encoding.trim().to_lowercase())
        .filter(|encoding| !encoding.is_empty() && encoding != "identity")
        .collect();
    encodings
        .iter()
        .rev()
        .try_fold(body.to_vec(), |body, encoding| decode(encoding, &body))
}

#[cfg(test)]
pub mod tests {
    use miniz_oxide::deflate::{compress_to_vec, compress_to_vec_zlib};

    use super::*;

    pub fn gzip(payload: &[u8]) -> Vec<u8> {
        let mut out = vec![0x1f, 0x8b, 8, 0, 0, 0, 0, 0, 0, 3];
        out.extend(compress_to_vec(payload, 6));
        out.extend(crc32(payload).to_le_bytes());
        out.extend((payload.len() as u32).to_le_bytes());
        out
    }

    #[test]
    fn gzip_deflate_and_identity_bodies_are_decoded_and_a_list_in_reverse() {
        let payload = "x".repeat(100_000).into_bytes();
        assert_eq!(decode_content("gzip", &gzip(&payload)).unwrap(), payload);
        assert_eq!(
            decode_content("x-gzip", &[gzip(&payload), gzip(b"more")].concat()).unwrap(),
            [payload.as_slice(), b"more"].concat()
        );
        let zlib = compress_to_vec_zlib(&payload, 6);
        assert_eq!(decode_content("deflate", &zlib).unwrap(), payload);
        assert_eq!(decode_content("identity", &payload).unwrap(), payload);
        assert_eq!(
            decode_content("gzip, deflate", &compress_to_vec_zlib(&gzip(&payload), 6)).unwrap(),
            payload
        );
    }

    #[test]
    fn a_truncated_or_corrupt_body_and_an_unknown_encoding_are_refused() {
        let body = gzip(b"payload");
        assert!(decode_content("gzip", &body[..body.len() - 1]).is_err());
        let mut corrupt = body.clone();
        let last = corrupt.len() - 1;
        corrupt[last] ^= 1;
        assert!(decode_content("gzip", &corrupt).is_err());
        assert_eq!(
            decode_content("compress", b"x").unwrap_err(),
            "unsupported content-encoding: compress"
        );
    }
}
