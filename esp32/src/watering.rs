/*
This module will handle the watering logic for the irrigation system.
*/

// use std::time::{Duration, Instant};
// use esp_idf_svc::hal::gpio::{PinDriver, Pull};
#[derive(PartialEq, Eq, Ord, PartialOrd, Debug)]
/// The current Setting is very simple with only duration for watering require.
/// 
/// The reason is because we use a pressure regulated dripper. Currently at 7.8 Litres per hour.
/// 
/// And since it is dripping the rate will equalise over time across all drippers. Even at large amount such as 40-50.
/// 
/// Also, we will running zones sequentially, so volume from the taps will not be fight between zones.
/// and pressure will be maintained during watering.
pub struct Setting {
	duration: u32,
	number_of_drippers: u32,
	// Given by the PI database
	event_id: u32,
}

/// A struct to hold all the settings for a zone in the irrigation system.
/// The settings works as a mapping of time (in seconds) to a watering duration.
/// the time will start at 000000 and will be incremented by 1 secs for each entry.
pub struct Timer {
	times: Vec<(u32, Setting)>,
	last_watered: Option<usize>,
}

const OVERLAP_TIME_FRAME: u32 = 3 * 60 * 60;
const THREE_O_CLOCK: u32 = 3 * 60 * 60;

impl Timer {
	pub fn _new() -> Self {
		Self {
			times: Vec::new(),
			last_watered: None,
		}
	}

	// Watering is overlapped if new set time is within the duration of an existing setting.
	// We want setting to be within 3 hours of each others.
	fn _overlapped(&self, time: u32) -> bool {
		for (t, _) in &self.times {
			if time > *t && time < *t + OVERLAP_TIME_FRAME {
				return true;
			}
			else if time <= THREE_O_CLOCK && *t >= THREE_O_CLOCK && time + OVERLAP_TIME_FRAME > *t {
				return true;
			}
		}
		false
	}

	pub fn _add_setting(&mut self, time: u32, setting: Setting) -> bool {
		if self._overlapped(time) {
			return false;
		}
		let (idx, exist) = self._insert_position(time);
		self._insert_setting(idx, exist, time, setting);
		true
	}

	// Very small number of settings so linear is fine. There wouldn't even be 10 settings for any zone.
	fn _insert_position(&self, time: u32) -> (Option<usize>, bool) {
		for (i, (t, _)) in self.times.iter().enumerate() {
			if time == *t {
				return (Some(i), true);
			}
			else if time < *t {
				return (Some(i), false);
			}
		}
		(None, false)
	}

	/// Insert a new setting into the timer.
	fn _insert_setting(&mut self, idx: Option<usize>, exist: bool, time: u32, setting: Setting) {
		let Some(idx) = idx else {
			self.times.push((time, setting));
			return;
		};
		if exist {
			self.times[idx] = (time, setting);
		}
		else {
			self.times.insert(idx, (time, setting));
		}

	}

	/// Call when a it is time to water the zone.
	pub fn _run() {}

	/// Get the current time in seconds and check for next watering time.
	/// The difference is the time to wait before next cycle of watering.
	pub fn _time_till_next_watering(&self) -> Option<u32> {

		None
	}
}

pub fn _start() {

}

pub fn _stop() {

}