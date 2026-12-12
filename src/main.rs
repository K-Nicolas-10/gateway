//! Hackstage BLE gateway for the ESP32 (ESP-WROOM-32).
//!
//! It scans for bracelet advertisements, aggregates them per tag per second,
//! and posts one batch per second to the Hackstage ingest API over Wi-Fi.
//! The contract is `proto/hackstage/v1/ingest.proto` and `docs/SPEC.md` in hackstage-web.

#![no_std]
#![no_main]

extern crate alloc;

mod advert;
mod ingest;
mod window;

use alloc::collections::VecDeque;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU32, Ordering};

use embassy_executor::Spawner;
use embassy_futures::{join::join, select::select};
use embassy_net::{Runner, Stack, StackResources};
use embassy_time::{Duration, Instant, Ticker, Timer};
use esp_alloc as _;
use esp_backtrace as _;
use esp_hal::{ram, rng::Rng, timer::timg::TimerGroup};
use esp_radio::{
    ble::controller::BleConnector,
    wifi::{
        AuthenticationMethodConfig, Config, ControllerConfig, Interface, PowerSaveMode,
        WifiController, sta::StationConfig,
    },
};
use log::{info, warn};
use static_cell::StaticCell;
use trouble_host::prelude::*;

use crate::window::{Sighting, WINDOW};

esp_bootloader_esp_idf::esp_app_desc!();

const WIFI_SSID: &str = env!("WIFI_SSID");
const WIFI_PASSWORD: &str = env!("WIFI_PASSWORD");
const SERVER_ADDR: &str = env!("SERVER_ADDR");
const GATEWAY_TOKEN: &str = env!("GATEWAY_TOKEN");

/// The spec buffers at most 10 s of batches.
const MAX_QUEUED_BATCHES: usize = 10;
/// The spec retries a failed batch once, then drops it.
const MAX_ATTEMPTS: u8 = 2;

/// Adverts heard per second from any device. It shows the radio load at the venue.
static ADVERTS_HEARD: AtomicU32 = AtomicU32::new(0);

struct Batch {
    sightings: Vec<Sighting>,
    attempts: u8,
}

#[esp_hal::main]
async fn main(spawner: Spawner) -> ! {
    let peripherals = esp_hal::init(esp_hal::Config::default());
    esp_log::init_uart!(peripherals);
    // Coexistence needs more RAM. The bootloader RAM is free after boot.
    esp_alloc::heap_allocator!(#[ram(reclaimed)] size: esp_bootloader_esp_idf::RECLAIMED_MEMORY_SIZE);
    esp_alloc::heap_allocator!(size: 24 * 1024);

    advert::self_check();
    window::self_check();
    ingest::self_check();
    info!("self-check passed, firmware {}", env!("CARGO_PKG_VERSION"));

    let server = ingest::Server {
        addr: SERVER_ADDR.parse().expect("SERVER_ADDR must be IPv4:port, e.g. 192.168.1.10:8080"),
        host: SERVER_ADDR,
        token: GATEWAY_TOKEN,
    };

    let timg0 = TimerGroup::new(peripherals.TIMG0);
    esp_rtos::start(timg0.timer0);

    let ble = BleConnector::new(peripherals.BT, Default::default()).unwrap();

    let station = Config::Station(
        StationConfig::default()
            .with_ssid(WIFI_SSID.try_into().unwrap())
            .with_authentication(AuthenticationMethodConfig::Wpa2Personal(
                WIFI_PASSWORD.try_into().unwrap(),
            )),
    );
    let mut wifi = WifiController::new(
        peripherals.WIFI,
        ControllerConfig::default().with_initial_config(station),
    )
    .unwrap();
    // Coexistence on the ESP32 requires Wi-Fi modem sleep. It frees radio time for the BLE scan.
    wifi.set_power_saving(PowerSaveMode::Minimum).unwrap();

    let rng = Rng::new();
    let seed = u64::from(rng.random()) << 32 | u64::from(rng.random());
    static RESOURCES: StaticCell<StackResources<3>> = StaticCell::new();
    let (stack, runner) = embassy_net::new(
        Interface::station(),
        embassy_net::Config::dhcpv4(Default::default()),
        RESOURCES.init(StackResources::new()),
        seed,
    );

    spawner.spawn(wifi_task(wifi).unwrap());
    spawner.spawn(net_task(runner).unwrap());
    spawner.spawn(ble_task(ExternalController::new(ble), stack).unwrap());

    let mut queue: VecDeque<Batch> = VecDeque::new();
    let mut ticker = Ticker::every(Duration::from_secs(1));
    loop {
        ticker.next().await;
        let sightings = critical_section::with(|cs| WINDOW.borrow_ref_mut(cs).take());
        let heard = ADVERTS_HEARD.swap(0, Ordering::Relaxed);
        info!("window: {} tags, {} adverts heard, {} batches queued", sightings.len(), heard, queue.len());
        if queue.len() == MAX_QUEUED_BATCHES {
            queue.pop_front();
        }
        queue.push_back(Batch { sightings, attempts: 0 });

        if !stack.is_config_up() {
            continue;
        }
        while let Some(batch) = queue.front_mut() {
            let started = Instant::now();
            match ingest::post(stack, &server, &batch.sightings).await {
                Ok(()) => {
                    info!("sent {} sightings in {} ms", batch.sightings.len(), started.elapsed().as_millis());
                    queue.pop_front();
                }
                Err(e) => {
                    batch.attempts += 1;
                    warn!("send failed (attempt {}): {:?}", batch.attempts, e);
                    // A 4xx rejects the batch itself (400 bad batch, 401 bad token), so a retry can't help.
                    let rejected = matches!(e, ingest::Error::Status(400..=499));
                    if rejected || batch.attempts >= MAX_ATTEMPTS {
                        queue.pop_front();
                    }
                    break;
                }
            }
        }
    }
}

#[embassy_executor::task]
async fn wifi_task(mut wifi: WifiController<'static>) {
    loop {
        match wifi.connect_async().await {
            Ok(_) => {
                info!("wifi connected to {}", WIFI_SSID);
                let _ = wifi.wait_for_disconnect_async().await;
                warn!("wifi disconnected");
            }
            Err(e) => warn!("wifi connect failed: {:?}", e),
        }
        Timer::after(Duration::from_secs(5)).await;
    }
}

#[embassy_executor::task]
async fn net_task(mut runner: Runner<'static, Interface>) {
    runner.run().await
}

#[embassy_executor::task]
async fn ble_task(controller: ExternalController<BleConnector<'static>, 1>, net: Stack<'static>) {
    let mut resources: HostResources<DefaultPacketPool, 1, 1> = HostResources::new();
    let stack = trouble_host::new(controller, &mut resources).build();
    let mut runner = stack.runner();
    let mut central = stack.central();
    let mut scanner = Scanner::new(&mut central);

    // Passive scanning never transmits. Duplicate filtering stays off, because counts need every packet.
    // A scan window shorter than the interval leaves radio time for Wi-Fi.
    // A continuous scan starves the Wi-Fi handshake, and the gateway never joins the network.
    let config = ScanConfig {
        active: false,
        interval: embassy_time::Duration::from_millis(100),
        window: embassy_time::Duration::from_millis(50),
        ..Default::default()
    };
    let (result, _) = join(runner.run_with_handler(&Collector), async {
        // Scan only once the gateway has an address. Without a server to send to, sightings are
        // useless, and even a gapped scan slows the Wi-Fi handshake and DHCP by several retries.
        loop {
            net.wait_config_up().await;
            let session = scanner.scan(&config).await.unwrap();
            info!("ble scanning");
            select(net.wait_config_down(), net.wait_link_down()).await;
            drop(session);
            info!("ble scan paused until wifi reconnects");
        }
    })
    .await;
    panic!("ble runner stopped: {:?}", result);
}

struct Collector;

impl EventHandler for Collector {
    fn on_adv_reports(&self, mut reports: LeAdvReportsIter<'_>) {
        let now = Instant::now();
        while let Some(Ok(report)) = reports.next() {
            ADVERTS_HEARD.fetch_add(1, Ordering::Relaxed);
            if let Some(advert) = advert::parse(report.data) {
                critical_section::with(|cs| WINDOW.borrow_ref_mut(cs).record(advert, report.rssi, now));
            }
        }
    }
}
