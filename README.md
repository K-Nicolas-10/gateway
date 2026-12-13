# gateway

[![CI](https://github.com/K-Nicolas-10/gateway/actions/workflows/ci.yml/badge.svg)](https://github.com/K-Nicolas-10/gateway/actions/workflows/ci.yml) [![License: MIT](https://img.shields.io/badge/license-MIT-green.svg)](LICENSE)

> Part of **BPConnect**, built for Hackstage: [bracelet](https://github.com/K-Nicolas-10/festival-smart-bracelet) → [gateway](https://github.com/K-Nicolas-10/gateway) (this repo) → [dashboard + Wrapped](https://github.com/K-Nicolas-10/hackstage-web)

BLE-to-Wi-Fi gateway firmware for Hackstage / BPConnect festival tracking. Runs on an **ESP32 (ESP-WROOM-32)**, written in `no_std` Rust with Embassy, `embassy-net`, and trouBLE.

Gateways sit around stages, bars, and food courts. Each gateway listens passively for bracelet advertisements, aggregates sightings into 1-second windows, and posts one JSON batch per second over Wi-Fi to the Hackstage ingest API. The server resolves tags and computes zone occupancy.

```text
bracelet ──BLE legacy advert (4 Hz)──▶ gateway (this repo) ──HTTP POST (1 Hz)──▶ Hackstage server
```

<p align="center"><img src="docs/images/live-map.jpg" alt="BPConnect live map with nine gateways, zone counts and arrival warnings" width="820"></p>
<p align="center"><sub>What the gateways feed: the BPConnect live map, here driven by the simulator with 100 bracelets and nine gateways.</sub></p>

The cross-repo wire contract lives in `hackstage-web`: `proto/hackstage/v1/ingest.proto` and `docs/FIRMWARE.md` (referenced from `docs/SPEC.md`).

## What It Does

* **Scans passively and continuously (when Wi-Fi is up).** Never transmits on BLE, leaves duplicate filtering off so packet counts are exact, and pauses scanning while Wi-Fi/DHCP is down so BLE does not starve the Wi-Fi handshake.
* **Filters for Hackstage v2 adverts.** Walks BLE AD structures safely (without assuming fixed offsets) and matches Manufacturer Specific Data with company ID `0xFFFF`, magic `"HS"`, version `0x02`, an 8-byte rotating tag, and 1 sealed telemetry byte.
* **Aggregates per tag per 1 s window.** Computes rounded `rssiMean`, strongest `rssiMax`, packet `count`, and monotonic `last_seen_ms` timestamp using an $O(\log n)$ sorted table (up to 512 unique tags per window, split into disjoint ≤256-tag batches; extra tags are counted and logged). Copies `tag` and `sealedBattery` unchanged without decoding them.
  * *Wire naming note:* The JSON/protobuf field is named `sealedBattery` for contract stability; current bracelet firmware places sealed movement energy (`0..=100` before XOR masking) in this byte. The gateway treats it as an opaque `0..=255` integer.
* **Decoupled sender with HTTP/1.1 Keep-Alive & freshness priority.** A dedicated `sender_task` drains batches independently of the 1 s `Ticker` over a persistent keep-alive TCP socket (`POST /hackstage.v1.IngestService/ReportSightings`, `Authorization: Bearer <token>`).
  * Sends empty batches (`"sightings":[]`) when idle as a 1 Hz server heartbeat (server marks gateway offline after 15 s of silence), without piling up or retrying stale empty heartbeats.
  * Drains newest batches first (`BatchQueue::pop_freshest`) so live positioning receives `<5 s` sightings immediately after a Wi-Fi blip.
  * Retries transient failures once (`MAX_ATTEMPTS = 2`), drops `4xx` rejections immediately (logging up to 128 bytes of sanitized server error text), and caps RAM at 10 batches / 1024 total sightings (~20 KB with compact 20-byte `Sighting` records).
  * Computes `ageMs` at send time (including retries) and drops sightings older than 15 s (`MAX_AGE_MS = 15_000`) because the server rejects any batch containing a stale sighting.
* **Streams the HTTP JSON body from a stack buffer in ~1 KB chunks.** A full 256-tag batch is ~28 KB; dry-running `ByteCounter` for `Content-Length` and streaming from a zero-heap `ChunkBuf<1280>` protects the shared ESP32 heap.
* **Runs BLE + Wi-Fi coexistence with hardware watchdog.** Shares the ESP32's single 2.4 GHz radio via `esp-radio` `coex` (`PowerSaveMode::Minimum`, passive 50 ms / 100 ms scanning) and enables a 30 s `TIMG1` hardware watchdog that resets the board if coexistence stalls the runtime.

## Hardware

* **MCU:** ESP32 / ESP-WROOM-32 (`xtensa-esp32-none-elf`), 2.4 GHz Wi-Fi 4 + BLE 4.2.
* **Serial:** UART0 at 115200 baud for flashing and logging.

## Build and Flash

### Prerequisites

Install the Xtensa Rust toolchain (`channel = "esp"`, pinned in [rust-toolchain.toml](rust-toolchain.toml)) and `espflash`:

```sh
cargo install espup espflash --locked
espup install --targets esp32
. ~/export-esp.sh
```

### Compile-Time Configuration

Settings are compiled into the firmware via environment variables (refuses to compile if missing):

| Variable | Example | Meaning |
| --- | --- | --- |
| `WIFI_SSID` | `hackstage` | 2.4 GHz WPA2-Personal network (ESP32 has no 5 GHz radio) |
| `WIFI_PASSWORD` | `…` | Wi-Fi passphrase |
| `SERVER_ADDR` | `192.168.1.10:8080` or `ingest.local:8080` | Server `host:port` (IPv4 literal or DNS hostname; validated at compile time) |
| `GATEWAY_TOKEN` | `hsg_…` | Bearer token printed once when creating the gateway on the server (`make -s gateways ARGS="create <name> <x> <y>"`) |

### Flash and Monitor

```sh
WIFI_SSID=hackstage WIFI_PASSWORD=… SERVER_ADDR=192.168.1.10:8080 GATEWAY_TOKEN=… \
  cargo run --release
```

`.cargo/config.toml` runs `espflash flash --monitor` automatically. Each gateway requires its own token, so build once per unit.

> **Security:** The Wi-Fi password and `GATEWAY_TOKEN` are embedded in the binary. Treat flashed boards and `.bin`/ELF build artifacts like credentials, and keep `.env` files out of git.

## Serial Log

On boot, `advert`, `window`, and `ingest` run assert-based self-checks (spec advert parsing, window aggregation/rounding, base64, HTTP status parsing, JSON body & byte counter parity). Any failure panics immediately before initializing radios.

```text
self-check passed, firmware 0.1.0
wifi connected to hackstage
ble scanning
window: 3 tags, 412 adverts heard, 0 batches queued
sent 3 sightings in 38 ms
```

`adverts heard` counts *every* BLE advertisement received in that second (not just bracelets) and is useful for gauging 2.4 GHz congestion at the venue. Neither raw tags nor request bodies are logged.

## Testing Without Bracelets

In `hackstage-web`, generate test advertisement bytes for a registered bracelet:

```sh
make bracelets ARGS="advert ID [COUNTER] [BATTERY]"
```

Advertise those bytes from a phone running **nRF Connect** (Android, Advertiser tab) and the gateway will detect and forward it identically to a physical bracelet.

## Host Unit Tests

Pure protocol, config validation, windowing/queue, Base64, and HTTP codec modules live in `src/lib.rs` and run directly on the host without ESP32 hardware:

```sh
cargo +stable test --lib --target x86_64-unknown-linux-gnu
```

## Known Limits

* **Plain HTTP only (no TLS yet):** Supports IPv4 literals and DNS hostnames over HTTP/1.1 Keep-Alive. Suitable for trusted local/bench Wi-Fi networks; add TLS (`embedded-tls` + CA trust config) before deploying over untrusted WAN links.
* **Unstable `esp-radio` coexistence:** Wi-Fi/BLE coexistence is still marked unstable in `esp-radio`; the 30 s `TIMG1` hardware watchdog recovers automatically from runtime/sender stalls.
* **Window cap:** Up to 512 unique tags per 1 s window (split into two disjoint 256-tag batches); additional tags in the same second are dropped and logged.

## Repository Layout

| Path | Description |
| --- | --- |
| [src/lib.rs](src/lib.rs) | `no_std` + `alloc` library root exposing host-testable pure modules |
| [src/advert.rs](src/advert.rs) | Zero-dependency bounds-checked BLE AD structure walker and Hackstage v2 parser |
| [src/config.rs](src/config.rs) | Compile-time validation for SSID, password, token, and `host:port` |
| [src/window.rs](src/window.rs) | Compact 20-byte `Sighting`, sorted `Window` (`O(log n)`), batch splitter, freshness-first `BatchQueue` |
| [src/ingest_codec.rs](src/ingest_codec.rs) | Zero-heap `ChunkBuf`, `ByteCounter`, canonical proto3 JSON writer, Base64, HTTP response header parser |
| [src/ingest.rs](src/ingest.rs) | Persistent HTTP/1.1 Keep-Alive `TcpSocket` client with DNS resolution and error snippet logging |
| [src/main.rs](src/main.rs) | Boot, heap reclamation, `TIMG1` watchdog, Wi-Fi/net/BLE/sender Embassy tasks, 1 s window ticker |
| [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) | Detailed task topology, memory layout, coexistence rules, wire format, and failure modes |
| [docs/adr/](docs/adr/README.md) | Architecture Decision Records |
| [AGENTS.md](AGENTS.md) | Coding conventions, interoperability invariants, and contributor/agent guide |

## License

[MIT](LICENSE)
