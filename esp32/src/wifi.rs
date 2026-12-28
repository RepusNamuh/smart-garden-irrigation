use core::convert::TryInto;
use embedded_svc::wifi::{AuthMethod, ClientConfiguration as Cliconfig, Configuration as WifiConfig};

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
};

use log::info;
use anyhow;
use dotenvy::dotenv;

pub fn set_up(hostname: &str, sys_loop: &EspSystemEventLoop, nvs: &EspDefaultNvsPartition) -> anyhow::Result<BlockingWifi<EspWifi<'static>>> {
    let wifi = configure_wifi(hostname, sys_loop, nvs)?;
    let mut wifi = BlockingWifi::wrap(wifi, sys_loop.clone())?;
    connect_wifi(&mut wifi)?;
    Ok(wifi)
}

fn configure_wifi(hostname: &str, sys_loop: &EspSystemEventLoop, nvs: &EspDefaultNvsPartition) -> anyhow::Result<EspWifi<'static>> {
    let peripherals = Peripherals::take().expect("Failed to take peripherals");
    let wifi = WifiDriver::new(peripherals.modem, sys_loop.clone(), Some(nvs.clone()))?;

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

    dotenv().ok();
    let ssid = env!("SSID");
    let pwrd = env!("PASSWORD");

    let wifi_configuration = WifiConfig::Client(Cliconfig {
        ssid: ssid.try_into().unwrap(),
        bssid: None,
        auth_method: AuthMethod::WPAWPA2Personal,
        password: pwrd.try_into().unwrap(),
        channel: None,
        ..Default::default()
    });
    wifi.set_configuration(&wifi_configuration)?;

    Ok(wifi)
}

fn connect_wifi(wifi: &mut BlockingWifi<EspWifi<'static>>) -> anyhow::Result<()> {
    wifi.start()?;
    info!("Wifi started");

    wifi.connect()?;
    info!("Wifi connected");

    wifi.wait_netif_up()?;
    info!("Wifi netif up");

    Ok(())
}