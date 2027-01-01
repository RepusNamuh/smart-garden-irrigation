/*
What the ESP32 does while it is awake: handle messages from the Pi and run the valve.
The message formats are in protocol.rs.

Nothing here blocks for long while watering, so "stop" is read straight away.
*/

use crate::{
	mqtt::{self, Link, Msg},
	protocol::{Command, RunRequest, Status, WAIT_ANY, WAIT_SCHEDULED},
	sys_time, watering, wifi,
};

use esp_idf_svc::{
	nvs::{EspNvs, NvsDefault},
	wifi::{BlockingWifi, EspWifi},
};
use std::{
	sync::atomic::{AtomicU32, Ordering::Relaxed},
	sync::mpsc::RecvTimeoutError,
	time::{Duration, Instant},
};

use log::*;

// TODO: placeholder timings, tune these.
/// "t": a schedule this close is pending, so stay awake for it.
const JOB_WINDOW_S: i64 = 2 * 60;
/// Wake this long before a job. Must be smaller than JOB_WINDOW_S.
const WAKE_EARLY_S: i64 = 60;
/// A job is still run if we wake up this late (the sleep clock drifts).
const LATE_GRACE_S: i64 = 5 * 60;
/// Shortest sleep when a job is overdue, so we don't wake and sleep in a tight loop.
const MIN_SLEEP_S: i64 = 10;
/// Sleep cap when Wi-Fi/MQTT failed.
const RETRY_SLEEP_S: i64 = 15 * 60;
/// Sleep cap when everything is fine (also limits clock drift). Also caps "wait".
const MAX_SLEEP_S: i64 = 60 * 60;
/// Both the network and NVS failed.
const LONG_SLEEP_S: i64 = 6 * 60 * 60;
/// Connected but no go-ahead this long after our expected turn: water anyway.
/// Must be longer than the longest queue of zones.
const MAX_PI_WAIT_S: i64 = 60 * 60;
/// A scheduled run is skipped if it would start less than this after the last watering.
const MIN_GAP_S: i64 = 3 * 60 * 60;
// TODO: placeholder, tune this.
/// A run shorter than this is too little water to count towards MIN_GAP_S.
const MIN_COUNTED_RUN: Duration = Duration::from_secs(5 * 60);
/// Sleep if no MQTT message arrives for this long (and there is nothing to do).
const MQTT_IDLE: Duration = Duration::from_secs(3);
/// With no stored schedule, how long to wait for the retained settings.
const SETTINGS_TIMEOUT: Duration = Duration::from_secs(2);
/// How often the clock and the valve are checked.
const TICK: Duration = Duration::from_millis(1000);

/// When the last counted watering finished (unix seconds). While one is in progress, when
/// it is due to finish, in case a reset cuts it short.
#[unsafe(link_section = ".rtc.data")]
static LAST_WATERED: AtomicU32 = AtomicU32::new(0);
/// NVS copy of LAST_WATERED: RTC memory is cleared by a reset or power loss.
const NVS_LAST_WATERED: &str = "last_watered";

/// A schedule which is due soon but not started.
struct Pending {
	schedule: watering::Schedule,
	/// Its scheduled start (unix seconds, without the wait).
	start: i64,
	/// The Pi gave the go-ahead.
	cleared: bool,
}

/// What to do after a message.
enum Flow {
	StayAwake,
	Sleep,
}

pub struct Session<'a> {
	// `link` is declared before `wifi` so MQTT is dropped while the network is still up.
	link: Option<Link>,
	wifi: Option<BlockingWifi<EspWifi<'static>>>,
	hostname: &'a str,
	id: &'a str,
	timer: watering::Timer,
	nvs: Option<EspNvs<NvsDefault>>,
	pending: Option<Pending>,
	/// The watering in progress.
	run: Option<watering::ActiveRun>,
	/// When to send the next "wait" status. None once it is dealt with.
	announce_at: Option<Instant>,
	last_message: Instant,
	offline: bool,
}

impl<'a> Session<'a> {
	/// `wifi` is None when there is no network.
	pub fn new(
		hostname: &'a str,
		id: &'a str,
		wifi: Option<BlockingWifi<EspWifi<'static>>>,
		nvs: Option<EspNvs<NvsDefault>>,
	) -> Self {
		let mut timer = watering::Timer::new();
		if let Some(nvs) = &nvs {
			timer.restore_schedules(nvs);
			restore_last_watered(nvs);
		}
		Self {
			link: None,
			offline: wifi.is_none(),
			wifi,
			hostname,
			id,
			timer,
			nvs,
			pending: None,
			run: None,
			announce_at: None,
			last_message: Instant::now(),
		}
	}

	/// Runs until it is time to deep sleep, and returns for how long.
	pub fn run(mut self) -> Duration {
		if !self.offline {
			self.connect();
		}
		// With no stored schedule, give the retained settings a chance to arrive first.
		let delay = if self.timer.has_schedules() { Duration::ZERO } else { SETTINGS_TIMEOUT };
		self.announce_at = Some(Instant::now() + delay);

		loop {
			self.finish_run();
			self.pick_pending();
			self.start_scheduled();
			self.announce();

			if let Some(msg) = self.receive() {
				if let Flow::Sleep = self.handle(msg) {
					break;
				}
			} else if self.is_idle() {
				break;
			}
		}

		self.save_schedules();
		let starts_in = self.next_schedule().map(|(_, starts_in)| starts_in);
		sleep_duration(starts_in, self.offline, self.nvs.is_some())
	}

	fn connect(&mut self) {
		match mqtt::connect(self.hostname, self.id) {
			Ok(link) => self.link = Some(link),
			Err(e) => {
				warn!("MQTT unavailable: {e:?}");
				self.offline = true;
			}
		}
		self.last_message = Instant::now();
	}

	/// The next message, or None if none arrived within a tick.
	fn receive(&mut self) -> Option<Msg> {
		// Wake up exactly when the run ends.
		let timeout = self.run.as_ref().map_or(TICK, |run| run.remaining().min(TICK));
		let Some(link) = &self.link else {
			std::thread::sleep(timeout);
			return None;
		};
		match link.recv(timeout) {
			Ok(msg) => Some(msg),
			Err(RecvTimeoutError::Timeout) => None,
			Err(RecvTimeoutError::Disconnected) => {
				warn!("MQTT message channel closed");
				self.link = None;
				self.offline = true;
				None
			}
		}
	}

	/// Nothing to water, nothing to say and the Pi has gone quiet.
	fn is_idle(&self) -> bool {
		if self.run.is_some() || self.pending.is_some() {
			return false;
		}
		self.link.is_none()
			|| (self.announce_at.is_none() && self.last_message.elapsed() >= MQTT_IDLE)
	}

	fn handle(&mut self, msg: Msg) -> Flow {
		match msg {
			Msg::Connected => self.resubscribe(),
			Msg::Disconnected => info!("Disconnected from MQTT broker"),
			Msg::Received { topic, payload } => {
				self.last_message = Instant::now();
				match topic.rsplit('/').next() {
					Some("cmd") => match Command::parse(&payload) {
						Ok(command) => return self.on_command(command),
						Err(e) => warn!("Bad command {}: {e}", String::from_utf8_lossy(&payload)),
					},
					Some("settings") => self.on_settings(payload),
					_ => warn!("Received message on unknown topic: {topic}"),
				}
			}
		}
		Flow::StayAwake
	}

	fn on_command(&mut self, command: Command) -> Flow {
		info!("Received command: {command:?}");
		match command {
			Command::Wait { duration, reason } => self.wait(duration, &reason),
			Command::Run(RunRequest::Scheduled) => self.clear_scheduled(),
			Command::Run(RunRequest::OnDemand { duration }) => self.run_on_demand(duration),
			Command::Stop => self.stop(),
			Command::Cancel => self.cancel_next(),
			// Only "stop" may cut a run short.
			Command::Sleep if self.run.is_some() => warn!("Ignoring sleep while watering"),
			Command::Sleep => return Flow::Sleep,
		}
		Flow::StayAwake
	}

	/// Light sleep, reconnect, then tell the Pi why we were waiting.
	fn wait(&mut self, seconds: u64, reason: &str) {
		if self.run.is_some() {
			warn!("Ignoring wait while watering");
			return;
		}
		// Wi-Fi does not survive light sleep, so shut it down cleanly and reconnect after.
		self.link = None;
		if let Some(wifi) = &mut self.wifi {
			wifi::suspend(wifi);
		}

		crate::light_sleep(Duration::from_secs(seconds.min(MAX_SLEEP_S as u64)));

		match self.wifi.as_mut().map(wifi::resume) {
			Some(Ok(())) => self.connect(),
			Some(Err(e)) => {
				warn!("Wifi unavailable: {e:?}");
				self.offline = true;
			}
			None => {}
		}
		self.announce_at = None; // "wake for" takes its place
		self.publish(Status::Wait(&format!("wake for {reason}")));
	}

	/// The Pi's go-ahead for the pending schedule. `start_scheduled` does the rest.
	fn clear_scheduled(&mut self) {
		let Some(pending) = &mut self.pending else {
			warn!("No scheduled run is due, ignoring");
			return;
		};
		if !pending.cleared {
			pending.cleared = true;
			// Remember how long the Pi made us wait, for when it is not there.
			let waited = (unix_now() - pending.start).max(0) as u32;
			self.timer.record_wait(&pending.schedule, waited);
			self.save_schedules();
		}
	}

	/// Starts now, replacing any run in progress.
	fn run_on_demand(&mut self, seconds: u64) {
		let seconds = self.timer.cap_duration(seconds);
		// Close the old run first: dropping it after the new one starts would shut the valve.
		self.end_run();
		self.start_run(seconds);
	}

	fn stop(&mut self) {
		self.end_run();
		watering::_stop(); // even if we think nothing is running
		self.publish(Status::Done);
	}

	/// Skips the next scheduled run. A run in progress is not affected.
	fn cancel_next(&mut self) {
		let next = match &self.pending {
			Some(pending) => Some(pending.start),
			None => self
				.next_schedule()
				.map(|(schedule, starts_in)| set_start(&schedule, starts_in)),
		};
		let Some(start) = next else {
			warn!("No scheduled run to cancel");
			return;
		};
		info!("Cancelling the scheduled run set for {start}");
		self.mark_handled(start);
		// If we were waiting on it, tell the Pi where we are now.
		if self.pending.take().is_some() {
			self.announce_at = Some(Instant::now());
		}
	}

	fn on_settings(&mut self, payload: Vec<u8>) {
		// A run whose set time has passed but whose wait hasn't. Clearing the wait would
		// make it look missed, so it has to be picked up first.
		let queued = self
			.next_schedule()
			.map(|(schedule, starts_in)| Pending {
				start: set_start(&schedule, starts_in),
				schedule,
				cleared: false,
			})
			.filter(|p| p.start <= unix_now());
		let old_version = self.timer.version();
		let had_pending = self.pending.is_some();

		let version = match self.timer.renew_schedules(payload) {
			Ok(version) => version,
			Err(e) => {
				warn!("Bad settings, keeping the old ones: {e:?}");
				return;
			}
		};
		self.save_schedules();
		if let Some(link) = &mut self.link {
			link.publish_settings_version(version);
		}

		if old_version != Some(version) && self.pending.is_none() && queued.is_some() {
			self.pending = queued;
			self.announce_at = Some(Instant::now()); // ask for the go-ahead
		}
		// Refresh the pending schedule, or drop it if it was removed.
		self.pending = self.pending.take().and_then(|p| {
			let mut schedule = self.timer.find(&p.schedule)?;
			// Only later occurrences lose the wait: this one still needs it for its fallback start.
			schedule.waiting_time = p.schedule.waiting_time;
			Some(Pending { schedule, ..p })
		});
		// Either no need to wait any longer, or the Pi must hear that we stopped waiting.
		if self.announce_at.is_some() || (had_pending && self.pending.is_none()) {
			self.announce_at = Some(Instant::now());
		}
		self.pick_pending();
	}

	fn resubscribe(&mut self) {
		let Some(link) = &mut self.link else { return };
		if let Err(e) = link.subscribe() {
			warn!("Failed to resubscribe: {e:?}");
		}
		// Repeat where we are, unless the first status is still to come or we are busy.
		if self.announce_at.is_none() && self.run.is_none() {
			self.announce_at = Some(Instant::now());
		}
	}

	/// Sends the "wait" status once it is due.
	fn announce(&mut self) {
		if !self.announce_at.is_some_and(|at| Instant::now() >= at) {
			return;
		}
		self.announce_at = None;
		self.last_message = Instant::now(); // give the Pi time to answer
		if self.run.is_none() {
			let reason = if self.pending.is_some() { WAIT_SCHEDULED } else { WAIT_ANY };
			self.publish(Status::Wait(reason));
		}
	}

	fn publish(&mut self, status: Status) {
		if let Some(link) = &mut self.link {
			link.publish_status(status);
		}
		self.last_message = Instant::now();
	}

	fn next_schedule(&self) -> Option<(watering::Schedule, i64)> {
		self.timer.next_schedule(LATE_GRACE_S)
	}

	/// Holds on to the next schedule once it is close.
	fn pick_pending(&mut self) {
		if self.pending.is_some() {
			return;
		}
		self.pending = self
			.next_schedule()
			.filter(|&(_, starts_in)| starts_in <= JOB_WINDOW_S)
			.map(|(schedule, starts_in)| Pending {
				start: set_start(&schedule, starts_in),
				schedule,
				cleared: false,
			});
		// Ask the Pi about it, if we are not already about to.
		if self.pending.is_some() && self.announce_at.is_none() {
			self.announce_at = Some(Instant::now());
		}
	}

	/// Starts the pending schedule on the Pi's go-ahead, or on our own if that never comes.
	fn start_scheduled(&mut self) {
		if self.run.is_some() {
			return;
		}
		let Some(pending) = &self.pending else { return };
		let overdue = unix_now() - pending.start - i64::from(pending.schedule.waiting_time);
		// Connected: give the Pi extra time. Otherwise go at the remembered time.
		let extra = if self.link.is_some() { MAX_PI_WAIT_S } else { 0 };
		if !pending.cleared && overdue < extra {
			return;
		}
		let (start, seconds) = (pending.start, pending.schedule.duration);
		// Mark as done if the next schedule is within MIN_GAP_S of the last watering.
		let too_soon = unix_now().max(start) < i64::from(LAST_WATERED.load(Relaxed)) + MIN_GAP_S;
		// Mark first, so it is never started twice, even if a reset cuts this run short.
		self.mark_handled(start);
		self.pending = None;
		if too_soon {
			info!("Skipping the scheduled run, watered recently");
			self.publish(Status::Done);
		} else {
			self.start_run(seconds);
		}
	}

	fn start_run(&mut self, seconds: u32) {
		info!("Watering for {seconds} seconds");
		self.run = Some(watering::ActiveRun::start(Duration::from_secs(seconds.into())));
	}

	fn finish_run(&mut self) {
		self.record_if_counted();
		if self.run.as_ref().is_some_and(|run| run.remaining().is_zero()) {
			self.end_run();
			info!("Watering done");
			self.publish(Status::Done);
		}
	}

	/// Once a run is long enough to count, saves when it is due to finish.
	fn record_if_counted(&mut self) {
		let Some(run) = &mut self.run else { return };
		if run.recorded || run.elapsed() < MIN_COUNTED_RUN {
			return;
		}
		run.recorded = true;
		let ends = unix_now() + run.remaining().as_secs() as i64;
		self.save_last_watered(ends);
	}

	/// Closes the valve, if anything was running, and records when if the run counts.
	fn end_run(&mut self) {
		let Some(run) = self.run.take() else { return };
		let counted = run.elapsed() >= MIN_COUNTED_RUN;
		drop(run); // closes the valve
		if counted {
			self.save_last_watered(unix_now());
		}
		// A schedule may still be waiting for the Pi's go-ahead: ask again.
		if self.pending.is_some() {
			self.announce_at = Some(Instant::now());
		}
	}

	/// This occurrence has been run, skipped or cancelled: never pick it again.
	fn mark_handled(&mut self, start: i64) {
		self.timer.mark_handled(start);
		self.save_schedules();
	}

	fn save_last_watered(&mut self, time: i64) {
		let time = time as u32;
		LAST_WATERED.store(time, Relaxed);
		if let Some(nvs) = &mut self.nvs {
			if let Err(e) = nvs.set_u32(NVS_LAST_WATERED, time) {
				warn!("Failed to save the last watering time: {e:?}");
			}
		}
	}

	fn save_schedules(&mut self) {
		if let Some(nvs) = &mut self.nvs {
			if let Err(e) = self.timer.save(nvs) {
				warn!("Failed to save schedules: {e:?}");
			}
		}
	}
}

fn restore_last_watered(nvs: &EspNvs<NvsDefault>) {
	match nvs.get_u32(NVS_LAST_WATERED) {
		Ok(Some(time)) => {
			LAST_WATERED.fetch_max(time, Relaxed);
		}
		Ok(None) => {}
		Err(e) => warn!("Failed to read the last watering time: {e:?}"),
	}
}

/// When a schedule is set to start (unix seconds, without the wait).
fn set_start(schedule: &watering::Schedule, starts_in: i64) -> i64 {
	unix_now() + starts_in - i64::from(schedule.waiting_time)
}

fn unix_now() -> i64 {
	sys_time::unix_now() as i64
}

fn sleep_duration(starts_in: Option<i64>, offline: bool, nvs_ok: bool) -> Duration {
	let cap = if offline { RETRY_SLEEP_S } else { MAX_SLEEP_S };
	let secs = match starts_in {
		// Wake a bit early. If it is closer than that, sleep right up to it.
		Some(starts_in) if starts_in > WAKE_EARLY_S => (starts_in - WAKE_EARLY_S).min(cap),
		Some(starts_in) => starts_in.max(MIN_SLEEP_S),
		// No schedule, but network or NVS still works: try again soon.
		None if !offline || nvs_ok => RETRY_SLEEP_S,
		None => LONG_SLEEP_S,
	};
	Duration::from_secs(secs as u64)
}
