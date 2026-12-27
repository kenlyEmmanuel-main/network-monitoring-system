//! Network measurements: reachability checks and counted-bytes download tests.

use std::io::{ErrorKind, Read};
use std::net::{Ipv4Addr, SocketAddr, TcpStream, ToSocketAddrs};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use crate::db::{Check, Test};
use crate::link::Link;
use crate::now;

const TIMEOUT: Duration = Duration::from_secs(3);
const STREAMS: usize = 4;
/// Excluded from the measured window so TCP ramp-up does not lower the result.
const RAMP_UP: Duration = Duration::from_secs(1);
/// A download silent for this long at the end is a dead connection, not a slow one.
const STALL: Duration = Duration::from_millis(1500);

pub struct Endpoint {
    pub name: &'static str,
    pub url: &'static str,
}

pub const ENDPOINTS: [Endpoint; 2] = [
    Endpoint { name: "cloudflare", url: "https://speed.cloudflare.com/__down?bytes=50000000" },
    Endpoint { name: "kernel.org", url: "https://cdn.kernel.org/pub/linux/kernel/v6.x/linux-6.7.4.tar.xz" },
];

/// Time to a TCP answer. A refused connection still proves the host is reachable.
fn tcp_ms(addr: SocketAddr) -> Option<f64> {
    let start = Instant::now();
    match TcpStream::connect_timeout(&addr, TIMEOUT) {
        Ok(_) => {}
        Err(e) if e.kind() == ErrorKind::ConnectionRefused => {}
        Err(_) => return None,
    }
    Some(start.elapsed().as_secs_f64() * 1000.0)
}

fn dns_ms() -> Option<f64> {
    let (tx, rx) = mpsc::channel();
    // The system resolver has no timeout parameter, so wait on it from outside.
    thread::spawn(move || {
        let start = Instant::now();
        let ok = ("speed.cloudflare.com", 443).to_socket_addrs().is_ok_and(|mut a| a.next().is_some());
        let _ = tx.send(ok.then(|| start.elapsed().as_secs_f64() * 1000.0));
    });
    rx.recv_timeout(TIMEOUT).ok().flatten()
}

pub fn check() -> Check {
    let ts = now();
    let link = Link::current();
    let gateway = link.gateway;
    thread::scope(|s| {
        let gw = s.spawn(move || gateway.and_then(|g| tcp_ms((g, 80).into())));
        let a = s.spawn(|| tcp_ms((Ipv4Addr::new(1, 1, 1, 1), 443).into()));
        let b = s.spawn(|| tcp_ms((Ipv4Addr::new(8, 8, 8, 8), 443).into()));
        let dns_ms = dns_ms();
        Check {
            ts,
            gateway_ms: gw.join().ok().flatten(),
            inet_a_ms: a.join().ok().flatten(),
            inet_b_ms: b.join().ok().flatten(),
            dns_ms,
            link,
        }
    })
}

#[derive(Debug, Default)]
struct Download {
    total_bytes: u64,
    window_bytes: u64,
    window_ms: u64,
    cuts: u32,
    error: Option<String>,
}

fn agent(timeout: Duration) -> ureq::Agent {
    ureq::Agent::config_builder().timeout_global(Some(timeout)).build().into()
}

/// Downloads until told to stop, reconnecting when the network breaks the connection.
fn stream(
    url: &str,
    deadline: Instant,
    count: &AtomicU64,
    cuts: &AtomicU32,
    stop: &AtomicBool,
) -> Result<(), String> {
    let agent = agent(deadline.saturating_duration_since(Instant::now()) + TIMEOUT);
    let mut buf = vec![0; 64 * 1024];
    while !stop.load(Ordering::Relaxed) {
        let response = agent.get(url).call().map_err(|e| e.to_string())?;
        let mut body = response.into_body().into_reader();
        while !stop.load(Ordering::Relaxed) {
            match body.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    count.fetch_add(n as u64, Ordering::Relaxed);
                }
                Err(_) => {
                    if !stop.load(Ordering::Relaxed) {
                        cuts.fetch_add(1, Ordering::Relaxed);
                        thread::sleep(Duration::from_millis(100));
                    }
                    break;
                }
            }
        }
    }
    Ok(())
}

fn download(url: &str, length: Duration) -> Download {
    let count = AtomicU64::new(0);
    let cuts = AtomicU32::new(0);
    let stop = AtomicBool::new(false);
    let error = Mutex::new(None);
    let start = Instant::now();
    let deadline = start + length;
    let mut result = Download::default();
    let mut stalled = false;
    thread::scope(|s| {
        for _ in 0..STREAMS {
            s.spawn(|| {
                if let Err(e) = stream(url, deadline, &count, &cuts, &stop)
                    // Failures after the deadline are streams being cut off, not faults.
                    && !stop.load(Ordering::Relaxed)
                {
                    error.lock().unwrap().get_or_insert(e);
                }
            });
        }
        thread::sleep(RAMP_UP);
        let (window_start, before) = (Instant::now(), count.load(Ordering::Relaxed));
        let (mut seen, mut progress) = (before, window_start);
        while Instant::now() < deadline {
            thread::sleep(Duration::from_millis(100));
            let total = count.load(Ordering::Relaxed);
            if total != seen {
                (seen, progress) = (total, Instant::now());
            }
        }
        stalled = progress.elapsed() >= STALL.min(length.saturating_sub(RAMP_UP) / 2);
        result.window_bytes = count.load(Ordering::Relaxed) - before;
        result.window_ms = window_start.elapsed().as_millis() as u64;
        stop.store(true, Ordering::Relaxed);
    });
    result.total_bytes = count.into_inner();
    result.cuts = cuts.into_inner();
    result.error = error.into_inner().unwrap();
    if result.error.is_none() && (stalled || result.total_bytes == 0) {
        result.error = Some("data stopped arriving".into());
    }
    result
}

/// The network Cloudflare sees this connection come from. Upstreams can differ per
/// destination, so this is only meaningful for the Cloudflare endpoint.
fn upstream() -> Option<String> {
    let agent = agent(TIMEOUT);
    let get = |url: &str| agent.get(url).call().ok()?.into_body().read_to_string().ok();
    let trace = get("https://speed.cloudflare.com/cdn-cgi/trace")?;
    let ip = trace.lines().find_map(|l| l.strip_prefix("ip="))?;
    let org = get(&format!("https://ipinfo.io/{ip}/org"))?;
    Some(org.trim().to_owned()).filter(|o| !o.is_empty())
}

pub fn speed_test(endpoint: &Endpoint, secs: u64, origin: &str, confirms: Option<i64>) -> Test {
    let ts = now();
    let mut link = Link::current();
    let before = link.rx_bytes();
    let d = download(endpoint.url, Duration::from_secs(secs));
    let received = link.rx_bytes().saturating_sub(before);
    // Wi-Fi lowers its rate when idle, so read it again straight after the download.
    let after = Link::current();
    let moved = after.interface != link.interface;
    if !moved {
        link.mbps = link.mbps.into_iter().chain(after.mbps).reduce(f64::max);
    }
    // The interface also counts packet headers, about 6% on top of the payload.
    let own = d.total_bytes + d.total_bytes * 6 / 100;
    Test {
        id: 0,
        ts,
        origin: origin.into(),
        confirms,
        endpoint: endpoint.name.into(),
        total_bytes: d.total_bytes,
        window_bytes: d.window_bytes,
        window_ms: d.window_ms,
        other_bytes: received.saturating_sub(own),
        cuts: d.cuts,
        error: d.error.or_else(|| moved.then(|| "network link changed".into())),
        link,
        upstream: (endpoint.name == "cloudflare").then(upstream).flatten(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::net::TcpListener;

    /// Serves every connection `chunk` bytes per 20 ms, or a bare status line,
    /// hanging up after `writes` chunks.
    fn serve(status: &'static str, chunk: usize, writes: usize) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        thread::spawn(move || {
            for conn in listener.incoming() {
                thread::spawn(move || {
                    let mut conn = conn.unwrap();
                    let _ = conn.read(&mut [0; 1024]);
                    let length = if chunk == 0 { 0 } else { 1_000_000_000 };
                    let _ = write!(conn, "HTTP/1.1 {status}\r\nContent-Length: {length}\r\n\r\n");
                    let data = vec![0; chunk];
                    let mut left = writes;
                    while chunk > 0 && left > 0 && conn.write_all(&data).is_ok() {
                        left -= 1;
                        thread::sleep(Duration::from_millis(20));
                    }
                });
            }
        });
        url
    }

    #[test]
    fn measures_the_bytes_it_received() {
        // 4 streams x 25 kB per 20 ms is at most 40 Mbps.
        let d = download(&serve("200 OK", 25_000, usize::MAX), Duration::from_secs(3));
        let mbps = d.window_bytes as f64 * 8.0 / d.window_ms as f64 / 1000.0;
        assert!(d.error.is_none(), "{:?}", d.error);
        assert!((20.0..=44.0).contains(&mbps), "{mbps}");
        assert!(d.total_bytes > d.window_bytes);
    }

    #[test]
    fn broken_connections_are_counted_and_retried() {
        let d = download(&serve("200 OK", 25_000, 25), Duration::from_secs(3));
        assert!(d.error.is_none(), "{:?}", d.error);
        assert!(d.cuts >= 4, "{}", d.cuts);
        assert!(d.window_bytes > 1_000_000);
    }

    #[test]
    fn server_refusal_is_an_error_not_a_speed() {
        let d = download(&serve("429 Too Many Requests", 0, 0), Duration::from_secs(2));
        assert!(d.error.is_some());
        assert_eq!(d.total_bytes, 0);
    }
}
