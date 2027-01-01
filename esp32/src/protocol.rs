/*
The wire format between the Pi and the ESP32. Every payload is JSON.

Topics have the format

	/<destination>/<id>/<kind>

	* destination is esp32 (Pi publishes, ESP32 subscribes) or pi (the other way around)
	* id is the unique identifier of the ESP32, so each one has its own queues

Pi -> ESP32
	/esp32/<id>/settings   the watering schedules, see watering.rs. Sent on every /new
	/esp32/<id>/cmd        one of
		{"wait": {"duration": <seconds>, "reason": "<text>"}}
		{"run": {"type": "scheduled run"}}
		{"run": {"type": "on demand", "duration": <seconds>}}
		"stop"
		"cancel"    skip the next scheduled run
		"sleep"
		"done"      first boot setup is finished

ESP32 -> Pi
	/new/<id>              "<id>", on every connect, so the Pi can subscribe to this ESP32
	/pi/<id>/settings      {"version": <number>}, after settings are applied
	/pi/<id>/status        one of
		{"wait": "setup"}          first boot, nothing is due, waiting for "done"
		{"wait": "any"}
		{"wait": "scheduled run"}
		{"wait": "wake for <reason>"}
		{"in-progress": <seconds>}   the valve has just opened
		{"watering": <seconds left>} checking in during a run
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
	Done,
}

#[derive(Deserialize, Debug, PartialEq)]
#[serde(tag = "type")]
pub enum RunRequest {
	#[serde(rename = "scheduled run")]
	Scheduled,
	#[serde(rename = "on demand")]
	OnDemand { duration: u32 },
}

impl Command {
	/// Reads a cmd message from the Pi, see the list at the top of this file.
	pub fn parse(payload: &[u8]) -> serde_json::Result<Self> {
		let value: Value = serde_json::from_slice(payload)?;
		// Stop, cancel, sleep and done carry no data, so both "stop" and {"stop": <anything>} are accepted.
		if value == "stop" || value.get("stop").is_some() {
			return Ok(Self::Stop);
		}
		if value == "cancel" || value.get("cancel").is_some() {
			return Ok(Self::Cancel);
		}
		if value == "sleep" || value.get("sleep").is_some() {
			return Ok(Self::Sleep);
		}
		if value == "done" || value.get("done").is_some() {
			return Ok(Self::Done);
		}
		serde_json::from_value(value)
	}
}

#[derive(Serialize, Debug)]
#[serde(rename_all = "lowercase")]
pub enum Status<'a> {
	Wait(&'a str),
	#[serde(rename = "in-progress")]
	InProgress(u32),
	Watering(u32),
	Done,
}

/// Like WAIT_ANY, but still in first boot setup.
pub const WAIT_SETUP: &str = "setup";
/// Nothing is due soon, the Pi can send anything.
pub const WAIT_ANY: &str = "any";
/// A schedule is close, we are waiting for the Pi's go-ahead.
pub const WAIT_SCHEDULED: &str = "scheduled run";

#[derive(Serialize, Debug)]
pub struct SettingsVersion {
	pub version: u32,
}
