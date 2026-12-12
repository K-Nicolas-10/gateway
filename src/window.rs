use alloc::vec::Vec;
use core::cell::RefCell;

use critical_section::Mutex;
use embassy_time::Instant;

use crate::advert::{Advert, Tag};

pub const MAX_SIGHTINGS: usize = 256;

/// The BLE task records into this window. The sender takes it once per second.
pub static WINDOW: Mutex<RefCell<Window>> = Mutex::new(RefCell::new(Window::new()));

pub struct Sighting {
    pub tag: Tag,
    pub sealed_battery: u8,
    pub rssi_max: i8,
    pub count: u32,
    pub last_seen: Instant,
    rssi_sum: i32,
}

impl Sighting {
    /// RssiMean rounds to the nearest dBm. It never exceeds rssi_max.
    pub fn rssi_mean(&self) -> i32 {
        let count = self.count as i32;
        -((-self.rssi_sum + count / 2) / count)
    }
}

pub struct Window {
    sightings: Vec<Sighting>,
}

impl Window {
    pub const fn new() -> Self {
        Self { sightings: Vec::new() }
    }

    /// Record drops a new tag when the window is full. The ingest API accepts at most 256 per batch.
    pub fn record(&mut self, advert: Advert, rssi: i8, now: Instant) {
        // The controller reports 127 when RSSI is not available.
        if !(-127..=0).contains(&rssi) {
            return;
        }
        if let Some(s) = self.sightings.iter_mut().find(|s| s.tag == advert.tag) {
            s.rssi_sum += i32::from(rssi);
            s.rssi_max = s.rssi_max.max(rssi);
            s.count += 1;
            s.last_seen = now;
            s.sealed_battery = advert.sealed_battery;
        } else if self.sightings.len() < MAX_SIGHTINGS {
            self.sightings.push(Sighting {
                tag: advert.tag,
                sealed_battery: advert.sealed_battery,
                rssi_max: rssi,
                count: 1,
                last_seen: now,
                rssi_sum: i32::from(rssi),
            });
        }
    }

    pub fn take(&mut self) -> Vec<Sighting> {
        core::mem::take(&mut self.sightings)
    }
}

pub fn self_check() {
    let now = Instant::from_millis(1000);
    let advert = |tag_byte, battery| Advert { tag: [tag_byte; 8], sealed_battery: battery };
    let mut w = Window::new();
    w.record(advert(1, 10), -70, now);
    w.record(advert(1, 11), -65, now + embassy_time::Duration::from_millis(200));
    w.record(advert(1, 11), -72, now);
    w.record(advert(2, 20), -80, now);
    w.record(advert(3, 30), 127, now);
    let s = w.take();
    assert_eq!(s.len(), 2);
    assert_eq!((s[0].count, s[0].rssi_max, s[0].rssi_mean()), (3, -65, -69));
    assert_eq!(s[0].sealed_battery, 11);
    assert_eq!((s[1].count, s[1].rssi_mean()), (1, -80));
    assert!(w.take().is_empty());

    let half = Sighting { rssi_sum: -141, count: 2, ..s.into_iter().next().unwrap() };
    assert_eq!(half.rssi_mean(), -71);

    for i in 0..=MAX_SIGHTINGS {
        let mut tag = [0; 8];
        tag[..2].copy_from_slice(&(i as u16).to_le_bytes());
        w.record(Advert { tag, sealed_battery: 0 }, -50, now);
    }
    assert_eq!(w.take().len(), MAX_SIGHTINGS);
}
