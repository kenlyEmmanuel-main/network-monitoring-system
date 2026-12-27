use std::path::PathBuf;

use serde::Deserialize;

use crate::Result;

const TEMPLATE: &str = r#"# Network monitor settings. Restart the collector after editing.
provider = "GTSI"

# Speed promised by the subscribed plan. Verdicts are recalculated from the raw
# measurements whenever this changes.
plan_mbps = 300.0
plan_verified = false

# A test is slow below this fraction of the expected speed.
slow_fraction = 0.5

check_interval_secs = 30
test_interval_mins = 60
test_secs = 5
# Automatic tests stop for the day at this much downloaded data.
daily_cap_mb = 5000
"#;

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub provider: String,
    pub plan_mbps: f64,
    pub plan_verified: bool,
    pub slow_fraction: f64,
    pub check_interval_secs: u64,
    pub test_interval_mins: u64,
    pub test_secs: u64,
    pub daily_cap_mb: u64,
}

impl Default for Config {
    fn default() -> Self {
        toml::from_str(TEMPLATE).expect("built-in config is valid")
    }
}

impl Config {
    /// Loads the config, writing the commented default on first use.
    pub fn load() -> Result<Self> {
        let path = config_path()?;
        if !path.exists() {
            std::fs::create_dir_all(path.parent().expect("config path has a parent"))?;
            std::fs::write(&path, TEMPLATE)?;
        }
        let cfg: Self = toml::from_str(&std::fs::read_to_string(&path)?)
            .map_err(|e| format!("{}: {e}", path.display()))?;
        if cfg.plan_mbps <= 0.0
            || !(0.0..=1.0).contains(&cfg.slow_fraction)
            || cfg.check_interval_secs == 0
            || cfg.test_interval_mins == 0
            || cfg.test_secs < 2
        {
            return Err(format!("{}: a setting is out of range", path.display()).into());
        }
        Ok(cfg)
    }
}

fn xdg(var: &str, fallback: &str) -> Result<PathBuf> {
    if let Some(dir) = std::env::var_os(var).filter(|v| !v.is_empty()) {
        return Ok(PathBuf::from(dir).join("nms"));
    }
    let home = std::env::var_os("HOME").ok_or("HOME is not set")?;
    Ok(PathBuf::from(home).join(fallback).join("nms"))
}

pub fn config_path() -> Result<PathBuf> {
    Ok(xdg("XDG_CONFIG_HOME", ".config")?.join("config.toml"))
}

pub fn data_dir() -> Result<PathBuf> {
    xdg("XDG_DATA_HOME", ".local/share")
}
