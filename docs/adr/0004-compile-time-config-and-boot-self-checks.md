# 0004: Compile-time configuration and boot-time self-checks

Status: accepted, 2026-12-12

## Context

The initial festival deployment uses a small fleet (~5 ESP-WROOM-32 gateways), each needing Wi-Fi credentials, the server's `IPv4:port`, and its own bearer token. Building an on-device captive portal or BLE provisioning flow would add substantial attack surface, flash/RAM overhead, and schedule risk. Meanwhile, `#![no_std]` / `#![no_main]` Xtensa firmware cannot run standard host `cargo test` out of the box.

## Decision

- Inject and **validate at compile time** (`const fn` in `src/config.rs`) `WIFI_SSID`, `WIFI_PASSWORD`, `SERVER_ADDR` (`host:port`), and `GATEWAY_TOKEN` via `env!()`; missing or malformed values fail the build before flashing.
- Keep pure modules (`advert`, `config`, `window`, `ingest_codec`) in a `no_std` + `alloc` library target (`src/lib.rs`) verified by both host-runnable `cargo +stable test --lib --target x86_64-unknown-linux-gnu` and boot-time `self_check()` assertions before initializing Wi-Fi or BLE.

## Alternatives

- **Runtime NVS provisioning (CLI / serial menu / captive portal):** Better for large fleets (50+ gateways) where flashing one binary image per fleet is desired, but unnecessary overhead for 5 bench/demo units.
- **Skipping boot self-checks:** Saves a few milliseconds on boot, but allows silent serialization or parser regressions to reach the venue.

## Consequences

- Zero runtime config parsing UI, zero NVS flash code, and guaranteed non-empty env vars at build time.
- Each gateway requires a per-device build/flash because `GATEWAY_TOKEN` is unique per gateway, and firmware binaries must be protected like secrets.
- Parser, aggregation, Base64, HTTP status parsing, and JSON byte-counting bugs fail loudly on boot.
- Moving pure logic into a host-testable library crate later will allow CI `cargo test` alongside boot self-checks.
