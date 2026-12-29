mod notify;
mod report;

use std::fs::File;
use std::path::PathBuf;
use std::thread::sleep;
use std::time::{Duration, Instant};

use clap::{Parser, Subcommand};
use picket_core::alert::{self, Alert, Tracker};
use picket_core::config::{self, Config};
use picket_core::db::{Db, Test};
use picket_core::link::Link;
use picket_core::probe::{self, ENDPOINTS, Endpoint};
use picket_core::suspend::SleepWatch;
use picket_core::verdict::{self, Connection, Verdict};
use picket_core::{Result, day_start, lock, now};

const REPEAT_DELAY: Duration = Duration::from_secs(60);
/// A repeat this overdue no longer says anything about the test it was meant to confirm.
const REPEAT_LATEST: Duration = Duration::from_secs(300);
/// How often to look again when the connection is down as a repeat falls due.
const REPEAT_RETRY: Duration = Duration::from_secs(30);
const NAP: Duration = Duration::from_secs(5);
/// Shorter differences between the two clocks are not worth treating as sleep.
const SLEPT: Duration = Duration::from_secs(5);
/// How long to wait after waking for the network to come back.
const WAKE_WAIT: Duration = Duration::from_secs(30);

#[derive(Parser)]
#[command(name = "picket", version, about = "Records internet speed and outages")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Record checks and hourly speed tests until stopped
    Run,
    /// Run one speed test now; a slow result is repeated after a minute
    Test,
    /// Show the current connection and latest tests
    Status,
    /// Summarize recorded history
    Report {
        #[arg(long, default_value_t = 30)]
        days: u32,
    },
    /// Write measurements to CSV files
    Export {
        #[arg(long, default_value_t = 30)]
        days: u32,
        /// Output directory
        #[arg(long, default_value = ".")]
        dir: PathBuf,
    },
}

fn main() {
    if let Err(e) = run(Cli::parse()) {
        eprintln!("picket: {e}");
        std::process::exit(1);
    }
}

fn run(cli: Cli) -> Result<()> {
    let cfg = Config::load()?;
    let db = Db::open(&config::data_dir()?.join("picket.db"))?;
    match cli.command {
        Command::Run => collect(&db, cfg),
        Command::Test => test_now(&db, &cfg),
        Command::Status => report::status(&db, &cfg),
        Command::Report { days } => report::report(&db, &cfg, days),
        Command::Export { days, dir } => report::export(&db, &cfg, days, &dir),
    }
}

fn collect(db: &Db, mut cfg: Config) -> Result<()> {
    let _running = lock::try_exclusive("collector.lock")?.ok_or("the collector is already running")?;
    db.add_event(now(), "start", env!("CARGO_PKG_VERSION"))?;
    println!("Recording for {} ({} Mbps plan)", cfg.provider, cfg.plan_mbps);
    let mut previous = None;
    let mut tracker = Tracker::default();
    let mut pending: Option<Repeat> = None;
    let mut watch = SleepWatch::start();
    let mut woke = false;
    loop {
        if woke {
            tracker.reset();
            previous = None;
            pending = None;
            wait_for_network();
        }
        match Config::load() {
            Ok(new) if new != cfg => {
                println!("Settings changed");
                cfg = new;
            }
            Ok(_) => {}
            Err(e) => eprintln!("Keeping the previous settings: {e}"),
        }
        let check = probe::check();
        woke = woke_up(db, &mut watch)?;
        if woke {
            // Connections cut by going to sleep say nothing about the internet.
            continue;
        }
        db.add_check(&check)?;
        // The tracker follows every check, so switching alerts on does not replay old trouble.
        if let Some(alert) = tracker.step(&check) {
            if cfg.alerts {
                announce(db, &alert)?;
            } else {
                tracker.not_shown();
            }
        }
        let connection = verdict::connection(&check);
        if previous != Some(connection) {
            println!("Connection: {connection}");
            previous = Some(connection);
        }
        let online = connection == Connection::Online;
        if let Some(repeat) = pending.take() {
            match repeat_step(repeat.due, Instant::now(), online) {
                Step::Wait => pending = Some(repeat),
                Step::Run => {
                    confirm(db, &cfg, repeat)?;
                }
                Step::Drop => println!("Too late to repeat the slow test"),
            }
        } else if online
            && test_due(db, &cfg)?
            && let Started::Slow(repeat) = first_test(db, &cfg, "auto")?
        {
            pending = Some(repeat);
        }

        // A waiting repeat keeps other tests out, so look at it as soon as it is due and often after.
        let interval = Duration::from_secs(cfg.check_interval_secs);
        let length = pending.as_ref().map_or(interval, |r| {
            let left = r.due.saturating_duration_since(Instant::now());
            interval.min(if left.is_zero() { REPEAT_RETRY } else { left })
        });
        woke = rest(db, &mut watch, length)?;
    }
}

/// Waits for `length`, or until the laptop wakes from sleep, which returns true.
fn rest(db: &Db, watch: &mut SleepWatch, length: Duration) -> Result<bool> {
    let end = Instant::now() + length;
    loop {
        // Short naps, so that waking is noticed at once and not when the wait is over.
        sleep(end.saturating_duration_since(Instant::now()).min(NAP));
        if woke_up(db, watch)? {
            return Ok(true);
        }
        if Instant::now() >= end {
            return Ok(false);
        }
    }
}

/// Whether the laptop slept since the last call, recording the time as a gap.
fn woke_up(db: &Db, watch: &mut SleepWatch) -> Result<bool> {
    let slept = watch.slept();
    if slept <= SLEPT {
        return Ok(false);
    }
    let secs = slept.as_secs();
    db.add_event(now() - secs as i64, "gap", &format!("{secs} s not recorded (laptop asleep)"))?;
    Ok(true)
}

fn wait_for_network() {
    let deadline = Instant::now() + WAKE_WAIT;
    while Link::current().gateway.is_none() && Instant::now() < deadline {
        sleep(Duration::from_secs(1));
    }
}

fn test_due(db: &Db, cfg: &Config) -> Result<bool> {
    let now = now();
    let last = db.last_test()?.map(|t| t.ts);
    Ok(interval_passed(last, now, cfg.test_interval_mins as i64 * 60)
        && db.bytes_since(day_start(now), false)? < cfg.daily_cap_mb * 1_000_000)
}

/// A last test in the future means the clock was moved back, which must not stop testing.
fn interval_passed(last: Option<i64>, now: i64, interval: i64) -> bool {
    last.is_none_or(|last| last > now || now - last >= interval)
}

#[derive(Debug, PartialEq)]
enum Step {
    Wait,
    Run,
    Drop,
}

fn repeat_step(due: Instant, now: Instant, online: bool) -> Step {
    match now.checked_duration_since(due) {
        Some(late) if late > REPEAT_LATEST => Step::Drop,
        Some(_) if online => Step::Run,
        _ => Step::Wait,
    }
}

/// A slow test waiting to be repeated on the other server.
struct Repeat {
    due: Instant,
    first: Test,
    other: &'static Endpoint,
    /// Keeps other tests out until the repeat is done or given up.
    _testing: File,
}

enum Started {
    /// Another test is already running.
    Busy,
    Done,
    Slow(Repeat),
}

/// Runs one test; a slow one still needs its repeat.
fn first_test(db: &Db, cfg: &Config, origin: &str) -> Result<Started> {
    let Some(testing) = lock::try_exclusive("test.lock")? else {
        return Ok(Started::Busy);
    };
    let last = db.last_test()?.map(|t| t.endpoint);
    let index = ENDPOINTS.iter().position(|e| Some(e.name) != last.as_deref()).unwrap_or(0);

    let mut test = probe::speed_test(&ENDPOINTS[index], cfg.test_secs, origin, None);
    test.id = db.add_test(&test)?;
    let result = verdict::classify(cfg, &test);
    println!("{}", report::test_line(&test, &result));
    if result != Verdict::Slow {
        return Ok(Started::Done);
    }
    println!("Slow result, repeating on another server in {} s", REPEAT_DELAY.as_secs());
    Ok(Started::Slow(Repeat {
        due: Instant::now() + REPEAT_DELAY,
        first: test,
        other: &ENDPOINTS[(index + 1) % ENDPOINTS.len()],
        _testing: testing,
    }))
}

/// Repeats a slow test and announces a slowdown both servers agree on.
fn confirm(db: &Db, cfg: &Config, repeat: Repeat) -> Result<Option<std::thread::JoinHandle<()>>> {
    let second = probe::speed_test(repeat.other, cfg.test_secs, "confirm", Some(repeat.first.id));
    db.add_test(&second)?;
    println!("{}", report::test_line(&second, &verdict::classify(cfg, &second)));
    let pair = [repeat.first, second];
    if cfg.alerts
        && verdict::judge(cfg, &pair).first() == Some(&Verdict::Slow)
        && alert::slow_alert_due(db.last_event("alert", "slow")?, now())
    {
        return announce(db, &Alert::Slow { first_mbps: pair[0].mbps(), second_mbps: pair[1].mbps() });
    }
    Ok(None)
}

fn announce(db: &Db, alert: &Alert) -> Result<Option<std::thread::JoinHandle<()>>> {
    let sent = notify::send(alert.title(), alert.body());
    db.add_event(now(), "alert", alert.name())?;
    Ok(sent)
}

/// `picket test`: the recorder is a separate process, so this one can simply wait.
fn test_now(db: &Db, cfg: &Config) -> Result<()> {
    match first_test(db, cfg, "manual")? {
        Started::Busy => return Err("another speed test is already running".into()),
        Started::Done => {}
        Started::Slow(repeat) => {
            let mut watch = SleepWatch::start();
            sleep(REPEAT_DELAY);
            if watch.slept() > SLEPT {
                println!("The laptop slept, so the test is not repeated");
            } else if let Some(sending) = confirm(db, cfg, repeat)? {
                // Exiting at once would cut the notification off.
                let _ = sending.join();
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_clock_moved_back_does_not_stop_testing() {
        assert!(interval_passed(Some(10_000), 5_000, 3600));
        assert!(!interval_passed(Some(5_000), 5_010, 3600));
        assert!(interval_passed(Some(5_000), 8_600, 3600));
        assert!(interval_passed(None, 0, 3600));
    }

    #[test]
    fn a_repeat_waits_for_the_connection_but_not_for_ever() {
        let due = Instant::now();
        let after = |secs| due + Duration::from_secs(secs);
        assert_eq!(repeat_step(after(60), due, true), Step::Wait);
        assert_eq!(repeat_step(due, after(1), true), Step::Run);
        assert_eq!(repeat_step(due, after(1), false), Step::Wait);
        assert_eq!(repeat_step(due, after(301), true), Step::Drop);
        assert_eq!(repeat_step(due, after(301), false), Step::Drop);
    }
}
