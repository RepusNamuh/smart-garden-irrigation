#![allow(unexpected_cfgs)]
#![allow(unknown_lints)]

/**
 * Wake flow (every deep sleep wake starts again from main):
 *
 * 1. Wi-Fi. If it works, sync time.
 * 2. NVS. Restore the saved schedules.
 * 3. MQTT, whenever Wi-Fi works. Tell the Pi what we are waiting for:
 *    "scheduled run" if a schedule is close, otherwise "any".
 * 4. Do what the Pi says (wait, run, stop, cancel, sleep), see handler.rs.
 *    On first boot, stay awake until it says "done" and a while after (needs Wi-Fi).
 *    Without the Pi, water at start_time + the wait it last made us do.
 *    Connected but unanswered for a minute counts as without.
 * 5. Deep sleep:
 *      - job known            -> until just before it, at most MAX_SLEEP_S
 *      - no schedules         -> MAX_SLEEP_S
 *      - clock never set      -> RETRY_SLEEP_S if connected, MAX_SLEEP_S if not
 */
mod handler;
mod mqtt;
mod protocol;
mod watering;
mod wifi;
mod sys_time;

use esp_idf_svc::{
    sys,
    sys::{esp, esp_mac_type_t_ESP_MAC_WIFI_STA, esp_read_mac},
    sys::{esp_sleep_enable_timer_wakeup, esp_deep_sleep_start, esp_light_sleep_start},
    log::EspLogger,
    eventloop::EspSystemEventLoop,
    nvs::{EspNvs, EspDefaultNvsPartition, NvsDefault},
};

use std::time::Duration;
use anyhow;
use log::*;
use xxhash_rust::xxh3;

/// The chip's factory Wi-Fi MAC address, which gives every node its own name and ID.
fn read_mac() -> anyhow::Result<[u8; 6]> {
    let mut mac: [u8; 6] = [0; 6];
    let result = unsafe { esp_read_mac(mac.as_mut_ptr() as *mut u8, esp_mac_type_t_ESP_MAC_WIFI_STA) };
    if result != 0 {
        return Err(anyhow::anyhow!("Failed to read MAC address"));
    }
    Ok(mac)
}

/// Entry point of every boot, wakes from deep sleep included. Closes the valve, works out
/// who we are, runs one wake and goes back to deep sleep. It must never return, or the
/// chip stays awake.
fn main() {
    // It is necessary to call this function once. Otherwise, some patches to the runtime
    // implemented by esp-idf-sys might not link properly. See https://github.com/esp-rs/esp-idf-template/issues/71
    sys::link_patches();

    // Bind the log crate to the ESP Logging facilities
    EspLogger::initialize_default();

    // A latching valve stays open through a crash or power dip, so close it on every boot.
    watering::_stop();

    sys_time::init_timezone();

    let mac_addr = read_mac().expect("Failed to read MAC address");
    let hostname = format!("esp32-{:02x}{:02x}{:02x}", mac_addr[3], mac_addr[4], mac_addr[5]);
    let id = hash_to_9_digit(&hostname).to_string();

    // main must never return (the chip would stay awake), so every path ends in deep sleep.
    // Returning from `run` also drops MQTT and Wi-Fi before we sleep.
    let sleep_for = run(&hostname, &id);
    deep_sleep(sleep_for);
}

/// One wake: brings up Wi-Fi, the clock and storage, then lets the session do the
/// watering work. Returns how long to deep sleep.
fn run(hostname: &str, id: &str) -> Duration {
    let sys_loop = EspSystemEventLoop::take().expect("Failed to take system event loop");
    let nvs_partition = EspDefaultNvsPartition::take()
        .inspect_err(|e| warn!("NVS partition unavailable: {e:?}"))
        .ok();

    // 1. Wi-Fi, then time.
    let (wifi, online) = match wifi::set_up(hostname, &sys_loop, nvs_partition.as_ref()) {
        Ok((wifi, online)) => (Some(wifi), online),
        Err(e) => {
            warn!("No Wifi driver: {e:?}");
            (None, false)
        }
    };
    if online {
        update_time();
    }

    // 2. Stored schedules.
    let nvs = nvs_partition.as_ref().and_then(|p| connect_to_nvs(p, "settings"));

    // 3 to 5. MQTT, messages and watering, until there is nothing left to do.
    handler::Session::new(hostname, id, wifi, online, nvs).run()
}

/// Opens a namespace in flash storage. None if that fails: we carry on, but remember
/// nothing through a power cut.
fn connect_to_nvs(partition: &EspDefaultNvsPartition, name: &str) -> Option<EspNvs<NvsDefault>> {
    EspNvs::new(partition.clone(), name, true)
        .inspect_err(|e| warn!("Failed to open NVS namespace '{name}': {e:?}"))
        .ok()
}

/// Pauses the chip for `duration`, then carries on from here with RAM kept. Used during
/// runs and short waits. Wi-Fi must be stopped first.
pub fn light_sleep(duration: Duration) {
    info!("Entering light sleep for {} seconds", duration.as_secs());
    let slept = esp!(unsafe { esp_sleep_enable_timer_wakeup(duration.as_micros() as u64) })
        .and_then(|_| esp!(unsafe { esp_light_sleep_start() }));
    if let Err(e) = slept {
        // Still wait as long as we were told to.
        warn!("Light sleep failed, waiting awake: {e}");
        std::thread::sleep(duration);
    }
}

/// Powers the chip down until the timer fires. The next wake starts again from `main`.
pub fn deep_sleep(duration: Duration) {
    unsafe {
        info!("Entering deep sleep for {} seconds", duration.as_secs());
        esp_sleep_enable_timer_wakeup(duration.as_micros() as u64);
        esp_deep_sleep_start();
    }
}

/// Sets the clock over SNTP if it is due, see `sys_time::needs_sync`. A failure is only
/// logged, and tried again next wake.
fn update_time() {
    if sys_time::needs_sync() {
        match sys_time::sync_time(Duration::from_secs(3)) {
            Ok(_) => {
                info!("Time synchronized successfully");
                sys_time::mark_synced(); // only on success, so a failure is retried
            }
            Err(e) => warn!("Failed to sync time: {:?}", e),
        }
    }
}

/// Turns the hostname into the node's short numeric ID, used in MQTT topics and as the
/// zone's ID on the Pi. The same board always gets the same one.
fn hash_to_9_digit(input: &str) -> u32 {
    let mut hash = xxh3::Xxh3::new();
    hash.update(input.as_bytes());
    let out = hash.digest();
    (out % 1_000_000_000) as u32
}