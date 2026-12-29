//! Decides when a desktop notification is worth sending. Nothing here talks to the desktop.

use crate::db::Check;
use crate::verdict::{connection, Connection};

const DOWN_CHECKS: u32 = 3;
const DOWN_SPAN: i64 = 60;
const UP_CHECKS: u32 = 2;
const QUIET: i64 = 15 * 60;
const SLOW_EVERY: i64 = 6 * 3600;

#[derive(Debug, Clone, PartialEq)]
pub enum Alert {
    /// Down since `since`, first noticed as `kind`.
    Down { since: i64, kind: Connection },
    Recovered { since: i64, until: i64 },
    /// Went down again soon after a recovery.
    Unstable,
    /// Both servers were slow.
    Slow { first_mbps: f64, second_mbps: f64 },
}

impl Alert {
    /// Stable name stored as the detail of an `alert` event.
    pub fn name(&self) -> &'static str {
        match self {
            Self::Down { .. } => "down",
            Self::Recovered { .. } => "recovered",
            Self::Unstable => "unstable",
            Self::Slow { .. } => "slow",
        }
    }

    pub fn title(&self) -> String {
        match self {
            Self::Down { .. } => "Internet is down",
            Self::Recovered { .. } => "Internet is back",
            Self::Unstable => "Internet keeps dropping",
            Self::Slow { .. } => "Internet is slow",
        }
        .into()
    }

    pub fn body(&self) -> String {
        match self {
            Self::Down { kind: Connection::LocalFault, .. } => {
                "The router or Wi-Fi is not answering.".into()
            }
            Self::Down { .. } => "The router answers, but the internet does not.".into(),
            Self::Recovered { since, until } => {
                format!("It was down for {}.", duration(until - since))
            }
            Self::Unstable => "It went down again soon after coming back.".into(),
            Self::Slow { first_mbps, second_mbps } => format!(
                "It was slow on both servers: {first_mbps:.0} and {second_mbps:.0} Mbps."
            ),
        }
    }
}

/// Follows the checks and reports each incident once.
#[derive(Debug, Default)]
pub struct Tracker {
    /// Consecutive checks that disagree with the current state: how many, and the first's time.
    run: u32,
    run_from: i64,
    /// The confirmed incident still going on.
    incident: Option<Incident>,
    /// Until when a new incident counts as the connection still being unstable.
    quiet_until: Option<i64>,
    unstable_sent: bool,
}

#[derive(Debug)]
struct Incident {
    since: i64,
    announced: bool,
}

impl Incident {
    /// An incident kept quiet for being one of many still matters once it lasts.
    fn announce_late(&mut self, now: i64, kind: Connection) -> Option<Alert> {
        if self.announced || now - self.since < QUIET {
            return None;
        }
        self.announced = true;
        Some(Alert::Down { since: self.since, kind })
    }
}

impl Tracker {
    pub fn step(&mut self, check: &Check) -> Option<Alert> {
        if check.during_test == Some(true) {
            return None;
        }
        let kind = connection(check);
        let down = matches!(kind, Connection::Outage | Connection::LocalFault);
        // A DNS fault alone is not an outage, but names must work again before one is over.
        let steady = match &self.incident {
            Some(_) => kind != Connection::Online,
            None => !down,
        };
        if steady {
            self.run = 0;
            return self.incident.as_mut().and_then(|i| i.announce_late(check.ts, kind));
        }
        if self.run == 0 {
            self.run_from = check.ts;
        }
        self.run = self.run.saturating_add(1);
        if self.incident.is_none() {
            self.confirm_down(check.ts, kind)
        } else {
            self.confirm_up()
        }
    }

    fn confirm_down(&mut self, now: i64, kind: Connection) -> Option<Alert> {
        let since = self.run_from;
        if self.run < DOWN_CHECKS || now - since < DOWN_SPAN {
            return None;
        }
        self.run = 0;
        // The lower bound keeps a clock that moved back from silencing alerts for good.
        let quiet = self.quiet_until.is_some_and(|until| (1..=QUIET).contains(&(until - since)));
        self.incident = Some(Incident { since, announced: !quiet });
        if !quiet {
            self.unstable_sent = false;
            Some(Alert::Down { since, kind })
        } else if !self.unstable_sent {
            self.unstable_sent = true;
            Some(Alert::Unstable)
        } else {
            None
        }
    }

    fn confirm_up(&mut self) -> Option<Alert> {
        if self.run < UP_CHECKS {
            return None;
        }
        self.run = 0;
        let incident = self.incident.take()?;
        let until = self.run_from;
        self.quiet_until = Some(until + QUIET);
        incident.announced.then_some(Alert::Recovered { since: incident.since, until })
    }

    /// Takes back the last alert because it was not shown, so no recovery is announced for it.
    pub fn not_shown(&mut self) {
        self.unstable_sent = false;
        if let Some(incident) = &mut self.incident {
            incident.announced = false;
        }
    }

    /// Forgets the current incident, after sleep or a restart.
    pub fn reset(&mut self) {
        self.run = 0;
        self.incident = None;
    }
}

fn duration(seconds: i64) -> String {
    let minutes = (seconds + 30) / 60;
    let plural = |n: i64| if n == 1 { "" } else { "s" };
    match (minutes / 60, minutes % 60) {
        (0, 0) => "less than a minute".into(),
        (0, m) => format!("{m} minute{}", plural(m)),
        (h, 0) => format!("{h} hour{}", plural(h)),
        (h, m) => format!("{h} hour{} {m} minute{}", plural(h), plural(m)),
    }
}

/// Whether a confirmed slowdown may be announced again.
pub fn slow_alert_due(last: Option<i64>, now: i64) -> bool {
    last.is_none_or(|last| last > now || now - last >= SLOW_EVERY)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn check(ts: i64, state: char) -> Check {
        let ok = Some(5.0);
        let c = Check { ts, gateway_ms: ok, ..Check::default() };
        match state {
            'u' => Check { inet_a_ms: ok, dns_ms: ok, ..c },
            'o' => c,
            'd' => Check { inet_a_ms: ok, ..c },
            _ => Check { gateway_ms: None, ..c },
        }
    }

    /// One check every 30 seconds from `from`.
    fn feed(t: &mut Tracker, from: i64, states: &str) -> Vec<Alert> {
        states
            .chars()
            .enumerate()
            .filter_map(|(i, s)| t.step(&check(from + i as i64 * 30, s)))
            .collect()
    }

    #[test]
    fn one_bad_check_and_short_bursts_stay_quiet() {
        assert_eq!(feed(&mut Tracker::default(), 0, "uuouuooulu"), []);
        let mut t = Tracker::default();
        for ts in [0, 10, 59] {
            assert_eq!(t.step(&check(ts, 'o')), None);
        }
        assert!(t.step(&check(60, 'o')).is_some());
    }

    #[test]
    fn a_long_outage_after_short_drops_is_still_announced() {
        let mut t = Tracker::default();
        feed(&mut t, 0, "oooouuoooouu");
        let long = feed(&mut t, 360, &("o".repeat(60) + "uu"));
        assert!(matches!(long[..], [Alert::Down { since: 360, .. }, Alert::Recovered { since: 360, .. }]), "{long:?}");
    }

    #[test]
    fn an_outage_is_not_over_while_names_fail() {
        let sent = feed(&mut Tracker::default(), 0, "ooooddddduu");
        assert!(matches!(sent[..], [Alert::Down { .. }, Alert::Recovered { until: 270, .. }]), "{sent:?}");
        assert_eq!(feed(&mut Tracker::default(), 0, "dddddddd"), []);
    }

    #[test]
    fn no_recovery_is_announced_for_an_alert_that_was_not_shown() {
        let mut t = Tracker::default();
        assert_eq!(feed(&mut t, 0, "ooo").len(), 1);
        t.not_shown();
        assert_eq!(feed(&mut t, 90, "ouu"), []);
    }

    #[test]
    fn an_outage_is_reported_once_and_its_end_once() {
        let states = format!("{}{}", "o".repeat(10), "u".repeat(10));
        assert_eq!(
            feed(&mut Tracker::default(), 0, &states),
            [
                Alert::Down { since: 0, kind: Connection::Outage },
                Alert::Recovered { since: 0, until: 300 },
            ]
        );
    }

    #[test]
    fn a_change_of_kind_is_the_same_incident() {
        assert_eq!(
            feed(&mut Tracker::default(), 0, "lllooouolluu"),
            [
                Alert::Down { since: 0, kind: Connection::LocalFault },
                Alert::Recovered { since: 0, until: 300 },
            ]
        );
    }

    #[test]
    fn flapping_for_an_hour_is_announced_once() {
        let mut t = Tracker::default();
        let alerts = feed(&mut t, 0, &"oooouuuu".repeat(15));
        let names: Vec<_> = alerts.iter().map(Alert::name).collect();
        assert_eq!(names, ["down", "recovered", "unstable"]);
        // A quarter of an hour of calm makes the next outage news again.
        assert_eq!(feed(&mut t, 3600, &"u".repeat(31)), []);
        assert_eq!(feed(&mut t, 4600, "ooo"), [Alert::Down { since: 4600, kind: Connection::Outage }]);
    }

    #[test]
    fn reset_forgets_the_incident() {
        let mut t = Tracker::default();
        assert_eq!(feed(&mut t, 0, "ooo").len(), 1);
        t.reset();
        assert_eq!(feed(&mut t, 1000, "uuoo"), []);
        assert_eq!(feed(&mut t, 1120, "o"), [Alert::Down { since: 1060, kind: Connection::Outage }]);
    }

    #[test]
    fn checks_during_a_test_are_ignored() {
        let mut t = Tracker::default();
        assert_eq!(feed(&mut t, 0, "oo"), []);
        for (ts, s) in [(60, 'u'), (70, 'u'), (80, 'o')] {
            assert_eq!(t.step(&Check { during_test: Some(true), ..check(ts, s) }), None);
        }
        assert_eq!(feed(&mut t, 90, "o"), [Alert::Down { since: 0, kind: Connection::Outage }]);
    }

    #[test]
    fn slow_alerts_are_spaced_out() {
        assert!(slow_alert_due(None, 100_000));
        assert!(!slow_alert_due(Some(100_000 - SLOW_EVERY + 1), 100_000));
        assert!(slow_alert_due(Some(100_000 - SLOW_EVERY), 100_000));
        assert!(slow_alert_due(Some(100_001), 100_000));
    }
}
