use std::mem::MaybeUninit;
use std::time::{SystemTime, UNIX_EPOCH};

pub fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

pub fn now_unix_nanos() -> i128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as i128)
        .unwrap_or(0)
}

#[derive(Clone, Copy, Debug)]
pub struct LocalTm {
    pub year: i32,
    pub mon: i32,
    pub mday: i32,
    pub hour: i32,
    pub min: i32,
    pub sec: i32,
    pub gmtoff: i64,
}

pub fn local_tm(unix_sec: i64) -> LocalTm {
    unsafe {
        let t = unix_sec as libc::time_t;
        let mut tm = MaybeUninit::<libc::tm>::zeroed();
        let res = libc::localtime_r(&t, tm.as_mut_ptr());
        if res.is_null() {
            return LocalTm {
                year: 1970,
                mon: 1,
                mday: 1,
                hour: 0,
                min: 0,
                sec: 0,
                gmtoff: 0,
            };
        }
        let tm = tm.assume_init();
        LocalTm {
            year: tm.tm_year + 1900,
            mon: tm.tm_mon + 1,
            mday: tm.tm_mday,
            hour: tm.tm_hour,
            min: tm.tm_min,
            sec: tm.tm_sec,
            gmtoff: tm.tm_gmtoff as i64,
        }
    }
}

pub fn fmt_datetime(unix_sec: i64) -> String {
    let t = local_tm(unix_sec);
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
        t.year, t.mon, t.mday, t.hour, t.min, t.sec
    )
}

pub fn fmt_datetime_file(unix_sec: i64) -> String {
    let t = local_tm(unix_sec);
    format!(
        "{:04}-{:02}-{:02}_{:02}-{:02}-{:02}",
        t.year, t.mon, t.mday, t.hour, t.min, t.sec
    )
}

pub fn fmt_datetime_hm(unix_sec: i64) -> String {
    let t = local_tm(unix_sec);
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}",
        t.year, t.mon, t.mday, t.hour, t.min
    )
}

pub fn fmt_rfc3339(unix_sec: i64) -> String {
    let t = local_tm(unix_sec);
    if t.gmtoff == 0 {
        format!(
            "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z",
            t.year, t.mon, t.mday, t.hour, t.min, t.sec
        )
    } else {
        let sign = if t.gmtoff >= 0 { '+' } else { '-' };
        let abs = t.gmtoff.abs();
        let off_h = abs / 3600;
        let off_m = (abs % 3600) / 60;
        format!(
            "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}{}{:02}:{:02}",
            t.year, t.mon, t.mday, t.hour, t.min, t.sec, sign, off_h, off_m
        )
    }
}

/// Formats as "DD/MM HH:MM" (matching Go's "02/01 15:04").
pub fn fmt_datetime_short_dm(unix_sec: i64) -> String {
    let tm = local_tm(unix_sec);
    format!("{:02}/{:02} {:02}:{:02}", tm.mday, tm.mon, tm.hour, tm.min)
}
