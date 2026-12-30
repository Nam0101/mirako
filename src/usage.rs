//! `idle_minutes`: which of two paired machines a build runs on. The one nobody is at; when both
//! are in use, or neither is, the one `prefer_host`/`prefer_here` names at this hour, or else the
//! less loaded one. A host short of disk gets none.

use crate::client::human;
use crate::gc;
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Duration;

/// What a machine tells about itself; `None` is what it cannot measure.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq)]
pub struct Usage {
    /// since the last key press, click or mouse move (macOS only)
    pub idle: Option<Duration>,
    /// 1-minute load average per core
    pub load: Option<f64>,
    /// bytes free where a host keeps its project copies
    pub free: Option<u64>,
}

/// `<idle seconds> <load> [<free bytes>]` in this variable replaces the measurement (the end-to-end tests).
const OVERRIDE: &str = "MIRAKO_USAGE";

/// A host with less free than this gets no build: it would fail halfway for want of space.
const MIN_FREE: u64 = 5 << 30;

impl Usage {
    /// `copies` is the folder of the project copies, on a host.
    pub fn measure(copies: Option<&Path>) -> Self {
        if let Ok(fixed) = std::env::var(OVERRIDE) {
            let mut n = fixed.split_whitespace().map(|n| n.parse::<f64>().ok());
            return Usage {
                idle: n.next().flatten().map(Duration::from_secs_f64),
                load: n.next().flatten(),
                free: n.next().flatten().map(|b| b as u64),
            };
        }
        Usage {
            idle: input_idle(),
            load: load_per_core(),
            free: copies.and_then(gc::free_space_for),
        }
    }
}

/// Where a build of this machine runs, and why.
#[derive(Debug, PartialEq)]
pub struct Place {
    pub here: bool,
    pub why: String,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Side {
    Host,
    Here,
}

/// `Mon-Fri 08:30-18:00`: a stretch of the day on some days of the week, in this machine's local time.
#[derive(Debug, Clone, PartialEq)]
pub struct Hours {
    /// from Sunday
    days: [bool; 7],
    /// minutes of the day, the end excluded
    from: u32,
    to: u32,
}

const DAYS: [&str; 7] = ["sun", "mon", "tue", "wed", "thu", "fri", "sat"];

impl Hours {
    pub fn parse(text: &str) -> Result<Self> {
        Self::parts(text).with_context(|| format!("`{text}` is not like `Mon-Fri 08:30-18:00`"))
    }

    fn parts(text: &str) -> Result<Self> {
        let day = |d: &str| DAYS.iter().position(|n| d.eq_ignore_ascii_case(n)).context("no such day");
        let minute = |t: &str| -> Result<u32> {
            let (h, m) = t.split_once(':').context("a time is HH:MM")?;
            let (h, m): (u32, u32) = (h.parse()?, m.parse()?);
            if m > 59 || h * 60 + m > 24 * 60 {
                bail!("no such time");
            }
            Ok(h * 60 + m)
        };
        let (on, at) = text.trim().split_once(' ').context("days, a space, times")?;
        let (first, last) = on.split_once('-').unwrap_or((on, on));
        let (first, last) = (day(first)?, day(last)?);
        let (from, to) = at.trim().split_once('-').context("two times")?;
        let (from, to) = (minute(from)?, minute(to)?);
        if from >= to {
            bail!("it ends before it starts");
        }
        let mut days = [false; 7];
        for i in 0..=(last + 7 - first) % 7 {
            days[(first + i) % 7] = true;
        }
        Ok(Hours { days, from, to })
    }

    /// `weekday` from Sunday, `minute` of the day.
    fn contain(&self, (weekday, minute): (usize, u32)) -> bool {
        self.days[weekday] && (self.from..self.to).contains(&minute)
    }

    pub fn now(&self) -> bool {
        local_time().is_some_and(|t| self.contain(t))
    }
}

/// The weekday from Sunday and the minute of the day.
#[cfg(unix)]
fn local_time() -> Option<(usize, u32)> {
    // SAFETY: `time` takes a null pointer, `localtime_r` fills the zeroed struct or returns null
    let tm = unsafe {
        let now = libc::time(std::ptr::null_mut());
        let mut tm: libc::tm = std::mem::zeroed();
        if libc::localtime_r(&now, &mut tm).is_null() {
            return None;
        }
        tm
    };
    Some((tm.tm_wday as usize, (tm.tm_hour * 60 + tm.tm_min) as u32))
}

/// Not read on Windows: no hours apply there.
#[cfg(not(unix))]
fn local_time() -> Option<(usize, u32)> {
    None
}

/// The rule, for a build started on the machine `here` whose host is `there`. A client that cannot
/// tell whether it is in use counts as in use, a host as idle: the build goes to the host. So it
/// does when the host cannot tell how much disk it has left.
pub fn place(here: &Usage, there: &Usage, idle_minutes: u32, prefer: Option<Side>, host: &str) -> Place {
    if let Some(free) = there.free.filter(|&f| f < MIN_FREE) {
        return Place {
            here: true,
            why: format!("{host} has only {} of disk left", human(free)),
        };
    }
    let limit = Duration::from_secs(u64::from(idle_minutes) * 60);
    let used_here = here.idle.is_none_or(|i| i < limit);
    let used_there = there.idle.is_some_and(|i| i < limit);
    if used_here != used_there {
        let (used, free) = if used_here {
            ("this machine", host)
        } else {
            (host, "this machine")
        };
        return Place {
            here: used_there,
            why: format!("{used} is in use and {free} is not"),
        };
    }
    let both = if used_here {
        "both machines are in use"
    } else {
        "neither machine is in use"
    };
    if let Some(side) = prefer {
        let name = if side == Side::Here { "this machine" } else { host };
        return Place {
            here: side == Side::Here,
            why: format!("{both}, and {name} is preferred at this hour"),
        };
    }
    match (here.load, there.load) {
        // a tie saves the sync
        (Some(h), Some(t)) => Place {
            here: t >= h,
            why: format!("{both}, load per core {h:.2} here and {t:.2} on {host}"),
        },
        _ => Place {
            here: false,
            why: format!("{both}, and their loads cannot be compared"),
        },
    }
}

fn input_idle() -> Option<Duration> {
    if !cfg!(target_os = "macos") {
        return None;
    }
    let out = Command::new("/usr/sbin/ioreg")
        .args(["-c", "IOHIDSystem", "-r", "-d", "1", "-k", "HIDIdleTime"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    parse_idle(&String::from_utf8_lossy(&out.stdout))
}

/// The `"HIDIdleTime" = <nanoseconds>` line of `ioreg`.
fn parse_idle(ioreg: &str) -> Option<Duration> {
    let value = ioreg.lines().find_map(|l| l.trim().strip_prefix("\"HIDIdleTime\" = "))?;
    value.trim().parse().ok().map(Duration::from_nanos)
}

#[cfg(unix)]
fn load_per_core() -> Option<f64> {
    let mut one = 0f64;
    // SAFETY: writes at most the one sample asked for
    if unsafe { libc::getloadavg(&mut one, 1) } != 1 {
        return None;
    }
    Some(one / std::thread::available_parallelism().ok()?.get() as f64)
}

/// Windows keeps no load average.
#[cfg(not(unix))]
fn load_per_core() -> Option<f64> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn usage(idle_minutes: impl Into<Option<u64>>, load: impl Into<Option<f64>>) -> Usage {
        Usage {
            idle: idle_minutes.into().map(|m| Duration::from_secs(m * 60)),
            load: load.into(),
            free: None,
        }
    }

    /// Whether the build stays here.
    fn here(here: Usage, there: Usage) -> bool {
        place(&here, &there, 10, None, "m4").here
    }

    #[test]
    fn the_machine_nobody_is_at_builds_however_loaded_it_is() {
        assert!(!here(usage(9, 0.0), usage(10, 5.0)));
        assert!(here(usage(10, 5.0), usage(9, 0.0)));
        let why = place(&usage(10, 5.0), &usage(9, 0.0), 10, None, "m4").why;
        assert_eq!(why, "m4 is in use and this machine is not");
    }

    #[test]
    fn between_two_idle_or_two_used_machines_the_less_loaded_one_builds() {
        for idle in [0, 30] {
            assert!(!here(usage(idle, 1.5), usage(idle, 0.5)));
            assert!(here(usage(idle, 0.5), usage(idle, 1.5)));
            assert!(here(usage(idle, 0.5), usage(idle, 0.5)), "a tie saves the sync");
        }
        let why = place(&usage(0, 0.5), &usage(0, 1.5), 10, None, "m4").why;
        assert_eq!(why, "both machines are in use, load per core 0.50 here and 1.50 on m4");
    }

    #[test]
    fn what_cannot_be_measured_sends_the_build_to_the_host() {
        assert!(!here(usage(None, 0.5), usage(None, 1.5)), "a Linux client and host");
        assert!(!here(usage(30, 0.5), usage(30, None)));
        assert!(!here(usage(30, 0.5), usage(None, None)));
        // its load still counts next to an idle client's
        assert!(here(usage(30, 0.5), usage(None, 1.0)));
    }

    #[test]
    fn a_preferred_side_beats_the_loads_and_not_the_machine_in_use() {
        for idle in [0, 30] {
            let (free, busy) = (usage(idle, 0.0), usage(idle, 9.0));
            assert!(!place(&free, &busy, 10, Some(Side::Host), "m4").here);
            assert!(place(&busy, &free, 10, Some(Side::Here), "m4").here);
        }
        assert!(place(&usage(30, 1.0), &usage(0, 1.0), 10, Some(Side::Host), "m4").here);
        assert!(!place(&usage(0, 1.0), &usage(30, 1.0), 10, Some(Side::Here), "m4").here);
        let why = place(&usage(30, 0.0), &usage(30, 9.0), 10, Some(Side::Host), "m4").why;
        assert_eq!(why, "neither machine is in use, and m4 is preferred at this hour");
    }

    #[test]
    fn a_host_short_of_disk_gets_no_build_and_one_that_cannot_tell_does() {
        let left = |free| Usage { free, ..usage(30, 0.0) };
        for prefer in [None, Some(Side::Host)] {
            let at = |free| place(&usage(0, 9.0), &left(free), 10, prefer, "m4");
            assert!(at(Some(0)).here && at(Some(MIN_FREE - 1)).here);
            assert!(!at(Some(MIN_FREE)).here && !at(None).here);
            assert_eq!(at(Some(3 << 29)).why, "m4 has only 1.5 GB of disk left");
        }
        // this machine's own disk is not asked about
        assert!(
            !place(
                &Usage {
                    free: Some(0),
                    ..usage(0, 9.0)
                },
                &left(None),
                10,
                None,
                "m4"
            )
            .here
        );
    }

    #[test]
    fn hours_hold_from_their_first_minute_to_the_one_before_their_last() {
        let office = Hours::parse("Mon-Fri 08:30-18:00").unwrap();
        let at = |day, h: u32, m: u32| office.contain((day, h * 60 + m));
        assert!(!at(1, 8, 29) && at(1, 8, 30) && at(3, 12, 0) && at(5, 17, 59) && !at(5, 18, 0));
        assert!(!at(6, 12, 0) && !at(0, 12, 0), "the weekend");
        // around the end of the week, one day, the whole day
        let days = |t: &str| Hours::parse(t).unwrap().days;
        assert_eq!(days("sat-mon 0:00-1:00"), [true, true, false, false, false, false, true]);
        assert_eq!(days("Wed 9:00-10:00"), [false, false, false, true, false, false, false]);
        assert!(Hours::parse("Sun-Sat 00:00-24:00").unwrap().now() == cfg!(unix));
    }

    #[test]
    fn hours_that_cannot_be_read_are_an_error_quoting_them() {
        for bad in [
            "",
            "Mon-Fri",
            "08:30-18:00",
            "Mon-Fry 08:30-18:00",
            "Mon 18:00-08:30",
            "Mon 9-18",
            "Mon 08:60-18:00",
            "Mon 08:00-24:01",
        ] {
            let e = format!("{:#}", Hours::parse(bad).unwrap_err());
            assert!(e.contains(&format!("`{bad}`")), "{e}");
        }
    }

    #[test]
    fn the_idle_time_is_read_from_ioreg() {
        let text = "+-o IOHIDSystem  <class IOHIDSystem>\n    {\n      \"HIDParameters\" = {\"HIDIdleTime\"=7}\n      \"HIDIdleTime\" = 2093000000000\n    }\n";
        assert_eq!(parse_idle(text), Some(Duration::from_secs(2093)));
        assert_eq!(parse_idle(""), None);
        assert_eq!(parse_idle("\"HIDIdleTime\" = many"), None);
    }

    #[test]
    fn this_machine_measures_its_load() {
        assert_eq!(load_per_core().is_some(), cfg!(unix));
    }
}
