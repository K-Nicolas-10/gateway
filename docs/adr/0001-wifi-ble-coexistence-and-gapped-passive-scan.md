# 0001: Wi-Fi/BLE coexistence with modem sleep and gapped passive scanning

Status: accepted, 2026-12-12

## Context

The ESP32 (ESP-WROOM-32) has only one 2.4 GHz RF chain shared between Wi-Fi and BLE. Running a continuous 100% duty-cycle BLE scan starves the Wi-Fi WPA2 handshake and DHCP, preventing the gateway from joining the network. Conversely, keeping Wi-Fi active without modem sleep starves BLE reception.

## Decision

- Enable `esp-radio`'s `coex` feature and set Wi-Fi power saving to `PowerSaveMode::Minimum` (modem sleep) so the radio arbiter yields airtime to BLE between Wi-Fi beacons and HTTP transmissions.
- Configure BLE scanning as **passive** (`active: false`, never transmitting scan requests) with duplicate filtering disabled (so per-second packet counts remain accurate) and a 50% duty cycle (`window: 50 ms`, `interval: 100 ms`).
- Gate BLE scanning on network readiness (`net.wait_config_up()`): pause scanning whenever Wi-Fi link or DHCP config drops (`select(wait_config_down, wait_link_down)`), and resume once an IPv4 lease is acquired.
- Reclaim ESP-IDF bootloader RAM (`RECLAIMED_MEMORY_SIZE`) plus 24 KB of heap to satisfy the higher memory footprint of concurrent Wi-Fi and BLE stacks.

## Alternatives

- **100% duty-cycle BLE scan:** Maximizes BLE reception in isolation, but causes Wi-Fi association and DHCP retries to fail.
- **Active BLE scanning (`active: true`):** Sends `SCAN_REQ` packets on air, wasting RF time and adding zero value because bracelets are non-scannable (`ADV_NONCONN_IND`).
- **Dual-MCU gateway (separate BLE + Wi-Fi chips):** Eliminates radio contention, but doubles hardware BOM and wiring complexity for a 5-gateway deployment.

## Consequences

- Gateways associate and acquire DHCP leases reliably without BLE interference.
- Passive scanning at 50 ms / 100 ms catches ~2 packets/s from a 250 ms bracelet while leaving ample airtime for 1 Hz Wi-Fi uploads.
- Sightings received during a Wi-Fi outage are intentionally not collected until Wi-Fi reconnects.
- Coexistence in `esp-radio` is currently marked `unstable`; long-running deployments should monitor for scan or Wi-Fi stalls.
