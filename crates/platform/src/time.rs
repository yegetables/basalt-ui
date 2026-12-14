//! Local-timezone wall-clock formatting helpers for displaying timestamps in the UI.

/// Formats a UTC Unix timestamp (in milliseconds) as `HH:MM:SS` in the host's local timezone.
///
/// Falls back to UTC `HH:MM:SS` if the OS timezone conversion API fails.
#[must_use]
pub fn format_local_hms(unix_ms: u64) -> String {
    #[cfg(windows)]
    {
        format_local_hms_win(unix_ms).unwrap_or_else(|| format_utc_hms(unix_ms))
    }
    #[cfg(not(windows))]
    {
        format_utc_hms(unix_ms)
    }
}

/// Formats a UTC Unix timestamp (in milliseconds) as `HH:MM:SS` in UTC.
#[must_use]
fn format_utc_hms(unix_ms: u64) -> String {
    let total_secs = unix_ms / 1000;
    let secs_of_day = total_secs % 86_400;
    let h = secs_of_day / 3600;
    let m = (secs_of_day % 3600) / 60;
    let s = secs_of_day % 60;
    format!("{h:02}:{m:02}:{s:02}")
}

#[cfg(windows)]
fn format_local_hms_win(unix_ms: u64) -> Option<String> {
    use windows_sys::Win32::Foundation::{FILETIME, SYSTEMTIME};
    use windows_sys::Win32::System::Time::{FileTimeToSystemTime, SystemTimeToTzSpecificLocalTime};

    // 100-nanosecond intervals between 1601-01-01 and 1970-01-01 (UTC).
    const EPOCH_DIFF_100NS: u64 = 116_444_736_000_000_000;

    let ticks = unix_ms.checked_mul(10_000)?.checked_add(EPOCH_DIFF_100NS)?;
    let ft = FILETIME {
        dwLowDateTime: (ticks & 0xFFFF_FFFF) as u32,
        dwHighDateTime: (ticks >> 32) as u32,
    };

    // SAFETY: `SYSTEMTIME` is a plain Win32 C struct initialized to zero.
    let mut utc_st: SYSTEMTIME = unsafe { std::mem::zeroed() };
    // SAFETY: Both pointers reference valid stack variables for the synchronous Win32 call.
    let ok_utc = unsafe { FileTimeToSystemTime(&raw const ft, &raw mut utc_st) };
    if ok_utc == 0 {
        return None;
    }

    // SAFETY: `SYSTEMTIME` is a plain Win32 C struct initialized to zero.
    let mut local_st: SYSTEMTIME = unsafe { std::mem::zeroed() };
    // SAFETY: Passing null for `lpTimeZoneInformation` instructs Windows to use the active
    // local timezone (including DST rules); both `SYSTEMTIME` pointers are valid on the stack.
    let ok_local = unsafe {
        SystemTimeToTzSpecificLocalTime(std::ptr::null(), &raw const utc_st, &raw mut local_st)
    };
    if ok_local == 0 {
        return None;
    }

    Some(format!(
        "{:02}:{:02}:{:02}",
        local_st.wHour, local_st.wMinute, local_st.wSecond
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_utc_hms_correctly() {
        assert_eq!(format_utc_hms(0), "00:00:00");
        assert_eq!(
            format_utc_hms((12 * 3600 + 34 * 60 + 56) * 1000),
            "12:34:56"
        );
    }

    #[test]
    fn format_local_hms_returns_valid_hms_string() {
        let formatted = format_local_hms(1_700_000_000_000);
        let parts: Vec<&str> = formatted.split(':').collect();
        assert_eq!(parts.len(), 3);
        let h: u32 = parts[0].parse().expect("hour");
        let m: u32 = parts[1].parse().expect("minute");
        let s: u32 = parts[2].parse().expect("second");
        assert!(h < 24);
        assert!(m < 60);
        assert!(s < 60);
    }
}
