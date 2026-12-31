
#![allow(unexpected_cfgs)]
#![allow(unknown_lints)]

/**
 * There are quite a few issues with the current code. It doesn't handle any errors if wifi isn't set up.
 * It doesn't handle any errors if MQTT isn't connected. It doesn't handle any errors 
 */
mod handler;
mod watering;
mod wifi;
mod sys_time;

use esp_idf_svc::{
    sys,
    sys::{esp_mac_type_t_ESP_MAC_WIFI_STA, esp_read_mac},
    sys::{esp_sleep_enable_timer_wakeup, esp_deep_sleep_start, esp_light_sleep_start},
    log::EspLogger,
    eventloop::EspSystemEventLoop,
    nvs::{EspNvs, EspDefaultNvsPartition, NvsDefault},
    mdns::EspMdns,
    mqtt::client::QoS,
};

use std::{
    time::Duration,
    sync::mpsc,
    sync::mpsc::RecvTimeoutError,
    sync::atomic::{AtomicU32, Ordering::Relaxed},
};
use anyhow;
use log::*;
use xxhash_rust::xxh3;

#[unsafe(link_section = ".rtc.data")]
static HOST_IP: AtomicU32 = AtomicU32::new(0);

fn read_mac() -> anyhow::Result<[u8; 6]> {
    let mut mac: [u8; 6] = [0; 6];
    let result = unsafe { esp_read_mac(mac.as_mut_ptr() as *mut u8, esp_mac_type_t_ESP_MAC_WIFI_STA) };
    if result != 0 {
        return Err(anyhow::anyhow!("Failed to read MAC address"));
    }
    Ok(mac)
}

fn main() -> anyhow::Result<()> {
    // It is necessary to call this function once. Otherwise, some patches to the runtime
    // implemented by esp-idf-sys might not link properly. See https://github.com/esp-rs/esp-idf-template/issues/71
    sys::link_patches();

    // Bind the log crate to the ESP Logging facilities
    EspLogger::initialize_default();

    sys_time::init_timezone();

    let mac_addr = read_mac()?;
    let hostname = &format!("esp32-{:02x}{:02x}{:02x}", mac_addr[3], mac_addr[4], mac_addr[5]);
    let id = hash_to_9_digit(hostname).to_string();
    
    let sys_loop = EspSystemEventLoop::take().expect("Failed to take system event loop");
    let nvs_partition = EspDefaultNvsPartition::take().expect("Failed to take default NVS partition");

    let wifi = wifi::set_up(hostname, &sys_loop, &nvs_partition)?;

    let ip_self = wifi.wifi().sta_netif().get_ip_info()?;
    info!("IP Info: {:?}", ip_self);

    let ip_broker = find_broker(hostname)?;
    info!("MQTT Broker IP: {:?}", ip_broker);
    let url = format!("mqtt://{}:{}", ip_broker, env!("MQTT_PORT"));

    let (mut client, rx) = handler::mqtt_create(&url, &id)?;
    let commands = format!("/esp32/{id}/+");
    let advertise_topic = format!("/new/{id}");

    let mut watering_timer = watering::Timer::new();
    update_time();

    loop {  
        match rx.recv_timeout(Duration::from_millis(1000)) {
            Ok(handler::Msg::Connected) => {
                client.subscribe(&commands, QoS::AtLeastOnce)?;
                client.publish(&advertise_topic, QoS::AtLeastOnce, false, id.as_bytes())?;
                handler::send_wait_state(&mut client, &id);
                info!("Connected to MQTT broker at {url}, subscribed to {commands}");
            }
            Ok(handler::Msg::Disconnected) => {
                info!("Disconnected from MQTT broker");
            }
            // TODO: Settings handling is completed. We need to handle the cmd logics here.
            // 1) What to do on a wait command? Wait will be in a json message with optional sub-command of duration.
            // 2) What to do on a scheduled run command? Will be a json with certain sub-command of scheduled or immediate
            // 3) What to do on a sudden run command? Same as 3), Need to ensure that a sudden command override any scheduled command.
            // 4) What to do on a stop command? Need to check if any watering is in progress which probably run in a separate thread, so need to find how to do this.
            // 5) What to do on a sleep command? Simply save the state and go to sleep for the duration of min(watering_timer._time_till_next_watering(), max_sleep_duration).
            Ok(handler::Msg::Received { topic, payload }) => match topic.rsplit('/').next(){
                Some("cmd") => handler::handle_cmd(&mut client, &id, payload),
                Some("settings") => watering_timer.renew_schedules(payload)?,
                _ => warn!("Received message on unknown topic: {}", topic),
            },

            Err(RecvTimeoutError::Timeout) => {
                // Periodic work: check watering timers, decide whether to sleep.
            }
            Err(RecvTimeoutError::Disconnected) => {
                anyhow::bail!("MQTT message channel disconnected");
            }
        }
    }
}

fn connect_to_evs(partition: &EspDefaultNvsPartition, name: &str) -> anyhow::Result<EspNvs<NvsDefault>> {
    let nvs = EspNvs::new(partition.clone(), name, true)?;
    Ok(nvs)
}

pub fn light_sleep(duration: Duration) {
    unsafe {
        info!("Entering light sleep for {} seconds", duration.as_secs());
        esp_sleep_enable_timer_wakeup(duration.as_micros() as u64);
        esp_light_sleep_start();
    }
}

pub fn deep_sleep(duration: Duration) {
    unsafe {
        info!("Entering deep sleep for {} seconds", duration.as_secs());
        esp_sleep_enable_timer_wakeup(duration.as_micros() as u64);
        esp_deep_sleep_start();
    }
}

fn update_time() {
    if sys_time::needs_sync() {
        if let Err(e) = sys_time::sync_time(Duration::from_secs(5)) {
            warn!("Failed to sync time: {:?}", e);
        } else {
            info!("Time synchronized successfully");
        }
        sys_time::mark_synced();
    }
}

fn saved_ip() -> Option<std::net::Ipv4Addr> {
    let ip = HOST_IP.load(Relaxed);
    if ip == 0 {
        return None;
    }
    Some(std::net::Ipv4Addr::from(ip))
}

fn find_broker(hostname:&str) -> anyhow::Result<std::net::Ipv4Addr> {
    if let Some(ip) = saved_ip() {
        return Ok(ip);
    }

    let mut mdns = EspMdns::take()?;
    mdns.set_hostname(hostname)?;

    let broker = env!("MQTT_BROKER").trim().trim_end_matches(".local");
    info!("Looking up broker: '{broker}'");

    let ip_broker = match broker.parse::<std::net::Ipv4Addr>() {
        Ok(ip) => ip,
        Err(_) => loop {
            match mdns.query_a(broker, Duration::from_secs(5)) {
                Ok(ip) => break ip,
                Err(e) => warn!("mDNS lookup failed: {e}, retrying"),
            }
        },
    };
    HOST_IP.store(u32::from(ip_broker), Relaxed);
    Ok(ip_broker)
}

fn hash_to_9_digit(input: &str) -> u32 {
	let mut hash = xxh3::Xxh3::new();
	hash.update(input.as_bytes());
	let out = hash.digest();
	(out % 1_000_000_000) as u32
}


