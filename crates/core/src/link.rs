//! State of the network interface that carries the default route.

use std::fs;
use std::net::Ipv4Addr;
use std::process::Command;

#[derive(Debug, Clone, Default)]
pub struct Link {
    /// `wifi`, `cable` or `none`.
    pub kind: String,
    pub signal_dbm: Option<i64>,
    /// Negotiated receive rate; real throughput is lower.
    pub mbps: Option<f64>,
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
            let (signal_dbm, mbps) = parse_iw(&text);
            return Self { kind: "wifi".into(), signal_dbm, mbps, interface, gateway: Some(gateway) };
        }
        let mbps = fs::read_to_string(format!("{sys}/speed"))
            .ok()
            .and_then(|s| s.trim().parse::<f64>().ok())
            .filter(|v| *v > 0.0);
        Self { kind: "cable".into(), signal_dbm: None, mbps, interface, gateway: Some(gateway) }
    }

    pub fn rx_bytes(&self) -> u64 {
        fs::read_to_string(format!("/sys/class/net/{}/statistics/rx_bytes", self.interface))
            .ok()
            .and_then(|s| s.trim().parse().ok())
            .unwrap_or(0)
    }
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

fn parse_iw(text: &str) -> (Option<i64>, Option<f64>) {
    let field = |key: &str| {
        text.lines()
            .find_map(|l| l.trim().strip_prefix(key))
            .and_then(|v| v.split_whitespace().next())
    };
    (
        field("signal:").and_then(|v| v.parse().ok()),
        field("rx bitrate:").and_then(|v| v.parse().ok()),
    )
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
    fn reads_signal_and_rate() {
        let text = "Connected to 00:00\n\tsignal: -62 dBm\n\trx bitrate: 206.4 MBit/s 40MHz HE-MCS 4\n";
        assert_eq!(parse_iw(text), (Some(-62), Some(206.4)));
        assert_eq!(parse_iw("Not connected.\n"), (None, None));
    }
}
