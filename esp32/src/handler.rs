/*
What the ESP32 does while it is awake: handle messages from the Pi and run the valve.
The message formats are in protocol.rs.

While watering we light sleep with Wi-Fi off and check in with the Pi every NAP, so "stop"
takes up to about that long to arrive. Only "stop" cuts a run short.

On first boot the node is in setup: with Wi-Fi up it stays awake until the Pi says "done",
and for SETUP_WINDOW after that, retrying the broker if it can't be reached. Without "done"
within SETUP_TIMEOUT it sleeps as usual. Without Wi-Fi it sleeps straight away and tries
again on the next wake.
*/

use crate::{
	mqtt::{self, Link, Msg},
	protocol::{Command, RunRequest, Status, WAIT_ANY, WAIT_SCHEDULED, WAIT_SETUP},
	sys_time, watering, wifi,
};

use esp_idf_svc::{
	nvs::{EspNvs, NvsDefault},
	wifi::{BlockingWifi, EspWifi},
};
use std::{
	sync::atomic::{AtomicBool, AtomicU32, Ordering::Relaxed},
	sync::mpsc::RecvTimeoutError,
	time::{Duration, Instant},
};

use log::*;

// TODO: placeholder timings, tune these.
/// "t": a schedule this close is pending, so stay awake for it.
const JOB_WINDOW_S: i64 = 30;
/// Wake this long before a job. Must be smaller than JOB_WINDOW_S.
const WAKE_EARLY_S: i64 = 20;
/// A job is still run if we wake up this late (the sleep clock drifts).
const LATE_GRACE_S: i64 = 5 * 60;
/// Shortest sleep when a job is overdue, so we don't wake and sleep in a tight loop.
const MIN_SLEEP_S: i64 = 10;
/// Connected, but with no clock to follow the schedules by: try again this soon.
const RETRY_SLEEP_S: i64 = 15 * 60;
/// The longest we ever sleep, also what we do without Wi-Fi or the Pi. Also caps "wait".
const MAX_SLEEP_S: i64 = 60 * 60;
/// Connected, due, and no answer from the Pi this long after asking: water anyway.
/// The Pi answers with "wait" if it is not our turn yet.
const PI_REPLY_TIMEOUT: Duration = Duration::from_secs(60);
/// A scheduled run is skipped if it would start less than this after the last watering.
const MIN_GAP_S: i64 = 3 * 60 * 60;
// TODO: placeholder, tune this.
/// A run shorter than this is too little water to count towards MIN_GAP_S.
const MIN_COUNTED_RUN: Duration = Duration::from_secs(5 * 60);
/// Sleep if no MQTT message arrives for this long (and there is nothing to do).
const MQTT_IDLE: Duration = Duration::from_secs(2);
/// With no stored schedule, how long to wait for the Pi to send settings.
const SETTINGS_TIMEOUT: Duration = Duration::from_secs(1);
/// While watering, how long to light sleep between check-ins with the Pi.
const NAP: Duration = Duration::from_secs(5 * 60);
/// Rather than leave less than this after a nap, sleep straight to the end of the run.
const MIN_LAST_NAP: Duration = Duration::from_secs(60);
/// Not worth dropping the network for less than this.
const MIN_NAP: Duration = Duration::from_secs(30);
/// A run this close to its end on waking is finished off awake.
const END_SLACK: Duration = Duration::from_secs(2);
/// How long to stay awake after the Pi says setup is done.
const SETUP_WINDOW: Duration = Duration::from_secs(5 * 60);
/// In setup, how long to stay quiet before speaking up again. The Pi only answers.
const SETUP_STATUS_EVERY: Duration = Duration::from_secs(10);
/// The longest we stay awake in setup waiting for the Pi's "done".
const SETUP_TIMEOUT: Duration = Duration::from_secs(20 * 60);
/// In setup, the pause between attempts to reach the broker.
const SETUP_RETRY_EVERY: Duration = Duration::from_secs(15);
/// How often the clock and the valve are checked.
const TICK: Duration = Duration::from_millis(1000);

/// Setup ran out of SETUP_TIMEOUT: later wakes don't stay awake for it again (a late
/// "done" is still taken). A reset or power cycle does.
#[unsafe(link_section = ".rtc.data")]
static SETUP_GAVE_UP: AtomicBool = AtomicBool::new(false);

/// When the last counted watering finished (unix seconds). While one is in progress, when
/// it is due to finish, in case a reset cuts it short.
#[unsafe(link_section = ".rtc.data")]
static LAST_WATERED: AtomicU32 = AtomicU32::new(0);
/// NVS copy of LAST_WATERED: RTC memory is cleared by a reset or power loss.
const NVS_LAST_WATERED: &str = "last_watered";
/// Present once the Pi has said setup is done. Survives resets, unlike the reset reason.
const NVS_SETUP_DONE: &str = "setup_done";

/// A schedule which is due soon but not started.
struct Pending {
	schedule: watering::Schedule,
	/// Its scheduled start (unix seconds, without the wait).
	start: i64,
	/// The Pi gave the go-ahead.
	cleared: bool,
	/// When we last asked the Pi about it. None until we have.
	asked_at: Option<Instant>,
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
	/// The Pi told us to come back after this long, and we can deep sleep until then.
	sleep_for: Option<Duration>,
	/// False until the Pi has said "done", once in the node's life.
	setup_done: bool,
	/// When "done" arrived, in this wake.
	done_at: Option<Instant>,
	/// When this boot began, and when setup last tried to connect.
	started_at: Instant,
	retried_at: Instant,
	/// Wi-Fi has been up since we last failed to get it back.
	had_wifi: bool,
	/// When to send the next "wait" status. None once it is dealt with.
	announce_at: Option<Instant>,
	last_message: Instant,
	offline: bool,
}

impl<'a> Session<'a> {
	/// Sets up the state for one wake: restores the schedules and the last watering time from
	/// flash, and checks whether first setup is done. `wifi` is None without a driver.
	/// `online` is false if it could not connect.
	pub fn new(
		hostname: &'a str,
		id: &'a str,
		wifi: Option<BlockingWifi<EspWifi<'static>>>,
		online: bool,
		nvs: Option<EspNvs<NvsDefault>>,
	) -> Self {
		let mut timer = watering::Timer::new();
		if let Some(nvs) = &nvs {
			timer.restore_schedules(nvs);
			restore_last_watered(nvs);
		}
		// Without NVS we couldn't remember "done", so skip setup.
		let setup_done = nvs
			.as_ref()
			.is_none_or(|nvs| !matches!(nvs.get_u8(NVS_SETUP_DONE), Ok(None)));
		Self {
			link: None,
			offline: !online,
			wifi,
			hostname,
			id,
			timer,
			nvs,
			pending: None,
			run: None,
			sleep_for: None,
			setup_done,
			done_at: None,
			started_at: Instant::now(),
			retried_at: Instant::now(),
			had_wifi: online,
			announce_at: None,
			last_message: Instant::now(),
		}
	}

	/// The awake loop: waters what is due, talks to the Pi and naps through runs, until there
	/// is nothing left to do. Returns how long to deep sleep.
	pub fn run(mut self) -> Duration {
		if !self.offline {
			self.connect();
		}
		// With no stored schedule, give the settings a chance to arrive first.
		let delay = if self.timer.has_schedules() { Duration::ZERO } else { SETTINGS_TIMEOUT };
		self.announce_at = Some(Instant::now() + delay);

		loop {
			self.finish_run();
			self.pick_pending();
			self.start_scheduled();
			self.keep_setup_connected();
			self.keep_talking();
			self.announce();

			if let Some(msg) = self.receive() {
				if let Flow::Sleep = self.handle(msg) {
					break;
				}
			} else if self.can_nap() {
				self.nap();
			} else if self.is_idle() {
				break;
			}
		}

		self.save_schedules();
		let starts_in = self.next_schedule().map(|(_, starts_in)| starts_in);
		let sleep = sleep_duration(starts_in, self.timer.has_schedules(), self.offline);
		// Never later than the next schedule needs.
		self.sleep_for.map_or(sleep, |told| told.min(sleep))
	}

	/// Connects to the broker. Failing only marks us offline: watering goes on without the Pi.
	fn connect(&mut self) {
		match mqtt::connect(self.hostname, self.id) {
			Ok(link) => {
				self.link = Some(link);
				self.offline = false;
			}
			Err(e) => {
				warn!("MQTT unavailable: {e:?}");
				self.offline = true;
			}
		}
		self.last_message = Instant::now();
	}

	/// Drops MQTT and Wi-Fi, neither survives light sleep.
	fn disconnect(&mut self) {
		self.link = None;
		if let Some(wifi) = &mut self.wifi {
			wifi::suspend(wifi);
		}
	}

	/// Brings Wi-Fi and MQTT back after `disconnect`. Does nothing without a Wi-Fi driver.
	fn reconnect(&mut self) {
		match self.wifi.as_mut().map(wifi::resume) {
			Some(Ok(())) => self.connect(),
			Some(Err(e)) => {
				warn!("Wifi unavailable: {e:?}");
				self.offline = true;
			}
			None => {}
		}
	}

	/// Nothing left to say and the Pi has gone quiet.
	fn is_quiet(&self) -> bool {
		self.link.is_none()
			|| (self.announce_at.is_none() && self.last_message.elapsed() >= MQTT_IDLE)
	}

	/// Whether we are on the Wi-Fi network right now.
	fn has_wifi(&self) -> bool {
		self.wifi.as_ref().is_some_and(|wifi| wifi.is_connected().unwrap_or(false))
	}

	/// No sleeping of any kind: waiting for "done", or just after it. Only with Wi-Fi, or
	/// while `keep_setup_connected` still has its one try at getting it back.
	fn in_setup(&self) -> bool {
		let waiting = if self.setup_done {
			self.done_at.is_some_and(|at| at.elapsed() < SETUP_WINDOW)
		} else {
			!SETUP_GAVE_UP.load(Relaxed)
		};
		// A run naps and reconnects on its own, so it doesn't use the try.
		let retry_left = self.had_wifi && self.run.is_none();
		waiting && (self.has_wifi() || retry_left)
	}

	/// Keeps a node which is waiting in setup reachable, and ends the wait after
	/// SETUP_TIMEOUT. Lost Wi-Fi gets one more try, an unreachable broker is retried every
	/// SETUP_RETRY_EVERY.
	fn keep_setup_connected(&mut self) {
		if !self.in_setup() {
			return;
		}
		if !self.setup_done && self.started_at.elapsed() >= SETUP_TIMEOUT {
			warn!("Setup not finished in time, sleeping as usual");
			SETUP_GAVE_UP.store(true, Relaxed);
			return;
		}
		if !self.has_wifi() {
			// One try to get it back. If that fails we are out of setup, and sleep.
			info!("Wifi lost, trying to connect again");
			self.disconnect();
			self.reconnect();
		} else {
			self.had_wifi = true;
			// An attempt blocks for a while, too long with a valve about to close.
			let closing = self.run.as_ref().is_some_and(|run| run.remaining() < Duration::from_secs(60));
			if self.link.is_some() || closing || self.retried_at.elapsed() < SETUP_RETRY_EVERY {
				return;
			}
			info!("Trying to reach the broker again");
			self.connect();
		}
		self.had_wifi = self.has_wifi();
		self.retried_at = Instant::now();
		if self.link.is_some() {
			self.announce_at = Some(Instant::now());
		}
	}

	/// In setup, speaks up now and then so the Pi has something to answer.
	fn keep_talking(&mut self) {
		if !self.in_setup() || self.last_message.elapsed() < SETUP_STATUS_EVERY {
			return;
		}
		match &self.run {
			Some(run) => {
				let left = run.remaining().as_secs() as u32;
				self.publish(Status::Watering(left));
			}
			// Repeating it for a pending schedule would keep restarting PI_REPLY_TIMEOUT.
			None if self.pending.is_none() => self.announce_at = Some(Instant::now()),
			None => {}
		}
	}

	/// The Pi's "done": setup is over, stay awake a little longer. Saved in flash, so setup
	/// happens once in the node's life.
	fn finish_setup(&mut self) {
		if self.setup_done {
			return;
		}
		info!("Setup done, staying awake for {} seconds", SETUP_WINDOW.as_secs());
		self.setup_done = true;
		self.done_at = Some(Instant::now());
		if let Some(nvs) = &mut self.nvs {
			if let Err(e) = nvs.set_u8(NVS_SETUP_DONE, 1) {
				warn!("Failed to save that setup is done: {e:?}");
			}
		}
	}

	/// Whether we can light sleep: a run has a while left, and there is nothing to say or hear.
	fn can_nap(&self) -> bool {
		!self.in_setup()
			&& self.run.as_ref().is_some_and(|run| run.remaining() > MIN_NAP)
			&& self.is_quiet()
	}

	/// Light sleeps through part of a run. RAM is kept and the valve stays open, then we
	/// check in for anything the Pi is holding for us.
	fn nap(&mut self) {
		self.disconnect();
		let Some(run) = &self.run else { return };
		let left = run.remaining();
		crate::light_sleep(if left <= NAP + MIN_LAST_NAP { left } else { NAP });

		// Close the valve on time, before reconnecting, which can take a while.
		let left = self.run.as_ref().map(watering::ActiveRun::remaining);
		let over = left.is_some_and(|left| left <= END_SLACK);
		if over {
			std::thread::sleep(left.unwrap_or_default());
			self.end_run();
			info!("Watering done");
		}
		self.reconnect();
		match self.run.as_ref().map(|run| run.remaining().as_secs() as u32) {
			Some(left) => self.publish(Status::Watering(left)),
			None => self.publish(Status::Done),
		}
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
		!self.in_setup() && self.run.is_none() && self.pending.is_none() && self.is_quiet()
	}

	/// Deals with one event from MQTT. Says whether to stay awake or sleep now.
	fn handle(&mut self, msg: Msg) -> Flow {
		match msg {
			Msg::Connected => self.resubscribe(),
			Msg::Disconnected => {
				info!("Disconnected from MQTT broker");
				if self.in_setup() {
					self.link = None; // keep_setup_connected takes over
				}
			}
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

	/// Carries out a command from the Pi. Only "stop" can cut short a run in progress.
	fn on_command(&mut self, command: Command) -> Flow {
		info!("Received command: {command:?}");
		match command {
			Command::Wait { duration, reason } => return self.wait(duration, &reason),
			Command::Run(RunRequest::Scheduled) => self.clear_scheduled(),
			Command::Run(RunRequest::OnDemand { .. }) if self.run.is_some() => {
				warn!("Already watering, ignoring run now")
			}
			Command::Run(RunRequest::OnDemand { duration }) => self.start_run(duration),
			Command::Stop => self.stop(),
			Command::Cancel => self.cancel_next(),
			// Only "stop" may cut a run short.
			Command::Done => self.finish_setup(),
			Command::Sleep if self.run.is_some() => warn!("Ignoring sleep while watering"),
			Command::Sleep if self.in_setup() => warn!("Ignoring sleep during setup"),
			Command::Sleep => return Flow::Sleep,
		}
		Flow::StayAwake
	}

	/// Sleeps as long as the Pi says. With a schedule pending: light sleep, reconnect, then
	/// tell the Pi why we were waiting. Otherwise there is nothing to keep, so deep sleep.
	fn wait(&mut self, seconds: u64, reason: &str) -> Flow {
		if self.run.is_some() {
			warn!("Ignoring wait while watering");
			return Flow::StayAwake;
		}
		let duration = Duration::from_secs(seconds.min(MAX_SLEEP_S as u64));
		// Stay awake, and ask again when we were told to.
		if self.in_setup() {
			if let Some(pending) = &mut self.pending {
				pending.asked_at = None; // no self-start until we have asked again
				self.announce_at = Some(Instant::now() + duration);
			}
			return Flow::StayAwake;
		}
		if self.pending.is_none() {
			self.sleep_for = Some(duration);
			return Flow::Sleep;
		}
		self.disconnect();
		crate::light_sleep(duration);
		self.reconnect();
		self.announce_at = None; // "wake for" takes its place
		self.publish(Status::Wait(&format!("wake for {reason}")));
		self.asked_pi();
		Flow::StayAwake
	}

	/// The Pi has just heard from us, give it PI_REPLY_TIMEOUT to answer.
	fn asked_pi(&mut self) {
		if let Some(pending) = &mut self.pending {
			pending.asked_at = Some(Instant::now());
		}
	}

	/// The Pi's go-ahead for the pending schedule, `start_scheduled` does the rest. Also
	/// remembers how long we were made to wait, to wait as long when the Pi is away.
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

	/// Closes the valve now and tells the Pi the run is over.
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

	/// Applies new schedules from the Pi and confirms their version, without losing a run
	/// which is already due and waiting its turn.
	fn on_settings(&mut self, payload: Vec<u8>) {
		// A run whose set time has passed but whose wait hasn't. Clearing the wait would
		// make it look missed, so it has to be picked up first.
		let queued = self
			.next_schedule()
			.map(|(schedule, starts_in)| Pending {
				start: set_start(&schedule, starts_in),
				schedule,
				cleared: false,
				asked_at: None,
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

	/// After the MQTT client reconnects by itself: subscribes again and repeats what we are
	/// waiting for.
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

	/// Sends the "wait" status once it is due, saying what we are waiting for. It is the
	/// Pi's cue to answer with what to do.
	fn announce(&mut self) {
		if !self.announce_at.is_some_and(|at| Instant::now() >= at) {
			return;
		}
		self.announce_at = None;
		self.last_message = Instant::now(); // give the Pi time to answer
		if self.run.is_none() {
			let reason = if self.pending.is_some() {
				WAIT_SCHEDULED
			} else if !self.setup_done {
				WAIT_SETUP
			} else {
				WAIT_ANY
			};
			self.publish(Status::Wait(reason));
			self.asked_pi();
		}
	}

	/// Sends a status to the Pi, if we are connected.
	fn publish(&mut self, status: Status) {
		if let Some(link) = &mut self.link {
			link.publish_status(status);
		}
		self.last_message = Instant::now();
	}

	/// The next schedule to act on and the seconds until then. One missed by less than
	/// LATE_GRACE_S still counts.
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
				asked_at: None,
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
		// Without the go-ahead, not before the remembered time. Connected: the Pi must also
		// have had its chance to answer.
		let silent = self.link.is_none()
			|| pending.asked_at.is_some_and(|at| at.elapsed() >= PI_REPLY_TIMEOUT);
		if !pending.cleared && (overdue < 0 || !silent) {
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

	/// Opens the valve for this long and tells the Pi. Callers make sure nothing else is
	/// running.
	fn start_run(&mut self, seconds: u32) {
		info!("Watering for {seconds} seconds");
		self.run = Some(watering::ActiveRun::start(Duration::from_secs(seconds.into())));
		self.publish(Status::InProgress(seconds));
	}

	/// Ends the run once its time is up and tells the Pi. Also records a run once it is long
	/// enough to count, see `record_if_counted`.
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
		if let Some(pending) = &mut self.pending {
			pending.asked_at = None;
			self.announce_at = Some(Instant::now());
		}
	}

	/// This occurrence has been run, skipped or cancelled: never pick it again.
	fn mark_handled(&mut self, start: i64) {
		self.timer.mark_handled(start);
		self.save_schedules();
	}

	/// Remembers when the last counted watering ends, in RTC memory and flash, for the
	/// MIN_GAP_S rule.
	fn save_last_watered(&mut self, time: i64) {
		let time = time as u32;
		LAST_WATERED.store(time, Relaxed);
		if let Some(nvs) = &mut self.nvs {
			if let Err(e) = nvs.set_u32(NVS_LAST_WATERED, time) {
				warn!("Failed to save the last watering time: {e:?}");
			}
		}
	}

	/// Writes the schedules to flash. A failure is only logged.
	fn save_schedules(&mut self) {
		if let Some(nvs) = &mut self.nvs {
			if let Err(e) = self.timer.save(nvs) {
				warn!("Failed to save schedules: {e:?}");
			}
		}
	}
}

/// Reads the last watering time back from flash, after a reset or power cut has cleared
/// RTC memory.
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

/// The time in unix seconds, signed so that differences can go below zero.
fn unix_now() -> i64 {
	sys_time::unix_now() as i64
}

/// How long to deep sleep: until just before the next schedule, never more than MAX_SLEEP_S.
fn sleep_duration(starts_in: Option<i64>, has_schedules: bool, offline: bool) -> Duration {
	let secs = match starts_in {
		// Wake a bit early. If it is closer than that, sleep right up to it.
		Some(starts_in) if starts_in > WAKE_EARLY_S => (starts_in - WAKE_EARLY_S).min(MAX_SLEEP_S),
		Some(starts_in) => starts_in.max(MIN_SLEEP_S),
		// Schedules but no clock to follow them by, and the network is there: try again soon.
		None if has_schedules && !offline => RETRY_SLEEP_S,
		// Nothing to water, or no network to learn the time from.
		None => MAX_SLEEP_S,
	};
	Duration::from_secs(secs as u64)
}
