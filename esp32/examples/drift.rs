//! Measures how far the clock drifts over deep sleep. Test firmware, not the irrigation node.
//!
//!     cargo build --example drift
//!     espflash flash --port <port> target/riscv32imac-esp-espidf/debug/examples/drift
//!
//! Each wake reads the chip's own clock, then asks SNTP for the true time and reports the
//! difference on the serial log and on MQTT topic `/drift/<mac>`. It does this TRIALS
//! times, then stays awake.

#![allow(dead_code)]

#[path = "../src/sys_time.rs"]
mod sys_time;
#[path = "../src/wifi.rs"]
mod wifi;

use esp_idf_svc::{
    eventloop::EspSystemEventLoop,
    mdns::EspMdns,
    mqtt::client::{EspMqttClient, EventPayload, MqttClientConfiguration, QoS},
    nvs::EspDefaultNvsPartition,
    sys,
};
use log::*;
use std::{
    sync::atomic::{AtomicU32, Ordering::Relaxed},
    sync::mpsc,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const SLEEP_S: u64 = 5 * 60;
const TRIALS: u32 = 10;

/// The trial the current sleep belongs to.
#[unsafe(link_section = ".rtc.data")]
static TRIAL: AtomicU32 = AtomicU32::new(0);
/// When it went to sleep: unix seconds and microseconds. 0 seconds means unknown.
#[unsafe(link_section = ".rtc.data")]
static SLEPT_S: AtomicU32 = AtomicU32::new(0);
#[unsafe(link_section = ".rtc.data")]
static SLEPT_US: AtomicU32 = AtomicU32::new(0);

/// Our own clock, in microseconds since 1970.
fn now_us() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_micros() as i64)
}

/// Each boot: measures the sleep which just ended, reports it and sleeps again, until
/// TRIALS sleeps have been measured.
fn main() {
    sys::link_patches();
    esp_idf_svc::log::EspLogger::initialize_default();

    let mut mac = [0u8; 6];
    unsafe { sys::esp_read_mac(mac.as_mut_ptr(), sys::esp_mac_type_t_ESP_MAC_WIFI_STA) };
    let name = format!("drift-{:02x}{:02x}{:02x}", mac[3], mac[4], mac[5]);

    let sys_loop = EspSystemEventLoop::take().expect("event loop");
    let nvs = EspDefaultNvsPartition::take().ok();
    let wifi = wifi::set_up(&name, &sys_loop, nvs.as_ref());

    // Our own clock, and a crystal-timed stopwatch, read before SNTP corrects the clock.
    let (stopwatch, before) = (Instant::now(), now_us());
    let synced = sys_time::sync_time(Duration::from_secs(10)).is_ok();
    let (elapsed, after) = (stopwatch.elapsed().as_micros() as i64, now_us());
    let since_reset = i64::from(unsafe { sys::esp_log_timestamp() }) * 1000;

    let trial = TRIAL.load(Relaxed);
    let slept_at = i64::from(SLEPT_S.load(Relaxed)) * 1_000_000 + i64::from(SLEPT_US.load(Relaxed));
    let mut next = trial.max(1);

    if !synced {
        warn!("No SNTP answer, this sleep is not measured");
    } else if trial > 0 && slept_at > 0 {
        // Positive: our clock was ahead of the true time.
        let drift = (before + elapsed) - after;
        // From going to sleep to the reset that ended it.
        let actual = (after - since_reset) - slept_at;
        let line = format!(
            "trial={trial} sleep_s={SLEEP_S} actual_s={:.3} timer_error_ms={:.0} \
             clock_drift_ms={:.1} clock_drift_ppm={:.0}",
            actual as f64 / 1e6,
            (actual - SLEEP_S as i64 * 1_000_000) as f64 / 1e3,
            drift as f64 / 1e3,
            drift as f64 / actual as f64 * 1e6,
        );
        info!("DRIFT {line}");
        if let Err(e) = publish(&name, &line) {
            warn!("Could not publish: {e:?}");
        }
        next = trial + 1;
    }

    if next > TRIALS {
        info!("DRIFT done");
        loop {
            std::thread::sleep(Duration::from_secs(60));
        }
    }

    TRIAL.store(next, Relaxed);
    drop(wifi);
    let now = if synced { now_us() } else { 0 };
    SLEPT_S.store((now / 1_000_000) as u32, Relaxed);
    SLEPT_US.store((now % 1_000_000) as u32, Relaxed);
    unsafe {
        sys::esp_sleep_enable_timer_wakeup(SLEEP_S * 1_000_000);
        sys::esp_deep_sleep_start();
    }
}

/// Sends one result line to /drift/<name> on the broker, so it can be read without a
/// serial cable.
fn publish(name: &str, line: &str) -> anyhow::Result<()> {
    let broker = env!("MQTT_BROKER").trim().trim_end_matches(".local");
    let mut mdns = EspMdns::take()?;
    mdns.set_hostname(name)?;
    let ip = mdns.query_a(broker, Duration::from_secs(3))?;

    let (mut client, mut connection) = EspMqttClient::new(
        &format!("mqtt://{ip}:{}", env!("MQTT_PORT")),
        &MqttClientConfiguration {
            client_id: Some(name),
            username: Some(env!("MQTT_USERNAME")),
            password: Some(env!("MQTT_PASSWORD")),
            ..Default::default()
        },
    )?;
    let (connected, wait) = mpsc::channel();
    std::thread::Builder::new().stack_size(6 * 1024).spawn(move || {
        while let Ok(event) = connection.next() {
            if matches!(event.payload(), EventPayload::Connected(_)) {
                let _ = connected.send(());
            }
        }
    })?;
    wait.recv_timeout(Duration::from_secs(5))?;
    client.publish(&format!("/drift/{name}"), QoS::AtLeastOnce, false, line.as_bytes())?;
    std::thread::sleep(Duration::from_millis(500));
    Ok(())
}
