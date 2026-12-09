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
};

use std::{
    thread::sleep,
    time::Duration,
};

use log::info;
use anyhow;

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

    
    let sys_loop = EspSystemEventLoop::take().expect("Failed to take system event loop");
    let nvs = EspDefaultNvsPartition::take().expect("Failed to take default NVS partition");

    let wifi = wifi::set_up(hostname, &sys_loop, &nvs)?;

    let mut mdns = EspMdns::take()?;
    mdns.set_hostname(hostname)?;

    let ip_info = wifi.wifi().sta_netif().get_ip_info()?;
    info!("IP Info: {:?}", ip_info);

    loop {  
        sleep(Duration::from_secs(1));
    }
}


