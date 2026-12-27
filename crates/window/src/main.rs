use std::cell::RefCell;
use std::process::{Child, Command, Stdio};
use std::rc::Rc;
use std::time::Duration;

use nms_core::config::{self, Config};
use nms_core::db::{Db, Test};
use nms_core::verdict::{self, Connection, Verdict};
use nms_core::{Result, day_start, local, now};
use slint::{ModelRc, SharedString, Timer, TimerMode, VecModel};

slint::slint! {
    #[edition = "1.19"]
    import { Button, ComboBox, ListView, Palette } from "std-widgets.slint";

    export struct TestRow { time: string, speed: string, server: string, link: string, verdict: string, tone: int }

    component Tile inherits Rectangle {
        in property <string> label;
        in property <string> value;
        in property <color> tone: Palette.foreground;
        background: Palette.alternate-background;
        border-radius: 8px;
        VerticalLayout {
            padding: 12px;
            spacing: 4px;
            Text { text: root.label; color: Palette.foreground; opacity: 0.65; font-size: 12px; }
            Text { text: root.value; color: root.tone; font-size: 18px; font-weight: 600; overflow: elide; }
        }
    }

    export component Main inherits Window {
        title: "Network Monitor";
        preferred-width: 860px;
        preferred-height: 640px;
        min-width: 560px;
        min-height: 480px;
        background: Palette.background;

        in property <string> connection;
        in property <int> connection-tone;
        in property <string> speed;
        in property <string> usage;
        in property <string> summary;
        in property <string> note;
        in property <string> chart-top;
        in property <string> line;
        in property <float> limit;
        out property <length> plot-width: plot.width;
        out property <length> plot-height: plot.height;
        in property <bool> testing;
        in property <[TestRow]> tests;
        in-out property <int> range: 0;
        callback refresh();
        callback run-test();
        callback export();

        pure function tone(t: int) -> color {
            t == 1 ? #2e9e5b : t == 2 ? #d64545 : t == 3 ? #c98a14 : Palette.foreground
        }

        VerticalLayout {
            padding: 16px;
            spacing: 12px;
            HorizontalLayout {
                spacing: 12px;
                Tile { label: "Connection"; value: root.connection; tone: root.tone(root.connection-tone); }
                Tile { label: "Latest test"; value: root.speed; }
                Tile { label: "Test data today"; value: root.usage; }
            }
            Text { text: root.summary; color: Palette.foreground; font-size: 14px; wrap: word-wrap; }
            HorizontalLayout {
                spacing: 8px;
                ComboBox {
                    model: ["Last 24 hours", "Last 7 days", "Last 30 days"];
                    current-index <=> root.range;
                    selected => { root.refresh(); }
                }
                Rectangle { horizontal-stretch: 1; }
                Button { text: root.testing ? "Testing..." : "Test now"; enabled: !root.testing; clicked => { root.run-test(); } }
                Button { text: "Export CSV"; clicked => { root.export(); } }
            }
            plot := Rectangle {
                vertical-stretch: 1;
                min-height: 160px;
                changed width => { root.refresh(); }
                changed height => { root.refresh(); }
                background: Palette.alternate-background;
                border-radius: 8px;
                clip: true;
                Path {
                    width: 100%;
                    height: 100%;
                    viewbox-width: self.width / 1px;
                    viewbox-height: self.height / 1px;
                    commands: root.line;
                    stroke: #3b82d6;
                    stroke-width: 2px;
                }
                Rectangle { y: parent.height * root.limit; height: 1px; background: #d64545; visible: root.limit > 0; }
                Text { x: 8px; y: 6px; text: root.chart-top; color: Palette.foreground; opacity: 0.65; font-size: 12px; }
                Text { visible: root.line == ""; text: "No tests in this period"; color: Palette.foreground; opacity: 0.65; }
            }
            ListView {
                vertical-stretch: 1;
                min-height: 140px;
                for t in root.tests: HorizontalLayout {
                    height: 26px;
                    spacing: 12px;
                    Text { width: 130px; text: t.time; color: Palette.foreground; vertical-alignment: center; }
                    Text { width: 90px; text: t.speed; color: Palette.foreground; horizontal-alignment: right; vertical-alignment: center; }
                    Text { width: 80px; text: t.server; color: Palette.foreground; vertical-alignment: center; }
                    Text { width: 50px; text: t.link; color: Palette.foreground; vertical-alignment: center; }
                    Text { text: t.verdict; color: root.tone(t.tone); vertical-alignment: center; overflow: elide; }
                }
            }
            Text { text: root.note; color: Palette.foreground; opacity: 0.65; font-size: 12px; wrap: word-wrap; }
        }
    }
}

const RANGES: [i64; 3] = [86_400, 7 * 86_400, 30 * 86_400];

fn main() -> Result<()> {
    let ui = Main::new()?;
    let testing: Rc<RefCell<Option<Child>>> = Rc::default();
    let exporting: Rc<RefCell<Option<Child>>> = Rc::default();

    let refresh = {
        let ui = ui.as_weak();
        let testing = testing.clone();
        let exporting = exporting.clone();
        move || {
            let Some(ui) = ui.upgrade() else { return };
            let mut child = testing.borrow_mut();
            if let Some(Ok(Some(status))) = child.as_mut().map(Child::try_wait) {
                *child = None;
                ui.set_note(if status.success() { "Test finished." } else { "Test could not run; one may already be running." }.into());
            }
            ui.set_testing(child.is_some());
            let mut export = exporting.borrow_mut();
            if let Some(Ok(Some(status))) = export.as_mut().map(Child::try_wait) {
                *export = None;
                ui.set_note(if status.success() { "Saved nms-tests.csv and nms-checks.csv to Downloads." } else { "Export failed." }.into());
            }
            if let Err(e) = update(&ui) {
                ui.set_summary(e.to_string().into());
            }
        }
    };
    refresh();
    ui.on_refresh(refresh.clone());

    ui.on_run_test({
        let ui = ui.as_weak();
        move || {
            let Some(ui) = ui.upgrade() else { return };
            match collector().arg("test").stdout(Stdio::null()).spawn() {
                Ok(child) => {
                    *testing.borrow_mut() = Some(child);
                    ui.set_testing(true);
                    ui.set_note("Testing takes about 10 seconds, or over a minute if the result is slow.".into());
                }
                Err(e) => ui.set_note(format!("Could not start the test: {e}").into()),
            }
        }
    });
    ui.on_export({
        let ui = ui.as_weak();
        move || {
            let Some(ui) = ui.upgrade() else { return };
            let dir = std::env::home_dir().unwrap_or_default().join("Downloads");
            match collector().args(["export", "--days", "30", "--dir"]).arg(&dir).stdout(Stdio::null()).spawn() {
                Ok(child) => {
                    *exporting.borrow_mut() = Some(child);
                    ui.set_note("Exporting...".into());
                }
                Err(e) => ui.set_note(format!("Export failed: {e}").into()),
            }
        }
    });

    let timer = Timer::default();
    timer.start(TimerMode::Repeated, Duration::from_secs(5), refresh);
    ui.run()?;
    Ok(())
}

/// The `nms` program installed beside this one, or the one on PATH.
fn collector() -> Command {
    let beside = std::env::current_exe().ok().map(|p| p.with_file_name("nms")).filter(|p| p.exists());
    Command::new(beside.unwrap_or_else(|| "nms".into()))
}

fn update(ui: &Main) -> Result<()> {
    let cfg = Config::load()?;
    let path = config::data_dir()?.join("nms.db");
    if !path.exists() {
        ui.set_connection("not recording".into());
        ui.set_summary("Nothing recorded yet. Start the collector with: systemctl --user start nms".into());
        return Ok(());
    }
    let db = Db::open_read_only(&path)?;
    let now = now();

    let (label, tone) = match db.last_check()? {
        // A test and its repeat can hold up checks for about 90 seconds.
        Some(c) if now - c.ts <= cfg.check_interval_secs as i64 + 120 => {
            let state = verdict::connection(&c);
            (state.to_string(), if state == Connection::Online { 1 } else { 2 })
        }
        _ => ("not recording".into(), 3),
    };
    ui.set_connection(label.into());
    ui.set_connection_tone(tone);
    ui.set_usage(format!("{} MB", db.bytes_since(day_start(now), true)? / 1_000_000).into());

    let tests = db.tests(now - RANGES[2])?;
    ui.set_speed(tests.last().map_or("none yet".into(), speed));
    let summary = verdict::summarize(&verdict::episodes(&cfg, &tests));
    ui.set_summary(format!("{}, last 30 days: {summary}", cfg.provider).into());

    let span = RANGES[ui.get_range().clamp(0, 2) as usize];
    let start = now - span;
    let judged = verdict::judge(&cfg, &tests);
    let first = tests.partition_point(|t| t.ts < start);
    let shown = &tests[first..];
    let limit = shown
        .last()
        .and_then(|t| verdict::expected_mbps(&cfg, t))
        .map(|expected| expected * cfg.slow_fraction);
    let measured: Vec<&Test> = shown.iter().filter(|t| t.error.is_none()).collect();
    let top = measured.iter().map(|t| t.mbps()).chain(limit).fold(10.0, f64::max) * 1.1;
    ui.set_line(chart(&measured, start, span, top, ui.get_plot_width().into(), ui.get_plot_height().into()).into());
    ui.set_limit(limit.map_or(0.0, |l| (1.0 - l / top) as f32));
    ui.set_chart_top(match limit {
        Some(l) => format!("Top {top:.0} Mbps. Red line: slow below {l:.0} Mbps on the current link.").into(),
        None => format!("Top {top:.0} Mbps").into(),
    });

    let rows: Vec<TestRow> = shown
        .iter()
        .zip(&judged[first..])
        .rev()
        .take(200)
        .map(|(t, v)| {
            TestRow {
                time: local(t.ts).strftime("%b %d %H:%M").to_string().into(),
                speed: speed(t),
                server: t.endpoint.as_str().into(),
                link: t.link.kind.as_str().into(),
                tone: match v {
                    Verdict::Normal => 1,
                    Verdict::Slow => 2,
                    Verdict::Inconclusive(_) => 3,
                },
                verdict: v.to_string().into(),
            }
        })
        .collect();
    ui.set_tests(ModelRc::new(VecModel::from(rows)));
    Ok(())
}

fn speed(t: &Test) -> SharedString {
    if t.error.is_some() { "failed".into() } else { format!("{:.1} Mbps", t.mbps()).into() }
}

/// SVG path in a box of the given size, with a tick per test so that single tests stay visible.
/// The line breaks where tests are more than three hours apart.
fn chart(tests: &[&Test], start: i64, span: i64, top: f64, width: f64, height: f64) -> String {
    let mut path = String::new();
    let mut last: Option<i64> = None;
    for t in tests {
        let x = (t.ts - start) as f64 * width / span as f64;
        let y = height - t.mbps() * height / top;
        let step = if last.is_some_and(|l| t.ts - l <= 3 * 3600) { 'L' } else { 'M' };
        path += &format!("{step} {x:.1} {y:.1} L {x:.1} {:.1} L {x:.1} {y:.1} ", y + 4.0);
        last = Some(t.ts);
    }
    path
}
