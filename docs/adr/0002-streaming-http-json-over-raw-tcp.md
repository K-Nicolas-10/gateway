# 0002: Two-pass streaming ConnectRPC JSON over raw `embassy-net` TCP

Status: accepted, 2026-12-12

## Context

The gateway posts sightings to `hackstage-web`'s ConnectRPC `IngestService.ReportSightings` endpoint once per second (see `hackstage-web/docs/adr/0001-gateway-ingest-over-http.md`). A worst-case batch of 256 sightings serializes to roughly 28 KB of JSON. On the ESP32, Wi-Fi and BLE coexistence already consume most available heap, so allocating a 28 KB serialization buffer (plus a heavy HTTP/serde stack) risks out-of-memory panics.

## Decision

- Implement a minimal HTTP/1.1 **Keep-Alive** client directly over `embassy_net::tcp::TcpSocket` (`src/ingest.rs` + `src/ingest_codec.rs`) with a 3-second timeout, DNS + IPv4 support (`embassy-net` `dns` feature), full response body draining, and no `serde` or HTTP client framework dependency.
- Use a two-pass streaming serializer against a single `Instant::now()` snapshot:
  1. Dry-run `write_body` into a `ByteCounter` implementing `core::fmt::Write` to compute the exact `Content-Length`.
  2. Write HTTP headers and stream canonical proto3 JSON (`"uptimeMs":"..."`) from a fixed stack `ChunkBuf<1280>` (zero heap allocations) in ~1 KB chunks.
- Encode 8-byte tags with an inline zero-allocation Base64 helper (`[u8; 8] -> [u8; 12]`).
- Keep plain HTTP for local/bench networks (TLS deferred until server certificates and CA trust provisioning are defined).

## Alternatives

- **Serialize into a single `String` with `serde_json`:** Simpler code, but requires ~28 KB of contiguous heap per full batch plus binary size overhead.
- **`Transfer-Encoding: chunked`:** Avoids pass 1 (`ByteCounter`), but adds chunk framing complexity; pass 1 is pure integer/string-length arithmetic and takes microseconds.
- **Protobuf binary encoding (`application/proto`):** Smaller wire payload, but JSON makes bench debugging with `curl` trivial and ConnectRPC supports both natively.
- **HTTPS with `embedded-tls` + DNS:** Required for untrusted networks (`hackstage-web/docs/FIRMWARE.md`), deferred from the initial LAN prototype due to RAM and certificate provisioning overhead.

## Consequences

- Peak serialization buffer stays around ~1.2 KB regardless of whether a batch holds 0 or 256 sightings.
- Zero external JSON, HTTP, or Base64 crates are required.
- Plain HTTP and IPv4-only addressing restrict current deployment to trusted local Wi-Fi networks until TLS and DNS are added.
