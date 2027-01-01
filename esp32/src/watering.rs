/*
This module will handle the watering logic for the irrigation system.
*/

use serde::{Deserialize, Serialize};
use super::sys_time;
use esp_idf_svc::nvs::{EspNvs, NvsDefault};
use log::*;
use postcard;
use std::time::{Duration, Instant};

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
	/// Seconds after midnight, local time.
	start_time: u64,
	/// How long we last waited for the Pi after start_time, in seconds.
	pub waiting_time: u32,
	pub duration: u32,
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
	version: u32,
	schedules: Vec<SchedulePayload>,
}

impl Into<Schedule> for SchedulePayload {
	/// Turns a schedule as the Pi sends it into the form we keep. A new one has no wait yet.
	fn into(self) -> Schedule {
		Schedule {
			start_time: self.start,
			waiting_time: 0,
			duration: self.duration_s,
			day_mask: self.days,
		}
	}
}

#[derive(Serialize, Deserialize, Debug)]
/// A struct to hold all the settings for a zone in the irrigation system.
/// The settings works as a mapping of time (in seconds) to a watering duration.
/// the time will start at 000000 and will be incremented by 1 seconds for each entry.
pub struct Timer {
	schedules: Vec<Schedule>,
	/// Set start times (unix seconds) of occurrences already run, skipped or cancelled.
	handled: Vec<u32>,
	/// Version of the settings in use.
	version: Option<u32>,
}

const SECONDS_PER_DAY: i64 = 24 * 60 * 60;
const SECONDS_PER_WEEK: i64 = 7 * SECONDS_PER_DAY;
/// Set times this close are the same occurrence (allows for clock corrections).
const SAME_OCCURRENCE_S: i64 = 60;
/// Limit on `handled`, so it always fits in NVS.
const MAX_HANDLED: usize = 32;
// Change the key when the layout of Timer changes, old data could be misread.
const NVS_KEY: &str = "timer_v3";
const NVS_BUF_LEN: usize = 512;

impl Timer {
	/// An empty timer: no schedules, nothing handled, no settings version.
	pub fn new() -> Self {
		Self {
			schedules: Vec::new(),
			handled: Vec::new(),
			version: None,
		}
	}

	/// Whether there is anything to water on a schedule.
	pub fn has_schedules(&self) -> bool {
		!self.schedules.is_empty()
	}

	/// The version of the Pi's settings in use, None before the first ones arrive.
	pub fn version(&self) -> Option<u32> {
		self.version
	}

	/// Replaces the schedules with those in the Pi's settings message and returns its
	/// version. Learned waits are kept only if we already have that version: a new one means
	/// some zone changed, so they are forgotten. A message which can't be read changes
	/// nothing.
	pub fn renew_schedules(&mut self, payload: Vec<u8>) -> anyhow::Result<u32> {
		let settings: Payload = serde_json::from_slice(&payload)?;
		let version = settings.version;
		let unchanged = self.version == Some(version);
		let mut schedules: Vec<Schedule> = settings
			.schedules
			.into_iter()
			.map(|s| {
				let mut new: Schedule = s.into();
				// The same version is re-sent on every connect: only a new one clears the waits.
				if let Some(old) = self.find(&new).filter(|_| unchanged) {
					new.waiting_time = old.waiting_time;
				}
				new
			})
			.collect();

		self.version = Some(version);
		schedules.sort_by(|a, b| a.start_time.cmp(&b.start_time));
		self.schedules = schedules;
		info!("Updated watering schedules: {:?}", self.schedules);
		Ok(version)
	}

	/// The stored schedule with the same start time and days.
	pub fn find(&self, wanted: &Schedule) -> Option<Schedule> {
		self.schedules
			.iter()
			.find(|s| s.start_time == wanted.start_time && s.day_mask == wanted.day_mask)
			.copied()
	}

	/// Remembers how long after its set time the Pi let this schedule start, so that without
	/// the Pi we wait as long and stay out of other zones' way.
	pub fn record_wait(&mut self, wanted: &Schedule, waited: u32) {
		for s in &mut self.schedules {
			if s.start_time == wanted.start_time && s.day_mask == wanted.day_mask {
				s.waiting_time = waited;
			}
		}
	}

	/// Never picks the occurrence set to start at `start` again: it has been run, skipped or
	/// cancelled. Entries over a day old are dropped.
	pub fn mark_handled(&mut self, start: i64) {
		// Ones long past can't be picked anyway.
		let oldest = sys_time::unix_now() as i64 - SECONDS_PER_DAY;
		self.handled.retain(|&h| i64::from(h) > oldest);
		if self.handled.len() >= MAX_HANDLED {
			self.handled.remove(0);
		}
		self.handled.push(start as u32);
	}

	/// Whether the occurrence set to start at `start` is already dealt with.
	fn is_handled(&self, start: i64) -> bool {
		self.handled
			.iter()
			.any(|&h| (i64::from(h) - start).abs() <= SAME_OCCURRENCE_S)
	}

	/// The next schedule not yet handled, and the seconds until we should act on it
	/// (start_time + waiting_time). Zero or negative means it is due.
	/// A schedule that became due less than `late_grace` seconds ago still counts.
	/// Returns None if there are no schedules or the clock was never set.
	pub fn next_schedule(&self, late_grace: i64) -> Option<(Schedule, i64)> {
		let t = sys_time::local_time();
		// tm_year counts from 1900. Before 2025 means the clock was never synced.
		if t.tm_year < 125 {
			return None;
		}
		let now = sys_time::unix_now() as i64;
		// Seconds since Sunday 00:00 local time.
		let week_now = t.tm_wday as i64 * SECONDS_PER_DAY
			+ (t.tm_hour * 3600 + t.tm_min * 60 + t.tm_sec) as i64;

		self.schedules
			.iter()
			.flat_map(|s| {
				(0..7i64)
					.filter(move |day| s.day_mask & (1u8 << day) != 0)
					.map(move |day| (day, *s))
			})
			.map(|(day, s)| {
				let wait = i64::from(s.waiting_time);
				let week_start = day * SECONDS_PER_DAY + s.start_time as i64 + wait;
				let mut starts_in = (week_start - week_now).rem_euclid(SECONDS_PER_WEEK);
				if starts_in >= SECONDS_PER_WEEK - late_grace {
					starts_in -= SECONDS_PER_WEEK; // only just passed
				}
				// Compare without the wait, which varies.
				while self.is_handled(now + starts_in - wait) {
					starts_in += SECONDS_PER_WEEK;
				}
				(s, starts_in)
			})
			.min_by_key(|&(_, starts_in)| starts_in)
	}

	/// Save to NVS so the schedules survive deep sleep and power loss.
	pub fn save(&self, nvs: &mut EspNvs<NvsDefault>) -> anyhow::Result<()> {
		let mut buf = [0u8; NVS_BUF_LEN];
		let data = postcard::to_slice(self, &mut buf)?;
		nvs.set_blob(NVS_KEY, data)?;
		Ok(())
	}

	/// Loads what `save` wrote. Returns false, leaving the timer as it was, if there is
	/// nothing usable.
	pub fn restore_schedules(&mut self, nvs: &EspNvs<NvsDefault>) -> bool {
		let mut buf = [0u8; NVS_BUF_LEN];
		let data = match nvs.get_blob(NVS_KEY, &mut buf) {
			Ok(Some(data)) => data,
			Ok(None) => {
				info!("No schedules found in NVS");
				return false;
			}
			Err(e) => {
				warn!("Failed to read schedules from NVS: {:?}", e);
				return false;
			}
		};

		match postcard::from_bytes(data) {
			Ok(timer) => {
				*self = timer;
				true
			}
			Err(e) => {
				warn!("Failed to deserialize schedules from NVS: {:?}", e);
				false
			}
		}
	}
}

/// A run in progress. The valve is open while this exists and closes when it is dropped.
pub struct ActiveRun {
	started_at: Instant,
	ends_at: Instant,
	/// Its finish time has been saved as the last watering.
	pub recorded: bool,
}

impl ActiveRun {
	/// Opens the valve for `duration`. The run only keeps time: whoever holds it drops it
	/// once `remaining` is zero.
	pub fn start(duration: Duration) -> Self {
		_start();
		let started_at = Instant::now();
		Self { started_at, ends_at: started_at + duration, recorded: false }
	}

	/// How long the valve has been open.
	pub fn elapsed(&self) -> Duration {
		self.started_at.elapsed()
	}

	/// Zero once the run is over.
	pub fn remaining(&self) -> Duration {
		self.ends_at.saturating_duration_since(Instant::now())
	}
}

impl Drop for ActiveRun {
	/// Closes the valve, so it can't be left open by forgetting to.
	fn drop(&mut self) {
		_stop();
	}
}

/// Opens the valve. TODO: not written yet, no hardware is driven.
pub fn _start() {

}

/// Closes the valve. Must be safe to call when it is already closed, as every boot does.
/// TODO: not written yet.
pub fn _stop() {

}
