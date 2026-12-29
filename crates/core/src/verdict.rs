//! Verdicts derived from raw measurements. Nothing here is stored.

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use crate::config::Config;
use crate::db::{Check, DnsReply, Test};
use crate::local;

/// Below this signal the Wi-Fi link itself is suspect.
pub const WEAK_SIGNAL_DBM: i64 = -75;
/// Share of the negotiated Wi-Fi rate that real downloads can be expected to reach.
const WIFI_EFFICIENCY: f64 = 0.5;
const MIN_TESTS: usize = 24;
const MIN_DAYS: usize = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Connection {
    Online,
    /// The router answers but the internet does not.
    Outage,
    DnsFault,
    /// The router itself is unreachable, so the ISP cannot be judged.
    LocalFault,
}

impl fmt::Display for Connection {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str(match self {
            Self::Online => "online",
            Self::Outage => "internet outage",
            Self::DnsFault => "DNS fault",
            Self::LocalFault => "router or Wi-Fi fault",
        })
    }
}

pub fn connection(c: &Check) -> Connection {
    let internet = c.inet_a_ms.is_some() || c.inet_b_ms.is_some();
    match (internet, c.dns_ms.is_some(), c.gateway_ms.is_some()) {
        (true, true, _) => Connection::Online,
        (true, false, _) => Connection::DnsFault,
        (false, _, true) => Connection::Outage,
        (false, _, false) => Connection::LocalFault,
    }
}

/// What the direct DNS questions say. Never part of `connection`, so history stays comparable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DnsState {
    NotMeasured,
    Working,
    /// Asking through the router failed several times while a public server answered. The
    /// router passes questions on, so the cause may lie beyond it.
    RouterPathFailing,
    /// Neither way worked although the internet was reachable.
    Failing,
    /// Too few or mixed results.
    Unclear,
}

/// Judged from the most recent checks, oldest first.
pub fn dns_state(recent: &[Check]) -> DnsState {
    let measured = |r: DnsReply| !matches!(r, DnsReply::NotMeasured | DnsReply::NotSent);
    let answered = |r: DnsReply| matches!(r, DnsReply::Answered(_));
    let mut checks = recent
        .iter()
        .rev()
        .filter(|c| c.during_test != Some(true) && measured(c.dns_router) && measured(c.dns_public))
        .take(5)
        .peekable();
    let Some(newest) = checks.peek().copied() else {
        return DnsState::NotMeasured;
    };
    if answered(newest.dns_router) {
        return DnsState::Working;
    }
    let router_path = |c: &Check| !answered(c.dns_router) && answered(c.dns_public);
    let neither = |c: &Check| {
        !answered(c.dns_router)
            && !answered(c.dns_public)
            && (c.inet_a_ms.is_some() || c.inet_b_ms.is_some())
    };
    let (path_count, neither_count) = checks.fold((0, 0), |(p, n), c| {
        (p + u32::from(router_path(c)), n + u32::from(neither(c)))
    });
    if router_path(newest) && path_count >= 3 {
        DnsState::RouterPathFailing
    } else if neither(newest) && neither_count >= 3 {
        DnsState::Failing
    } else {
        DnsState::Unclear
    }
}

/// A stretch of consecutive failed checks of the same kind.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fault {
    pub kind: Connection,
    pub from: i64,
    /// The next check that differed, or the last failed one if recording stopped there.
    pub to: i64,
}

/// Faults in `checks`, oldest first. `max_gap` seconds without a check ends a fault, so time
/// that was not recorded is never counted as an outage.
pub fn faults(checks: &[Check], max_gap: i64) -> Vec<Fault> {
    let mut faults = Vec::new();
    let mut open: Option<Fault> = None;
    for c in checks {
        let kind = connection(c);
        if let Some(fault) = &mut open {
            let continuous = c.ts - fault.to <= max_gap;
            if continuous {
                fault.to = c.ts;
            }
            if !continuous || kind != fault.kind {
                faults.extend(open.take());
            }
        }
        if open.is_none() && kind != Connection::Online {
            open = Some(Fault { kind, from: c.ts, to: c.ts });
        }
    }
    faults.extend(open);
    faults
}

#[derive(Debug, Clone, PartialEq)]
pub enum Verdict {
    Normal,
    Slow,
    Inconclusive(&'static str),
}

impl fmt::Display for Verdict {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            Self::Normal => f.write_str("normal"),
            Self::Slow => f.write_str("slow"),
            Self::Inconclusive(why) => write!(f, "inconclusive: {why}"),
        }
    }
}

/// The speed this link should reach: the plan, or less when Wi-Fi cannot carry it.
/// `None` when the Wi-Fi rate is unknown.
pub fn expected_mbps(cfg: &Config, t: &Test) -> Option<f64> {
    if t.link.kind == "wifi" {
        t.link.mbps.map(|rate| cfg.plan_mbps.min(rate * WIFI_EFFICIENCY))
    } else {
        Some(t.link.mbps.map_or(cfg.plan_mbps, |rate| cfg.plan_mbps.min(rate * 0.9)))
    }
}

pub fn classify(cfg: &Config, t: &Test) -> Verdict {
    if t.error.is_some() || t.window_ms == 0 {
        return Verdict::Inconclusive("test failed");
    }
    // Interference only ever lowers a result, so a good speed needs no further checks.
    if t.mbps() >= cfg.plan_mbps * cfg.slow_fraction {
        return Verdict::Normal;
    }
    let Some(expected) = expected_mbps(cfg, t) else {
        return Verdict::Inconclusive("Wi-Fi speed unknown");
    };
    if t.mbps() >= expected * cfg.slow_fraction {
        return Verdict::Normal;
    }
    if t.cuts > 0 {
        return Verdict::Inconclusive("connections kept breaking");
    }
    if t.link.kind == "wifi" && t.link.signal_dbm.is_none_or(|s| s < WEAK_SIGNAL_DBM) {
        return Verdict::Inconclusive("weak Wi-Fi");
    }
    if t.other_bytes * 5 > t.total_bytes {
        return Verdict::Inconclusive("laptop was busy");
    }
    Verdict::Slow
}

/// One scheduled or manual test together with the repeats made on the other server.
#[derive(Debug, Clone)]
pub struct Episode {
    pub ts: i64,
    pub verdict: Verdict,
}

/// A verdict for every test, where a slow one only stands if its repeat agrees.
pub fn judge(cfg: &Config, tests: &[Test]) -> Vec<Verdict> {
    let repeats: BTreeMap<i64, &Test> =
        tests.iter().filter_map(|t| t.confirms.map(|id| (id, t))).collect();
    tests
        .iter()
        .map(|t| match classify(cfg, t) {
                Verdict::Slow if t.confirms.is_none() => match repeats.get(&t.id).map(|r| classify(cfg, r)) {
                    Some(Verdict::Slow) => Verdict::Slow,
                    Some(Verdict::Normal) => Verdict::Inconclusive("only one server was slow"),
                    Some(Verdict::Inconclusive(why)) => Verdict::Inconclusive(why),
                    None => Verdict::Inconclusive("not repeated"),
                },
                other => other,
        })
        .collect()
}

pub fn episodes(cfg: &Config, tests: &[Test]) -> Vec<Episode> {
    tests
        .iter()
        .zip(judge(cfg, tests))
        .filter(|(t, _)| t.confirms.is_none())
        .map(|(t, verdict)| Episode { ts: t.ts, verdict })
        .collect()
}

#[derive(Debug, Clone, PartialEq)]
pub enum Summary {
    NotEnoughData { usable: usize },
    Normal,
    OccasionallySlow,
    MostlySlow,
    /// Slow on several days at the same hours, and mostly fine otherwise.
    SuspectedThrottling { from_hour: i8, to_hour: i8, days: usize },
}

impl fmt::Display for Summary {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            Self::NotEnoughData { usable } => {
                write!(f, "not enough data yet ({usable} usable tests; needs {MIN_TESTS} over {MIN_DAYS} days)")
            }
            Self::Normal => f.write_str("normal"),
            Self::OccasionallySlow => f.write_str("occasionally slow, no clear pattern"),
            Self::MostlySlow => f.write_str("slow most of the time"),
            Self::SuspectedThrottling { from_hour, to_hour, days } => write!(
                f,
                "suspected throttling: slow around {from_hour:02}:00-{to_hour:02}:00 on {days} days (congestion can look the same)"
            ),
        }
    }
}

pub fn summarize(episodes: &[Episode]) -> Summary {
    let usable: Vec<_> = episodes
        .iter()
        .filter(|e| matches!(e.verdict, Verdict::Normal | Verdict::Slow))
        .map(|e| (e.ts, local(e.ts).hour(), e.verdict == Verdict::Slow))
        .collect();
    let days: BTreeSet<_> = usable.iter().map(|u| local(u.0).date()).collect();
    if usable.len() < MIN_TESTS || days.len() < MIN_DAYS {
        return Summary::NotEnoughData { usable: usable.len() };
    }
    let slow = usable.iter().filter(|u| u.2).count();
    if slow == 0 {
        return Summary::Normal;
    }
    if slow * 2 >= usable.len() {
        return Summary::MostlySlow;
    }
    // Try every daily window of 1 to 12 hours; keep the one that best separates slow from normal.
    let pattern = (0..24i8)
        .flat_map(|from| (1..=12i8).map(move |length| (from, length)))
        .filter_map(|(from, length)| {
            let (window, rest): (Vec<&(i64, i8, bool)>, Vec<&(i64, i8, bool)>) =
                usable.iter().partition(|u| (u.1 - from).rem_euclid(24) < length);
            let window_slow = window.iter().filter(|u| u.2).count();
            let rest_slow = slow - window_slow;
            // Counted from the window's start, so one night does not become two days.
            let slow_days = window
                .iter()
                .filter(|u| u.2)
                .map(|u| local(u.0 - i64::from(from) * 3600).date())
                .collect::<BTreeSet<_>>()
                .len();
            (slow_days >= MIN_DAYS && window_slow * 2 >= window.len() && rest_slow * 4 < rest.len())
                .then(|| (2 * window_slow as i64 - window.len() as i64, from, length, slow_days))
        })
        // Hours without tests score nothing, so prefer the shortest window that fits.
        .max_by_key(|p| (p.0, Reverse(p.2)));
    match pattern {
        Some((_, from, length, days)) => {
            Summary::SuspectedThrottling { from_hour: from, to_hour: (from + length) % 24, days }
        }
        None => Summary::OccasionallySlow,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::link::Link;

    fn test(mbps: f64, kind: &str, signal: Option<i64>, rate: f64) -> Test {
        Test {
            total_bytes: 10_000_000,
            window_bytes: (mbps * 125_000.0) as u64,
            window_ms: 1000,
            link: Link { kind: kind.into(), signal_dbm: signal, mbps: Some(rate), ..Link::default() },
            ..Test::default()
        }
    }

    #[test]
    fn wifi_is_judged_by_what_it_can_carry() {
        let cfg = Config::default();
        assert_eq!(classify(&cfg, &test(70.0, "wifi", Some(-62), 206.0)), Verdict::Normal);
        assert_eq!(classify(&cfg, &test(20.0, "wifi", Some(-62), 206.0)), Verdict::Slow);
        assert_eq!(classify(&cfg, &test(20.0, "wifi", Some(-80), 206.0)), Verdict::Inconclusive("weak Wi-Fi"));
        assert_eq!(classify(&cfg, &test(70.0, "cable", None, 1000.0)), Verdict::Slow);
    }

    #[test]
    fn faults_and_other_traffic_never_count_as_slow() {
        let cfg = Config::default();
        let failed = Test { error: Some("timeout".into()), ..test(0.0, "cable", None, 1000.0) };
        assert_eq!(classify(&cfg, &failed), Verdict::Inconclusive("test failed"));
        let cut = Test { cuts: 2, ..test(20.0, "cable", None, 1000.0) };
        assert_eq!(classify(&cfg, &cut), Verdict::Inconclusive("connections kept breaking"));
        let busy = Test { other_bytes: 5_000_000, ..test(20.0, "cable", None, 1000.0) };
        assert_eq!(classify(&cfg, &busy), Verdict::Inconclusive("laptop was busy"));
    }

    #[test]
    fn slow_needs_the_second_server_to_agree() {
        let cfg = Config::default();
        let first = Test { id: 1, ..test(20.0, "cable", None, 1000.0) };
        let verdict = |repeat: Option<f64>| {
            let mut tests = vec![first.clone()];
            tests.extend(repeat.map(|m| Test { id: 2, confirms: Some(1), ..test(m, "cable", None, 1000.0) }));
            episodes(&cfg, &tests).remove(0).verdict
        };
        assert_eq!(verdict(Some(20.0)), Verdict::Slow);
        assert_eq!(verdict(Some(250.0)), Verdict::Inconclusive("only one server was slow"));
        assert_eq!(verdict(None), Verdict::Inconclusive("not repeated"));
    }

    #[test]
    fn router_faults_are_not_outages() {
        let ok = Some(5.0);
        let c = Check { gateway_ms: ok, ..Check::default() };
        assert_eq!(connection(&c), Connection::Outage);
        assert_eq!(connection(&Check::default()), Connection::LocalFault);
        assert_eq!(connection(&Check { inet_b_ms: ok, dns_ms: ok, ..Check::default() }), Connection::Online);
    }

    #[test]
    fn dns_blames_the_router_path_only_after_repeated_failures() {
        use DnsReply::{Answered, Failed, NotMeasured, NotSent, TimedOut};
        let ok = Answered(5.0);
        let check = |dns_router, dns_public| Check {
            inet_a_ms: Some(5.0),
            dns_router,
            dns_public,
            ..Check::default()
        };
        let good = check(ok, ok);
        let path = check(TimedOut, ok);
        let both = check(Failed, TimedOut);
        let unmeasured = check(NotSent, NotMeasured);
        let busy = Check { during_test: Some(true), ..good.clone() };
        let offline = Check { inet_a_ms: None, ..both.clone() };
        let state = |c: &[&Check]| dns_state(&c.iter().map(|&c| c.clone()).collect::<Vec<_>>());

        assert_eq!(state(&[]), DnsState::NotMeasured);
        assert_eq!(state(&[&unmeasured, &busy]), DnsState::NotMeasured);
        assert_eq!(state(&[&path, &path, &path, &good]), DnsState::Working);
        assert_eq!(state(&[&path, &good, &path, &unmeasured, &path, &busy]), DnsState::RouterPathFailing);
        assert_eq!(state(&[&both, &both, &both]), DnsState::Failing);
        assert_eq!(state(&[&good, &path, &path]), DnsState::Unclear);
        assert_eq!(state(&[&offline, &offline, &offline]), DnsState::Unclear);
        // Older than the last five measured checks.
        assert_eq!(state(&[&path, &path, &good, &good, &good, &good, &path]), DnsState::Unclear);
    }

    #[test]
    fn faults_end_at_recovery_or_when_recording_stops() {
        let ok = Some(5.0);
        let online = |ts| Check { ts, gateway_ms: ok, inet_a_ms: ok, dns_ms: ok, ..Check::default() };
        let outage = |ts| Check { ts, gateway_ms: ok, ..Check::default() };
        let asleep_until = 10_000;
        let checks = [
            online(0),
            outage(30),
            outage(60),
            online(90),
            outage(120),
            outage(asleep_until),
            Check { ts: asleep_until + 30, ..Check::default() },
        ];
        let fault = |kind, from, to| Fault { kind, from, to };
        assert_eq!(
            faults(&checks, 150),
            [
                fault(Connection::Outage, 30, 90),
                fault(Connection::Outage, 120, 120),
                fault(Connection::Outage, asleep_until, asleep_until + 30),
                fault(Connection::LocalFault, asleep_until + 30, asleep_until + 30),
            ]
        );
    }

    /// Hourly episodes for `days` days, slow where `slow(day, hour)` says so.
    fn history(days: i64, slow: impl Fn(i64, i8) -> bool) -> Vec<Episode> {
        let start = crate::day_start(1_790_000_000);
        (0..days * 24)
            .map(|h| {
                let ts = start + h * 3600;
                let verdict = if slow(h / 24, local(ts).hour()) { Verdict::Slow } else { Verdict::Normal };
                Episode { ts, verdict }
            })
            .collect()
    }

    #[test]
    fn a_repeating_time_of_day_is_suspicious() {
        let evenings = history(4, |_, hour| (19..22).contains(&hour));
        assert_eq!(
            summarize(&evenings),
            Summary::SuspectedThrottling { from_hour: 19, to_hour: 22, days: 4 }
        );
        let suspected = |slow: fn(i64, i8) -> bool| match summarize(&history(5, slow)) {
            Summary::SuspectedThrottling { from_hour, to_hour, .. } => Some((from_hour, to_hour)),
            _ => None,
        };
        assert_eq!(suspected(|_, hour| (14..23).contains(&hour)), Some((14, 23)));
        assert_eq!(suspected(|_, hour| hour == 20), Some((20, 21)));
        // Hours when the laptop was off are not part of the pattern.
        let mut evenings = history(5, |_, hour| hour >= 20);
        evenings.retain(|e| local(e.ts).hour() >= 8);
        assert!(matches!(summarize(&evenings), Summary::SuspectedThrottling { from_hour: 20, to_hour: 0, .. }));
        // Two nights across midnight touch three dates but are still two nights.
        assert_eq!(suspected(|day, hour| (day < 2 && hour >= 22) || ((1..3).contains(&day) && hour < 2)), None);
        assert_eq!(summarize(&history(4, |day, _| day == 1)), Summary::OccasionallySlow);
        assert_eq!(summarize(&history(4, |_, _| true)), Summary::MostlySlow);
        assert_eq!(summarize(&history(4, |_, _| false)), Summary::Normal);
        assert!(matches!(summarize(&history(2, |_, _| true)), Summary::NotEnoughData { .. }));
    }
}
