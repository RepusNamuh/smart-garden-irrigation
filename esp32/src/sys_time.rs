use std::ffi::CStr;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use esp_idf_svc::sntp::{EspSntp, SyncStatus};
use std::sync::atomic::{AtomicU32, Ordering};
use esp_idf_svc::sys;

// UTC+10 standard, UTC+11 daylight saving (first Sun Oct to first Sun Apr)
const TZ: &CStr = c"AEST-10AEDT,M10.1.0,M4.1.0/3";

#[unsafe(link_section = ".rtc.data")]
static LAST_SYNC: AtomicU32 = AtomicU32::new(0);

#[unsafe(link_section = ".rtc.data")]
static _DRIFT_VALUES: [u32; 20] = [0; 20];

const RESYNC_SECS: u64 = 3 * 60 * 60;
const _MAX_DRIFT_PER_HOUR: u64 = 3 * 60; // in seconds

/// Call on every boot, including wake from deep sleep.
/// The TZ variable lives in normal RAM, so deep sleep wipes it.
pub fn init_timezone() {
    unsafe {
        sys::setenv(c"TZ".as_ptr(), TZ.as_ptr(), 1);
        sys::tzset();
    }
}

/// The date and time now in the garden's time zone, which schedules are written in.
pub fn local_time() -> sys::tm {
    let now = unix_now() as sys::time_t;
    let mut tm: sys::tm = unsafe { core::mem::zeroed() };
    unsafe { sys::localtime_r(&now, &mut tm) };
    tm
}


/// Seconds since 1970 by our own clock. It is kept through deep sleep, and drifts until
/// the next sync.
pub fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Sets the clock from an SNTP server, giving up after `timeout`. Needs Wi-Fi to be
/// connected.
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

/// Whether the clock was never set, or so long ago (RESYNC_SECS) that it has drifted too
/// far. Wi-Fi also uses it to decide when to look for the strongest access point again.
pub fn needs_sync() -> bool {
    let last = LAST_SYNC.load(Ordering::Relaxed) as u64;
    last == 0 || unix_now().saturating_sub(last) > RESYNC_SECS
}

/// Notes that the clock was just set, see `needs_sync`.
pub fn mark_synced() {
    LAST_SYNC.store(unix_now() as u32, Ordering::Relaxed);
}
