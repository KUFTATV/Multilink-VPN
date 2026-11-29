// linkctl.rs: what the user decides about each link (from the dashboard), and how much data each
// link used this month (milestone M9).
//
// Per link (by card name, e.g. "enp0s20f0u6"):
//   enabled    switched on or off by the user
//   down / up  speed limits in Mbit/s (none = only the link's own speed counts)
//   cap        monthly data cap in MB (none = no cap); reaching it switches the link off until the
//              next period starts, or until the cap is raised
// and one setting for all: the day of the month the usage counters start again (like a phone plan).
//
// Two plain text files in the settings folder (the same on Linux and Windows):
//   links.conf   "reset_day 1" and one line per link:  link <card> enabled=1 down=0 up=0 cap_mb=0
//                (0 = no limit / no cap)
//   usage        "period 2026-11-01" (when the current period started) and one line per link:
//                <card> <bytes used this period>
//
// Nothing here touches the network or the operating system: main.rs counts the bytes and applies
// the decisions, dashboard.rs shows them and changes them.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

/// What the user decided for one link.
#[derive(Debug, Clone, PartialEq)]
pub struct LinkSettings {
    pub enabled: bool,
    /// Download / upload speed limits in Mbit/s (None = no limit).
    pub down_mbit: Option<f64>,
    pub up_mbit: Option<f64>,
    /// Monthly data cap in MB (None = no cap).
    pub cap_mb: Option<u64>,
}

impl Default for LinkSettings {
    fn default() -> Self {
        LinkSettings {
            enabled: true,
            down_mbit: None,
            up_mbit: None,
            cap_mb: None,
        }
    }
}

/// All the user's link decisions (links.conf).
#[derive(Debug, Clone, PartialEq)]
pub struct Settings {
    pub links: BTreeMap<String, LinkSettings>,
    /// Day of the month (1-28) on which the usage counters start again.
    pub reset_day: u32,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            links: BTreeMap::new(),
            reset_day: 1,
        }
    }
}

fn settings_file(dir: &Path) -> PathBuf {
    dir.join("links.conf")
}

fn usage_file(dir: &Path) -> PathBuf {
    dir.join("usage")
}

/// A number setting: "0" means "none".
fn optional<T: std::str::FromStr + PartialEq + Default>(text: &str) -> Option<T> {
    text.parse::<T>().ok().filter(|v| *v != T::default())
}

impl Settings {
    /// The settings for one card (the defaults if the user never changed anything).
    pub fn link(&self, card: &str) -> LinkSettings {
        self.links.get(card).cloned().unwrap_or_default()
    }

    /// Reads links.conf (missing file or lines = defaults).
    pub fn load(dir: &Path) -> Settings {
        let mut settings = Settings::default();
        let text = fs::read_to_string(settings_file(dir)).unwrap_or_default();
        for line in text.lines() {
            let words: Vec<&str> = line.split_whitespace().collect();
            match words.as_slice() {
                ["reset_day", day] => {
                    if let Ok(day) = day.parse::<u32>() {
                        settings.reset_day = day.clamp(1, 28);
                    }
                }
                ["link", rest @ ..] => {
                    // Windows card names can have spaces ("Ethernet 2"): every word that isn't
                    // a setting (name=value) is part of the card's name.
                    let mut link = LinkSettings::default();
                    let mut name = Vec::new();
                    for item in rest {
                        match item.split_once('=') {
                            Some(("enabled", v)) => link.enabled = v != "0",
                            Some(("down", v)) => link.down_mbit = optional(v),
                            Some(("up", v)) => link.up_mbit = optional(v),
                            Some(("cap_mb", v)) => link.cap_mb = optional(v),
                            _ => name.push(*item),
                        }
                    }
                    if !name.is_empty() {
                        settings.links.insert(name.join(" "), link);
                    }
                }
                _ => {}
            }
        }
        settings
    }

    /// Writes links.conf.
    pub fn save(&self, dir: &Path) -> io::Result<()> {
        let mut text = format!("reset_day {}\n", self.reset_day);
        for (card, l) in &self.links {
            text.push_str(&format!(
                "link {card} enabled={} down={} up={} cap_mb={}\n",
                u8::from(l.enabled),
                l.down_mbit.unwrap_or(0.0),
                l.up_mbit.unwrap_or(0.0),
                l.cap_mb.unwrap_or(0)
            ));
        }
        fs::write(settings_file(dir), text)
    }
}

/// Bytes used per link in the current period (the `usage` file).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Usage {
    /// The first day of the current period, as "YYYY-MM-DD".
    pub period: String,
    pub bytes: BTreeMap<String, u64>,
}

impl Usage {
    pub fn load(dir: &Path) -> Usage {
        let mut usage = Usage::default();
        let text = fs::read_to_string(usage_file(dir)).unwrap_or_default();
        for line in text.lines() {
            // The number is the last word; everything before it is the card's name (which may
            // have spaces on Windows).
            match line.rsplit_once(' ') {
                Some(("period", p)) => usage.period = p.trim().to_string(),
                Some((card, n)) => {
                    if let Ok(n) = n.trim().parse() {
                        usage.bytes.insert(card.to_string(), n);
                    }
                }
                None => {}
            }
        }
        usage
    }

    pub fn save(&self, dir: &Path) -> io::Result<()> {
        let mut text = format!("period {}\n", self.period);
        for (card, n) in &self.bytes {
            text.push_str(&format!("{card} {n}\n"));
        }
        fs::write(usage_file(dir), text)
    }

    /// Starts a new period (all counters at 0) if `period` is a different one. Returns true then.
    pub fn roll(&mut self, period: &str) -> bool {
        if self.period == period {
            return false;
        }
        self.period = period.to_string();
        self.bytes.clear();
        true
    }

    pub fn add(&mut self, card: &str, bytes: u64) {
        *self.bytes.entry(card.to_string()).or_insert(0) += bytes;
    }

    pub fn used(&self, card: &str) -> u64 {
        self.bytes.get(card).copied().unwrap_or(0)
    }
}

/// True if `used` bytes have reached the cap (in MB).
pub fn cap_reached(used: u64, cap_mb: Option<u64>) -> bool {
    cap_mb.is_some_and(|cap| used >= cap * 1_000_000)
}

/// The first day of the current usage period, as "YYYY-MM-DD", for the time `unix_secs` (seconds
/// since 1970, UTC) and a reset on day `reset_day` of each month.
pub fn period_start(unix_secs: u64, reset_day: u32) -> String {
    let (mut year, mut month, day) = civil_from_days((unix_secs / 86_400) as i64);
    // Before this month's reset day: the period started on the reset day of last month.
    if day < reset_day {
        if month == 1 {
            month = 12;
            year -= 1;
        } else {
            month -= 1;
        }
    }
    format!("{year:04}-{month:02}-{reset_day:02}")
}

/// Days since 1970-01-01 -> (year, month, day). The standard library has no calendar, so this is
/// the well-known short algorithm by Howard Hinnant ("days_from_civil", reversed): it counts in
/// 400-year cycles (146 097 days) and in "years" that start on March 1st, which puts the
/// irregular February at the end.
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468; // days since 0000-03-01
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097; // day of the 400-year era: 0..146096
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365; // year of the era
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // day of the year (from March 1st)
    let mp = (5 * doy + 2) / 153; // month, counted from March = 0
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let year = yoe + era * 400 + i64::from(month <= 2);
    (year, month, day)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dates_are_right() {
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        assert_eq!(civil_from_days(19_782), (2024, 2, 29)); // a leap day
        // 2026-11-29 = 20 786 days after 1970-01-01.
        assert_eq!(civil_from_days(20_786), (2026, 11, 29));
    }

    #[test]
    fn periods_start_on_the_reset_day() {
        let nov_29 = 20_786 * 86_400;
        assert_eq!(period_start(nov_29, 1), "2026-11-01");
        assert_eq!(period_start(nov_29, 28), "2026-11-28");
        // Before the reset day: the period started last month.
        let nov_5 = (20_786 - 24) * 86_400;
        assert_eq!(period_start(nov_5, 10), "2026-10-10");
        // January before the reset day: last December.
        let jan_3_2027 = (20_786 + 35) * 86_400;
        assert_eq!(period_start(jan_3_2027, 15), "2026-12-15");
    }

    #[test]
    fn settings_round_trip_through_the_file() {
        let dir = std::env::temp_dir().join(format!("mlv-linkctl-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let mut s = Settings {
            reset_day: 15,
            ..Default::default()
        };
        s.links.insert("Ethernet 2".into(), LinkSettings::default());
        s.links.insert(
            "enp0s20f0u6".into(),
            LinkSettings {
                enabled: false,
                down_mbit: Some(50.0),
                up_mbit: None,
                cap_mb: Some(5000),
            },
        );
        s.save(&dir).unwrap();
        assert_eq!(Settings::load(&dir), s);
        assert_eq!(
            Settings::load(&dir).link("wlp0s20f3"),
            LinkSettings::default()
        );
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn usage_counts_saves_and_rolls_over() {
        let dir = std::env::temp_dir().join(format!("mlv-usage-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let mut u = Usage::default();
        assert!(u.roll("2026-11-01"));
        u.add("wlan0", 1500);
        u.add("wlan0", 500);
        u.add("Ethernet 2", 7);
        u.save(&dir).unwrap();
        let mut back = Usage::load(&dir);
        assert_eq!(back.used("wlan0"), 2000);
        assert_eq!(back.used("Ethernet 2"), 7);
        assert!(!back.roll("2026-11-01")); // same period: kept
        assert!(back.roll("2026-12-01")); // new period: back to 0
        assert_eq!(back.used("wlan0"), 0);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn caps() {
        assert!(!cap_reached(999_999, Some(1)));
        assert!(cap_reached(1_000_000, Some(1)));
        assert!(!cap_reached(u64::MAX, None));
    }
}
