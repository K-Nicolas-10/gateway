# gateway

BLE gateway firmware for Hackstage festival tracking. It runs on an ESP32 (ESP-WROOM-32), written in Rust with Embassy and trouBLE.

Gateways sit around stages, bars and food courts. Each one listens for bracelet advertisements and reports them to the Hackstage server once per second over Wi-Fi. The server works out which zone each bracelet is in.

```
bracelet ──BLE advert──▶ gateway (this repo) ──HTTP POST 1/s──▶ Hackstage server
```

The contract is defined in the `hackstage-web` repo: `proto/hackstage/v1/ingest.proto` and `docs/SPEC.md` (section "Firmware contract").

## What it does

- **Scans passively and continuously.** It never transmits on BLE.
- **Keeps only Hackstage v2 adverts.** A manufacturer-specific structure with company `0xFFFF`, magic `"HS"`, version `0x02`, an 8-byte rotating tag and a sealed battery byte. It walks the AD structures and does not assume fixed offsets.
- **Aggregates per tag per 1 s window.** Mean RSSI, max RSSI, packet count, time of the last packet. The tag and battery byte are copied unchanged; the gateway never decodes them.
- **Posts one batch per second**, also when it is empty, because the server uses it as a heartbeat.
  - `POST /hackstage.v1.IngestService/ReportSightings`, JSON, `Authorization: Bearer <token>`
  - It retries a failed batch once, then drops it. It buffers at most 10 batches.
  - `ageMs` is computed at send time, retries included, so the server's `seen_at` stays correct.
  - At most 256 tags per batch. Sightings older than 15 s are left out, because the server rejects a batch that contains one.
- **Streams the JSON body** in small pieces instead of building it in memory. A full batch is about 28 KB, and Wi-Fi and BLE already share the ESP32 heap.

Wi-Fi and BLE share one radio on the ESP32. The firmware runs them together through esp-radio's coexistence support, with Wi-Fi in modem-sleep mode so BLE gets as much radio time as possible.

## Build and flash

You need the Xtensa Rust toolchain and espflash:

```sh
cargo install espup espflash --locked
espup install --targets esp32
. ~/export-esp.sh
```

Settings are compiled into the firmware. Pass them as environment variables:

| Variable | Example | Meaning |
| --- | --- | --- |
| `WIFI_SSID` | `hackstage` | 2.4 GHz network. The ESP32 has no 5 GHz radio |
| `WIFI_PASSWORD` | `…` | WPA2 personal |
| `SERVER_ADDR` | `192.168.1.10:8080` | Server IPv4 address and port. Hostnames are not supported |
| `GATEWAY_TOKEN` | `…` | Token printed when the gateway is created on the server |

```sh
WIFI_SSID=hackstage WIFI_PASSWORD=… SERVER_ADDR=192.168.1.10:8080 GATEWAY_TOKEN=… \
  cargo run --release
```

`cargo run` flashes the board on the first serial port it finds and opens the serial monitor (115200 baud). Each gateway needs its own token, so build once per gateway.

The token ends up in the firmware image. Treat a flashed board and its `.bin` files like the token itself. Keep tokens out of git; `.env` is ignored for that reason.

## Serial log

On boot the firmware runs its self-checks: the parser against the advert from the spec, the window aggregation, the base64 and JSON encoding. A failure stops it with a panic.

```
self-check passed, firmware 0.1.0
wifi connected to hackstage
ble scanning
window: 3 tags, 412 adverts heard, 0 batches queued
sent 3 sightings in 38 ms
```

`adverts heard` counts every BLE advert in range, not only bracelets. Use it to measure how busy 2.4 GHz is at the venue.

## Testing without bracelets

In `hackstage-web`, `make bracelets ARGS="advert ID [COUNTER] [BATTERY]"` prints the advert bytes for a registered bracelet. Paste them into a phone running nRF Connect (Android, advertiser tab) and the gateway reports it like a real bracelet.

## Limits

- IPv4 address only, plain HTTP, no TLS. Fine on a local network, not over the internet.
- Wi-Fi and BLE coexistence is still marked unstable in esp-radio. Watch for the BLE scan or Wi-Fi stopping during long runs.
