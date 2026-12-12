//! Persistent HTTP/1.1 keep-alive ConnectRPC client over embassy-net TCP + DNS.

use core::fmt::Write as _;
use core::net::{Ipv4Addr, SocketAddrV4};

use embassy_net::{
    Stack,
    dns::DnsQueryType,
    tcp::{State, TcpSocket},
};
use embassy_time::{Duration, Instant};
use hackstage_gateway::{
    ingest_codec::{
        ByteCounter, ChunkBuf, PATH, ResponseHead, find_header_end, fresh, parse_response_head,
        write_body, write_head, write_sighting,
    },
    window::Sighting,
};
use log::warn;

const TIMEOUT: Duration = Duration::from_secs(3);
/// Leaves room for a full ~130-byte sighting before flushing to TCP.
const FLUSH_THRESHOLD: usize = 1024;
const CHUNK_BUF_SIZE: usize = 1280;

// Logs read the fields through Debug.
#[allow(dead_code)]
#[derive(Debug)]
pub enum Error {
    Dns,
    Connect,
    Io,
    BadResponse,
    Status(u16),
}

pub struct Server {
    pub host: &'static str,
    pub port: u16,
    pub host_header: &'static str,
    pub token: &'static str,
}

/// Posts one batch over a reusable HTTP/1.1 keep-alive TCP socket.
/// Transparently reconnects once if a reused idle socket was closed by the server.
pub async fn post(
    stack: Stack<'_>,
    socket: &mut TcpSocket<'_>,
    server: &Server,
    sightings: &[Sighting],
) -> Result<(), Error> {
    let reused = socket.state() == State::Established && socket.may_send() && socket.may_recv();
    if !reused {
        connect(stack, socket, server).await?;
    }

    match send_once(socket, server, sightings).await {
        Ok(()) => Ok(()),
        Err(Error::Io | Error::BadResponse) if reused => {
            socket.abort();
            connect(stack, socket, server).await?;
            send_once(socket, server, sightings).await
        }
        Err(e) => {
            if !matches!(e, Error::Status(_)) {
                socket.abort();
            }
            Err(e)
        }
    }
}

async fn connect(stack: Stack<'_>, socket: &mut TcpSocket<'_>, server: &Server) -> Result<(), Error> {
    if socket.state() != State::Closed {
        socket.abort();
    }
    let ip = resolve_ipv4(stack, server.host).await?;
    socket.set_timeout(Some(TIMEOUT));
    socket.connect(SocketAddrV4::new(ip, server.port)).await.map_err(|_| Error::Connect)
}

async fn resolve_ipv4(stack: Stack<'_>, host: &str) -> Result<Ipv4Addr, Error> {
    if let Ok(ip) = host.parse::<Ipv4Addr>() {
        return Ok(ip);
    }
    let addrs = stack.dns_query(host, DnsQueryType::A).await.map_err(|_| Error::Dns)?;
    addrs
        .into_iter()
        .find_map(|addr| match addr {
            embassy_net::IpAddress::Ipv4(ip) => Some(ip),
        })
        .ok_or(Error::Dns)
}

async fn send_once(
    socket: &mut TcpSocket<'_>,
    server: &Server,
    sightings: &[Sighting],
) -> Result<(), Error> {
    let now = Instant::now();
    let uptime_ms = now.as_millis();
    let now_ms = uptime_ms as u32;

    // Count the body first, then stream it from a stack buffer in ~1 KB chunks.
    // A full batch is about 28 KB, and Wi-Fi and BLE already share the ESP32 heap.
    let mut body_len = ByteCounter(0);
    write_body(&mut body_len, uptime_ms, sightings, now_ms).ok();

    let mut piece = ChunkBuf::<CHUNK_BUF_SIZE>::new();
    write!(
        piece,
        "POST {PATH} HTTP/1.1\r\nHost: {}\r\nAuthorization: Bearer {}\r\n\
         Content-Type: application/json\r\nContent-Length: {}\r\nConnection: keep-alive\r\n\r\n",
        server.host_header, server.token, body_len.0,
    )
    .map_err(|_| Error::Io)?;
    if piece.len() >= FLUSH_THRESHOLD {
        write_all(socket, piece.as_bytes()).await?;
        piece.clear();
    }

    write_head(&mut piece, uptime_ms).map_err(|_| Error::Io)?;
    for (i, s) in fresh(sightings, now_ms).enumerate() {
        if piece.len() >= FLUSH_THRESHOLD {
            write_all(socket, piece.as_bytes()).await?;
            piece.clear();
        }
        write_sighting(&mut piece, s, now_ms, i == 0).map_err(|_| Error::Io)?;
    }
    if piece.remaining() < 2 {
        write_all(socket, piece.as_bytes()).await?;
        piece.clear();
    }
    piece.push_str("]}").map_err(|_| Error::Io)?;
    write_all(socket, piece.as_bytes()).await?;
    socket.flush().await.map_err(|_| Error::Io)?;

    let (head, err_snippet) = read_response(socket).await?;
    if head.close || head.content_length.is_none() || head.chunked {
        socket.close();
    }
    match head.status {
        200 => Ok(()),
        code => {
            if !err_snippet.is_empty() {
                warn!("server {}: {}", code, err_snippet.as_str());
            }
            Err(Error::Status(code))
        }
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

struct Snippet {
    buf: [u8; 128],
    len: usize,
}

impl Snippet {
    const fn new() -> Self {
        Self { buf: [0; 128], len: 0 }
    }

    fn push_sanitized(&mut self, bytes: &[u8]) {
        for &b in bytes {
            if self.len >= self.buf.len() {
                break;
            }
            self.buf[self.len] = if b.is_ascii_graphic() || b == b' ' { b } else { b' ' };
            self.len += 1;
        }
    }

    fn is_empty(&self) -> bool {
        self.len == 0
    }

    fn as_str(&self) -> &str {
        core::str::from_utf8(&self.buf[..self.len]).unwrap_or("")
    }
}

async fn read_response(socket: &mut TcpSocket<'_>) -> Result<(ResponseHead, Snippet), Error> {
    let mut buf = [0u8; 512];
    let mut len = 0;
    let header_end = loop {
        if let Some(end) = find_header_end(&buf[..len]) {
            break end;
        }
        if len == buf.len() {
            return Err(Error::BadResponse);
        }
        match socket.read(&mut buf[len..]).await {
            Ok(0) | Err(_) => return Err(Error::BadResponse),
            Ok(n) => len += n,
        }
    };

    let head = parse_response_head(&buf[..header_end]).ok_or(Error::BadResponse)?;
    let mut snippet = Snippet::new();
    let tail = &buf[header_end..len];
    if head.status != 200 {
        snippet.push_sanitized(tail);
    }

    // Drain the full Content-Length body so the keep-alive stream stays aligned for the next POST.
    if let Some(content_length) = head.content_length {
        let mut remaining = content_length.saturating_sub(tail.len());
        let mut drain = [0u8; 128];
        while remaining > 0 {
            let want = remaining.min(drain.len());
            match socket.read(&mut drain[..want]).await {
                Ok(0) | Err(_) => return Err(Error::Io),
                Ok(n) => {
                    if head.status != 200 {
                        snippet.push_sanitized(&drain[..n]);
                    }
                    remaining -= n;
                }
            }
        }
    } else if head.status != 200 && snippet.is_empty() {
        let mut drain = [0u8; 128];
        if let Ok(n) = socket.read(&mut drain).await {
            snippet.push_sanitized(&drain[..n]);
        }
    }

    Ok((head, snippet))
}
