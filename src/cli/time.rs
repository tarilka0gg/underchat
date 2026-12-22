//! Times as they are written and printed: local, short.

use super::{Fail, Res, usage};

pub fn now() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64)
}

/// A length of time: 30s, 10m, 2h, 3d, 1w, or plain seconds.
pub fn length(s: &str) -> Res<i64> {
    let bad = || Fail::Usage(format!("can't read the length of time {s} (30s, 10m, 2h, 3d, 1w)"));
    let end = s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len());
    let n: i64 = s[..end].parse().map_err(|_| bad())?;
    let unit = match &s[end..] {
        "" | "s" => 1,
        "m" => 60,
        "h" => 3600,
        "d" => 86400,
        "w" => 7 * 86400,
        _ => return Err(bad()),
    };
    n.checked_mul(unit).filter(|n| (1..=10 * 366 * 86400).contains(n)).ok_or_else(bad)
}

/// A time to come: +2h, or as `since_time` reads it (HH:MM: today or tomorrow).
pub fn later(s: &str) -> Res<i64> {
    let t = match s.strip_prefix('+') {
        Some(l) => now() + length(l)?,
        None if s.ends_with(|c: char| c.is_ascii_alphabetic()) => return usage(format!("write +{s} for a time from now")),
        None => since_time(s)?,
    };
    let t = if t <= now() && s.len() <= 5 && s.contains(':') { t + 86400 } else { t };
    if t <= now() { usage(format!("{s} is over already")) } else { Ok(t) }
}

/// `YYYY-MM-DD`, for a new day in compact output.
pub fn day(t: i64) -> String {
    let tm = local(t);
    format!("{}-{:02}-{:02}", tm.tm_year + 1900, tm.tm_mon + 1, tm.tm_mday)
}

pub fn clock(t: i64) -> String {
    let tm = local(t);
    format!("{:02}:{:02}", tm.tm_hour, tm.tm_min)
}

fn local(t: i64) -> libc::tm {
    // SAFETY: localtime_r fills the tm it is given; zeroed is a valid tm
    unsafe {
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&(t as libc::time_t), &mut tm);
        tm
    }
}

/// Local `MM-DD HH:MM`.
pub fn when(t: i64) -> String {
    if t <= 0 {
        return "?".into();
    }
    let tm = local(t);
    format!("{:02}-{:02} {:02}:{:02}", tm.tm_mon + 1, tm.tm_mday, tm.tm_hour, tm.tm_min)
}

pub fn since_time(s: &str) -> Res<i64> {
    time_of(s, now()).ok_or_else(|| Fail::Usage(format!("can't read the time {s}")))
}

fn time_of(s: &str, now: i64) -> Option<i64> {
    let s = s.trim();
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    // unix seconds; a bare "2026" is more likely a slip than 1970
    if s.len() >= 9 && digits(s) {
        return s.parse().ok();
    }
    if let Some((i, unit)) = s.char_indices().last()
        && digits(&s[..i])
    {
        let secs = match unit {
            'm' => 60,
            'h' => 3600,
            'd' => 86400,
            'w' => 7 * 86400,
            _ => return None,
        };
        return now.checked_sub(s[..i].parse::<i64>().ok()?.checked_mul(secs)?);
    }
    let today = local(now);
    let (date, clock) = match s.split_once([' ', 'T']) {
        Some((d, c)) => (Some(d), Some(c)),
        None if s.contains(':') => (None, Some(s)),
        None => (Some(s), None),
    };
    let numbers = |s: &str, by: char| s.split(by).map(|p| if digits(p) { p.parse::<i32>().ok() } else { None }).collect::<Option<Vec<i32>>>();
    let (y, m, d) = match date.map(|d| numbers(d, '-')) {
        None => (today.tm_year + 1900, today.tm_mon + 1, today.tm_mday),
        Some(v) => match v?[..] {
            [y, m, d] if y >= 1970 => (y, m, d),
            // without a year: the last time it was that day
            [m, d] if (m, d) > (today.tm_mon + 1, today.tm_mday) => (today.tm_year + 1899, m, d),
            [m, d] => (today.tm_year + 1900, m, d),
            _ => return None,
        },
    };
    let (h, min) = match clock.map(|c| numbers(c, ':')) {
        None => (0, 0),
        Some(v) => match v?[..] {
            [h, m] => (h, m),
            _ => return None,
        },
    };
    if !(1..=12).contains(&m) || !(1..=31).contains(&d) || h > 23 || min > 59 {
        return None;
    }
    // SAFETY: mktime reads and normalises the tm it is given
    let t = unsafe {
        let mut tm: libc::tm = std::mem::zeroed();
        (tm.tm_year, tm.tm_mon, tm.tm_mday, tm.tm_hour, tm.tm_min, tm.tm_isdst) = (y - 1900, m - 1, d, h, min, -1);
        libc::mktime(&mut tm)
    };
    (t != -1).then_some(t as i64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn times_are_read_as_they_are_printed() {
        let now = 1_766_400_000;
        let t = time_of("2025-12-20 14:05", now).unwrap();
        assert_eq!(when(t), "12-20 14:05");
        assert_eq!(time_of(&when(t), now), Some(t));
        assert_eq!(time_of("2h", now), Some(now - 7200));
        assert_eq!(time_of("1766200000", now), Some(1_766_200_000));
        // a day still to come this year was last year's
        let later = time_of("12-31", now).unwrap();
        assert!(later < now && later > now - 366 * 86400);
        for bad in ["", "x", "h", "2y", "25:00", "13-01", "1:2:3", "é", "2026"] {
            assert_eq!(time_of(bad, now), None, "{bad}");
        }
    }

    #[test]
    fn lengths_and_times_to_come() {
        assert_eq!(length("2h").ok(), Some(7200));
        assert_eq!(length("90").ok(), Some(90));
        for bad in ["", "0", "h", "2y", "-3h", "99999999999w"] {
            assert!(length(bad).is_err(), "{bad}");
        }
        let t = later("+10m").ok().unwrap();
        assert!((599..=601).contains(&(t - now())));
        assert!(later("2020-01-01").is_err() && later("2h").is_err());
        let next = later("00:00").ok().unwrap();
        assert!(next > now() && next <= now() + 86401 + 3600);
    }
}
