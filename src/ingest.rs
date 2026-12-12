use alloc::string::String;
use core::fmt::Write as _;
use core::net::SocketAddrV4;

use embassy_net::{Stack, tcp::TcpSocket};
use embassy_time::{Duration, Instant};

use crate::window::Sighting;

const PATH: &str = "/hackstage.v1.IngestService/ReportSightings";
const FIRMWARE_VERSION: &str = env!("CARGO_PKG_VERSION");
const MAX_AGE_MS: u64 = 15_000;
const TIMEOUT: Duration = Duration::from_secs(3);

// Logs read the fields through Debug.
#[allow(dead_code)]
#[derive(Debug)]
pub enum Error {
    Connect,
    Io,
    BadResponse,
    Status(u16),
}

pub struct Server {
    pub addr: SocketAddrV4,
    pub host: &'static str,
    pub token: &'static str,
}

/// Post sends one batch as a Connect unary JSON call.
/// It computes ageMs from `Instant::now()`, so a retried batch carries correct ages.
pub async fn post(stack: Stack<'_>, server: &Server, sightings: &[Sighting]) -> Result<(), Error> {
    let mut rx = [0; 256];
    let mut tx = [0; 1536];
    let mut socket = TcpSocket::new(stack, &mut rx, &mut tx);
    socket.set_timeout(Some(TIMEOUT));
    socket.connect(server.addr).await.map_err(|_| Error::Connect)?;

    let now = Instant::now();
    let uptime_ms = now.as_millis();
    // Count the body first, then stream it in small pieces.
    // A full batch is about 28 KB, and Wi-Fi and BLE already share the heap.
    let mut body_len = ByteCounter(0);
    write_body(&mut body_len, uptime_ms, sightings, now).ok();

    let mut piece = String::new();
    write!(
        piece,
        "POST {PATH} HTTP/1.1\r\nHost: {}\r\nAuthorization: Bearer {}\r\n\
         Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        server.host, server.token, body_len.0,
    )
    .ok();
    write_head(&mut piece, uptime_ms).ok();
    for (i, s) in fresh(sightings, now).enumerate() {
        write_sighting(&mut piece, s, now, i == 0).ok();
        if piece.len() >= 1024 {
            write_all(&mut socket, piece.as_bytes()).await?;
            piece.clear();
        }
    }
    piece.push_str("]}");
    write_all(&mut socket, piece.as_bytes()).await?;
    socket.flush().await.map_err(|_| Error::Io)?;

    let status = read_status(&mut socket).await;
    socket.close();
    match status? {
        200 => Ok(()),
        code => Err(Error::Status(code)),
    }
}

async fn write_all(socket: &mut TcpSocket<'_>, mut data: &[u8]) -> Result<(), Error> {
    while !data.is_empty() {
        match socket.write(data).await {
            Ok(0) | Err(_) => return Err(Error::Io),
            Ok(n) => data = &data[n..],
        }
    }
    Ok(())
}

async fn read_status(socket: &mut TcpSocket<'_>) -> Result<u16, Error> {
    let mut buf = [0; 16];
    let mut len = 0;
    while len < 12 {
        match socket.read(&mut buf[len..]).await {
            Ok(0) | Err(_) => return Err(Error::BadResponse),
            Ok(n) => len += n,
        }
    }
    parse_status(&buf[..len]).ok_or(Error::BadResponse)
}

fn parse_status(line: &[u8]) -> Option<u16> {
    let rest = line.strip_prefix(b"HTTP/1.")?.get(2..5)?;
    core::str::from_utf8(rest).ok()?.parse().ok()
}

fn age_ms(s: &Sighting, now: Instant) -> u64 {
    now.saturating_duration_since(s.last_seen).as_millis()
}

fn write_body(
    w: &mut impl core::fmt::Write,
    uptime_ms: u64,
    sightings: &[Sighting],
    now: Instant,
) -> core::fmt::Result {
    write_head(w, uptime_ms)?;
    for (i, s) in fresh(sightings, now).enumerate() {
        write_sighting(w, s, now, i == 0)?;
    }
    w.write_str("]}")
}

/// Fresh skips sightings older than 15 s. The server rejects the whole batch for one of them.
fn fresh(sightings: &[Sighting], now: Instant) -> impl Iterator<Item = &Sighting> {
    sightings.iter().filter(move |s| age_ms(s, now) <= MAX_AGE_MS)
}

fn write_head(w: &mut impl core::fmt::Write, uptime_ms: u64) -> core::fmt::Result {
    write!(w, r#"{{"firmwareVersion":"{FIRMWARE_VERSION}","uptimeMs":{uptime_ms},"sightings":["#)
}

fn write_sighting(
    w: &mut impl core::fmt::Write,
    s: &Sighting,
    now: Instant,
    first: bool,
) -> core::fmt::Result {
    let tag = base64(&s.tag);
    write!(
        w,
        r#"{}{{"tag":"{}","rssiMean":{},"rssiMax":{},"count":{},"ageMs":{},"sealedBattery":{}}}"#,
        if first { "" } else { "," },
        core::str::from_utf8(&tag).unwrap(),
        s.rssi_mean(),
        s.rssi_max,
        s.count,
        age_ms(s, now),
        s.sealed_battery,
    )
}

struct ByteCounter(usize);

impl core::fmt::Write for ByteCounter {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        self.0 += s.len();
        Ok(())
    }
}

fn base64(tag: &[u8; 8]) -> [u8; 12] {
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

pub fn self_check() {
    assert_eq!(&base64(&[0x8F, 0x1E, 0x5C, 0xA5, 0xEF, 0x4F, 0x23, 0x11]), b"jx5cpe9PIxE=");
    assert_eq!(&base64(&[0; 8]), b"AAAAAAAAAAA=");
    assert_eq!(parse_status(b"HTTP/1.1 200 OK\r\n"), Some(200));
    assert_eq!(parse_status(b"HTTP/1.1 400 Bad"), Some(400));
    assert_eq!(parse_status(b"garbage"), None);

    let mut body = String::new();
    write_body(&mut body, 5, &[], Instant::from_millis(0)).unwrap();
    assert_eq!(body, r#"{"firmwareVersion":"0.1.0","uptimeMs":5,"sightings":[]}"#);
    let mut counter = ByteCounter(0);
    write_body(&mut counter, 5, &[], Instant::from_millis(0)).unwrap();
    assert_eq!(counter.0, body.len());
}
