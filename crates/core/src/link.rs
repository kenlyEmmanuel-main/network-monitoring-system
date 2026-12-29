//! State of the network interface that carries the default route.

use std::fs;
use std::net::Ipv4Addr;
use std::path::Path;
use std::process::Command;

#[derive(Debug, Clone, Default)]
pub struct Link {
    /// `wifi`, `cable` or `none`.
    pub kind: String,
    pub signal_dbm: Option<i64>,
    /// Negotiated receive rate; real throughput is lower.
    pub mbps: Option<f64>,
    /// Wi-Fi network name and channel frequency.
    pub ssid: Option<String>,
    pub freq_mhz: Option<i64>,
    pub interface: String,
    pub gateway: Option<Ipv4Addr>,
}

impl Link {
    pub fn current() -> Self {
        let table = fs::read_to_string("/proc/net/route").unwrap_or_default();
        let Some((interface, gateway)) = default_route(&table) else {
            return Self { kind: "none".into(), ..Self::default() };
        };
        let sys = format!("/sys/class/net/{interface}");
        if fs::exists(format!("{sys}/wireless")).unwrap_or(false) {
            let out = Command::new("iw").args(["dev", &interface, "link"]).output();
            let text = out.map(|o| String::from_utf8_lossy(&o.stdout).into_owned()).unwrap_or_default();
            return Self { interface, gateway: Some(gateway), ..parse_iw(&text) };
        }
        let mbps = fs::read_to_string(format!("{sys}/speed"))
            .ok()
            .and_then(|s| s.trim().parse::<f64>().ok())
            .filter(|v| *v > 0.0);
        Self { kind: "cable".into(), mbps, interface, gateway: Some(gateway), ..Self::default() }
    }

    /// `2.4 GHz`, `5 GHz`, `6 GHz`, `Wi-Fi` when the band is unknown, `Cable` or `None`.
    pub fn label(&self) -> &'static str {
        match (self.kind.as_str(), self.freq_mhz) {
            ("wifi", Some(..3000)) => "2.4 GHz",
            ("wifi", Some(..5925)) => "5 GHz",
            ("wifi", Some(_)) => "6 GHz",
            ("wifi", None) => "Wi-Fi",
            ("cable", _) => "Cable",
            _ => "None",
        }
    }

    /// Whether both describe the same connection. An unknown network name matches any.
    pub fn same_as(&self, other: &Self) -> bool {
        self.interface == other.interface
            && self.ssid.as_ref().zip(other.ssid.as_ref()).is_none_or(|(a, b)| a == b)
    }

    pub fn rx_bytes(&self) -> u64 {
        fs::read_to_string(format!("/sys/class/net/{}/statistics/rx_bytes", self.interface))
            .ok()
            .and_then(|s| s.trim().parse().ok())
            .unwrap_or(0)
    }
}

/// Whether the charger has power. `None` when no charger is listed.
pub fn on_ac() -> Option<bool> {
    charger_online(Path::new("/sys/class/power_supply"))
}

/// Supply names differ between laptops, so chargers are found by their type.
fn charger_online(dir: &Path) -> Option<bool> {
    let mut found = None;
    for supply in fs::read_dir(dir).ok()?.flatten() {
        let read = |file: &str| fs::read_to_string(supply.path().join(file)).unwrap_or_default();
        if matches!(read("type").trim(), "Mains" | "USB") {
            let online = read("online").trim() == "1";
            found = Some(online || found == Some(true));
        }
    }
    found
}

/// Lowest-metric default route from `/proc/net/route`.
fn default_route(table: &str) -> Option<(String, Ipv4Addr)> {
    table
        .lines()
        .skip(1)
        .filter_map(|line| {
            let f: Vec<&str> = line.split_whitespace().collect();
            if f.len() < 8 || f[1] != "00000000" || f[7] != "00000000" {
                return None;
            }
            let gateway = u32::from_str_radix(f[2], 16).ok().filter(|g| *g != 0)?;
            let metric: u32 = f[6].parse().ok()?;
            Some((metric, f[0].to_owned(), Ipv4Addr::from(gateway.to_ne_bytes())))
        })
        .min_by_key(|(metric, ..)| *metric)
        .map(|(_, interface, gateway)| (interface, gateway))
}

fn parse_iw(text: &str) -> Link {
    let line = |key: &str| text.lines().find_map(|l| l.trim().strip_prefix(key)).map(str::trim);
    let number = |key: &str| line(key)?.split_whitespace().next()?.parse::<f64>().ok();
    Link {
        kind: "wifi".into(),
        signal_dbm: number("signal:").map(|v| v as i64),
        mbps: number("rx bitrate:"),
        ssid: line("SSID:").filter(|s| !s.is_empty()).map(str::to_owned),
        freq_mhz: number("freq:").map(|v| v as i64),
        ..Link::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn picks_the_lowest_metric_default_route() {
        let table = "Iface Destination Gateway Flags RefCnt Use Metric Mask MTU Window IRTT\n\
            wlan0 00000000 0101A8C0 0003 0 0 600 00000000 0 0 0\n\
            enp4s0 00000000 FE01A8C0 0003 0 0 100 00000000 0 0 0\n\
            wlan0 0001A8C0 00000000 0001 0 0 600 00FFFFFF 0 0 0\n";
        let (interface, gateway) = default_route(table).unwrap();
        assert_eq!(interface, "enp4s0");
        assert_eq!(gateway, Ipv4Addr::new(192, 168, 1, 254));
    }

    #[test]
    fn reads_the_wifi_link() {
        let text = "Connected to 00:00 (on wlan0)\n\tSSID: My home 5G\n\tfreq: 5180.0\n\
            \tsignal: -62 dBm\n\trx bitrate: 206.4 MBit/s 40MHz HE-MCS 4\n";
        let link = parse_iw(text);
        assert_eq!((link.signal_dbm, link.mbps), (Some(-62), Some(206.4)));
        assert_eq!((link.ssid.as_deref(), link.label()), (Some("My home 5G"), "5 GHz"));
        let unknown = parse_iw("Not connected.\n");
        assert_eq!((unknown.signal_dbm, unknown.mbps, unknown.label()), (None, None, "Wi-Fi"));
    }

    #[test]
    fn finds_chargers_by_type_not_name() {
        let dir = std::env::temp_dir().join(format!("picket-power-{}", std::process::id()));
        let supply = |name: &str, kind: &str, online: &str| {
            let path = dir.join(name);
            fs::create_dir_all(&path).unwrap();
            fs::write(path.join("type"), format!("{kind}\n")).unwrap();
            fs::write(path.join("online"), format!("{online}\n")).unwrap();
        };
        supply("AC", "Battery", "1");
        assert_eq!(charger_online(&dir), None);
        supply("ADP1", "Mains", "0");
        assert_eq!(charger_online(&dir), Some(false));
        supply("ucsi-source-psy-1", "USB", "1");
        assert_eq!(charger_online(&dir), Some(true));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn switching_networks_is_noticed() {
        let on = |ssid: Option<&str>| Link { ssid: ssid.map(Into::into), ..Link::default() };
        assert!(!on(Some("home")).same_as(&on(Some("home_EXT"))));
        assert!(on(Some("home")).same_as(&on(None)));
    }
}
