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
use std::time::Duration;

// Kept short so a missing network doesn't keep the radio on.
const CACHED_TIMEOUT: Duration = Duration::from_secs(5);
const SCAN_TIMEOUT: Duration = Duration::from_secs(10);
const DHCP_TIMEOUT: Duration = Duration::from_secs(5);
const RADIO_TIMEOUT: Duration = Duration::from_secs(2);

// Save the last access point and channel to RTC memory so current spike doesn't last long.
#[unsafe(link_section = ".rtc.data")]
static AP_CHANNEL: AtomicU8 = AtomicU8::new(0);
#[unsafe(link_section = ".rtc.data")]
static AP_BSSID: [AtomicU8; 6] = [const { AtomicU8::new(0) }; 6];

/// Sets up the radio and tries to connect, the flag says whether it did. The driver is
/// returned either way so that we can try again: it can only be set up once.
pub fn set_up(hostname: &str, sys_loop: &EspSystemEventLoop, nvs: Option<&EspDefaultNvsPartition>) -> anyhow::Result<(BlockingWifi<EspWifi<'static>>, bool)> {
    let wifi = configure_wifi(hostname, sys_loop, nvs)?;
    let mut wifi = BlockingWifi::wrap(wifi, sys_loop.clone())?;
    let connected = connect_wifi(&mut wifi)
        .inspect_err(|e| log::warn!("Wifi unavailable: {e:?}"))
        .is_ok();
    Ok((wifi, connected))
}

/// Turns the radio off, for light sleep. Time limited, as the valve may be open.
pub fn suspend(wifi: &mut BlockingWifi<EspWifi<'static>>) {
    disconnect(wifi);
    let stopped = wifi.wifi_mut().stop().and_then(|_| {
        wifi.wifi_wait_while(|| wifi.wifi().is_started(), Some(RADIO_TIMEOUT))
    });
    if let Err(e) = stopped {
        log::warn!("Failed to stop wifi: {e}");
    }
}

/// Leaves the access point. `BlockingWifi::disconnect` has no time limit, so this uses
/// our own.
fn disconnect(wifi: &mut BlockingWifi<EspWifi<'static>>) {
    let _ = wifi.wifi_mut().disconnect();
    let _ = wifi.wifi_wait_while(|| wifi.wifi().is_connected(), Some(RADIO_TIMEOUT));
}

/// Connects again after `suspend`, trying the access point used last first.
pub fn resume(wifi: &mut BlockingWifi<EspWifi<'static>>) -> anyhow::Result<()> {
    // Use the access point saved last time.
    wifi.set_configuration(&client_config(true))?;
    connect_wifi(wifi)
}

/// The Wi-Fi settings to connect with. With `use_cache` it goes straight to the access
/// point and channel which worked last, which skips the scan.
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

/// Remembers the access point we are on, through deep sleep, for a fast connect next time.
fn save_ap() -> anyhow::Result<()> {
    let mut info = wifi_ap_record_t::default();
    esp!(unsafe { esp_wifi_sta_get_ap_info(&mut info) })?;
    for (slot, byte) in AP_BSSID.iter().zip(info.bssid) {
        slot.store(byte, Relaxed);
    }
    AP_CHANNEL.store(info.primary, Relaxed);
    Ok(())
}

/// Creates the Wi-Fi driver, with DHCP under our hostname. It takes the radio peripheral,
/// so it can only run once a boot. It starts with the saved access point, unless a time
/// sync is due: then it scans for the strongest one again, so a weak one isn't kept.
fn configure_wifi(hostname: &str, sys_loop: &EspSystemEventLoop, nvs: Option<&EspDefaultNvsPartition>) -> anyhow::Result<EspWifi<'static>> {
    let peripherals = Peripherals::take().expect("Failed to take peripherals");
    let wifi = WifiDriver::new(peripherals.modem, sys_loop.clone(), nvs.cloned())?;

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

    wifi.set_configuration(&client_config(!crate::sys_time::needs_sync()))?;

    Ok(wifi)
}

/// Like `BlockingWifi::connect`, but with our own time limit.
fn associate(wifi: &mut BlockingWifi<EspWifi<'static>>, timeout: Duration) -> anyhow::Result<()> {
    wifi.wifi_mut().connect()?;
    wifi.wifi_wait_while(|| wifi.wifi().is_connected().map(|c| !c), Some(timeout))?;
    Ok(())
}

/// Starts the radio and gets an IP address: first from the saved access point, then by a
/// full scan if that fails. Every step has a time limit, so a missing network costs well
/// under half a minute.
fn connect_wifi(wifi: &mut BlockingWifi<EspWifi<'static>>) -> anyhow::Result<()> {
    wifi.wifi_mut().start()?;
    wifi.wifi_wait_while(|| wifi.wifi().is_started().map(|s| !s), Some(RADIO_TIMEOUT))?;

    if let Err(e) = associate(wifi, CACHED_TIMEOUT) {
        log::warn!("Wifi connect failed: {e}, retrying without cache");
        AP_CHANNEL.store(0, Relaxed);
        disconnect(wifi);
        wifi.set_configuration(&client_config(false))?;
        associate(wifi, SCAN_TIMEOUT)?;
    }
    info!("Wifi connected");

    wifi.ip_wait_while(|| wifi.wifi().is_up().map(|up| !up), Some(DHCP_TIMEOUT))?;
    info!("Wifi netif up");

    save_ap()?;
    Ok(())
}