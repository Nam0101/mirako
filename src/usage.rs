//! `idle_minutes`: which of two paired machines a build runs on. The one somebody sits at hands
//! its builds to the other; an idle one keeps them, unless the other is idle too and less loaded.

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

    fn in_use(&self, idle_minutes: u32) -> bool {
        self.idle.is_some_and(|i| i < limit(idle_minutes))
    }
}

fn limit(idle_minutes: u32) -> Duration {
    Duration::from_secs(u64::from(idle_minutes) * 60)
}

/// This machine's usage when nobody is at it, so the host has to be asked before a build leaves.
/// `None`: the build goes to the host, because somebody is here, that cannot be told, or the rule is off (0).
pub fn idle_here(idle_minutes: u32) -> Option<Usage> {
    if idle_minutes == 0 {
        return None;
    }
    let here = Usage::measure();
    here.idle.is_some_and(|i| i >= limit(idle_minutes)).then_some(here)
}

/// Why a build of this idle machine stays on it, as the end of a sentence about the host; `None`: it goes there.
pub fn stays(here: &Usage, there: &Usage, idle_minutes: u32) -> Option<String> {
    if there.in_use(idle_minutes) {
        return Some("is in use".into());
    }
    match (here.load, there.load) {
        (Some(h), Some(t)) if t >= h => Some(format!("is no less loaded ({t:.2} per core, {h:.2} here)")),
        _ => None,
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

    #[test]
    fn a_host_in_use_gets_no_build_however_idle_its_cores_are() {
        assert_eq!(stays(&usage(30, 5.0), &usage(9, 0.0), 10).unwrap(), "is in use");
    }

    #[test]
    fn between_two_idle_machines_the_less_loaded_one_builds() {
        assert_eq!(stays(&usage(30, 1.5), &usage(10, 0.5), 10), None);
        assert!(stays(&usage(30, 0.5), &usage(10, 1.5), 10)
            .unwrap()
            .contains("1.50 per core, 0.50 here"));
        // a tie saves the sync
        assert!(stays(&usage(30, 0.5), &usage(30, 0.5), 10).is_some());
    }

    #[test]
    fn a_host_that_cannot_measure_itself_gets_the_build() {
        assert_eq!(stays(&usage(30, 0.5), &usage(None, None), 10), None);
        assert_eq!(stays(&usage(30, 0.5), &usage(30, None), 10), None);
        assert!(stays(&usage(30, 0.5), &usage(None, 1.0), 10).is_some());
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
