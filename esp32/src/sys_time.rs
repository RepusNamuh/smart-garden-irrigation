use std::ffi::CStr;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use esp_idf_svc::sntp::{EspSntp, SyncStatus};
use std::sync::atomic::{AtomicU32, Ordering, AtomicBool};
use esp_idf_svc::sys;

// UTC+10 standard, UTC+11 daylight saving (first Sun Oct to first Sun Apr)
const TZ: &CStr = c"AEST-10AEDT,M10.1.0,M4.1.0/3";

#[unsafe(link_section = ".rtc.data")]
static INIT_TIMEZONE: AtomicBool = AtomicBool::new(false);

#[unsafe(link_section = ".rtc.data")]
static LAST_SYNC: AtomicU32 = AtomicU32::new(0);

#[unsafe(link_section = ".rtc.data")]
static DRIFT_VALUES: [u32; 20] = [0; 20];

const RESYNC_SECS: u64 = 6 * 60 * 60;
const MAX_DRIFT_PER_HOUR: u64 = 3 * 60; // in seconds

/// Call on every boot, including wake from deep sleep.
pub fn init_timezone() {
	if INIT_TIMEZONE.load(Ordering::Relaxed) {
		return;
	}
	INIT_TIMEZONE.store(true, Ordering::Relaxed);
    unsafe {
        sys::setenv(c"TZ".as_ptr(), TZ.as_ptr(), 1);
        sys::tzset();
    }
}

pub fn local_time() -> sys::tm {
    let now = unix_now() as sys::time_t;
    let mut tm: sys::tm = unsafe { core::mem::zeroed() };
    unsafe { sys::localtime_r(&now, &mut tm) };
    tm
}


fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Needs Wi-Fi to be connected.
pub fn sync_time(timeout: Duration) -> anyhow::Result<()> {
    let sntp = EspSntp::new_default()?;
    let start = Instant::now();
    while sntp.get_sync_status() != SyncStatus::Completed {
        if start.elapsed() > timeout {
            anyhow::bail!("SNTP sync timed out");
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    Ok(())
}

pub fn potential_drift(sleep_time_s: u64) -> u64 {
    let drift_per_sec = MAX_DRIFT_PER_HOUR / 3600;
    sleep_time_s * drift_per_sec
}

pub fn needs_sync() -> bool {
    let last = LAST_SYNC.load(Ordering::Relaxed) as u64;
    last == 0 || unix_now().saturating_sub(last) > RESYNC_SECS
}

pub fn mark_synced() {
    LAST_SYNC.store(unix_now() as u32, Ordering::Relaxed);
}