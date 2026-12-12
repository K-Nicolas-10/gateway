# AGENTS.md

Guide for contributors and AI agents working on `gateway` (`hackstage-gateway`).

## System Role

This firmware runs on an **ESP32 (ESP-WROOM-32)** gateway. It passively scans BLE 4.2 advertisements for Hackstage v2 bracelet tags, aggregates sightings into 1-second windows, and posts one ConnectRPC unary JSON batch per second over Wi-Fi to `hackstage-web`.

The full ecosystem consists of three repositories:
1. `bracelet` — BLE transmitter (ESP32-C6, Rust).
2. `gateway` (this repo) — BLE passive scanner and HTTP batch forwarder (ESP-WROOM-32, Rust).
3. `hackstage-web` — Go ConnectRPC server, PostgreSQL storage, and React dashboard.

Authoritative cross-repo contract: `hackstage-web/proto/hackstage/v1/ingest.proto` and `hackstage-web/docs/FIRMWARE.md`.

## Non-Negotiable Interoperability Invariants

Do **not** change any of the following without coordinating updates across `bracelet`, `gateway`, and `hackstage-web`:

1. **BLE v2 advert parsing (`src/advert.rs`):**
   * Walk length-prefixed BLE AD structures safely (stop on malformed/truncated structures; do not assume Flags is at byte 0).
   * Match `ManufacturerSpecificData` with company ID `0xFFFF` and a 12-byte payload: `b"HS"`, version `0x02`, 8-byte `tag`, 1-byte `sealed_battery`.
   * Copy `tag` and `sealed_battery` verbatim. Never decode them on the gateway.
   * Note: `sealed_battery` / JSON `sealedBattery` carries the bracelet's sealed movement energy (`0..=100` before XOR), but the wire field name MUST remain `sealedBattery`.
2. **ConnectRPC HTTP/JSON endpoint (`src/ingest.rs`):**
   * `POST /hackstage.v1.IngestService/ReportSightings`
   * Headers: `Authorization: Bearer <token>`, `Content-Type: application/json`, accurate `Content-Length`.
   * Exact JSON keys: `firmwareVersion`, `uptimeMs`, `sightings` (`tag`, `rssiMean`, `rssiMax`, `count`, `ageMs`, `sealedBattery`).
   * `tag` must be standard padded Base64 of the 8 raw bytes (always 12 ASCII chars, e.g. `5d6nlFG/ics=`).
3. **Server validation bounds (`hackstage-web/internal/ingest/validate.go`):**
   Violating any of these triggers HTTP `400` and rejects the **entire** batch:
   * `firmwareVersion`: ≤ 64 UTF-8 bytes.
   * `uptimeMs`: `0..=i64::MAX`.
   * `sightings`: ≤ 256 items, unique by `tag`.
   * `rssiMean`: `-127..=0`.
   * `rssiMax`: `rssiMean..=0` (`rssi_mean()` rounding must never exceed `rssi_max`).
   * `count`: `1..=i32::MAX`.
   * `ageMs`: `0..=15_000` (computed at send time, including retries; drop older sightings before sending).
   * `sealedBattery`: `0..=255`.
4. **Heartbeat cadence:** Send a batch every 1 second even when `sightings` is empty (`[]`). The server marks a gateway offline after 15 seconds without a valid request.
5. **Privacy rules:** Never store, transmit, or log BLE MAC addresses. Never log raw bracelet tags, request bodies, Wi-Fi passwords, or `GATEWAY_TOKEN`.

## Radio Coexistence Guardrails

The ESP32 shares a single 2.4 GHz radio between Wi-Fi and BLE (`esp-radio` `coex`):

* Keep Wi-Fi `PowerSaveMode::Minimum` enabled (`src/main.rs`). Without modem sleep, BLE scanning starves.
* Keep BLE scanning passive (`active: false`) with duplicate filtering disabled (counts need every packet) and `window < interval` (`50 ms / 100 ms`). Continuous scanning (`window == interval`) starves Wi-Fi association and DHCP.
* Keep BLE scanning paused while `!net.is_config_up()` (wait for DHCP before scanning, drop scan session on link/config down).
* Respect the tight ESP32 heap: never buffer a full 256-tag JSON payload (~28 KB) in RAM. Keep two-pass streaming (`ByteCounter` + small chunks).

## Codebase Map

* `src/lib.rs` — Pure `no_std` + `alloc` library target for host unit tests (`advert`, `config`, `window`, `ingest_codec`).
* `src/advert.rs` — Zero-dependency bounds-checked BLE AD structure walker and Hackstage v2 matcher.
* `src/config.rs` — Compile-time `const fn` validators for `WIFI_SSID`, `WIFI_PASSWORD`, `SERVER_ADDR` (`host:port`), and `GATEWAY_TOKEN`.
* `src/window.rs` — Compact 20-byte `Sighting`, sorted `Window` (`O(log n)` lookup, 512-tag cap + drop counter), `split_batches` (≤256 per batch), freshness-first `BatchQueue` (10 batches / 1024 sightings cap).
* `src/ingest_codec.rs` — Stack `ChunkBuf`, `ByteCounter`, canonical proto3 JSON (`"uptimeMs":"..."`), `ageMs` & 15 s staleness filter, Base64, HTTP/1.x response header parser.
* `src/ingest.rs` — Persistent HTTP/1.1 Keep-Alive `TcpSocket` client with DNS + IPv4 support, body draining, and sanitized error body snippets.
* `src/main.rs` — `#[esp_hal::main]`, UART logging, reclaimed bootloader RAM + 24 KB heap, `self_check()`, `TIMG1` 30 s hardware watchdog, Wi-Fi + `embassy-net` (`StackResources<5>`) + `trouble-host`, `wifi_task`, `net_task`, `ble_task`, decoupled `sender_task`, `Collector`, and 1 s `Ticker`.

## Build and Verification

* Run host unit tests for pure logic (no ESP32 required):
  ```sh
  cargo +stable test --lib --target x86_64-unknown-linux-gnu
  ```
* Target builds require the Xtensa `esp` toolchain (`rust-toolchain.toml`) and environment setup:
  ```sh
  . ~/export-esp.sh
  WIFI_SSID=test WIFI_PASSWORD=testpass SERVER_ADDR=127.0.0.1:8080 GATEWAY_TOKEN=hsg_test \
    cargo check --release
  ```
* Self-checks also run on target at every boot.
* Keep the crate free of `unsafe`.

## Comments

Follow the project-wide style from `hackstage-web/AGENTS.md`:

* Default: no comments. Clear names replace them.
* Write a comment only when the code cannot show the reason: a non-obvious decision/trade-off, a workaround with an issue link, or an external hardware/spec constraint.
* Never write changelog comments ("now uses X", "fixed Y").
* Use Simplified Technical English: one idea per sentence (max 20 words), active voice, present tense, say why not what, no filler ("basically", "simply", "note that").

## Git

* Commits: Conventional Commits, imperative, max 72 characters.
* Scope is the module or area (e.g., `fix(ingest): ...`, `feat(window): ...`, `docs: ...`).
