/*
The MQTT connection: finding the broker, connecting, subscribing and publishing.
The payload formats are in protocol.rs.
*/

use crate::protocol::{SettingsVersion, Status};

use esp_idf_svc::{mdns::EspMdns, mqtt::client::*};
use serde::Serialize;
use std::{
	net::Ipv4Addr,
	sync::atomic::{AtomicU32, Ordering::Relaxed},
	sync::mpsc::{self, RecvTimeoutError},
	time::{Duration, Instant},
};

use log::*;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const MDNS_ATTEMPTS: u32 = 2;

/// The broker's IP, kept through deep sleep. 0 means unknown.
#[unsafe(link_section = ".rtc.data")]
static HOST_IP: AtomicU32 = AtomicU32::new(0);

pub enum Msg {
	Connected,
	Disconnected,
	Received { topic: String, payload: Vec<u8> },
}

pub struct Link {
	// `client` is declared first so it is dropped before `rx`.
	client: EspMqttClient<'static>,
	rx: mpsc::Receiver<Msg>,
	id: String,
}

/// Connects and subscribes, or gives up after CONNECT_TIMEOUT. On failure the saved
/// broker address is forgotten.
pub fn connect(hostname: &str, id: &str) -> anyhow::Result<Link> {
	try_connect(hostname, id).inspect_err(|_| {
		HOST_IP.store(0, Relaxed); // the Pi's IP may have changed, look it up next time
	})
}

/// The steps of `connect`: find the broker, start a client, wait until it is connected,
/// then subscribe.
fn try_connect(hostname: &str, id: &str) -> anyhow::Result<Link> {
	let url = format!("mqtt://{}:{}", find_broker(hostname)?, env!("MQTT_PORT"));

	let (client, rx) = create_client(&url, id)?;
	let mut link = Link { client, rx, id: id.to_string() };

	let deadline = Instant::now() + CONNECT_TIMEOUT;
	loop {
		match link.recv(deadline.saturating_duration_since(Instant::now())) {
			Ok(Msg::Connected) => break,
			Ok(_) => {}
			Err(e) => anyhow::bail!("No connection to {url}: {e}"),
		}
	}
	link.subscribe()?;
	info!("Connected to MQTT broker at {url}");
	Ok(link)
}

/// Creates an MQTT client and a receiver for what arrives. A thread turns the client's
/// events into `Msg`s, so the main loop can wait for them with a time limit.
fn create_client(url: &str, client_id: &str) -> anyhow::Result<(EspMqttClient<'static>, mpsc::Receiver<Msg>)> {
	let (mqtt_client, mut mqtt_conn) = EspMqttClient::new(
		url,
		&MqttClientConfiguration {
			client_id: Some(client_id),
			disable_clean_session: false,
			username: Some(env!("MQTT_USERNAME")),
			password: Some(env!("MQTT_PASSWORD")),
			..Default::default()
		}
	)?;

	let (tx, rx) = mpsc::channel();

	// There are 6 channels 3 to and 3 from the esp32. Each channel is set experiementally to 1024 bytes or 1KB.
	std::thread::Builder::new().stack_size(6 * 1024).spawn(move || {
		while let Ok(ev) = mqtt_conn.next() {
			let msg = match ev.payload() {
				EventPayload::Connected(_) => Msg::Connected,
				EventPayload::Disconnected => Msg::Disconnected,
				EventPayload::Received {
					topic: Some(topic),
					data,
					details: Details::Complete,
					..
				} => Msg::Received { topic: topic.into(), payload: data.to_vec() },
				EventPayload::Error(e) => {
					warn!("MQTT Error: {:?}", e);
					continue;
				}
				_ => continue,
			};
			if tx.send(msg).is_err() {
				warn!("MQTT message channel closed");
				break;
			}
		}
	})?;
	Ok((mqtt_client, rx))
}

impl Link {
	/// The next message or change in the connection, waiting at most `timeout`.
	pub fn recv(&self, timeout: Duration) -> Result<Msg, RecvTimeoutError> {
		self.rx.recv_timeout(timeout)
	}

	/// Subscribes to everything addressed to us and announces ourselves.
	/// Needed after every (re)connect. The Pi then sends the settings.
	pub fn subscribe(&mut self) -> anyhow::Result<()> {
		self.client.subscribe(&format!("/esp32/{}/+", self.id), QoS::AtLeastOnce)?;
		let topic = format!("/new/{}", self.id);
		let id = self.id.clone();
		self.publish(&topic, &id);
		Ok(())
	}

	/// Tells the Pi what we are doing: waiting, watering or done.
	pub fn publish_status(&mut self, status: Status) {
		let topic = format!("/pi/{}/status", self.id);
		self.publish(&topic, &status);
	}

	/// Confirms to the Pi which settings we have applied.
	pub fn publish_settings_version(&mut self, version: u32) {
		let topic = format!("/pi/{}/settings", self.id);
		self.publish(&topic, &SettingsVersion { version });
	}

	/// A failed publish is only logged: watering must carry on without the Pi.
	fn publish(&mut self, topic: &str, message: &impl Serialize) {
		let sent = serde_json::to_vec(message)
			.map_err(anyhow::Error::from)
			.and_then(|data| Ok(self.client.publish(topic, QoS::AtLeastOnce, false, &data)?));
		match sent {
			Ok(_) => info!("Published to {topic}"),
			Err(e) => warn!("Failed to publish to {topic}: {e:?}"),
		}
	}
}

/// The broker address found on an earlier wake, which saves looking it up again.
fn saved_ip() -> Option<Ipv4Addr> {
	let ip = HOST_IP.load(Relaxed);
	if ip == 0 {
		return None;
	}
	Some(Ipv4Addr::from(ip))
}

/// The broker's address: the saved one, else MQTT_BROKER itself if it is an IP address,
/// else an mDNS lookup of that name.
fn find_broker(hostname: &str) -> anyhow::Result<Ipv4Addr> {
	if let Some(ip) = saved_ip() {
		return Ok(ip);
	}

	let broker = env!("MQTT_BROKER").trim().trim_end_matches(".local");
	info!("Looking up broker: '{broker}'");

	let ip_broker = match broker.parse::<Ipv4Addr>() {
		Ok(ip) => ip,
		Err(_) => {
			let mut mdns = EspMdns::take()?;
			mdns.set_hostname(hostname)?;
			(0..MDNS_ATTEMPTS)
				.find_map(|_| {
					mdns.query_a(broker, Duration::from_secs(2))
						.inspect_err(|e| warn!("mDNS lookup failed: {e}"))
						.ok()
				})
				.ok_or_else(|| anyhow::anyhow!("mDNS could not find '{broker}'"))?
		}
	};
	HOST_IP.store(u32::from(ip_broker), Relaxed);
	Ok(ip_broker)
}
