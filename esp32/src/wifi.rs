/**
 * Stuff to think about wifi. What happen if the wifi is not up.
 * connect()? would return error or block indefinitely.
 * If it return error, mqtt connect would fail as well. Do we retry at all.
 * What to make sure that a schedule is follow after deep sleep even if wifi failed. Or the Pi fail
 * 
 * For later obviously. For now, this is enough.
 */

use core::convert::TryInto;
use embedded_svc::wifi::{
    AuthMethod, ClientConfiguration as Cliconfig, 
    Configuration as WifiConfig,
    ScanMethod
};

use esp_idf_svc::hal::{
    peripherals::Peripherals,
};

use esp_idf_svc::ipv4::{
    ClientConfiguration as IpClientConfig, Configuration as IpConfig,
    DHCPClientSettings
};

use esp_idf_svc::{
    netif::{EspNetif, NetifConfiguration, NetifStack},
    wifi::{BlockingWifi, EspWifi, WifiDriver},
    eventloop::EspSystemEventLoop,
    nvs::EspDefaultNvsPartition,
    sys::{esp, esp_wifi_sta_get_ap_info, wifi_ap_record_t},
};

use core::sync::atomic::{AtomicU8, Ordering::Relaxed};

use log::info;
use anyhow;

// Save the last access point and channel to RTC memory so current spike doesn't last long.
#[unsafe(link_section = ".rtc.data")]
static AP_CHANNEL: AtomicU8 = AtomicU8::new(0);
#[unsafe(link_section = ".rtc.data")]
static AP_BSSID: [AtomicU8; 6] = [const { AtomicU8::new(0) }; 6];

pub fn set_up(hostname: &str, sys_loop: &EspSystemEventLoop, nvs: Option<&EspDefaultNvsPartition>) -> anyhow::Result<BlockingWifi<EspWifi<'static>>> {
    let wifi = configure_wifi(hostname, sys_loop, nvs)?;
    let mut wifi = BlockingWifi::wrap(wifi, sys_loop.clone())?;
    connect_wifi(&mut wifi)?;
    Ok(wifi)
}

/// Turns the radio off, for light sleep.
pub fn suspend(wifi: &mut BlockingWifi<EspWifi<'static>>) {
    let _ = wifi.disconnect();
    if let Err(e) = wifi.stop() {
        log::warn!("Failed to stop wifi: {e}");
    }
}

/// Connects again after `suspend`.
pub fn resume(wifi: &mut BlockingWifi<EspWifi<'static>>) -> anyhow::Result<()> {
    connect_wifi(wifi)
}

fn client_config(use_cache: bool) -> WifiConfig {
    let channel = Some(AP_CHANNEL.load(Relaxed)).filter(|&c| use_cache && c != 0);
    let bssid = channel.map(|_| core::array::from_fn(|i| AP_BSSID[i].load(Relaxed)));

    let mut wifi_config = Cliconfig {
        ssid: env!("SSID").try_into().unwrap(),
        password: env!("PASSWORD").try_into().unwrap(),
        bssid,
        channel,
        auth_method: AuthMethod::WPAWPA2Personal,
        ..Default::default()
    };
    if channel.is_some() {
        wifi_config.scan_method = ScanMethod::FastScan;
    }
    WifiConfig::Client(wifi_config)
}

fn save_ap() -> anyhow::Result<()> {
    let mut info = wifi_ap_record_t::default();
    esp!(unsafe { esp_wifi_sta_get_ap_info(&mut info) })?;
    for (slot, byte) in AP_BSSID.iter().zip(info.bssid) {
        slot.store(byte, Relaxed);
    }
    AP_CHANNEL.store(info.primary, Relaxed);
    Ok(())
}

fn configure_wifi(hostname: &str, sys_loop: &EspSystemEventLoop, nvs: Option<&EspDefaultNvsPartition>) -> anyhow::Result<EspWifi<'static>> {
    let peripherals = Peripherals::take().expect("Failed to take peripherals");
    let wifi = WifiDriver::new(peripherals.modem, sys_loop.clone(), nvs.cloned())?;;

    let mut wifi = EspWifi::wrap_all(
        wifi,
        // Note that setting a custom hostname can be used with any network adapter, not just Wifi
        // I.e. that would work with Eth as well, because DHCP is an L3 protocol
        EspNetif::new_with_conf(&NetifConfiguration {
            ip_configuration: Some(IpConfig::Client(IpClientConfig::DHCP(
                DHCPClientSettings {
                    hostname: Some(hostname.try_into().unwrap()),
                },
            ))),
            ..NetifConfiguration::wifi_default_client()
        })?,
        #[cfg(esp_idf_esp_wifi_softap_support)]
        EspNetif::new(NetifStack::Ap)?,
    )?;

    wifi.set_configuration(&client_config(true))?;

    Ok(wifi)
}

fn connect_wifi(wifi: &mut BlockingWifi<EspWifi<'static>>) -> anyhow::Result<()> {
    wifi.start()?;

    if let Err(e) = wifi.connect() {
        log::warn!("Wifi connect failed: {e}, retrying without cache");
        AP_CHANNEL.store(0, Relaxed);
        let _ = wifi.disconnect();
        wifi.set_configuration(&client_config(false))?;
        wifi.connect()?;
    }
    info!("Wifi connected");

    wifi.wait_netif_up()?;
    info!("Wifi netif up");

    save_ap()?;
    Ok(())
}