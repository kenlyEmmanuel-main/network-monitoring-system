mod report;

use std::fs::{File, TryLockError};
use std::path::PathBuf;
use std::thread::sleep;
use std::time::Duration;

use clap::{Parser, Subcommand};
use picket_core::config::{self, Config};
use picket_core::db::Db;
use picket_core::probe::{self, ENDPOINTS};
use picket_core::verdict::{self, Connection, Verdict};
use picket_core::{Result, day_start, now};

const REPEAT_DELAY: Duration = Duration::from_secs(60);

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
        Command::Test => {
            if !speed_test(&db, &cfg, "manual")? {
                return Err("another speed test is already running".into());
            }
            Ok(())
        }
        Command::Status => report::status(&db, &cfg),
        Command::Report { days } => report::report(&db, &cfg, days),
        Command::Export { days, dir } => report::export(&db, &cfg, days, &dir),
    }
}

/// Takes an exclusive lock that lasts as long as the returned file, or `None` if it is held.
fn lock(name: &str) -> Result<Option<File>> {
    let file = File::create(config::data_dir()?.join(name))?;
    match file.try_lock() {
        Ok(()) => Ok(Some(file)),
        Err(TryLockError::WouldBlock) => Ok(None),
        Err(TryLockError::Error(e)) => Err(e.into()),
    }
}

fn collect(db: &Db, mut cfg: Config) -> Result<()> {
    let _running = lock("collector.lock")?.ok_or("the collector is already running")?;
    db.add_event(now(), "start", env!("CARGO_PKG_VERSION"))?;
    println!("Recording for {} ({} Mbps plan)", cfg.provider, cfg.plan_mbps);
    let mut previous = None;
    loop {
        match Config::load() {
            Ok(new) if new != cfg => {
                println!("Settings changed");
                cfg = new;
            }
            Ok(_) => {}
            Err(e) => eprintln!("Keeping the previous settings: {e}"),
        }
        let check = probe::check();
        db.add_check(&check)?;
        let connection = verdict::connection(&check);
        if previous != Some(connection) {
            println!("Connection: {connection}");
            previous = Some(connection);
        }
        if connection == Connection::Online && test_due(db, &cfg)? {
            speed_test(db, &cfg, "auto")?;
        }

        if !rest(db, Duration::from_secs(cfg.check_interval_secs))? {
            previous = None;
        }
    }
}

/// Sleeps for `length`. Returns false, and records the gap, if the laptop was suspended meanwhile:
/// the sleep clock stops during suspend but the wall clock does not.
fn rest(db: &Db, length: Duration) -> Result<bool> {
    let before = now();
    sleep(length);
    let away = now() - before - length.as_secs() as i64;
    if away > 30 {
        db.add_event(before, "gap", &format!("{away} s not recorded (laptop asleep)"))?;
        return Ok(false);
    }
    Ok(true)
}

fn test_due(db: &Db, cfg: &Config) -> Result<bool> {
    let now = now();
    let waited = db.last_test()?.is_none_or(|t| now - t.ts >= cfg.test_interval_mins as i64 * 60);
    Ok(waited && db.bytes_since(day_start(now), false)? < cfg.daily_cap_mb * 1_000_000)
}

/// Tests one server and, if it is slow, the other. Returns false if a test is already running.
fn speed_test(db: &Db, cfg: &Config, origin: &str) -> Result<bool> {
    let Some(_testing) = lock("test.lock")? else {
        return Ok(false);
    };
    let last = db.last_test()?.map(|t| t.endpoint);
    let first = ENDPOINTS.iter().position(|e| Some(e.name) != last.as_deref()).unwrap_or(0);

    let test = probe::speed_test(&ENDPOINTS[first], cfg.test_secs, origin, None);
    let id = db.add_test(&test)?;
    let result = verdict::classify(cfg, &test);
    println!("{}", report::test_line(&test, &result));
    if result == Verdict::Slow {
        println!("Slow result, repeating on another server in {} s", REPEAT_DELAY.as_secs());
        if !rest(db, REPEAT_DELAY)? {
            return Ok(true);
        }
        let other = &ENDPOINTS[(first + 1) % ENDPOINTS.len()];
        let repeat = probe::speed_test(other, cfg.test_secs, "confirm", Some(id));
        db.add_test(&repeat)?;
        println!("{}", report::test_line(&repeat, &verdict::classify(cfg, &repeat)));
    }
    Ok(true)
}
