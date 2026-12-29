use std::path::Path;

use rusqlite::{Connection, OpenFlags, Row, TransactionBehavior, params};

use crate::Result;
use crate::link::Link;

/// Triggers keep measurements append-only: verdicts are derived when read, never stored.
const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS checks (
    id INTEGER PRIMARY KEY,
    ts INTEGER NOT NULL,
    gateway_ms REAL,
    inet_a_ms REAL,
    inet_b_ms REAL,
    dns_ms REAL,
    link TEXT NOT NULL,
    signal_dbm INTEGER,
    link_mbps REAL
);
CREATE INDEX IF NOT EXISTS checks_ts ON checks(ts);
CREATE TABLE IF NOT EXISTS tests (
    id INTEGER PRIMARY KEY,
    ts INTEGER NOT NULL,
    origin TEXT NOT NULL,
    confirms INTEGER REFERENCES tests(id),
    endpoint TEXT NOT NULL,
    total_bytes INTEGER NOT NULL,
    window_bytes INTEGER NOT NULL,
    window_ms INTEGER NOT NULL,
    other_bytes INTEGER NOT NULL,
    cuts INTEGER NOT NULL,
    error TEXT,
    link TEXT NOT NULL,
    signal_dbm INTEGER,
    link_mbps REAL,
    upstream TEXT
);
CREATE INDEX IF NOT EXISTS tests_ts ON tests(ts);
CREATE TABLE IF NOT EXISTS events (
    id INTEGER PRIMARY KEY,
    ts INTEGER NOT NULL,
    kind TEXT NOT NULL,
    detail TEXT NOT NULL
);
CREATE TRIGGER IF NOT EXISTS checks_no_update BEFORE UPDATE ON checks
    BEGIN SELECT RAISE(ABORT, 'measurements are append-only'); END;
CREATE TRIGGER IF NOT EXISTS checks_no_delete BEFORE DELETE ON checks
    BEGIN SELECT RAISE(ABORT, 'measurements are append-only'); END;
CREATE TRIGGER IF NOT EXISTS tests_no_update BEFORE UPDATE ON tests
    BEGIN SELECT RAISE(ABORT, 'measurements are append-only'); END;
CREATE TRIGGER IF NOT EXISTS tests_no_delete BEFORE DELETE ON tests
    BEGIN SELECT RAISE(ABORT, 'measurements are append-only'); END;
CREATE TRIGGER IF NOT EXISTS events_no_update BEFORE UPDATE ON events
    BEGIN SELECT RAISE(ABORT, 'measurements are append-only'); END;
CREATE TRIGGER IF NOT EXISTS events_no_delete BEFORE DELETE ON events
    BEGIN SELECT RAISE(ABORT, 'measurements are append-only'); END;
";

/// Added after version 1. Older rows keep NULL, meaning not recorded.
const ADD_NETWORK: &str = "
ALTER TABLE checks ADD COLUMN ssid TEXT;
ALTER TABLE checks ADD COLUMN freq_mhz INTEGER;
ALTER TABLE tests ADD COLUMN ssid TEXT;
ALTER TABLE tests ADD COLUMN freq_mhz INTEGER;
";

/// Added after version 2. Direct DNS results are a state plus a time, so that NULL only ever
/// means not recorded.
const ADD_DIRECT_DNS: &str = "
ALTER TABLE checks ADD COLUMN dns_router TEXT;
ALTER TABLE checks ADD COLUMN dns_router_ms REAL;
ALTER TABLE checks ADD COLUMN dns_public TEXT;
ALTER TABLE checks ADD COLUMN dns_public_ms REAL;
ALTER TABLE checks ADD COLUMN during_test INTEGER;
ALTER TABLE checks ADD COLUMN on_ac INTEGER;
";

const VERSION: i64 = 3;

/// What one DNS server did when asked directly.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub enum DnsReply {
    #[default]
    NotMeasured,
    /// Any valid answer, including "no such name", with its time in milliseconds.
    Answered(f64),
    /// The server replied that it could not look the name up.
    Failed,
    TimedOut,
    /// The question could not be sent from this laptop.
    NotSent,
}

impl DnsReply {
    fn columns(self) -> (Option<&'static str>, Option<f64>) {
        match self {
            Self::NotMeasured => (None, None),
            Self::Answered(ms) => (Some("answered"), Some(ms)),
            Self::Failed => (Some("failed"), None),
            Self::TimedOut => (Some("timed out"), None),
            Self::NotSent => (Some("not sent"), None),
        }
    }

    fn read(r: &Row, at: usize) -> rusqlite::Result<Self> {
        let state: Option<String> = r.get(at)?;
        Ok(match state.as_deref() {
            Some("answered") => Self::Answered(r.get(at + 1)?),
            Some("failed") => Self::Failed,
            Some("timed out") => Self::TimedOut,
            Some("not sent") => Self::NotSent,
            _ => Self::NotMeasured,
        })
    }
}

#[derive(Debug, Clone, Default)]
pub struct Check {
    pub ts: i64,
    pub gateway_ms: Option<f64>,
    pub inet_a_ms: Option<f64>,
    pub inet_b_ms: Option<f64>,
    /// The laptop's own lookup, which is often answered from its memory.
    pub dns_ms: Option<f64>,
    pub link: Link,
    pub dns_router: DnsReply,
    pub dns_public: DnsReply,
    /// A speed test was downloading, so the times are not normal ones.
    pub during_test: Option<bool>,
    /// The charger had power.
    pub on_ac: Option<bool>,
}

#[derive(Debug, Clone, Default)]
pub struct Test {
    pub id: i64,
    pub ts: i64,
    /// `auto`, `manual` or `confirm`.
    pub origin: String,
    /// The slow test this one repeats.
    pub confirms: Option<i64>,
    pub endpoint: String,
    pub total_bytes: u64,
    /// Bytes counted after the ramp-up period, and how long that window lasted.
    pub window_bytes: u64,
    pub window_ms: u64,
    /// Traffic on this laptop during the test that was not the test itself.
    pub other_bytes: u64,
    /// Connections broken by the network partway through a download.
    pub cuts: u32,
    pub error: Option<String>,
    pub link: Link,
    pub upstream: Option<String>,
}

impl Test {
    pub fn mbps(&self) -> f64 {
        if self.window_ms == 0 {
            return 0.0;
        }
        self.window_bytes as f64 * 8.0 / self.window_ms as f64 / 1000.0
    }
}

pub struct Db(Connection);

impl Db {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let conn = Connection::open(path)?;
        conn.busy_timeout(std::time::Duration::from_secs(10))?;
        let mut db = Self(conn);
        if db.version()? > VERSION {
            return Err("this database was written by a newer version of Picket".into());
        }
        let conn = &db.0;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        conn.execute_batch(SCHEMA)?;
        db.upgrade()?;
        Ok(db)
    }

    pub fn open_read_only(path: &Path) -> Result<Self> {
        let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        conn.busy_timeout(std::time::Duration::from_secs(10))?;
        let db = Self(conn);
        if db.version()? < VERSION {
            return Err("restart the recorder to finish updating Picket".into());
        }
        Ok(db)
    }

    fn version(&self) -> Result<i64> {
        Ok(self.0.pragma_query_value(None, "user_version", |r| r.get(0))?)
    }

    fn upgrade(&mut self) -> Result<()> {
        if self.version()? < VERSION {
            let tx = self.0.transaction_with_behavior(TransactionBehavior::Immediate)?;
            // Another `picket` command may have upgraded while this one waited for the lock.
            let version: i64 = tx.pragma_query_value(None, "user_version", |r| r.get(0))?;
            if version < 2 {
                tx.execute_batch(ADD_NETWORK)?;
            }
            if version < 3 {
                tx.execute_batch(ADD_DIRECT_DNS)?;
                tx.pragma_update(None, "user_version", VERSION)?;
            }
            tx.commit()?;
        }
        Ok(())
    }

    pub fn add_check(&self, c: &Check) -> Result<()> {
        let (router, router_ms) = c.dns_router.columns();
        let (public, public_ms) = c.dns_public.columns();
        self.0.execute(
            "INSERT INTO checks (ts, gateway_ms, inet_a_ms, inet_b_ms, dns_ms, link, signal_dbm, link_mbps,
                                 ssid, freq_mhz, dns_router, dns_router_ms, dns_public, dns_public_ms,
                                 during_test, on_ac)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16)",
            params![
                c.ts, c.gateway_ms, c.inet_a_ms, c.inet_b_ms, c.dns_ms,
                c.link.kind, c.link.signal_dbm, c.link.mbps, c.link.ssid, c.link.freq_mhz,
                router, router_ms, public, public_ms, c.during_test, c.on_ac
            ],
        )?;
        Ok(())
    }

    pub fn add_test(&self, t: &Test) -> Result<i64> {
        self.0.execute(
            "INSERT INTO tests (ts, origin, confirms, endpoint, total_bytes, window_bytes, window_ms,
                                other_bytes, cuts, error, link, signal_dbm, link_mbps, ssid, freq_mhz, upstream)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16)",
            params![
                t.ts, t.origin, t.confirms, t.endpoint, t.total_bytes as i64, t.window_bytes as i64,
                t.window_ms as i64, t.other_bytes as i64, t.cuts, t.error, t.link.kind, t.link.signal_dbm,
                t.link.mbps, t.link.ssid, t.link.freq_mhz, t.upstream
            ],
        )?;
        Ok(self.0.last_insert_rowid())
    }

    pub fn add_event(&self, ts: i64, kind: &str, detail: &str) -> Result<()> {
        self.0.execute(
            "INSERT INTO events (ts, kind, detail) VALUES (?1, ?2, ?3)",
            params![ts, kind, detail],
        )?;
        Ok(())
    }

    /// When an event of this kind and detail was last recorded.
    pub fn last_event(&self, kind: &str, detail: &str) -> Result<Option<i64>> {
        Ok(self.0.query_row(
            "SELECT MAX(ts) FROM events WHERE kind = ?1 AND detail = ?2",
            [kind, detail],
            |r| r.get(0),
        )?)
    }

    /// Checks since `since`, oldest first.
    pub fn checks(&self, since: i64) -> Result<Vec<Check>> {
        self.query_checks("WHERE ts >= ?1 ORDER BY id", since)
    }

    pub fn last_check(&self) -> Result<Option<Check>> {
        Ok(self.query_checks("WHERE ts >= ?1 ORDER BY id DESC LIMIT 1", 0)?.pop())
    }

    /// Tests since `since`, oldest first.
    pub fn tests(&self, since: i64) -> Result<Vec<Test>> {
        self.query_tests("WHERE ts >= ?1 ORDER BY id", since)
    }

    pub fn last_test(&self) -> Result<Option<Test>> {
        Ok(self.query_tests("WHERE ts >= ?1 ORDER BY id DESC LIMIT 1", 0)?.pop())
    }

    /// Test downloads since `since`, optionally leaving out the ones started by hand.
    pub fn bytes_since(&self, since: i64, manual: bool) -> Result<u64> {
        let n: i64 = self.0.query_row(
            "SELECT COALESCE(SUM(total_bytes), 0) FROM tests WHERE ts >= ?1 AND (?2 OR origin <> 'manual')",
            params![since, manual],
            |r| r.get(0),
        )?;
        Ok(n as u64)
    }

    fn query_checks(&self, tail: &str, since: i64) -> Result<Vec<Check>> {
        let sql = format!(
            "SELECT ts, gateway_ms, inet_a_ms, inet_b_ms, dns_ms, link, signal_dbm, link_mbps, ssid, freq_mhz,
                    dns_router, dns_router_ms, dns_public, dns_public_ms, during_test, on_ac
             FROM checks {tail}"
        );
        let mut stmt = self.0.prepare(&sql)?;
        let rows = stmt.query_map([since], |r| {
            Ok(Check {
                ts: r.get(0)?,
                gateway_ms: r.get(1)?,
                inet_a_ms: r.get(2)?,
                inet_b_ms: r.get(3)?,
                dns_ms: r.get(4)?,
                link: read_link(r, 5)?,
                dns_router: DnsReply::read(r, 10)?,
                dns_public: DnsReply::read(r, 12)?,
                during_test: r.get(14)?,
                on_ac: r.get(15)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    fn query_tests(&self, tail: &str, since: i64) -> Result<Vec<Test>> {
        let sql = format!(
            "SELECT id, ts, origin, confirms, endpoint, total_bytes, window_bytes, window_ms,
                    other_bytes, cuts, error, link, signal_dbm, link_mbps, ssid, freq_mhz, upstream
             FROM tests {tail}"
        );
        let mut stmt = self.0.prepare(&sql)?;
        let rows = stmt.query_map([since], |r| {
            Ok(Test {
                id: r.get(0)?,
                ts: r.get(1)?,
                origin: r.get(2)?,
                confirms: r.get(3)?,
                endpoint: r.get(4)?,
                total_bytes: r.get::<_, i64>(5)? as u64,
                window_bytes: r.get::<_, i64>(6)? as u64,
                window_ms: r.get::<_, i64>(7)? as u64,
                other_bytes: r.get::<_, i64>(8)? as u64,
                cuts: r.get(9)?,
                error: r.get(10)?,
                link: read_link(r, 11)?,
                upstream: r.get(16)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }
}

fn read_link(r: &Row, at: usize) -> rusqlite::Result<Link> {
    Ok(Link {
        kind: r.get(at)?,
        signal_dbm: r.get(at + 1)?,
        mbps: r.get(at + 2)?,
        ssid: r.get(at + 3)?,
        freq_mhz: r.get(at + 4)?,
        ..Link::default()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn older_databases_are_upgraded_and_kept() {
        let path = std::env::temp_dir().join(format!("picket-upgrade-{}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let old = Connection::open(&path).unwrap();
        old.execute_batch(SCHEMA).unwrap();
        old.execute_batch("PRAGMA user_version = 1; INSERT INTO checks (ts, link, signal_dbm) VALUES (5, 'wifi', -60);").unwrap();
        drop(old);
        for _ in 0..2 {
            let db = Db::open(&path).unwrap();
            let link = Link { ssid: Some("home".into()), freq_mhz: Some(5180), ..Link::default() };
            let (dns_router, dns_public) = (DnsReply::TimedOut, DnsReply::Answered(12.5));
            db.add_check(&Check { ts: 6, link, dns_router, dns_public, on_ac: Some(false), ..Check::default() }).unwrap();
        }
        let checks = Db::open_read_only(&path).unwrap().checks(0).unwrap();
        assert_eq!((checks.len(), checks[0].link.signal_dbm, &checks[0].link.ssid), (3, Some(-60), &None));
        assert_eq!((checks[2].link.ssid.as_deref(), checks[2].link.freq_mhz), (Some("home"), Some(5180)));
        assert_eq!((checks[0].dns_router, checks[0].on_ac), (DnsReply::NotMeasured, None));
        assert_eq!((checks[2].dns_router, checks[2].dns_public), (DnsReply::TimedOut, DnsReply::Answered(12.5)));
        assert_eq!((checks[2].during_test, checks[2].on_ac), (None, Some(false)));
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn measurements_cannot_be_rewritten() {
        let db = Db::open(Path::new(":memory:")).unwrap();
        let id = db.add_test(&Test { ts: 10, window_bytes: 1_000_000, window_ms: 1000, ..Test::default() }).unwrap();
        assert!(db.0.execute("UPDATE tests SET window_bytes = 1 WHERE id = ?1", [id]).is_err());
        assert!(db.0.execute("DELETE FROM tests", []).is_err());
        assert_eq!(db.last_test().unwrap().unwrap().mbps(), 8.0);
    }
}
