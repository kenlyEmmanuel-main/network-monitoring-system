use std::path::PathBuf;

use serde::Deserialize;

use crate::Result;

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub provider: String,
    pub plan_mbps: f64,
    pub plan_verified: bool,
    pub slow_fraction: f64,
    pub check_interval_secs: u64,
    pub test_interval_mins: u64,
    pub test_secs: u64,
    pub daily_cap_mb: u64,
    pub alerts: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            provider: "GTSI".into(),
            plan_mbps: 300.0,
            plan_verified: false,
            slow_fraction: 0.5,
            check_interval_secs: 30,
            test_interval_mins: 60,
            test_secs: 5,
            daily_cap_mb: 5000,
            alerts: true,
        }
    }
}

impl Config {
    /// Loads the config, writing the commented default on first use.
    pub fn load() -> Result<Self> {
        let path = config_path()?;
        if !path.exists() {
            Self::default().save()?;
        }
        let cfg: Self = toml::from_str(&std::fs::read_to_string(&path)?)
            .map_err(|e| format!("{}: {e}", path.display()))?;
        cfg.validate().map_err(|e| format!("{}: {e}", path.display()))?;
        Ok(cfg)
    }

    /// Replaces the config file, keeping a damaged one as `config.toml.bak`. The running
    /// recorder picks the change up by itself.
    pub fn save(&self) -> Result<()> {
        self.validate()?;
        let path = config_path()?;
        if path.exists() && Self::load().is_err() {
            std::fs::copy(&path, path.with_extension("toml.bak"))?;
        }
        std::fs::create_dir_all(path.parent().expect("config path has a parent"))?;
        let draft = path.with_extension("toml.new");
        std::fs::write(&draft, self.to_toml())?;
        std::fs::rename(&draft, &path)?;
        Ok(())
    }

    /// Longest expected time between two checks, in seconds: a slow test, the wait before its
    /// repeat and the repeat itself all hold up checking.
    pub fn max_check_gap(&self) -> i64 {
        (self.check_interval_secs + 2 * self.test_secs + 110) as i64
    }

    fn validate(&self) -> Result<(), &'static str> {
        if self.provider.trim().is_empty() {
            return Err("the provider needs a name");
        }
        if !(1.0..=100_000.0).contains(&self.plan_mbps) {
            return Err("plan speed must be between 1 and 100000 Mbps");
        }
        if !(0.05..=0.95).contains(&self.slow_fraction) {
            return Err("the slow limit must be between 5 and 95%");
        }
        if !(5..=3600).contains(&self.check_interval_secs) {
            return Err("the check interval must be between 5 and 3600 seconds");
        }
        if !(5..=1440).contains(&self.test_interval_mins) {
            return Err("the test interval must be between 5 and 1440 minutes");
        }
        if !(2..=60).contains(&self.test_secs) {
            return Err("test length must be between 2 and 60 seconds");
        }
        if self.daily_cap_mb > 10_000_000 {
            return Err("the daily limit must be at most 10000 GB");
        }
        Ok(())
    }

    fn to_toml(&self) -> String {
        format!(
            "# Picket settings. Changes apply from the next check.\n\
             provider = {}\n\n\
             # Speed promised by the subscribed plan. Verdicts are recalculated from the raw\n\
             # measurements whenever this changes.\n\
             plan_mbps = {:?}\n\
             plan_verified = {}\n\n\
             # A test is slow below this fraction of the expected speed.\n\
             slow_fraction = {:?}\n\n\
             check_interval_secs = {}\n\
             test_interval_mins = {}\n\
             test_secs = {}\n\
             # Automatic tests stop for the day at this much downloaded data.\n\
             daily_cap_mb = {}\n\n\
             # Desktop notifications for outages, recoveries and confirmed slowdowns.\n\
             alerts = {}\n",
            toml::Value::String(self.provider.clone()),
            self.plan_mbps,
            self.plan_verified,
            self.slow_fraction,
            self.check_interval_secs,
            self.test_interval_mins,
            self.test_secs,
            self.daily_cap_mb,
            self.alerts,
        )
    }
}

fn xdg(var: &str, fallback: &str) -> Result<PathBuf> {
    if let Some(dir) = std::env::var_os(var).filter(|v| !v.is_empty()) {
        return Ok(PathBuf::from(dir).join("picket"));
    }
    let home = std::env::var_os("HOME").ok_or("HOME is not set")?;
    Ok(PathBuf::from(home).join(fallback).join("picket"))
}

pub fn config_path() -> Result<PathBuf> {
    Ok(xdg("XDG_CONFIG_HOME", ".config")?.join("config.toml"))
}

pub fn data_dir() -> Result<PathBuf> {
    xdg("XDG_DATA_HOME", ".local/share")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn written_settings_read_back_unchanged() {
        let cfg = Config {
            provider: "A \"quoted\" \\ name\n# not a comment".into(),
            plan_mbps: 299.5,
            plan_verified: true,
            slow_fraction: 0.35,
            alerts: false,
            ..Config::default()
        };
        assert_eq!(toml::from_str::<Config>(&cfg.to_toml()).unwrap(), cfg);
    }

    #[test]
    fn settings_from_an_older_version_keep_their_values() {
        let cfg: Config = toml::from_str("provider = \"Other\"\nplan_mbps = 50.0\n").unwrap();
        assert_eq!(cfg, Config { provider: "Other".into(), plan_mbps: 50.0, ..Config::default() });
    }

    #[test]
    fn unusable_settings_are_refused() {
        for plan_mbps in [0.0, -5.0, f64::NAN, f64::INFINITY] {
            assert!(Config { plan_mbps, ..Config::default() }.validate().is_err());
        }
        assert!(Config { check_interval_secs: 0, ..Config::default() }.validate().is_err());
        assert!(Config::default().validate().is_ok());
    }
}
