/*
Here is where we will handle messages and command from the MQTT broker.
The subscribed topics will have a format

	/<destination>/<id>/<command>
	
	* where destination is esp32 (for pi publish and esp32 subscribe) or pi (for esp32 publish and pi subscribe)
	* where id is the unique identifier for the esp32 so each esp32 have separate commands queues.
	* command towards the esp32 is currently:
		* settings - for sending a json object with settings for esp32 to update
		* status - for sending a string command such as RUN or DONE or WAIT to the esp32
		* time - for syncing the time of esp32 to the pi (esp32 deepsleep will desync the internal clock)
	* command from the esp32 are currently:
		* status - for sendin a string of WAIT (esp32 waiting for next command), DONE or INPROG
		* settings - for sending a string of current settings version to the pi.

On first connection for esp32 to the broker, publish to the global topic /new, 
sending the unique identifier of itself so pi can subscribe to the topics of this esp32.

For now the MQTT will be blocking instead of async, in the order
	* connect/reconnect to broker on wake
	* re-sync the time with pi
	* update settings if needed
	* then wait for commands from pi.
*/


use esp_idf_svc::mqtt::client::*;
use std::sync::mpsc;

use log::*;
use serde_json::json;

pub enum Msg {
	Connected,
	Disconnected,
	Received { topic: String, payload: Vec<u8> },
}

/// Creates an MQTT client and a receiver for incoming messages.
pub fn mqtt_create(url: &str, client_id: &str) -> anyhow::Result<(EspMqttClient<'static>, mpsc::Receiver<Msg>)> {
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
				} => {
						Msg::Received { topic: topic.into(), payload: data.to_vec()}
					},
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

pub fn handle_mqtt_message(
	client: &mut EspMqttClient,
	id_self: &str,
	topic: &str,
	payload: Vec<u8>,
) {
	let topic = topic.rsplit('/').next();
	match topic {
		Some("cmd") => handle_cmd(client, id_self, payload),
		Some("settings") => handle_settings(client, id_self, payload),
		_ => warn!("Received message on unknown topic: {}", topic.unwrap_or("")),
	}
}

pub fn to_pi_topic(id_self: &str, topic_type: &str) -> String {
	format!("/pi/{id_self}/{topic_type}")
}

pub fn send_wait_state(client: &mut EspMqttClient, id_self: &str) {
	let msg = r#"{"state":"WAIT"}"#;
	let _ = client.publish(
		&to_pi_topic(id_self, "state"), 
		QoS::AtLeastOnce, false, 
		msg.as_bytes()
	).unwrap();
}

fn handle_cmd(client: &mut EspMqttClient, id_self: &str, payload: Vec<u8>) {
	let cmd = String::from_utf8_lossy(&payload);
	info!("Received command: {}", cmd);
	let message = r#"{"status":"CMD"}"#;
	let _ = client.publish(&to_pi_topic(id_self, "state"), QoS::AtLeastOnce, false, message.as_bytes()).unwrap();
}

fn handle_settings(client: &mut EspMqttClient, id_self: &str, payload: Vec<u8>) {
	let settings = String::from_utf8_lossy(&payload);
	info!("Received settings: {}", settings);
	let message = r#"{"version": "1.0"}"#;
	let _ = client.publish(&to_pi_topic(id_self, "settings"), QoS::AtLeastOnce, false, message.as_bytes()).unwrap();
}


