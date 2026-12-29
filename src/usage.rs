//! `idle_minutes`: which of two paired machines a build runs on. The one nobody is at; when both
//! are in use, or neither is, the less loaded one.

use serde::{Deserialize, Serialize};
use std::process::{Command, Stdio};
use std::time::Duration;

/// What a machine tells about itself; `None` is what it cannot measure.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq)]
pub struct Usage {
    /// since the last key press, click or mouse move (macOS only)
    pub idle: Option<Duration>,
    /// 1-minute load average per core
    pub load: Option<f64>,
}

/// `<idle seconds> <load>` in this variable replaces the measurement (the end-to-end tests).
const OVERRIDE: &str = "MIRAKO_USAGE";

impl Usage {
    pub fn measure() -> Self {
        if let Ok(fixed) = std::env::var(OVERRIDE) {
            let mut n = fixed.split_whitespace().map(|n| n.parse::<f64>().ok());
            return Usage {
                idle: n.next().flatten().map(Duration::from_secs_f64),
                load: n.next().flatten(),
            };
        }
        Usage {
            idle: input_idle(),
            load: load_per_core(),
        }
    }
}

/// Where a build of this machine runs, and why.
#[derive(Debug, PartialEq)]
pub struct Place {
    pub here: bool,
    pub why: String,
}

/// The rule, for a build started on the machine `here` whose host is `there`. A client that cannot
/// tell whether it is in use counts as in use, a host as idle: the build goes to the host.
pub fn place(here: &Usage, there: &Usage, idle_minutes: u32, host: &str) -> Place {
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
        }
    }

    /// Whether the build stays here.
    fn here(here: Usage, there: Usage) -> bool {
        place(&here, &there, 10, "m4").here
    }

    #[test]
    fn the_machine_nobody_is_at_builds_however_loaded_it_is() {
        assert!(!here(usage(9, 0.0), usage(10, 5.0)));
        assert!(here(usage(10, 5.0), usage(9, 0.0)));
        let why = place(&usage(10, 5.0), &usage(9, 0.0), 10, "m4").why;
        assert_eq!(why, "m4 is in use and this machine is not");
    }

    #[test]
    fn between_two_idle_or_two_used_machines_the_less_loaded_one_builds() {
        for idle in [0, 30] {
            assert!(!here(usage(idle, 1.5), usage(idle, 0.5)));
            assert!(here(usage(idle, 0.5), usage(idle, 1.5)));
            assert!(here(usage(idle, 0.5), usage(idle, 0.5)), "a tie saves the sync");
        }
        let why = place(&usage(0, 0.5), &usage(0, 1.5), 10, "m4").why;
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
