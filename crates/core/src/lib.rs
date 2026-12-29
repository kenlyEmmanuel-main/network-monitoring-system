//! Measurements, storage and verdict rules shared by the collector and the window.

pub mod alert;
pub mod config;
pub mod db;
pub mod link;
pub mod lock;
pub mod probe;
pub mod suspend;
pub mod verdict;

pub type Error = Box<dyn std::error::Error + Send + Sync>;
pub type Result<T, E = Error> = std::result::Result<T, E>;

pub fn now() -> i64 {
    jiff::Timestamp::now().as_second()
}

pub fn local(ts: i64) -> jiff::ZonedDateTime {
    jiff::Timestamp::from_second(ts)
        .unwrap_or(jiff::Timestamp::UNIX_EPOCH)
        .to_zoned_datetime(jiff::tz::TimeZone::system())
}

/// Unix time of the most recent local midnight.
pub fn day_start(ts: i64) -> i64 {
    local(ts)
        .start_of_day()
        .map_or(ts - ts.rem_euclid(86_400), |z| z.timestamp().as_second())
}
