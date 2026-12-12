//! Pure HTTP/JSON encoding, Base64, stack chunk buffer, and HTTP response header parsing.

use core::fmt::{self, Write as _};

use crate::window::Sighting;

pub const PATH: &str = "/hackstage.v1.IngestService/ReportSightings";
pub const FIRMWARE_VERSION: &str = env!("CARGO_PKG_VERSION");
pub const MAX_AGE_MS: u32 = 15_000;

/// Fixed-capacity stack buffer implementing `core::fmt::Write` so HTTP streaming avoids heap churn.
pub struct ChunkBuf<const N: usize> {
    buf: [u8; N],
    len: usize,
}

impl<const N: usize> ChunkBuf<N> {
    pub const fn new() -> Self {
        Self { buf: [0; N], len: 0 }
    }

    pub fn as_bytes(&self) -> &[u8] {
        &self.buf[..self.len]
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn remaining(&self) -> usize {
        N - self.len
    }

    pub fn clear(&mut self) {
        self.len = 0;
    }

    pub fn push_str(&mut self, s: &str) -> fmt::Result {
        self.write_str(s)
    }
}

impl<const N: usize> fmt::Write for ChunkBuf<N> {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        let bytes = s.as_bytes();
        if bytes.len() > self.remaining() {
            return Err(fmt::Error);
        }
        self.buf[self.len..self.len + bytes.len()].copy_from_slice(bytes);
        self.len += bytes.len();
        Ok(())
    }
}

pub struct ByteCounter(pub usize);

impl fmt::Write for ByteCounter {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        self.0 += s.len();
        Ok(())
    }
}

pub fn age_ms(s: &Sighting, now_ms: u32) -> u32 {
    now_ms.wrapping_sub(s.last_seen_ms)
}

/// Skips sightings older than 15 s because the server rejects an entire batch containing one.
pub fn fresh(sightings: &[Sighting], now_ms: u32) -> impl Iterator<Item = &Sighting> {
    sightings.iter().filter(move |s| age_ms(s, now_ms) <= MAX_AGE_MS)
}

pub fn write_body(
    w: &mut impl fmt::Write,
    uptime_ms: u64,
    sightings: &[Sighting],
    now_ms: u32,
) -> fmt::Result {
    write_head(w, uptime_ms)?;
    for (i, s) in fresh(sightings, now_ms).enumerate() {
        write_sighting(w, s, now_ms, i == 0)?;
    }
    w.write_str("]}")
}

/// Quotes `uptimeMs` as a decimal string per canonical proto3 JSON uint64 encoding.
pub fn write_head(w: &mut impl fmt::Write, uptime_ms: u64) -> fmt::Result {
    write!(
        w,
        r#"{{"firmwareVersion":"{FIRMWARE_VERSION}","uptimeMs":"{uptime_ms}","sightings":["#
    )
}

pub fn write_sighting(
    w: &mut impl fmt::Write,
    s: &Sighting,
    now_ms: u32,
    first: bool,
) -> fmt::Result {
    let tag = base64(&s.tag);
    write!(
        w,
        r#"{}{{"tag":"{}","rssiMean":{},"rssiMax":{},"count":{},"ageMs":{},"sealedBattery":{}}}"#,
        if first { "" } else { "," },
        core::str::from_utf8(&tag).unwrap(),
        s.rssi_mean(),
        s.rssi_max,
        s.count,
        age_ms(s, now_ms),
        s.sealed_battery,
    )
}

pub fn base64(tag: &[u8; 8]) -> [u8; 12] {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = [b'='; 12];
    for (i, group) in tag.chunks(3).enumerate() {
        let n = group.iter().enumerate().fold(0u32, |n, (j, &b)| n | u32::from(b) << (16 - 8 * j));
        for k in 0..=group.len() {
            out[4 * i + k] = ALPHABET[(n >> (18 - 6 * k) & 0x3F) as usize];
        }
    }
    out
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ResponseHead {
    pub status: u16,
    pub content_length: Option<usize>,
    pub close: bool,
    pub chunked: bool,
}

/// Returns the byte offset immediately after `\r\n\r\n`, if present.
pub fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n").map(|pos| pos + 4)
}

/// Parses HTTP/1.x status line and keep-alive framing headers from a complete header block.
pub fn parse_response_head(headers: &[u8]) -> Option<ResponseHead> {
    let text = core::str::from_utf8(headers).ok()?;
    let mut lines = text.split("\r\n");
    let status_line = lines.next()?;
    let status = parse_status(status_line.as_bytes())?;
    let mut close = status_line.starts_with("HTTP/1.0");
    let mut content_length = None;
    let mut chunked = false;

    for line in lines {
        if line.is_empty() {
            break;
        }
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        let value = value.trim();
        if name.eq_ignore_ascii_case("content-length") {
            content_length = value.parse().ok();
        } else if name.eq_ignore_ascii_case("connection") {
            if contains_ascii_ci(value, "close") {
                close = true;
            } else if contains_ascii_ci(value, "keep-alive") {
                close = false;
            }
        } else if name.eq_ignore_ascii_case("transfer-encoding")
            && contains_ascii_ci(value, "chunked")
        {
            chunked = true;
        }
    }

    Some(ResponseHead { status, content_length, close, chunked })
}

pub fn parse_status(line: &[u8]) -> Option<u16> {
    let rest = line.strip_prefix(b"HTTP/1.")?;
    if !matches!(rest.first(), Some(b'0' | b'1')) || rest.get(1) != Some(&b' ') {
        return None;
    }
    let code = rest.get(2..5)?;
    core::str::from_utf8(code).ok()?.parse().ok()
}

fn contains_ascii_ci(haystack: &str, needle: &str) -> bool {
    let h = haystack.as_bytes();
    let n = needle.as_bytes();
    if n.len() > h.len() {
        return false;
    }
    h.windows(n.len()).any(|w| w.eq_ignore_ascii_case(n))
}

pub fn self_check() {
    assert_eq!(&base64(&[0x8F, 0x1E, 0x5C, 0xA5, 0xEF, 0x4F, 0x23, 0x11]), b"jx5cpe9PIxE=");
    assert_eq!(&base64(&[0xE5, 0xDE, 0xA7, 0x94, 0x51, 0xBF, 0x89, 0xCB]), b"5d6nlFG/ics=");
    assert_eq!(&base64(&[0; 8]), b"AAAAAAAAAAA=");
    assert_eq!(parse_status(b"HTTP/1.1 200 OK\r\n"), Some(200));
    assert_eq!(parse_status(b"HTTP/1.0 400 Bad"), Some(400));
    assert_eq!(parse_status(b"HTTP/1.9 200 OK"), None);
    assert_eq!(parse_status(b"garbage"), None);

    let raw_resp = b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 2\r\n\r\n{}";
    let end = find_header_end(raw_resp).unwrap();
    assert_eq!(&raw_resp[end..], b"{}");
    assert_eq!(
        parse_response_head(&raw_resp[..end]),
        Some(ResponseHead { status: 200, content_length: Some(2), close: false, chunked: false })
    );

    let mut body = ChunkBuf::<128>::new();
    write_body(&mut body, 5, &[], 0).unwrap();
    assert_eq!(
        core::str::from_utf8(body.as_bytes()).unwrap(),
        r#"{"firmwareVersion":"0.1.0","uptimeMs":"5","sightings":[]}"#
    );
    let mut counter = ByteCounter(0);
    write_body(&mut counter, 5, &[], 0).unwrap();
    assert_eq!(counter.0, body.len());
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::advert::Advert;
    use crate::window::Window;

    #[test]
    fn self_check_passes() {
        self_check();
    }

    #[test]
    fn wrapping_age_ms_handles_u32_rollover() {
        let mut w = Window::new();
        w.record(Advert { tag: [1; 8], sealed_battery: 42 }, -60, u32::MAX - 500);
        let (s, _) = w.take();
        assert_eq!(age_ms(&s[0], 500), 1001);
    }

    #[test]
    fn parse_response_head_detects_close_and_chunked() {
        let raw = b"HTTP/1.1 503 Service Unavailable\r\nConnection: close\r\nTransfer-Encoding: chunked\r\n\r\n";
        let end = find_header_end(raw).unwrap();
        assert_eq!(
            parse_response_head(&raw[..end]),
            Some(ResponseHead { status: 503, content_length: None, close: true, chunked: true })
        );
    }

    #[test]
    fn stale_sightings_are_filtered_out() {
        let mut w = Window::new();
        w.record(Advert { tag: [1; 8], sealed_battery: 10 }, -60, 1000);
        w.record(Advert { tag: [2; 8], sealed_battery: 20 }, -70, 15_000);
        let (s, _) = w.take();
        let mut body = ChunkBuf::<512>::new();
        write_body(&mut body, 20_000, &s, 20_000).unwrap();
        let text = core::str::from_utf8(body.as_bytes()).unwrap();
        assert!(!text.contains("AQEBAQEBAQE="));
        assert!(text.contains("AgICAgICAgI="));
    }
}
