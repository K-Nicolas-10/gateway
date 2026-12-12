# Architecture — `gateway` (`hackstage-gateway`)

Technical reference for the ESP32 (ESP-WROOM-32) BLE-to-Wi-Fi gateway firmware.

## 1. System Context & Data Flow

```text
┌─────────────────────────────────────────────────────────────────────────┐
│                     ESP32 (hackstage-gateway)                           │
│                                                                         │
│  BLE 4.2 Radio ──▶ ble_task (trouBLE passive scanner, 50/100 ms)        │
│                       │                                                 │
│                       ▼ EventHandler::on_adv_reports                    │
│                   advert::parse() ──(Hackstage v2?)──▶ WINDOW (Mutex)   │
│                                                           │             │
│                                            take() every 1s│             │
│                                                           ▼             │
│  Wi-Fi Radio ◀──▶ net_task (embassy-net) ◀── main() VecDeque (max 10)   │
│       ▲                ▲                         │                      │
│       │                │                         ▼                      │
│   wifi_task       DHCPv4/TCP              ingest::post()                │
│  (reconnect)       (3 sockets)         (2-pass streaming JSON)          │
└──────────────────────────────────────────────────┬──────────────────────┘
                                                   │ HTTP/1.1 POST 1/s
                                                   ▼
                                     Hackstage Server (ConnectRPC)
```

## 2. Memory & Peripheral Budget

| Resource | Configuration | Purpose |
| --- | --- | --- |
| UART0 | `esp_log::init_uart!` | Serial logs at 115200 baud (`ESP_LOG=info`) |
| Reclaimed RAM | `esp_bootloader_esp_idf::RECLAIMED_MEMORY_SIZE` | Primary heap region freed after bootloader exits (required for BLE + Wi-Fi coex) |
| Extra heap | `24 * 1024` bytes | Secondary heap region via `esp_alloc` |
| `TIMG0.timer0` | `esp_rtos::start` | Embassy / RTOS timer tick source |
| `TIMG1.wdt` | `MwdtStage::Stage0` (30 s) | Hardware watchdog; resets ESP32 if main or `sender_task` stalls |
| `BT` + `WIFI` | `esp-radio` (`ble`, `wifi`, `coex`) | Shared 2.4 GHz radio hardware |
| `RNG` | Hardware RNG | 64-bit seed for `embassy-net` TCP/DHCP/DNS stack |
| `StackResources<5>` | `StaticCell` | Socket slots for `embassy-net` (DHCP + DNS + persistent TCP + closing sockets) |
| `HostResources<_, 1, 1>` | `trouble-host` | BLE host packet pool & connection/channel buffers |

## 3. Boot Sequence (`src/main.rs`)

1. **HAL, UART, heap:** Initializes `esp_hal`, UART logging, reclaimed bootloader RAM heap, and 24 KB extra heap.
2. **Self-checks:** Calls `advert::self_check()`, `window::self_check()`, and `ingest::self_check()`. Panics immediately on mismatch.
3. **Server config:** Parses compile-time `SERVER_ADDR` into `SocketAddrV4` (`IPv4:port`) and pairs it with `GATEWAY_TOKEN`.
4. **Radio & network init:**
   * Starts `esp_rtos` on `TIMG0.timer0`.
   * Initializes `BleConnector` on `peripherals.BT`.
   * Configures `WifiController` as WPA2-Personal station (`WIFI_SSID` / `WIFI_PASSWORD`) and enables `PowerSaveMode::Minimum` (modem sleep for coexistence).
   * Creates `embassy_net` DHCPv4 stack seeded from hardware `Rng`.
5. **Task spawn:** Spawns `wifi_task`, `net_task`, and `ble_task`, then enters the 1-second batch/send loop in `main()`.

## 4. Embassy Task Topology

### `wifi_task` (`src/main.rs`)
Infinite reconnect loop: calls `wifi.connect_async()`, logs connection, awaits `wait_for_disconnect_async()`, logs disconnect, sleeps 5 s, and retries.

### `net_task` (`src/main.rs`)
Runs `embassy_net::Runner::run()` continuously to service Wi-Fi Ethernet frames, DHCPv4 lease state, and TCP timers.

### `ble_task` (`src/main.rs`)
Drives `trouble-host` with two concurrent futures via `join`:
1. `runner.run_with_handler(&Collector)` — processes HCI events and invokes `Collector::on_adv_reports`.
2. Scan lifecycle loop:
   * Awaits `net.wait_config_up()` (valid DHCPv4 lease) before scanning so BLE does not slow Wi-Fi association or DHCP.
   * Starts passive scanning (`active: false`, `interval: 100 ms`, `window: 50 ms`, duplicate filtering off).
   * Awaits `select(net.wait_config_down(), net.wait_link_down())`, drops the scan session to pause BLE, and loops.
3. Panics if `runner` ever returns unexpectedly.

### `main` 1-Second Windowing & Watchdog Loop (`src/main.rs`)
Runs on `Ticker::every(Duration::from_secs(1))` completely decoupled from HTTP I/O:
1. Checks `SENDER_ALIVE_MS` and feeds `timg1.wdt` if `sender_task` made progress within `25 s` (otherwise withholds feed so the 30 s hardware watchdog resets a wedged board).
2. Drains `(sightings, dropped)` from `WINDOW` inside `critical_section::with(...)` and swaps `ADVERTS_HEARD` to `0`.
3. Splits `sightings` into disjoint `<= 256`-tag batches via `split_batches()` (always at least one empty heartbeat batch when quiet), pushes them into `QUEUE` (`BatchQueue`), logs window stats (including any drops), and signals `QUEUE_READY`.

### `sender_task` (`src/main.rs`)
Owns a persistent `TcpSocket` (`rx = [0; 512]`, `tx = [0; 1536]`) and runs independently of the 1 s ticker:
1. Updates `SENDER_ALIVE_MS` on every loop turn (and wakes every 5 s while idle so empty venues or Wi-Fi outages never trigger false watchdog resets).
2. When Wi-Fi/DHCP is down, aborts the socket and waits for `stack.wait_config_up()`.
3. Pops the **freshest** batch (`QUEUE.pop_freshest()`), posts via `ingest::post()`, and logs elapsed ms on `Ok(())`.
4. On `Err(e)`: increments `attempts`, drops immediately on HTTP `400..=499`, or requeues non-empty batches for 1 retry (`requeue_retry`) followed by a 1 s backoff.

## 5. Module Details

### `src/advert.rs` — BLE AD Parser
* Zero-dependency bounds-checked walker over length-prefixed BLE AD structures; stops immediately at length `0` or truncated lengths.
* Matches AD length `15`, type `0xFF`, little-endian company ID `0xFFFF`, `b"HS"`, version `0x02`, 8-byte `tag`, and 1-byte `sealed_battery`.

### `src/window.rs` — Sorted Aggregator & Freshness-First `BatchQueue`
* Compact 20-byte `Sighting` (`const` asserted): `tag: [u8; 8]`, `last_seen_ms: u32`, `rssi_sum: i32`, `count: u16`, `rssi_max: i8`, `sealed_battery: u8`.
* `Window::record(advert, rssi, now_ms)` ignores RSSI outside `-127..=0`, uses `binary_search_by_key` ($O(\log n)$) inside the critical section, caps at `MAX_WINDOW_SIGHTINGS = 512`, and increments `dropped` on overflow.
* `Sighting::rssi_mean(&self) -> i32`: `-((-self.rssi_sum + count / 2) / count)`, guaranteed within `[-127, rssi_max]`.
* `BatchQueue` enforces both `MAX_QUEUED_BATCHES = 10` and `MAX_QUEUED_SIGHTINGS = 1024` (~20 KB max RAM), deduplicates redundant empty heartbeats when queued, pops newest-first (`pop_freshest`), and never retries empty heartbeats.

### `src/ingest_codec.rs` & `src/ingest.rs` — Persistent Streaming ConnectRPC Client
* Resolves `SERVER_ADDR` directly if IPv4 or via `embassy-net` DNS (`DnsQueryType::A`) if a hostname.
* Reuses an HTTP/1.1 `Connection: keep-alive` `TcpSocket` (`TIMEOUT = 3 s`); transparently reconnects once if a reused idle socket was closed by the server.
* Captures `now = Instant::now()` once before writing so `ByteCounter` `Content-Length` and streamed body `ageMs` match identically.
* Streams headers and canonical proto3 JSON (`"uptimeMs":"..."`) from a stack `ChunkBuf<1280>` (zero heap allocations) in ~1 KB chunks, dropping sightings older than `15_000 ms` (`wrapping_sub`).
* Parses HTTP/1.x response headers (`Content-Length`, `Connection: close`, `Transfer-Encoding: chunked`), drains the full response body to keep the stream aligned for keep-alive reuse, and logs up to 128 sanitized bytes of error body on non-200 status.

## 6. Failure Modes & Behavior

| Failure | Behavior |
| --- | --- |
| `self_check()` failure | Panics on boot before radio init |
| Invalid `SERVER_ADDR` / SSID / password | Panics on boot during parsing |
| Wi-Fi disconnect / DHCP loss | `ble_task` pauses scan; `main` queues up to 10 batches (dropping oldest); `wifi_task` retries every 5 s |
| TCP connect / I/O timeout (3 s) or HTTP `5xx` | Batch stays at front of queue for 1 retry (`MAX_ATTEMPTS = 2`), then dropped |
| HTTP `400` / `401` (`4xx`) | Batch dropped immediately on first attempt |
| Sighting ages past `15_000 ms` while queued | Filtered out by `fresh()` before serialization so remaining sightings (or empty heartbeat) still pass server validation |
| `trouble-host` runner exits | Panics (`ble runner stopped`) |
