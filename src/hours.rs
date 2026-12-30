//! The hours in which a worker may run jobs, such as overnight. They follow
//! the worker's own clock and time zone, so a window keeps its wall-clock
//! times when daylight saving starts or ends.
use std::ffi::{c_char, c_int, c_long};
use std::time::{SystemTime, UNIX_EPOCH};

const DAY: u32 = 24 * 60;
const DAYS: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
/// How far ahead to look, in minutes. A closed stretch starts within a week
/// and lasts less than another, and clock changes add an hour or so.
const HORIZON: u64 = 15 * DAY as u64;

#[repr(C)]
struct Tm {
    tm_sec: c_int,
    tm_min: c_int,
    tm_hour: c_int,
    tm_mday: c_int,
    tm_mon: c_int,
    tm_year: c_int,
    tm_wday: c_int,
    tm_yday: c_int,
    tm_isdst: c_int,
    tm_gmtoff: c_long,
    tm_zone: *const c_char,
}

unsafe extern "C" {
    fn tzset();
    fn localtime_r(time: *const i64, tm: *mut Tm) -> *mut Tm;
}

/// A time of the week on a local clock.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Local {
    /// Days since Sunday.
    day: usize,
    /// Minutes since midnight.
    minute: u32,
}

/// The local time at TIME, in seconds since the epoch.
fn local(time: u64) -> Option<Local> {
    let mut tm = std::mem::MaybeUninit::<Tm>::uninit();
    // SAFETY: localtime_r reads the time and fills the whole struct, unless
    // it returns null.
    let tm = unsafe {
        if localtime_r(&(time as i64), tm.as_mut_ptr()).is_null() {
            return None;
        }
        tm.assume_init()
    };
    Some(Local {
        day: tm.tm_wday as usize,
        minute: (tm.tm_hour * 60 + tm.tm_min) as u32,
    })
}

/// Read /etc/localtime again if it has changed. localtime_r alone need not.
fn refresh_zone() {
    // SAFETY: nothing in compute changes the environment while it runs.
    unsafe { tzset() }
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// A window that opens on some days of the week.
#[derive(Debug, PartialEq)]
struct Window {
    days: [bool; 7],
    /// Minutes after the midnight that starts the day. A window that ends no
    /// later than it starts ends on the next day.
    from: u32,
    until: u32,
}

impl Window {
    /// A window such as `22:00-07:00` or `Mon-Thu,Sun 22:00-07:00`.
    fn parse(text: &str) -> Option<Self> {
        let (days, times) = match text.split_once(' ') {
            Some((days, times)) => (Some(days), times),
            None => (None, text),
        };
        let (from, until) = times.split_once('-')?;
        let (from, until) = (minutes(from)?, minutes(until)?);
        if from == DAY {
            return None;
        }
        Some(Self {
            days: days.map_or(Some([true; 7]), week)?,
            from,
            until: if until <= from { until + DAY } else { until },
        })
    }

    fn covers(&self, at: Local) -> bool {
        let within = |minute| (self.from..self.until).contains(&minute);
        self.days[at.day] && within(at.minute)
            || self.days[(at.day + 6) % 7] && within(at.minute + DAY)
    }
}

/// Minutes since midnight at a time from 00:00 to 24:00.
fn minutes(time: &str) -> Option<u32> {
    let (hour, minute) = time.split_once(':')?;
    let number = |text: &str| {
        (text.len() == 2 && text.bytes().all(|b| b.is_ascii_digit()))
            .then(|| text.parse::<u32>().ok())?
    };
    let (hour, minute) = (number(hour)?, number(minute)?);
    (minute < 60 && hour * 60 + minute <= DAY).then_some(hour * 60 + minute)
}

/// Days such as `Mon-Fri,Sun`. A range can go past the end of the week.
fn week(text: &str) -> Option<[bool; 7]> {
    let day = |name| DAYS.iter().position(|day| *day == name);
    let mut days = [false; 7];
    for range in text.split(',') {
        let (first, last) = range.split_once('-').unwrap_or((range, range));
        let (mut at, last) = (day(first)?, day(last)?);
        days[at] = true;
        while at != last {
            at = (at + 1) % 7;
            days[at] = true;
        }
    }
    Some(days)
}

/// A stretch in which a worker runs no jobs, in seconds since the epoch.
pub type Closed = (u64, u64);

/// Stretches as `FROM-UNTIL`, separated by commas.
pub fn render(closed: &[Closed]) -> String {
    let closed: Vec<_> = closed
        .iter()
        .map(|(from, until)| format!("{from}-{until}"))
        .collect();
    closed.join(",")
}

/// What render printed, or nothing if it makes no sense.
pub fn stretches(text: &str) -> Vec<Closed> {
    let stretch = |text: &str| {
        let (from, until) = text.split_once('-')?;
        Some((from.parse().ok()?, until.parse().ok()?))
    };
    let closed: Option<_> = text.trim().split(',').map(stretch).collect();
    closed.unwrap_or_default()
}

/// The windows in which a worker runs jobs.
#[derive(Debug, PartialEq)]
pub struct Hours(Vec<Window>);

impl Hours {
    /// The hours the worker's policy sets, or None if it may always run jobs.
    pub fn configured() -> Option<Self> {
        Self::parse(&crate::resources::policy("hours")?)
    }

    /// One window, such as `01:00-05:00`.
    pub fn window(text: &str) -> Option<Self> {
        Some(Self(vec![Window::parse(text)?]))
    }

    /// Windows separated by semicolons. Hours that make no sense never open,
    /// since running jobs at the wrong time is worse than running none.
    fn parse(text: &str) -> Option<Self> {
        (!text.is_empty()).then(|| {
            let windows = text.split(';').map(Window::parse).collect::<Option<_>>();
            Self(windows.unwrap_or_default())
        })
    }

    fn covers(&self, at: Option<Local>) -> bool {
        at.is_some_and(|at| self.0.iter().any(|window| window.covers(at)))
    }

    /// Whether the worker may run jobs now.
    pub fn open(&self) -> bool {
        refresh_zone();
        self.covers(local(now()))
    }

    /// The stretches of at least the next week in which the worker runs no
    /// jobs, in seconds since the epoch. One that has begun starts at zero.
    pub fn closed(&self) -> Vec<Closed> {
        refresh_zone();
        self.closed_after(now(), local)
    }

    fn closed_after(&self, now: u64, local: impl Fn(u64) -> Option<Local>) -> Vec<Closed> {
        // Windows start and end on the minute, as do time zones.
        let first = now / 60;
        let mut closed = Vec::new();
        let mut from = None;
        for minute in first..first + HORIZON {
            let open = self.covers(local(minute * 60));
            match from {
                None if !open => from = Some(if minute == first { 0 } else { minute * 60 }),
                Some(start) if open => {
                    closed.push((start, minute * 60));
                    from = None;
                }
                _ => {}
            }
        }
        // The last one goes on past the horizon, unless it never ends.
        if from == Some(0) {
            closed.push((0, u64::MAX));
        }
        closed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(day: &str, time: &str) -> Option<Local> {
        Some(Local {
            day: DAYS.iter().position(|d| *d == day).unwrap(),
            minute: minutes(time).unwrap(),
        })
    }

    fn hours(text: &str) -> Hours {
        Hours::parse(text).unwrap()
    }

    #[test]
    fn a_window_past_midnight_belongs_to_the_day_it_opens() {
        let nights = hours("Mon-Fri 22:00-07:00");
        for (day, time, open) in [
            ("Mon", "06:00", false),
            ("Mon", "21:59", false),
            ("Mon", "22:00", true),
            ("Tue", "06:59", true),
            ("Tue", "07:00", false),
            ("Sat", "06:59", true),
            ("Sat", "22:00", false),
            ("Sun", "03:00", false),
        ] {
            assert_eq!(nights.covers(at(day, time)), open, "{day} {time}");
        }
        // From Saturday into Sunday, around the end of the week.
        assert!(hours("Sat 22:00-07:00").covers(at("Sun", "01:00")));
        assert!(!hours("Sat 22:00-07:00").covers(at("Sat", "01:00")));
    }

    #[test]
    fn windows_add_up_and_can_last_a_whole_day() {
        let hours = hours("22:00-06:30;Sat,Sun 00:00-24:00");
        assert!(hours.covers(at("Wed", "02:00")));
        assert!(!hours.covers(at("Wed", "12:00")));
        assert!(hours.covers(at("Sat", "12:00")));
        assert!(hours.covers(at("Sun", "23:59")));
        assert!(!hours.covers(at("Mon", "06:30")));
        // Equal times last until the same time on the next day.
        let day = super::Hours::parse("Mon 12:00-12:00").unwrap();
        assert!(day.covers(at("Mon", "12:00")) && day.covers(at("Tue", "11:59")));
        assert!(!day.covers(at("Mon", "11:59")) && !day.covers(at("Tue", "12:00")));
    }

    #[test]
    fn days_are_names_lists_and_ranges() {
        let days = |text| week(text).map(|days| days.map(u8::from));
        assert_eq!(days("Mon-Fri"), Some([0, 1, 1, 1, 1, 1, 0]));
        assert_eq!(days("Fri-Mon"), Some([1, 1, 0, 0, 0, 1, 1]));
        assert_eq!(days("Tue,Thu-Fri"), Some([0, 0, 1, 0, 1, 1, 0]));
        assert_eq!(days("Mon-"), None);
        assert_eq!(days("monday"), None);
    }

    #[test]
    fn without_hours_there_is_no_limit_and_nonsense_never_opens() {
        assert_eq!(Hours::parse(""), None);
        for text in [
            "22:00",
            "24:00-07:00",
            "22:00-24:01",
            "22:60-07:00",
            "2:00-07:00",
            "+2:00-07:00",
            "Mo 22:00-07:00",
            "22:00-07:00;",
        ] {
            assert_eq!(Hours::parse(text), Some(Hours(Vec::new())), "{text}");
        }
        assert!(!hours("22:00").covers(at("Mon", "23:00")));
    }

    // The epoch was a Thursday.
    fn utc(time: u64) -> Option<Local> {
        Some(Local {
            day: (time / 86400 + 4) as usize % 7,
            minute: (time / 60) as u32 % DAY,
        })
    }

    #[test]
    fn a_worker_knows_when_it_is_closed_next() {
        let hour = 3600;
        let nights = hours("22:00-07:00");
        let closed = |now| nights.closed_after(now, utc);
        let first = |now| closed(now)[0];
        assert_eq!(first(12 * hour + 5), (0, 22 * hour));
        assert_eq!(first(23 * hour), (31 * hour, 46 * hour));
        assert_eq!(first(22 * hour - 1), (0, 22 * hour));
        assert_eq!(first(22 * hour), (31 * hour, 46 * hour));
        // Two weeks of days, which stay the same until one is over.
        let days = closed(12 * hour);
        assert_eq!(days.len(), 15);
        assert_eq!(days[14], ((14 * 24 + 7) * hour, (14 * 24 + 22) * hour));
        assert_eq!(closed(13 * hour), days);
        assert_eq!(stretches(&render(&days)), days);
        // Closed for nearly a week.
        assert_eq!(
            hours("Thu 00:00-01:00").closed_after(0, utc),
            [(hour, 7 * 24 * hour), ((7 * 24 + 1) * hour, 14 * 24 * hour)]
        );
        assert!(hours("00:00-24:00").closed_after(0, utc).is_empty());
        assert_eq!(hours("nonsense").closed_after(0, utc), [(0, u64::MAX)]);
        assert!(stretches("").is_empty() && stretches("0-1,2").is_empty());
    }

    #[test]
    fn windows_follow_the_wall_clock_when_it_changes() {
        let hour = 3600;
        let nights = hours("22:00-07:00");
        // The clock skips from 02:00 to 03:00 on Friday, so that night is short.
        let spring = |time| utc(time + if time >= 26 * hour { hour } else { 0 });
        let first = nights.closed_after(23 * hour, spring)[0];
        assert_eq!(first, (30 * hour, 45 * hour));
        // It goes back from 03:00 to 02:00, so that night is long.
        let autumn = |time| utc(time - if time >= 27 * hour { hour } else { 0 });
        let first = nights.closed_after(23 * hour, autumn)[0];
        assert_eq!(first, (32 * hour, 47 * hour));
        // A window in the skipped hour does not open that day.
        let first = hours("02:00-03:00").closed_after(20 * hour, spring)[0];
        assert_eq!(first, (0, 49 * hour));
    }

    #[test]
    fn local_time_is_within_a_week() {
        let now = local(now()).unwrap();
        assert!(now.day < 7 && now.minute < DAY);
    }
}
