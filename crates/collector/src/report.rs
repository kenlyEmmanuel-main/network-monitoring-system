use std::collections::BTreeMap;
use std::path::Path;

use picket_core::config::Config;
use picket_core::db::{Db, DnsReply, Test};
use picket_core::verdict::{self, Connection, DnsState, Verdict};
use picket_core::{Result, day_start, local, now};

fn since(days: u32) -> i64 {
    now() - i64::from(days) * 86_400
}

fn stamp(ts: i64) -> String {
    local(ts).strftime("%Y-%m-%d %H:%M:%S").to_string()
}

pub fn test_line(t: &Test, v: &Verdict) -> String {
    let speed = if t.error.is_some() { "failed".into() } else { format!("{:.1} Mbps", t.mbps()) };
    format!("{}  {speed:>11}  {:<10}  {:<7}  {v}", stamp(t.ts), t.endpoint, t.link.label())
}

pub fn status(db: &Db, cfg: &Config) -> Result<()> {
    let verified = if cfg.plan_verified { "" } else { ", unverified" };
    println!("Provider:    {} ({} Mbps plan{verified})", cfg.provider, cfg.plan_mbps);
    match db.last_check()? {
        Some(c) => println!(
            "Connection:  {} ({} s ago, {})",
            verdict::connection(&c),
            now() - c.ts,
            c.link.ssid.as_deref().map_or(c.link.label().into(), |s| format!("{s}, {}", c.link.label()))
        ),
        None => println!("Connection:  nothing recorded yet"),
    }
    let recent = db.checks(now() - 10 * cfg.check_interval_secs as i64)?;
    println!(
        "DNS:         {}",
        match verdict::dns_state(&recent) {
            DnsState::NotMeasured => "not measured",
            DnsState::Working => "working",
            DnsState::RouterPathFailing => "asking through the router fails, a public server answers",
            DnsState::Failing => "failing both through the router and with a public server",
            DnsState::Unclear => "unclear",
        }
    );
    println!("Test data:   {} MB today", db.bytes_since(day_start(now()), true)? / 1_000_000);
    let tests = db.tests(since(30))?;
    if let Some(t) = tests.last()
        && let Some(expected) = verdict::expected_mbps(cfg, t)
    {
        println!("Slow means:  below {:.0} Mbps on this link", expected * cfg.slow_fraction);
    }
    println!("Last 30 days: {}", verdict::summarize(&verdict::episodes(cfg, &tests)));
    if !tests.is_empty() {
        println!("\nLatest tests");
    }
    for (t, v) in tests.iter().zip(verdict::judge(cfg, &tests)).rev().take(5) {
        println!("  {}", test_line(t, &v));
    }
    Ok(())
}

pub fn report(db: &Db, cfg: &Config, days: u32) -> Result<()> {
    let tests = db.tests(since(days))?;
    let episodes = verdict::episodes(cfg, &tests);
    let count = |f: fn(&Verdict) -> bool| episodes.iter().filter(|e| f(&e.verdict)).count();
    println!("{} - last {days} days, judged against {} Mbps", cfg.provider, cfg.plan_mbps);
    println!("Result:        {}", verdict::summarize(&episodes));
    println!(
        "Tests:         {} normal, {} slow, {} inconclusive",
        count(|v| *v == Verdict::Normal),
        count(|v| *v == Verdict::Slow),
        count(|v| matches!(v, Verdict::Inconclusive(_)))
    );

    let broken = tests.iter().filter(|t| t.cuts > 0).count();
    println!("Broken:        connections were cut off in {broken} of {} downloads", tests.len());

    let mut states = BTreeMap::new();
    let checks = db.checks(since(days))?;
    for c in &checks {
        *states.entry(verdict::connection(c).to_string()).or_insert(0usize) += 1;
    }
    let online = states.get(&Connection::Online.to_string()).copied().unwrap_or(0);
    if !checks.is_empty() {
        println!("Online:        {:.2}% of {} checks", online as f64 * 100.0 / checks.len() as f64, checks.len());
    }
    for (state, n) in states.iter().filter(|(s, _)| **s != Connection::Online.to_string()) {
        println!("  {state}: {n} checks");
    }

    let measured = || tests.iter().filter(|t| t.error.is_none());
    averages("By hour", measured().map(|t| (format!("{:02}:00", local(t.ts).hour()), t.mbps())));
    averages(
        "By connection",
        measured().map(|t| (t.link.ssid.as_ref().map_or(t.link.label().into(), |s| format!("{s} ({})", t.link.label())), t.mbps())),
    );
    averages(
        "By upstream network (Cloudflare tests)",
        measured().filter_map(|t| Some((t.upstream.clone()?, t.mbps()))),
    );
    Ok(())
}

fn averages(title: &str, rows: impl Iterator<Item = (String, f64)>) {
    let mut groups: BTreeMap<String, (f64, u32)> = BTreeMap::new();
    for (key, mbps) in rows {
        let group = groups.entry(key).or_default();
        group.0 += mbps;
        group.1 += 1;
    }
    if groups.is_empty() {
        return;
    }
    println!("\n{title}");
    for (key, (sum, n)) in groups {
        println!("  {key}  {:.1} Mbps average over {n} tests", sum / f64::from(n));
    }
}

fn cell<T: ToString>(v: Option<T>) -> String {
    v.map_or_else(String::new, |v| v.to_string())
}

/// The state and time columns of a direct DNS question, worded as in the database.
fn dns_cells(reply: DnsReply) -> [String; 2] {
    let (state, ms) = match reply {
        DnsReply::NotMeasured => ("", None),
        DnsReply::Answered(ms) => ("answered", Some(ms)),
        DnsReply::Failed => ("failed", None),
        DnsReply::TimedOut => ("timed out", None),
        DnsReply::NotSent => ("not sent", None),
    };
    [state.into(), cell(ms)]
}

pub fn export(db: &Db, cfg: &Config, days: u32, dir: &Path) -> Result<()> {
    std::fs::create_dir_all(dir)?;
    let path = dir.join("picket-tests.csv");
    let mut out = csv::Writer::from_path(&path)?;
    out.write_record([
        "id", "time", "origin", "repeats_test", "server", "mbps", "total_bytes", "window_bytes", "window_ms",
        "other_bytes", "broken_connections", "error", "link", "wifi_name", "wifi_mhz", "signal_dbm", "link_mbps", "upstream", "plan_mbps", "verdict",
    ])?;
    let tests = db.tests(since(days))?;
    for (t, v) in tests.iter().zip(verdict::judge(cfg, &tests)) {
        out.write_record([
            t.id.to_string(),
            local(t.ts).strftime("%Y-%m-%dT%H:%M:%S%:z").to_string(),
            t.origin.clone(),
            cell(t.confirms),
            t.endpoint.clone(),
            if t.error.is_some() { String::new() } else { format!("{:.2}", t.mbps()) },
            t.total_bytes.to_string(),
            t.window_bytes.to_string(),
            t.window_ms.to_string(),
            t.other_bytes.to_string(),
            t.cuts.to_string(),
            cell(t.error.as_ref()),
            t.link.kind.clone(),
            cell(t.link.ssid.as_ref()),
            cell(t.link.freq_mhz),
            cell(t.link.signal_dbm),
            cell(t.link.mbps),
            cell(t.upstream.as_ref()),
            cfg.plan_mbps.to_string(),
            v.to_string(),
        ])?;
    }
    out.flush()?;
    println!("{}", path.display());

    let path = dir.join("picket-checks.csv");
    let mut out = csv::Writer::from_path(&path)?;
    out.write_record([
        "time", "state", "router_ms", "internet_a_ms", "internet_b_ms", "dns_ms", "link", "wifi_name", "wifi_mhz", "signal_dbm", "link_mbps",
        "dns_router", "dns_router_ms", "dns_public", "dns_public_ms", "during_test", "on_ac",
    ])?;
    for c in db.checks(since(days))? {
        let [router, router_ms] = dns_cells(c.dns_router);
        let [public, public_ms] = dns_cells(c.dns_public);
        out.write_record([
            local(c.ts).strftime("%Y-%m-%dT%H:%M:%S%:z").to_string(),
            verdict::connection(&c).to_string(),
            cell(c.gateway_ms),
            cell(c.inet_a_ms),
            cell(c.inet_b_ms),
            cell(c.dns_ms),
            c.link.kind.clone(),
            cell(c.link.ssid.as_ref()),
            cell(c.link.freq_mhz),
            cell(c.link.signal_dbm),
            cell(c.link.mbps),
            router,
            router_ms,
            public,
            public_ms,
            cell(c.during_test),
            cell(c.on_ac),
        ])?;
    }
    out.flush()?;
    println!("{}", path.display());
    Ok(())
}
