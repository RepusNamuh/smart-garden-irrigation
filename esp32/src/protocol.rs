/*
The wire format between the Pi and the ESP32. Every payload is JSON.

Topics have the format

	/<destination>/<id>/<kind>

	* destination is esp32 (Pi publishes, ESP32 subscribes) or pi (the other way around)
	* id is the unique identifier of the ESP32, so each one has its own queues

Pi -> ESP32
	/esp32/<id>/settings   (retained) the watering schedules, see watering.rs
	/esp32/<id>/cmd        one of
		{"wait": {"duration": <seconds>, "reason": "<text>"}}
		{"run": {"type": "scheduled run"}}
		{"run": {"type": "on demand", "duration": <seconds>}}
		"stop"
		"cancel"    skip the next scheduled run
		"sleep"

ESP32 -> Pi
	/new/<id>              "<id>", on every connect, so the Pi can subscribe to this ESP32
	/pi/<id>/settings      {"version": <number>}, after settings are applied
	/pi/<id>/status        one of
		{"wait": "any"}
		{"wait": "scheduled run"}
		{"wait": "wake for <reason>"}
		"done"
*/

use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Deserialize, Debug, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum Command {
	Wait { duration: u64, reason: String },
	Run(RunRequest),
	Stop,
	Cancel,
	Sleep,
}

#[derive(Deserialize, Debug, PartialEq)]
#[serde(tag = "type")]
pub enum RunRequest {
	#[serde(rename = "scheduled run")]
	Scheduled,
	#[serde(rename = "on demand")]
	OnDemand { duration: u64 },
}

impl Command {
	pub fn parse(payload: &[u8]) -> serde_json::Result<Self> {
		let value: Value = serde_json::from_slice(payload)?;
		// Stop, cancel and sleep carry no data, so both "stop" and {"stop": <anything>} are accepted.
		if value == "stop" || value.get("stop").is_some() {
			return Ok(Self::Stop);
		}
		if value == "cancel" || value.get("cancel").is_some() {
			return Ok(Self::Cancel);
		}
		if value == "sleep" || value.get("sleep").is_some() {
			return Ok(Self::Sleep);
		}
		serde_json::from_value(value)
	}
}

#[derive(Serialize, Debug)]
#[serde(rename_all = "lowercase")]
pub enum Status<'a> {
	Wait(&'a str),
	Done,
}

/// Nothing is due soon, the Pi can send anything.
pub const WAIT_ANY: &str = "any";
/// A schedule is close, we are waiting for the Pi's go-ahead.
pub const WAIT_SCHEDULED: &str = "scheduled run";

#[derive(Serialize, Debug)]
pub struct SettingsVersion {
	pub version: u32,
}
