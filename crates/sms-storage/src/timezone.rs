//! Windows local-time implementation used for legacy timestamps and exports.

use chrono::{DateTime, Datelike, NaiveDate, NaiveDateTime, Timelike, Utc};
use sms_core::LocalTimezone;

/// Operating-system local timezone, DST-aware through the Win32 timezone APIs.
#[derive(Clone, Copy, Debug, Default)]
pub struct SystemLocalTimezone;

impl SystemLocalTimezone {
    #[must_use]
    pub const fn new() -> Self {
        Self
    }
}

#[cfg(windows)]
fn naive_to_system_time(
    local: NaiveDateTime,
) -> Option<windows_sys::Win32::Foundation::SYSTEMTIME> {
    Some(windows_sys::Win32::Foundation::SYSTEMTIME {
        wYear: u16::try_from(local.year()).ok()?,
        wMonth: u16::try_from(local.month()).ok()?,
        wDayOfWeek: u16::try_from(local.weekday().num_days_from_sunday()).ok()?,
        wDay: u16::try_from(local.day()).ok()?,
        wHour: u16::try_from(local.hour()).ok()?,
        wMinute: u16::try_from(local.minute()).ok()?,
        wSecond: u16::try_from(local.second()).ok()?,
        wMilliseconds: u16::try_from(local.and_utc().timestamp_subsec_millis()).ok()?,
    })
}

#[cfg(windows)]
fn system_time_to_naive(
    value: &windows_sys::Win32::Foundation::SYSTEMTIME,
) -> Option<NaiveDateTime> {
    NaiveDate::from_ymd_opt(
        i32::from(value.wYear),
        u32::from(value.wMonth),
        u32::from(value.wDay),
    )?
    .and_hms_milli_opt(
        u32::from(value.wHour),
        u32::from(value.wMinute),
        u32::from(value.wSecond),
        u32::from(value.wMilliseconds),
    )
}

impl LocalTimezone for SystemLocalTimezone {
    #[cfg(windows)]
    fn to_local_naive(&self, utc: DateTime<Utc>) -> Option<NaiveDateTime> {
        let utc_system = naive_to_system_time(utc.naive_utc())?;
        let mut local_system = windows_sys::Win32::Foundation::SYSTEMTIME {
            wYear: 0,
            wMonth: 0,
            wDayOfWeek: 0,
            wDay: 0,
            wHour: 0,
            wMinute: 0,
            wSecond: 0,
            wMilliseconds: 0,
        };
        // SAFETY: Both pointers reference valid, initialised `SYSTEMTIME`
        // values and a null timezone pointer requests the current timezone.
        let ok = unsafe {
            windows_sys::Win32::System::Time::SystemTimeToTzSpecificLocalTime(
                std::ptr::null(),
                &utc_system,
                &mut local_system,
            )
        };
        if ok == 0 {
            return None;
        }
        system_time_to_naive(&local_system)
    }

    #[cfg(windows)]
    fn to_utc(&self, local: NaiveDateTime) -> Option<DateTime<Utc>> {
        let local_system = naive_to_system_time(local)?;
        let mut utc_system = windows_sys::Win32::Foundation::SYSTEMTIME {
            wYear: 0,
            wMonth: 0,
            wDayOfWeek: 0,
            wDay: 0,
            wHour: 0,
            wMinute: 0,
            wSecond: 0,
            wMilliseconds: 0,
        };
        // SAFETY: Both pointers reference valid, initialised `SYSTEMTIME`
        // values and a null timezone pointer requests the current timezone.
        let ok = unsafe {
            windows_sys::Win32::System::Time::TzSpecificLocalTimeToSystemTime(
                std::ptr::null(),
                &local_system,
                &mut utc_system,
            )
        };
        if ok == 0 {
            return None;
        }
        let naive_utc = system_time_to_naive(&utc_system)?;
        Some(DateTime::<Utc>::from_naive_utc_and_offset(naive_utc, Utc))
    }

    #[cfg(not(windows))]
    fn to_local_naive(&self, utc: DateTime<Utc>) -> Option<NaiveDateTime> {
        Some(utc.naive_utc())
    }

    #[cfg(not(windows))]
    fn to_utc(&self, local: NaiveDateTime) -> Option<DateTime<Utc>> {
        Some(DateTime::<Utc>::from_naive_utc_and_offset(local, Utc))
    }
}
