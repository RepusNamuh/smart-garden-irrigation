#![allow(unexpected_cfgs)]
#![allow(unknown_lints)]

mod handler;
mod watering;
mod wifi;

use esp_idf_svc::{
    sys,
    sys::{esp_mac_type_t_ESP_MAC_WIFI_STA, esp_read_mac},
    log::EspLogger,
    eventloop::EspSystemEventLoop,
    nvs::EspDefaultNvsPartition,
    mdns::EspMdns,
    mqtt::client::QoS,
};

use std::{
    thread::sleep,
    time::Duration,
    sync::mpsc::RecvTimeoutError,
};

use log::*;
use anyhow;
use xxhash_rust::xxh3;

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

    let mac_addr = read_mac()?;
    let hostname = &format!("esp32-{:02x}{:02x}{:02x}", mac_addr[3], mac_addr[4], mac_addr[5]);
    let id = hash_to_9_digit(hostname).to_string();
    
    let sys_loop = EspSystemEventLoop::take().expect("Failed to take system event loop");
    let nvs = EspDefaultNvsPartition::take().expect("Failed to take default NVS partition");

    let wifi = wifi::set_up(hostname, &sys_loop, &nvs)?;

    let mut mdns = EspMdns::take()?;
    mdns.set_hostname(hostname)?;

    let ip_self = wifi.wifi().sta_netif().get_ip_info()?;
    info!("IP Info: {:?}", ip_self);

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
    info!("MQTT Broker IP: {:?}", ip_broker);
    let url = format!("mqtt://{}:{}", ip_broker, env!("MQTT_PORT"));

    let (mut client, rx) = handler::mqtt_create(&url, &id)?;
    let commands = format!("/esp32/{id}/+");
    let state = format!("/pi/{id}/state");
    let advertise_topic = format!("/new/{id}");

    loop {  
        match rx.recv_timeout(Duration::from_millis(1000)) {
            Ok(handler::Msg::Connected) => {
                client.subscribe(&commands, QoS::AtLeastOnce)?;
                client.publish(&advertise_topic, QoS::AtLeastOnce, false, id.as_bytes())?;
                client.publish(&state, QoS::AtLeastOnce, false, b"WAIT")?;
                info!("Connected to MQTT broker at {url}, subscribed to {commands}");
            }
            Ok(handler::Msg::Disconnected) => {
                info!("Disconnected from MQTT broker");
            }
            Ok(handler::Msg::Received { topic, payload }) => match topic.rsplit('/').next(){
                Some("time") => info!("Received time update, No impl yet"),
                Some("settings") => info!("Received settings update, No impl yet"),
                Some("command") => info!("Command received: {:?}", String::from_utf8_lossy(&payload)),
                _ => warn!("Received message on unknown topic: {}", topic),
            }
            Err(RecvTimeoutError::Timeout) => {
                // Periodic work: check watering timers, decide whether to sleep.
            }
            Err(RecvTimeoutError::Disconnected) => {
                anyhow::bail!("MQTT message channel disconnected");
            }
        }
    }
}

fn hash_to_9_digit(input: &str) -> u32 {
	let mut hash = xxh3::Xxh3::new();
	hash.update(input.as_bytes());
	let out = hash.digest();
	(out % 1_000_000_000) as u32
}


