use std::cell::{Cell, RefCell};
use std::process::{Child, Command, Stdio};
use std::rc::Rc;
use std::time::Duration;

use picket_core::config::{self, Config};
use picket_core::db::{Check, Db, DnsReply, Test};
use picket_core::verdict::{self, Connection, DnsState, Summary, Verdict};
use picket_core::{Result, day_start, local, now};
use slint::{ModelRc, SharedString, Timer, TimerMode, VecModel};

slint::include_modules!();

const HOUR: i64 = 3600;
const DAY: i64 = 24 * HOUR;
const RANGES: [i64; 3] = [DAY, 7 * DAY, 30 * DAY];

/// Programs started from the window, collected when they finish.
#[derive(Default)]
struct Jobs {
    test: Option<Child>,
    export: Option<Child>,
    recorder: Option<Child>,
}

/// `Some(success)` once the program in `slot` has finished.
fn finished(slot: &mut Option<Child>) -> Option<bool> {
    let status = slot.as_mut()?.try_wait().ok()??;
    *slot = None;
    Some(status.success())
}

/// Shows one line under the tabs; parser errors span several.
fn say(ui: &Main, tone: Tone, text: impl AsRef<str>) {
    ui.set_message(text.as_ref().lines().next().unwrap_or_default().into());
    ui.set_message_tone(tone);
}

fn main() -> Result<()> {
    let ui = Main::new()?;
    slint::set_xdg_app_id("picket-window")?;
    let jobs = Rc::new(RefCell::new(Jobs::default()));

    let refresh = {
        let (ui, jobs, failed) = (ui.as_weak(), jobs.clone(), Rc::new(Cell::new(false)));
        move || {
            let Some(ui) = ui.upgrade() else { return };
            collect_jobs(&ui, &mut jobs.borrow_mut());
            match update(&ui) {
                Ok(()) if failed.replace(false) => say(&ui, Tone::Muted, ""),
                Ok(()) => {}
                Err(e) => {
                    failed.set(true);
                    say(&ui, Tone::Danger, capital(&e.to_string()));
                }
            }
        }
    };
    ui.on_refresh(refresh.clone());

    let on = |action: fn(&Main, &mut Jobs)| {
        let (ui, jobs) = (ui.as_weak(), jobs.clone());
        move || {
            if let Some(ui) = ui.upgrade() {
                action(&ui, &mut jobs.borrow_mut());
            }
        }
    };
    ui.on_run_test(on(|ui, jobs| match collector().arg("test").stdout(Stdio::null()).spawn() {
        Ok(child) => {
            jobs.test = Some(child);
            ui.set_testing(true);
            say(ui, Tone::Muted, "Testing takes about 10 seconds, or over a minute if the result is slow.");
        }
        Err(e) => say(ui, Tone::Danger, format!("Could not start the test: {e}")),
    }));
    ui.on_export(on(|ui, jobs| {
        if jobs.export.is_some() {
            return;
        }
        let dir = std::env::home_dir().unwrap_or_default().join("Downloads");
        match collector().args(["export", "--days", "30", "--dir"]).arg(dir).stdout(Stdio::null()).spawn() {
            Ok(child) => jobs.export = Some(child),
            Err(e) => say(ui, Tone::Danger, format!("Export failed: {e}")),
        }
    }));
    ui.on_toggle_recorder(on(|ui, jobs| {
        if jobs.recorder.is_some() {
            return;
        }
        let action = if ui.get_recording() { "stop" } else { "start" };
        match Command::new("systemctl").args(["--user", action, "picket.service"]).spawn() {
            Ok(child) => {
                jobs.recorder = Some(child);
                ui.set_recorder_note(if action == "stop" { "Stopping" } else { "Starting" }.into());
            }
            Err(e) => say(ui, Tone::Danger, format!("Could not {action} the recorder: {e}")),
        }
    }));
    ui.on_save(on(|ui, _| match read_form(&ui.get_form()).and_then(|cfg| cfg.save()) {
        Ok(()) => {
            show_settings(ui);
            say(ui, Tone::Ok, "Settings saved. The recorder uses them from its next check.");
        }
        Err(e) => say(ui, Tone::Danger, format!("Not saved: {e}.")),
    }));
    ui.on_discard(on(|ui, _| show_settings(ui)));
    ui.on_minimize(on(|ui, _| ui.window().set_minimized(true)));
    ui.on_maximize(on(|ui, _| ui.window().set_maximized(!ui.window().is_maximized())));
    ui.on_quit(on(|ui, _| {
        let _ = ui.window().hide();
    }));

    show_settings(&ui);
    refresh();
    let timer = Timer::default();
    timer.start(TimerMode::Repeated, Duration::from_secs(5), refresh.clone());
    // Jobs finish between refreshes, so look for them more often while any is running.
    let quick = Timer::default();
    quick.start(TimerMode::Repeated, Duration::from_millis(500), move || {
        let busy = {
            let jobs = jobs.borrow();
            jobs.test.is_some() || jobs.export.is_some() || jobs.recorder.is_some()
        };
        if busy {
            refresh();
        }
    });
    ui.run()?;
    Ok(())
}

fn collect_jobs(ui: &Main, jobs: &mut Jobs) {
    match finished(&mut jobs.test) {
        Some(true) => say(ui, Tone::Ok, "Test finished."),
        Some(false) => say(ui, Tone::Warning, "The test could not run. Another one may be in progress."),
        None => {}
    }
    match finished(&mut jobs.export) {
        Some(true) => say(ui, Tone::Ok, "Saved picket-tests.csv and picket-checks.csv to Downloads."),
        Some(false) => say(ui, Tone::Danger, "Export failed."),
        None => {}
    }
    if finished(&mut jobs.recorder) == Some(false) {
        say(ui, Tone::Danger, "The recorder could not be started or stopped. Is picket.service installed?");
    }
    ui.set_testing(jobs.test.is_some());
    if jobs.recorder.is_none() {
        let active = Command::new("systemctl")
            .args(["--user", "--quiet", "is-active", "picket.service"])
            .status()
            .is_ok_and(|s| s.success());
        ui.set_recording(active);
        ui.set_recorder_note(if active { "Runs without this window" } else { "Starts again at the next login" }.into());
    }
}

/// The `picket` program installed beside this one, or the one on PATH.
fn collector() -> Command {
    let beside = std::env::current_exe().ok().map(|p| p.with_file_name("picket")).filter(|p| p.exists());
    Command::new(beside.unwrap_or_else(|| "picket".into()))
}

fn show_settings(ui: &Main) {
    let loaded = Config::load();
    // Offer working values when the file is damaged, ready to be saved over it.
    let damaged = loaded.is_err();
    let cfg = loaded.unwrap_or_default();
    ui.set_form(Settings {
        provider: cfg.provider.into(),
        plan: cfg.plan_mbps.to_string().into(),
        verified: cfg.plan_verified,
        slow: ((cfg.slow_fraction * 1000.0).round() / 10.0).to_string().into(),
        interval: cfg.test_interval_mins.to_string().into(),
        length: cfg.test_secs.to_string().into(),
        cap: (cfg.daily_cap_mb as f64 / 1000.0).to_string().into(),
        alerts: cfg.alerts,
    });
    ui.set_changed_form(damaged);
}

fn read_form(form: &Settings) -> Result<Config> {
    let number = |text: &str, name: &str| -> Result<f64> {
        text.trim().parse().map_err(|_| format!("{name} must be a number").into())
    };
    let whole = |text: &str, name: &str| -> Result<u64> {
        text.trim().parse().map_err(|_| format!("{name} must be a whole number").into())
    };
    let cap = number(&form.cap, "daily limit")?;
    if !(0.0..=10_000.0).contains(&cap) {
        return Err("daily limit must be between 0 and 10000 GB".into());
    }
    Ok(Config {
        provider: form.provider.trim().into(),
        plan_mbps: number(&form.plan, "plan speed")?,
        plan_verified: form.verified,
        slow_fraction: number(&form.slow, "the slow limit")? / 100.0,
        test_interval_mins: whole(&form.interval, "the test interval")?,
        test_secs: whole(&form.length, "test length")?,
        daily_cap_mb: (cap * 1000.0).round() as u64,
        alerts: form.alerts,
        // Settings without a field here keep their values. A damaged file has none to keep,
        // which the message on screen says before anything is saved over it.
        ..Config::load().unwrap_or_default()
    })
}

fn update(ui: &Main) -> Result<()> {
    // Said first because only one line is shown.
    let cfg = Config::load().map_err(|e| {
        format!("Settings are damaged. Saving replaces them and keeps the old file as config.toml.bak. {e}")
    })?;
    let path = config::data_dir()?.join("picket.db");
    if !path.exists() {
        ui.set_summary("Nothing recorded yet. Turn on the recorder to begin.".into());
        return Ok(());
    }
    let db = Db::open_read_only(&path)?;
    let now = now();
    show_checks(ui, &cfg, &db.checks(now - 7 * DAY)?, now);
    let tests = db.tests(now - RANGES[2])?;
    show_tests(ui, &cfg, &tests, now);

    let automatic = db.bytes_since(day_start(now), false)?;
    let gb = |bytes: u64| bytes as f64 / 1e9;
    ui.set_data_today(format!("{:.2} GB", gb(db.bytes_since(day_start(now), true)?)).into());
    let due = tests.last().map_or(now, |t| t.ts + cfg.test_interval_mins as i64 * 60);
    ui.set_next_test(
        if !ui.get_recording() {
            "Recorder stopped".into()
        } else if automatic >= cfg.daily_cap_mb * 1_000_000 {
            "Daily limit reached".into()
        } else if due <= now {
            "Due now".into()
        } else {
            local(due).strftime("%H:%M").to_string().into()
        },
    );
    Ok(())
}

fn reading(value: impl ToString, word: impl ToString, tone: Tone, fraction: f64) -> Reading {
    Reading {
        value: value.to_string().into(),
        word: word.to_string().into(),
        tone,
        fraction: fraction as f32,
    }
}

fn millis(v: Option<f64>) -> SharedString {
    match v {
        None => "No reply".into(),
        Some(..1.0) => "Under 1 ms".into(),
        Some(v) => format!("{v:.0} ms").into(),
    }
}

fn dns_reply(reply: DnsReply) -> SharedString {
    match reply {
        DnsReply::NotMeasured => "—".into(),
        DnsReply::Answered(ms) => millis(Some(ms)),
        DnsReply::Failed => "Failed".into(),
        DnsReply::TimedOut => "No reply".into(),
        DnsReply::NotSent => "Not sent".into(),
    }
}

/// The quicker of the two internet replies.
fn fastest(c: &Check) -> Option<f64> {
    [c.inet_a_ms, c.inet_b_ms].into_iter().flatten().reduce(f64::min)
}

fn duration(secs: i64) -> String {
    match secs {
        ..60 => "Under 1 min".into(),
        60..HOUR => format!("{} min", secs / 60),
        _ => format!("{} h {} min", secs / HOUR, secs % HOUR / 60),
    }
}

fn show_checks(ui: &Main, cfg: &Config, checks: &[Check], now: i64) {
    let max_gap = cfg.max_check_gap();
    let day = &checks[checks.partition_point(|c| c.ts < now - DAY)..];
    let online = day.iter().filter(|c| verdict::connection(c) == Connection::Online).count();
    let last = checks.last().filter(|c| now - c.ts <= max_gap);
    ui.set_online(if day.is_empty() {
        reading("—", "No data", Tone::Muted, 0.0)
    } else {
        let share = online as f64 / day.len() as f64;
        // Never round a day with faults up to 100.
        let percent = if online == day.len() { "100".into() } else { format!("{:.1}", (share * 1000.0).floor() / 10.0) };
        let word = match verdict::faults(day, max_gap).len() {
            0 => "No faults".into(),
            1 => "1 fault".into(),
            n => format!("{n} faults"),
        };
        // Coloured as a warning only while the fault lasts; past ones are just counted.
        let tone = if last.is_some_and(|c| verdict::connection(c) != Connection::Online) {
            Tone::Warning
        } else if online == day.len() {
            Tone::Ok
        } else {
            Tone::Plain
        };
        reading(percent, word, tone, share)
    });
    ui.set_alert(if last.is_some() { "" } else { "Readings are out of date" }.into());
    ui.set_last_check(checks.last().map_or("Never".into(), |c| {
        let ago = now - c.ts;
        if ago < 60 { format!("{ago} s ago").into() } else { format!("{} ago", duration(ago)).into() }
    }));
    let faults = verdict::faults(checks, max_gap);
    let rows: Vec<FaultRow> = faults
        .iter()
        .rev()
        .take(20)
        .map(|f| FaultRow {
            when: local(f.from).strftime("%b %d %H:%M").to_string().into(),
            length: duration(f.to - f.from).into(),
            kind: capital(&f.kind.to_string()),
            tone: if f.kind == Connection::LocalFault { Tone::Warning } else { Tone::Danger },
        })
        .collect();
    ui.set_faults(ModelRc::new(VecModel::from(rows)));

    let Some(c) = last else {
        ui.set_response(reading("—", "No data", Tone::Muted, 0.0));
        for set in [
            Main::set_internet_a,
            Main::set_internet_b,
            Main::set_router,
            Main::set_dns,
            Main::set_dns_router,
            Main::set_dns_public,
            Main::set_link,
            Main::set_signal,
        ] {
            set(ui, "—".into());
        }
        ui.set_dns_warning("".into());
        ui.set_network("".into());
        ui.set_signal_tone(Tone::Muted);
        draw_response(ui, checks, now, max_gap);
        return;
    };
    let state = verdict::connection(c);
    // A time taken during a speed test is not a normal ping; show the latest one that is.
    let best = fastest(c).and_then(|_| {
        let normal = checks.iter().rev().find(|c| c.during_test != Some(true))?;
        fastest(normal).filter(|_| now - normal.ts <= max_gap)
    });
    let tone = match state {
        Connection::Online => Tone::Ok,
        Connection::LocalFault => Tone::Warning,
        _ => Tone::Danger,
    };
    ui.set_response(reading(
        best.map_or("—".into(), |ms| format!("{ms:.0}")),
        // Short enough for a half-width window; the Connection page has the full wording.
        match state {
            Connection::Online => "Online",
            Connection::Outage => "Outage",
            Connection::DnsFault => "DNS fault",
            Connection::LocalFault => "No router",
        },
        tone,
        best.unwrap_or(0.0) / 200.0,
    ));
    ui.set_internet_a(millis(c.inet_a_ms));
    ui.set_internet_b(millis(c.inet_b_ms));
    ui.set_router(millis(c.gateway_ms));
    ui.set_dns(millis(c.dns_ms));
    ui.set_dns_router(dns_reply(c.dns_router));
    ui.set_dns_public(dns_reply(c.dns_public));
    let recent = &checks[checks.partition_point(|c| c.ts < now - HOUR)..];
    ui.set_dns_warning(
        match verdict::dns_state(recent) {
            DnsState::RouterPathFailing => {
                "Asking through the router fails while a public server answers. The cause may be the router or what lies beyond it."
            }
            DnsState::Failing => "Neither the router nor Google answers, although the internet is reachable.",
            DnsState::NotMeasured | DnsState::Working | DnsState::Unclear => "",
        }
        .into(),
    );
    ui.set_link(c.link.label().into());
    ui.set_network(c.link.ssid.as_deref().unwrap_or_default().into());
    let (signal, tone) = match c.link.signal_dbm {
        None => ("—".into(), Tone::Muted),
        Some(dbm) if dbm < verdict::WEAK_SIGNAL_DBM => (format!("{dbm} dBm, weak"), Tone::Warning),
        Some(dbm) if dbm < -65 => (format!("{dbm} dBm, fair"), Tone::Plain),
        Some(dbm) => (format!("{dbm} dBm, good"), Tone::Ok),
    };
    ui.set_signal(signal.into());
    ui.set_signal_tone(tone);
    draw_response(ui, checks, now, max_gap);
}

fn capital(text: &str) -> SharedString {
    let mut chars = text.chars();
    chars.next().map_or_else(String::new, |c| c.to_uppercase().chain(chars).collect()).into()
}

fn draw_response(ui: &Main, checks: &[Check], now: i64, max_gap: i64) {
    let hour = &checks[checks.partition_point(|c| c.ts < now - HOUR)..];
    // Left out entirely, not as missing values, so the line passes over them.
    let normal = || hour.iter().filter(|c| c.during_test != Some(true));
    let internet: Vec<_> = normal().map(|c| (c.ts, fastest(c))).collect();
    let router: Vec<_> = normal().map(|c| (c.ts, c.gateway_ms)).collect();
    let top = internet.iter().chain(&router).filter_map(|p| p.1).fold(50.0, f64::max).min(300.0);
    let plot = Plot {
        start: now - HOUR,
        span: HOUR,
        top,
        width: ui.get_response_width().into(),
        height: ui.get_response_height().into(),
        max_gap,
    };
    let (line, area) = plot.draw(&internet);
    ui.set_response_empty(if hour.is_empty() { "No checks in the last hour" } else { "No replies in the last hour" }.into());
    ui.set_response_line(line);
    ui.set_response_area(area);
    ui.set_router_line(plot.draw(&router).0);
    ui.set_response_scale(format!("0 to {top:.0} ms").into());
}

fn show_tests(ui: &Main, cfg: &Config, tests: &[Test], now: i64) {
    let judged = verdict::judge(cfg, tests);
    let tone = |v: &Verdict| match v {
        Verdict::Normal => Tone::Ok,
        Verdict::Slow => Tone::Danger,
        Verdict::Inconclusive(_) => Tone::Warning,
    };
    let limit = tests.last().and_then(|t| verdict::expected_mbps(cfg, t)).map(|e| e * cfg.slow_fraction);
    ui.set_speed(match tests.last().zip(judged.last()) {
        None => reading("—", "No tests yet", Tone::Muted, 0.0),
        Some((t, _)) if t.error.is_some() => reading("—", "Test failed", Tone::Warning, 0.0),
        Some((t, v)) => {
            let word = match v {
                Verdict::Normal => "Normal",
                Verdict::Slow => "Slow",
                Verdict::Inconclusive(_) => "Inconclusive",
            };
            let expected = verdict::expected_mbps(cfg, t).unwrap_or(cfg.plan_mbps);
            reading(format!("{:.1}", t.mbps()), word, tone(v), t.mbps() / expected)
        }
    });

    let summary = verdict::summarize(&verdict::episodes(cfg, tests));
    ui.set_summary_tone(match summary {
        Summary::NotEnoughData { .. } => Tone::Muted,
        Summary::Normal => Tone::Ok,
        Summary::OccasionallySlow => Tone::Warning,
        Summary::MostlySlow | Summary::SuspectedThrottling { .. } => Tone::Danger,
    });
    ui.set_summary(format!("{}: {summary}.", cfg.provider).into());

    let span = RANGES[ui.get_range().clamp(0, 2) as usize];
    let first = tests.partition_point(|t| t.ts < now - span);
    let shown = &tests[first..];
    let points: Vec<_> = shown.iter().map(|t| (t.ts, t.error.is_none().then(|| t.mbps()))).collect();
    let top = points.iter().filter_map(|p| p.1).chain(limit).fold(10.0, f64::max) * 1.1;
    let plot = Plot {
        start: now - span,
        span,
        top,
        width: ui.get_graph_width().into(),
        height: ui.get_graph_height().into(),
        // Earlier tests may have been recorded at a longer interval than the current one.
        max_gap: 3 * HOUR.max(cfg.test_interval_mins as i64 * 60),
    };
    let (line, area) = plot.draw(&points);
    ui.set_speed_empty(if shown.is_empty() { "No speed tests in this period" } else { "Every test in this period failed" }.into());
    ui.set_speed_line(line);
    ui.set_speed_area(area);
    ui.set_speed_limit(limit.map_or(0.0, |l| (1.0 - l / top) as f32));
    ui.set_speed_scale(match limit {
        _ if points.iter().all(|p| p.1.is_none()) => "".into(),
        Some(l) => format!("0 to {top:.0} Mbps, slow below {l:.0} on this link").into(),
        None => format!("0 to {top:.0} Mbps").into(),
    });

    let rows: Vec<TestRow> = shown
        .iter()
        .zip(&judged[first..])
        .rev()
        .map(|(t, v)| TestRow {
            time: local(t.ts).strftime("%b %d %H:%M").to_string().into(),
            speed: if t.error.is_some() { "Failed".into() } else { format!("{:.1} Mbps", t.mbps()).into() },
            server: capital(&t.endpoint),
            link: t.link.label().into(),
            verdict: capital(&v.to_string()),
            tone: tone(v),
        })
        .collect();
    ui.set_tests(ModelRc::new(VecModel::from(rows)));

    ui.set_link_rate(tests.last().and_then(|t| t.link.mbps).map_or("—".into(), |m| format!("{m:.0} Mbps").into()));
    ui.set_upstream(tests.iter().rev().find_map(|t| t.upstream.as_deref()).unwrap_or("Not known yet").into());
    let broken = tests.iter().filter(|t| t.cuts > 0).count();
    ui.set_broken(format!("{broken} of {}", tests.len()).into());
    ui.set_broken_tone(if broken > 0 { Tone::Warning } else { Tone::Plain });
}

struct Plot {
    start: i64,
    span: i64,
    top: f64,
    width: f64,
    height: f64,
    /// Points further apart than this are not joined.
    max_gap: i64,
}

impl Plot {
    /// SVG paths for the line and for the area under it. A missing value breaks both, and
    /// values above `top` are drawn at the top.
    fn draw(&self, points: &[(i64, Option<f64>)]) -> (SharedString, SharedString) {
        let (mut line, mut area) = (String::new(), String::new());
        let mut run: Vec<(f64, f64)> = Vec::new();
        let mut last = i64::MIN;
        let mut finish = |run: &mut Vec<(f64, f64)>| {
            let Some(&first) = run.first() else { return };
            // A lone point still needs to be visible.
            if run.len() == 1 {
                run.insert(0, (first.0 - 3.0, first.1));
            }
            let joined: Vec<String> = run.iter().map(|(x, y)| format!("{x:.1} {y:.1}")).collect();
            let joined = joined.join(" L ");
            let (left, right) = (run[0].0, run[run.len() - 1].0);
            line += &format!("M {joined} ");
            area += &format!("M {left:.1} {h:.1} L {joined} L {right:.1} {h:.1} Z ", h = self.height);
            run.clear();
        };
        for &(ts, value) in points {
            if value.is_none() || ts.saturating_sub(last) > self.max_gap {
                finish(&mut run);
            }
            if let Some(value) = value {
                let x = (ts - self.start) as f64 * self.width / self.span as f64;
                let y = self.height - 1.0 - (value / self.top).min(1.0) * (self.height - 2.0);
                run.push((x, y));
                last = ts;
            }
        }
        finish(&mut run);
        (line.into(), area.into())
    }
}
