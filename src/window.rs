//! Per-tag 1-second sighting aggregation and bounded freshness-first batch queue.

use alloc::collections::VecDeque;
use alloc::vec::Vec;

use crate::advert::{Advert, Tag};

/// Maximum unique tags allowed by the server in one ReportSightings batch.
pub const MAX_BATCH_SIGHTINGS: usize = 256;
/// Maximum unique tags collected per 1 s window before dropping (splits into up to 2 batches).
pub const MAX_WINDOW_SIGHTINGS: usize = 512;
/// Maximum buffered batches per FIRMWARE.md ("at most ten seconds of aggregated records").
pub const MAX_QUEUED_BATCHES: usize = 10;
/// Caps total queued sightings (~20 KB) so crowded outages cannot exhaust the ESP32 heap.
pub const MAX_QUEUED_SIGHTINGS: usize = 1024;
/// Retry a transient failure once, then discard.
pub const MAX_ATTEMPTS: u8 = 2;

/// Compact 20-byte sighting record (down from 32 bytes to cut queue RAM by 37.5%).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Sighting {
    pub tag: Tag,
    /// Monotonic boot milliseconds mod 2^32 (safe with wrapping_sub up to 49 days; MAX_AGE_MS is 15 s).
    pub last_seen_ms: u32,
    rssi_sum: i32,
    pub count: u16,
    pub rssi_max: i8,
    pub sealed_battery: u8,
}

const _: () = assert!(core::mem::size_of::<Sighting>() == 20);

impl Sighting {
    /// Rounds to the nearest dBm. Guaranteed to lie in [-127, rssi_max].
    pub fn rssi_mean(&self) -> i32 {
        let count = i32::from(self.count);
        -((-self.rssi_sum + count / 2) / count)
    }
}

pub struct Window {
    /// Kept sorted by `tag` for O(log n) lookup inside the BLE critical section.
    sightings: Vec<Sighting>,
    dropped: u32,
}

impl Window {
    pub const fn new() -> Self {
        Self { sightings: Vec::new(), dropped: 0 }
    }

    /// Records one advert into the active window, counting drops above MAX_WINDOW_SIGHTINGS.
    pub fn record(&mut self, advert: Advert, rssi: i8, now_ms: u32) {
        // The BLE controller reports 127 when RSSI is unavailable.
        if !(-127..=0).contains(&rssi) {
            return;
        }
        match self.sightings.binary_search_by_key(&advert.tag, |s| s.tag) {
            Ok(idx) => {
                let s = &mut self.sightings[idx];
                if s.count < u16::MAX {
                    s.rssi_sum += i32::from(rssi);
                    s.count += 1;
                }
                s.rssi_max = s.rssi_max.max(rssi);
                s.last_seen_ms = now_ms;
                s.sealed_battery = advert.sealed_battery;
            }
            Err(idx) if self.sightings.len() < MAX_WINDOW_SIGHTINGS => {
                self.sightings.insert(
                    idx,
                    Sighting {
                        tag: advert.tag,
                        last_seen_ms: now_ms,
                        rssi_sum: i32::from(rssi),
                        count: 1,
                        rssi_max: rssi,
                        sealed_battery: advert.sealed_battery,
                    },
                );
            }
            Err(_) => {
                self.dropped = self.dropped.saturating_add(1);
            }
        }
    }

    /// Drains the window, returning collected sightings and the count of dropped adverts.
    pub fn take(&mut self) -> (Vec<Sighting>, u32) {
        let sightings = core::mem::take(&mut self.sightings);
        let dropped = core::mem::replace(&mut self.dropped, 0);
        (sightings, dropped)
    }
}

/// Splits a window into disjoint <=256-tag batches. Always yields at least one empty heartbeat batch.
pub fn split_batches(mut sightings: Vec<Sighting>) -> Vec<Vec<Sighting>> {
    if sightings.len() <= MAX_BATCH_SIGHTINGS {
        let mut out = Vec::with_capacity(1);
        out.push(sightings);
        return out;
    }
    let mut out = Vec::new();
    while sightings.len() > MAX_BATCH_SIGHTINGS {
        let tail = sightings.split_off(MAX_BATCH_SIGHTINGS);
        out.push(sightings);
        sightings = tail;
    }
    if !sightings.is_empty() {
        out.push(sightings);
    }
    out
}

#[derive(Debug)]
pub struct Batch {
    pub sightings: Vec<Sighting>,
    pub attempts: u8,
}

/// Bounded queue that drops oldest batches under pressure and serves newest batches first.
pub struct BatchQueue {
    batches: VecDeque<Batch>,
    total_sightings: usize,
}

impl BatchQueue {
    pub const fn new() -> Self {
        Self { batches: VecDeque::new(), total_sightings: 0 }
    }

    pub fn len(&self) -> usize {
        self.batches.len()
    }

    pub fn is_empty(&self) -> bool {
        self.batches.is_empty()
    }

    pub fn total_sightings(&self) -> usize {
        self.total_sightings
    }

    /// Enqueues a newly captured batch, evicting oldest entries to respect batch and RAM limits.
    pub fn push(&mut self, sightings: Vec<Sighting>) {
        // Avoid piling up redundant empty heartbeats when newer or existing batches are queued.
        if sightings.is_empty() && !self.batches.is_empty() {
            return;
        }
        while !self.batches.is_empty()
            && (self.batches.len() >= MAX_QUEUED_BATCHES
                || self.total_sightings + sightings.len() > MAX_QUEUED_SIGHTINGS)
        {
            if let Some(evicted) = self.batches.pop_front() {
                self.total_sightings -= evicted.sightings.len();
            }
        }
        self.total_sightings += sightings.len();
        self.batches.push_back(Batch { sightings, attempts: 0 });
    }

    /// Pops the newest batch first so live positioning receives fresh (<5 s) sightings immediately.
    pub fn pop_freshest(&mut self) -> Option<Batch> {
        let batch = self.batches.pop_back()?;
        self.total_sightings -= batch.sightings.len();
        Some(batch)
    }

    /// Requeues a failed non-empty batch for one retry if room remains without displacing newer data.
    pub fn requeue_retry(&mut self, batch: Batch) {
        if batch.sightings.is_empty() || batch.attempts >= MAX_ATTEMPTS {
            return;
        }
        if self.batches.len() >= MAX_QUEUED_BATCHES
            || self.total_sightings + batch.sightings.len() > MAX_QUEUED_SIGHTINGS
        {
            return;
        }
        self.total_sightings += batch.sightings.len();
        self.batches.push_front(batch);
    }
}

pub fn self_check() {
    let advert = |tag_byte, battery| Advert { tag: [tag_byte; 8], sealed_battery: battery };
    let mut w = Window::new();
    w.record(advert(2, 20), -80, 1000);
    w.record(advert(1, 10), -70, 1000);
    w.record(advert(1, 11), -65, 1200);
    w.record(advert(1, 11), -72, 1000);
    w.record(advert(3, 30), 127, 1000);
    let (s, dropped) = w.take();
    assert_eq!(dropped, 0);
    assert_eq!(s.len(), 2);
    // Sorted by tag: tag [1; 8] first, tag [2; 8] second.
    assert_eq!(s[0].tag, [1; 8]);
    assert_eq!((s[0].count, s[0].rssi_max, s[0].rssi_mean()), (3, -65, -69));
    assert_eq!(s[0].sealed_battery, 11);
    assert_eq!(s[1].tag, [2; 8]);
    assert_eq!((s[1].count, s[1].rssi_mean()), (1, -80));
    assert!(w.take().0.is_empty());

    let half = Sighting { rssi_sum: -141, count: 2, ..s.into_iter().next().unwrap() };
    assert_eq!(half.rssi_mean(), -71);

    // Exceeding MAX_WINDOW_SIGHTINGS records drops and splits cleanly into <=256 batches.
    for i in 0..=MAX_WINDOW_SIGHTINGS {
        let mut tag = [0; 8];
        tag[..2].copy_from_slice(&(i as u16).to_be_bytes());
        w.record(Advert { tag, sealed_battery: 0 }, -50, 2000);
    }
    let (s, dropped) = w.take();
    assert_eq!(s.len(), MAX_WINDOW_SIGHTINGS);
    assert_eq!(dropped, 1);
    let parts = split_batches(s);
    assert_eq!(parts.len(), 2);
    assert_eq!(parts[0].len(), MAX_BATCH_SIGHTINGS);
    assert_eq!(parts[1].len(), MAX_BATCH_SIGHTINGS);

    // BatchQueue prefers freshest batch and skips empty heartbeat retries.
    let mut q = BatchQueue::new();
    q.push(Vec::new());
    q.push(Vec::new());
    assert_eq!(q.len(), 1);
    let mut b1 = q.pop_freshest().unwrap();
    b1.attempts = 1;
    q.requeue_retry(b1);
    assert!(q.is_empty());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn self_check_passes() {
        self_check();
    }

    #[test]
    fn queue_serves_newest_first_and_bounds_memory() {
        let mut q = BatchQueue::new();
        for n in 0..6u8 {
            let mut batch = Vec::new();
            for i in 0..MAX_BATCH_SIGHTINGS {
                let mut tag = [n; 8];
                tag[6..8].copy_from_slice(&(i as u16).to_be_bytes());
                batch.push(Sighting {
                    tag,
                    last_seen_ms: u32::from(n) * 1000,
                    rssi_sum: -60,
                    count: 1,
                    rssi_max: -60,
                    sealed_battery: n,
                });
            }
            q.push(batch);
        }
        // 1024 sightings cap holds at most 4 full 256-tag batches.
        assert_eq!(q.len(), 4);
        assert_eq!(q.total_sightings(), 1024);
        let newest = q.pop_freshest().unwrap();
        assert_eq!(newest.sightings[0].sealed_battery, 5);
    }

    #[test]
    fn empty_window_splits_into_single_heartbeat_batch() {
        let parts = split_batches(Vec::new());
        assert_eq!(parts.len(), 1);
        assert!(parts[0].is_empty());
    }
}
