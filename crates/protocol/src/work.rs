//! Host-owned automation definitions and task snapshots.
use chrono::{DateTime, NaiveDateTime, TimeZone, Utc};
use chrono_tz::Tz;
use croner::Cron;
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Default, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Trigger {
    #[default]
    Schedule,
    Review,
    Failure,
    Commit,
    File,
    Reconnect,
    Finished,
    Webhook,
    Patrol,
    Manual,
}
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    #[default]
    Read,
    Isolate,
    Current,
}
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Step {
    pub bot: String,
    pub folder: String,
    pub prompt: String,
    pub mode: Mode,
    pub include_edits: bool,
    /// Dependencies are indexes of earlier steps. Empty means independent.
    pub after: Vec<usize>,
}
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Rule {
    pub id: String,
    pub name: String,
    pub trigger: Trigger,
    pub schedule: String,
    pub zone: String,
    pub steps: Vec<Step>,
    pub paused: bool,
    pub queue: bool,
    pub changed_only: bool,
    pub notify: bool,
    pub outbound: bool,
    pub filter: String,
    pub next: Option<u64>,
    pub baseline: String,
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    #[default]
    Pending,
    Preparing,
    Running,
    Waiting,
    Failed,
    Done,
    Cancelled,
    Skipped,
}
impl Phase {
    pub fn active(self) -> bool {
        matches!(
            self,
            Self::Pending | Self::Preparing | Self::Running | Self::Waiting
        )
    }
}
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Run {
    pub step: Step,
    pub state: Phase,
    pub cwd: String,
    pub session: String,
    pub previous: Vec<String>,
    pub handoff: bool,
    pub result: String,
    pub attempt: u32,
}
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Task {
    pub id: String,
    pub rule: String,
    pub title: String,
    pub source: String,
    pub context: String,
    pub at: u64,
    pub runs: Vec<Run>,
    pub notes: Vec<String>,
    pub paused: bool,
    pub attention: bool,
    pub notify: bool,
    pub outbound: bool,
    pub reported: bool,
    pub fingerprint: String,
}
impl Task {
    pub fn dependent_started(&self, index: usize) -> bool {
        self.runs
            .iter()
            .any(|r| r.step.after.contains(&index) && r.state != Phase::Pending)
    }

    pub fn repair_context(&self, index: usize, also: &[usize]) -> Option<String> {
        let mut selected = std::collections::HashSet::new();
        let mut results = Vec::new();
        for i in std::iter::once(index).chain(also.iter().copied()) {
            let run = self.runs.get(i)?;
            let result = run.result.trim();
            if !selected.insert(i) || result.is_empty() || result == "NO_FINDINGS" {
                return None;
            }
            results.push(format!("[Step {}]\n{result}", i + 1));
        }
        let text = results.join("\n\n");
        (text.len() <= 12000).then_some(text)
    }

    pub fn ready(&self, run: &Run) -> bool {
        (run.handoff || run.state == Phase::Pending)
            && run.step.after.iter().all(|&i| {
                self.runs
                    .get(i)
                    .is_some_and(|r| r.state == Phase::Done && !r.handoff)
            })
    }
    pub fn state(&self) -> Phase {
        use Phase::*;
        for phase in [
            Waiting, Running, Preparing, Failed, Cancelled, Skipped, Pending,
        ] {
            if self.runs.iter().any(|r| {
                if r.handoff {
                    phase == Pending
                } else {
                    r.state == phase
                }
            }) {
                return phase;
            }
        }
        Done
    }
}
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Board {
    pub revision: u64,
    pub rules: Vec<Rule>,
    pub tasks: Vec<Task>,
    pub seen: Vec<String>,
    pub inbound: bool,
    pub outbound: bool,
}
#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum Action {
    List,
    Save {
        revision: u64,
        rule: Rule,
    },
    Delete {
        revision: u64,
        id: String,
    },
    Run {
        revision: u64,
        id: String,
    },
    Update {
        revision: u64,
        id: String,
        change: Change,
    },
    Adopt {
        session: String,
    },
}
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Change {
    Dismiss,
    Restore,
    Pause,
    Resume,
    Cancel,
    Retry(usize),
    Transfer {
        index: usize,
        bot: String,
        note: String,
    },
    RepairStep {
        index: usize,
        #[serde(default)]
        also: Vec<usize>,
        bot: String,
        prompt: String,
        #[serde(default)]
        include_edits: bool,
    },
}

impl Rule {
    pub fn timed(&self) -> bool {
        matches!(self.trigger, Trigger::Schedule | Trigger::Patrol)
    }
    pub fn next_after(&self, ms: u64) -> Result<Option<u64>, &'static str> {
        if !self.timed() {
            return Ok(None);
        }
        let tz = self
            .zone
            .parse::<Tz>()
            .map_err(|_| "Invalid IANA time zone")?;
        let start = DateTime::from_timestamp_millis(i64::try_from(ms).map_err(|_| "Invalid time")?)
            .ok_or("Invalid time")?
            .with_timezone(&tz);
        let s = self.schedule.trim();
        if let Some(at) = s.strip_prefix("ONCE ") {
            let date = NaiveDateTime::parse_from_str(at, "%Y-%m-%d %H:%M")
                .map_err(|_| "ONCE YYYY-MM-DD HH:MM")?;
            let time = tz
                .from_local_datetime(&date)
                .single()
                .ok_or("Ambiguous or missing local time")?;
            return Ok((time > start).then(|| time.timestamp_millis() as u64));
        }
        let pattern = if let Some(recur) = s.strip_prefix("RRULE:") {
            recurrence(recur)?
        } else {
            s.to_owned()
        };
        if pattern.len() > 160 || pattern.split_whitespace().count() != 5 || !pattern.is_ascii() {
            return Err("Expected five cron fields");
        }
        let cron = pattern
            .parse::<Cron>()
            .map_err(|_| "Invalid cron pattern")?;
        let next = cron
            .find_next_occurrence(&start, false)
            .map_err(|_| "No next occurrence")?;
        Ok(Some(next.timestamp_millis() as u64))
    }
}
pub fn time_zones() -> impl Iterator<Item = &'static str> {
    chrono_tz::TZ_VARIANTS.iter().map(|tz| tz.name())
}

pub fn format_time(ms: u64, zone: &str) -> String {
    let tz = zone.parse::<Tz>().unwrap_or(chrono_tz::UTC);
    DateTime::<Utc>::from_timestamp_millis(ms as i64)
        .map(|t| t.with_timezone(&tz).format("%Y-%m-%d %H:%M").to_string())
        .unwrap_or_default()
}

fn recurrence(s: &str) -> Result<String, &'static str> {
    let (mut freq, mut hour, mut minute, mut days) = ("", "0", "0", String::new());
    let mut fields = std::collections::HashSet::new();
    for entry in s.split(';') {
        let (key, value) = entry.split_once('=').ok_or("Invalid RRULE")?;
        if !fields.insert(key) {
            return Err("Repeated RRULE field");
        }
        match key {
            "FREQ" => freq = value,
            "BYHOUR" if value.parse::<u8>().is_ok_and(|v| v < 24) => hour = value,
            "BYMINUTE" if value.parse::<u8>().is_ok_and(|v| v < 60) => minute = value,
            "BYDAY" => {
                for day in value.split(',') {
                    let n = ["SU", "MO", "TU", "WE", "TH", "FR", "SA"]
                        .iter()
                        .position(|&d| d == day)
                        .ok_or("Invalid BYDAY")?;
                    if !days.is_empty() {
                        days.push(',')
                    }
                    days.push_str(&n.to_string());
                }
            }
            _ => return Err("Unsupported RRULE field"),
        }
    }
    match freq {
        "DAILY" if days.is_empty() => Ok(format!("{minute} {hour} * * *")),
        "HOURLY" if days.is_empty() && !fields.contains("BYHOUR") => {
            Ok(format!("{minute} * * * *"))
        }
        "WEEKLY" if !days.is_empty() => Ok(format!("{minute} {hour} * * {days}")),
        _ => Err("Use HOURLY, DAILY, or WEEKLY with BYDAY"),
    }
}
#[cfg(test)]
#[test]
fn calendar_slots() {
    let mut r = Rule {
        zone: "Asia/Shanghai".into(),
        schedule: "RRULE:FREQ=WEEKLY;BYDAY=MO,FR;BYHOUR=9".into(),
        ..Default::default()
    };
    let first = r.next_after(0).unwrap().unwrap();
    assert_eq!(format_time(first, &r.zone), "1970-01-02 09:00");
    r.schedule = "0 9 * * 1-5".into();
    assert_eq!(
        format_time(r.next_after(first).unwrap().unwrap(), &r.zone),
        "1970-01-05 09:00"
    );
    r.schedule = "ONCE 1970-01-02 09:00".into();
    assert_eq!(r.next_after(first), Ok(None));
    r.schedule = "RRULE:FREQ=DAILY;INTERVAL=2".into();
    assert!(r.next_after(first).is_err());
}
