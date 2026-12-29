/*
This module will handle the watering logic for the irrigation system.
*/

// use std::time::{Duration, Instant};
// use esp_idf_svc::hal::gpio::{PinDriver, Pull};
#[derive(PartialEq, Eq, Ord, PartialOrd, Debug, Clone, Copy)]
/// The current Setting is very simple with only duration for watering require.
/// 
/// The reason is because we use a pressure regulated dripper. Currently at 7.8 Litres per hour.
/// 
/// And since it is dripping the rate will equalise over time across all drippers. Even at large amount such as 40-50.
/// 
/// Also, we will running zones sequentially, so volume from the taps will not be fight between zones.
/// and pressure will be maintained during watering.
pub struct Schedule {
	start_time: u32,
	duration: u32,
	// Bitmask for days of the week. Mon = 1... Sun = 64.
	day_mask: u8,
}

/// A struct to hold all the settings for a zone in the irrigation system.
/// The settings works as a mapping of time (in seconds) to a watering duration.
/// the time will start at 000000 and will be incremented by 1 seconds for each entry.
pub struct Timer {
	schedules: Vec<Schedule>,
	// The last time the zone was watered.
	// First number is the time in seconds, the second number is the bimask for the day of the week.
	last_watered: Option<(u32, u8)>,
}

const OVERLAP_TIME_FRAME: u32 = 3 * 60 * 60;
const THREE_O_CLOCK: u32 = 3 * 60 * 60;

impl Timer {
	pub fn _new() -> Self {
		Self {
			schedules: Vec::new(),
			last_watered: None,
		}
	}

	// Watering is overlapped if new set time is within the duration of an existing setting.
	// We want setting to be within 3 hours of each others.
	fn _overlapped(&self, schedule: Schedule) -> bool {
		false
	}

	pub fn _add_schedule(&mut self, schedule: Schedule) -> bool {
		if self._overlapped(schedule) {
			return false;
		}
		let (idx, exist) = self._insert_position(schedule.start_time);
		self._insert_schedule(idx, exist, schedule);
		true
	}

	// Very small number of settings so linear is fine. There wouldn't even be 10 settings for any zone.
	fn _insert_position(&self, time: u32) -> (Option<usize>, bool) {
		(None, false)
	}

	/// Insert a new setting into the timer.
	fn _insert_schedule(&mut self, idx: Option<usize>, exist: bool, schedule: Schedule) {
		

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