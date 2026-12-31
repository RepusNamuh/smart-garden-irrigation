/*
This module will handle the watering logic for the irrigation system.
*/

use serde::{Deserialize, Serialize};
use serde_json::json;
use super::sys_time;
use log::*;

// use std::time::{Duration, Instant};
// use esp_idf_svc::hal::gpio::{PinDriver, Pull};
#[derive(PartialEq, Eq, Ord, PartialOrd, Debug, Clone, Copy, Serialize, Deserialize)]
/// The current Setting is very simple with only duration for watering require.
/// 
/// The reason is because we use a pressure regulated dripper. Currently at 7.8 Litres per hour.
/// 
/// And since it is dripping the rate will equalise over time across all drippers. Even at large amount such as 40-50.
/// 
/// Also, we will running zones sequentially, so volume from the taps will not be fight between zones.
/// and pressure will be maintained during watering.
pub struct Schedule {
	start_time: u64,
	waiting_time: u32,
	duration: u32,
	// Bitmask for days of the week. Sun = 1, Mon = 2, ..., Sat = 64.
	day_mask: u8,
}

#[derive(Deserialize, Debug)]
struct SchedulePayload {
	start: u64,
	days: u8,
	duration_s: u32,
}

#[derive(Deserialize, Debug)]
struct Payload {
	max_run_s: u32,
	schedules: Vec<SchedulePayload>,
}

impl Into<Schedule> for SchedulePayload {
	fn into(self) -> Schedule {
		Schedule {
			start_time: self.start,
			waiting_time: 0,
			duration: self.duration_s,
			day_mask: self.days,
		}
	}
}

/// A struct to hold all the settings for a zone in the irrigation system.
/// The settings works as a mapping of time (in seconds) to a watering duration.
/// the time will start at 000000 and will be incremented by 1 seconds for each entry.
pub struct Timer {
	schedules: Vec<Schedule>,
	max_duration: Option<u32>,
}

const SECONDS_PER_DAY: u32 = 24 * 60 * 60;

impl Timer {
	pub fn new() -> Self {
		Self {
			schedules: Vec::new(),
			max_duration: None,
		}
	}

	/// Update the timer with new schedules and maximum duration.
	pub fn renew_schedules(&mut self, payload: Vec<u8>) -> anyhow::Result<()> {
		let settings: Payload = serde_json::from_slice(&payload)?;
		let max_duration = settings.max_run_s;
		let mut schedules: Vec<Schedule> = settings.schedules.into_iter().map(|s| s.into()).collect();

		self.max_duration = Some(max_duration);
		schedules.sort_by(|a, b| a.start_time.cmp(&b.start_time));
		self.schedules = schedules;
		info!("Updated watering schedules: {:?}", self.schedules);
		Ok(())
	}

	/// Get the current time in seconds and check for next watering time.
	/// The difference is the time to wait before next cycle of watering.
	pub fn _time_till_next_watering(&self) -> Option<u32> {
		let t = sys_time::local_time();
		let now = (t.tm_hour *3600 + t.tm_min * 60 + t.tm_sec) as u32;
		let today = t.tm_wday as u32;
		
		(0..=7).find_map(|days_ahead| {
			let day_bit = 1u8 << today;

			self.schedules
				.iter()
				.filter(|s| s.day_mask & day_bit != 0)
				.find(|s| days_ahead > 0 || s.start_time as u32 > now)
				.map(|s| {
					let time = days_ahead * SECONDS_PER_DAY + s.start_time as u32 - now;
					info!("Next watering in {} seconds, schedule: {:?}", time, s);
					(time, *s)
				})
		});
		None
	}
}

pub fn _start() {

}

pub fn _stop() {

}