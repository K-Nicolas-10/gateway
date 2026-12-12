# 0003: 1-second window aggregation, empty heartbeats, and bounded retry queue

Status: accepted, 2026-12-12

## Context

Each bracelet advertises at 4 Hz (every 250 ms). Forwarding every individual BLE packet over Wi-Fi would flood the shared 2.4 GHz radio and overwhelm the server. Gateways also lack SNTP wall-clock sync, and the server's positioning engine relies on recent sightings (last 5 s), rejects sightings older than 15 s (`ageMs > 15_000`), caps batches at 256 unique tags, and marks gateways offline after 15 s of silence.

## Decision

- Aggregate incoming Hackstage v2 adverts in a sorted 1-second `WINDOW` (`critical_section::Mutex<RefCell<Window>>`), keyed by 8-byte `tag` with $O(\log n)$ binary search and compact 20-byte `Sighting` records:
  - Track `rssi_sum`, `rssi_max`, `count` (`u16`), monotonic `last_seen_ms` (`u32`), and latest `sealed_battery`.
  - Discard invalid RSSI values outside `-127..=0` (e.g. `127`).
  - Collect up to `MAX_WINDOW_SIGHTINGS = 512` (counting drops above the cap) and split into disjoint `<= 256`-tag batches via `split_batches()`.
  - Compute `rssi_mean` with integer half-away-from-zero rounding (`-((-rssi_sum + count / 2) / count)`) so `rssi_mean <= rssi_max` always holds.
- Decouple 1-second windowing (`main` ticker) from HTTP I/O (`sender_task`) via a bounded `BatchQueue` capped at both `MAX_QUEUED_BATCHES = 10` and `MAX_QUEUED_SIGHTINGS = 1024` (~20 KB max RAM), draining **newest batches first** so live positioning receives `<5 s` data immediately after outages.
- Send empty batches (`"sightings":[]`) when idle so the server receives a 1 Hz health heartbeat, without piling up or retrying stale empty heartbeats.
- Recompute `ageMs = now_ms.wrapping_sub(last_seen_ms)` at send time (retries included) and filter out sightings with `ageMs > 15_000` before serializing.
- Retry failed non-empty batches at most once (`MAX_ATTEMPTS = 2`), except HTTP `400..=499` responses, which drop immediately.
- Run a 30-second `TIMG1` hardware watchdog fed by the 1 s ticker only while `sender_task` remains responsive.

## Alternatives

- **Per-packet forwarding:** Too much Wi-Fi airtime and server write amplification.
- **SNTP wall-clock timestamps:** Adds NTP dependency and fails if NTP is blocked on an isolated event LAN; relative `ageMs` avoids clock sync entirely.
- **Infinite retry / large RAM buffer:** Stale data older than 15 s is rejected by the server anyway and wastes scarce ESP32 RAM.

## Consequences

- Wi-Fi wakes roughly once per second instead of per BLE packet, preserving radio time for BLE scanning.
- A server `400` (bad batch) or `401` (bad token) never stalls the queue with pointless retries.
- Filtering stale sightings before serialization prevents one aged-out entry from causing the server to reject an entire retried batch.
- At venues exceeding 256 simultaneously visible bracelets per gateway per second, tags past 256 are currently dropped (splitting into disjoint batches is a future improvement).
