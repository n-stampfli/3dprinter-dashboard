//! Time as the Python server sees it: time.time(), the loop pauses, and local wall-clock texts. Only the test
//! programs can replace the clock (examples/testserver.rs); the finished program always uses the system's.

use crate::py;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tz::TimeZone;

pub trait Clock: Send + Sync {
    /// time.time()
    fn now(&self) -> f64;
    /// The time.sleep() that paces a background loop.
    fn pause(&self, _loop_name: &'static str, seconds: f64) {
        std::thread::sleep(Duration::from_secs_f64(seconds));
    }
}

pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> f64 {
        SystemTime::now().duration_since(UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64())
    }
}

#[derive(Debug, Clone, Copy)]
pub struct Wall {
    pub y: i64,
    pub mo: i64,
    pub d: i64,
    pub h: i64,
    pub mi: i64,
    pub s: i64,
}

impl Wall {
    pub fn of_seconds(wall: i64) -> Self {
        let (y, mo, d) = py::civil_from_days(wall.div_euclid(86400));
        let s = wall.rem_euclid(86400);
        Wall { y, mo, d, h: s / 3600, mi: s / 60 % 60, s: s % 60 }
    }
    pub fn date(&self) -> String {
        format!("{:04}-{:02}-{:02}", self.y, self.mo, self.d)
    }
    pub fn hm(&self) -> String {
        format!("{:02}:{:02}", self.h, self.mi)
    }
    pub fn hms(&self) -> String {
        format!("{:02}:{:02}:{:02}", self.h, self.mi, self.s)
    }
}

pub struct Zones {
    local: TimeZone,
}

impl Zones {
    pub fn new() -> Self {
        let local = match std::env::var("TZ") {
            Ok(name) => {
                let name = name.strip_prefix(':').unwrap_or(&name);
                TimeZone::from_posix_tz(name).unwrap_or_else(|_| TimeZone::utc())
            }
            Err(_) => TimeZone::local().unwrap_or_else(|_| TimeZone::utc()),
        };
        Zones { local }
    }

    /// Wall-clock seconds since 1970 of a UTC time; None outside the years 1 to 9999.
    fn wall(zone: &TimeZone, utc: f64) -> Option<i64> {
        if !(-60_000_000_000.0..=250_000_000_000.0).contains(&utc) {
            return None;
        }
        let utc = utc.floor() as i64;
        let offset = zone.find_local_time_type(utc).map_or(0, |t| i64::from(t.ut_offset()));
        let wall = utc + offset;
        (1..=9999).contains(&py::civil_from_days(wall.div_euclid(86400)).0).then_some(wall)
    }

    pub fn local_wall(&self, utc: f64) -> Option<i64> {
        Self::wall(&self.local, utc)
    }

    /// time.localtime()
    pub fn local(&self, utc: f64) -> Wall {
        Wall::of_seconds(Self::wall(&self.local, utc).unwrap_or(0))
    }
}

impl Default for Zones {
    fn default() -> Self {
        Self::new()
    }
}
