use chrono::{Local, NaiveTime};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobKind {
    Scheduled,
    Reminder,
    Offline,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Job {
    pub id: i64,
    pub kind: JobKind,
    pub chat_mid: String,
    pub body: String,
    pub reference: Option<String>,
    pub due: i64,
    pub fired: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct ReplyRule {
    pub keyword: String,
    pub text: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuietHours {
    pub now: bool,
    pub period: Option<(NaiveTime, NaiveTime)>,
}
impl QuietHours {
    pub fn includes(&self, time: NaiveTime) -> bool {
        self.now
            || self.period.is_some_and(|(start, end)| {
                if start > end {
                    time >= start || time < end
                } else {
                    time >= start && time < end
                }
            })
    }
    pub fn active(&self) -> bool {
        self.includes(Local::now().time())
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Preferences {
    pub quiet: QuietHours,
    pub rules: BTreeMap<String, ReplyRule>,
}

#[derive(Debug, Clone, Default)]
pub struct Snapshot {
    pub jobs: Vec<Job>,
    pub prefs: Preferences,
}

#[derive(Debug, Clone)]
pub enum Change {
    Schedule {
        chat_mid: String,
        body: String,
        due: i64,
    },
    Remind {
        chat_mid: String,
        message_id: String,
        due: i64,
    },
    Remove(i64),
    Reply {
        chat_mid: String,
        rule: Option<ReplyRule>,
    },
    Quiet(QuietHours),
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn quiet_hours_include_start_exclude_end_and_wrap_midnight() {
        let t = |h| NaiveTime::from_hms_opt(h, 0, 0).unwrap();
        let mut quiet = QuietHours {
            now: false,
            period: Some((t(22), t(7))),
        };
        for h in [22, 23, 0, 6] {
            assert!(quiet.includes(t(h)));
        }
        for h in [7, 12, 21] {
            assert!(!quiet.includes(t(h)));
        }
        quiet.period = Some((t(9), t(17)));
        assert!(quiet.includes(t(9)) && !quiet.includes(t(17)));
        quiet.now = true;
        assert!(quiet.includes(t(18)));
    }
}
