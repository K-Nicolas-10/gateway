//! Hackstage BLE gateway for the ESP32 (ESP-WROOM-32).
//!
//! It scans for bracelet advertisements, aggregates them per tag per second,
//! and posts one batch per second to the Hackstage ingest API over Wi-Fi.
//! The contract is `proto/hackstage/v1/ingest.proto` and `docs/FIRMWARE.md` in hackstage-web.

#![no_std]
#![no_main]

extern crate alloc;

mod ingest;

use core::cell::RefCell;
use core::sync::atomic::{AtomicU32, Ordering};

use critical_section::Mutex;
use embassy_executor::Spawner;
use embassy_futures::{join::join, select::select};
use embassy_net::{Runner, Stack, StackResources, tcp::TcpSocket};
use embassy_sync::{blocking_mutex::raw::CriticalSectionRawMutex, signal::Signal};
use embassy_time::{Duration, Instant, Ticker, Timer};
use esp_alloc as _;
use esp_backtrace as _;
use esp_hal::{
    ram,
    rng::Rng,
    time::Duration as HalDuration,
    timer::timg::{MwdtStage, TimerGroup},
};
use esp_radio::{
    ble::controller::BleConnector,
    wifi::{
        AuthenticationMethodConfig, Config, ControllerConfig, Interface, PowerSaveMode,
        WifiController, sta::StationConfig,
    },
};
use hackstage_gateway::{
    advert, config, ingest_codec,
    window::{BatchQueue, Window, split_batches},
};
use log::{info, warn};
use static_cell::StaticCell;
use trouble_host::prelude::*;

esp_bootloader_esp_idf::esp_app_desc!();

const WIFI_SSID: &str = config::validate_ssid(env!("WIFI_SSID"));
const WIFI_PASSWORD: &str = config::validate_password(env!("WIFI_PASSWORD"));
const SERVER_ADDR: &str = env!("SERVER_ADDR");
const SERVER_HOST_PORT: (&str, u16) = config::parse_server_addr(SERVER_ADDR);
const GATEWAY_TOKEN: &str = config::validate_token(env!("GATEWAY_TOKEN"));

const WDT_TIMEOUT: HalDuration = HalDuration::from_secs(30);
/// Stop feeding the hardware watchdog if sender_task makes no progress for this long.
const SENDER_STALL_MS: u32 = 25_000;

/// Adverts heard per second from any device. It shows the radio load at the venue.
static ADVERTS_HEARD: AtomicU32 = AtomicU32::new(0);
/// Monotonic ms of the sender task's last progress tick, checked by the watchdog feeder.
static SENDER_ALIVE_MS: AtomicU32 = AtomicU32::new(0);

/// The BLE task records into this window. The 1 s ticker drains it.
static WINDOW: Mutex<RefCell<Window>> = Mutex::new(RefCell::new(Window::new()));
/// Decouples 1 s windowing from HTTP latency and retries.
static QUEUE: Mutex<RefCell<BatchQueue>> = Mutex::new(RefCell::new(BatchQueue::new()));
static QUEUE_READY: Signal<CriticalSectionRawMutex, ()> = Signal::new();

#[esp_hal::main]
async fn main(spawner: Spawner) -> ! {
    let peripherals = esp_hal::init(esp_hal::Config::default());
    esp_log::init_uart!(peripherals);
    // Coexistence needs more RAM. The bootloader RAM is free after boot.
    esp_alloc::heap_allocator!(#[ram(reclaimed)] size: esp_bootloader_esp_idf::RECLAIMED_MEMORY_SIZE);
    esp_alloc::heap_allocator!(size: 24 * 1024);

    advert::self_check();
    config::self_check();
    hackstage_gateway::window::self_check();
    ingest_codec::self_check();
    info!("self-check passed, firmware {}", env!("CARGO_PKG_VERSION"));

    let server = ingest::Server {
        host: SERVER_HOST_PORT.0,
        port: SERVER_HOST_PORT.1,
        host_header: SERVER_ADDR,
        token: GATEWAY_TOKEN,
    };

    let timg0 = TimerGroup::new(peripherals.TIMG0);
    esp_rtos::start(timg0.timer0);

    // Hardware watchdog resets the ESP32 if unstable Wi-Fi/BLE coexistence deadlocks the runtime.
    let mut timg1 = TimerGroup::new(peripherals.TIMG1);
    timg1.wdt.set_timeout(MwdtStage::Stage0, WDT_TIMEOUT);
    timg1.wdt.enable();
    timg1.wdt.feed();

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
    // 5 slots cover DHCP, DNS, the persistent ingest socket, and closing sockets.
    static RESOURCES: StaticCell<StackResources<5>> = StaticCell::new();
    let (stack, runner) = embassy_net::new(
        Interface::station(),
        embassy_net::Config::dhcpv4(Default::default()),
        RESOURCES.init(StackResources::new()),
        seed,
    );

    SENDER_ALIVE_MS.store(Instant::now().as_millis() as u32, Ordering::Relaxed);

    spawner.spawn(wifi_task(wifi).unwrap());
    spawner.spawn(net_task(runner).unwrap());
    spawner.spawn(ble_task(ExternalController::new(ble), stack).unwrap());
    spawner.spawn(sender_task(stack, server).unwrap());

    let mut ticker = Ticker::every(Duration::from_secs(1));
    loop {
        ticker.next().await;

        let now_ms = Instant::now().as_millis() as u32;
        let sender_age = now_ms.wrapping_sub(SENDER_ALIVE_MS.load(Ordering::Relaxed));
        if sender_age < SENDER_STALL_MS {
            timg1.wdt.feed();
        } else {
            warn!("sender task stalled for {} ms, withholding watchdog feed", sender_age);
        }

        let (sightings, dropped) = critical_section::with(|cs| WINDOW.borrow_ref_mut(cs).take());
        let heard = ADVERTS_HEARD.swap(0, Ordering::Relaxed);
        let tag_count = sightings.len();
        let batches = split_batches(sightings);
        let queued = critical_section::with(|cs| {
            let mut q = QUEUE.borrow_ref_mut(cs);
            for batch in batches {
                q.push(batch);
            }
            q.len()
        });
        if dropped > 0 {
            warn!(
                "window: {} tags ({} dropped), {} adverts heard, {} batches queued",
                tag_count, dropped, heard, queued
            );
        } else {
            info!(
                "window: {} tags, {} adverts heard, {} batches queued",
                tag_count, heard, queued
            );
        }
        QUEUE_READY.signal(());
    }
}

#[embassy_executor::task]
async fn sender_task(stack: Stack<'static>, server: ingest::Server) {
    let mut rx = [0u8; 512];
    let mut tx = [0u8; 1536];
    let mut socket = TcpSocket::new(stack, &mut rx, &mut tx);

    loop {
        SENDER_ALIVE_MS.store(Instant::now().as_millis() as u32, Ordering::Relaxed);

        if !stack.is_config_up() {
            socket.abort();
            select(stack.wait_config_up(), Timer::after(Duration::from_secs(5))).await;
            continue;
        }

        let next = critical_section::with(|cs| QUEUE.borrow_ref_mut(cs).pop_freshest());
        let Some(mut batch) = next else {
            select(QUEUE_READY.wait(), Timer::after(Duration::from_secs(5))).await;
            continue;
        };

        let started = Instant::now();
        match ingest::post(stack, &mut socket, &server, &batch.sightings).await {
            Ok(()) => {
                info!(
                    "sent {} sightings in {} ms",
                    batch.sightings.len(),
                    started.elapsed().as_millis()
                );
            }
            Err(e) => {
                batch.attempts += 1;
                warn!("send failed (attempt {}): {:?}", batch.attempts, e);
                // A 4xx rejects the batch itself (400 bad batch, 401 bad token), so a retry cannot help.
                let rejected = matches!(e, ingest::Error::Status(400..=499));
                if !rejected {
                    critical_section::with(|cs| QUEUE.borrow_ref_mut(cs).requeue_retry(batch));
                    Timer::after(Duration::from_secs(1)).await;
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
        let now_ms = Instant::now().as_millis() as u32;
        while let Some(Ok(report)) = reports.next() {
            ADVERTS_HEARD.fetch_add(1, Ordering::Relaxed);
            if let Some(advert) = advert::parse(report.data) {
                critical_section::with(|cs| {
                    WINDOW.borrow_ref_mut(cs).record(advert, report.rssi, now_ms)
                });
            }
        }
    }
}
