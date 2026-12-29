//! Network measurements: reachability checks and counted-bytes download tests.

use std::hash::{BuildHasher, RandomState};
use std::io::{ErrorKind, Read};
use std::net::{Ipv4Addr, SocketAddr, TcpStream, ToSocketAddrs, UdpSocket};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use crate::db::{Check, DnsReply, Test};
use crate::link::{self, Link};
use crate::suspend::SleepWatch;
use crate::{lock, now};

const TIMEOUT: Duration = Duration::from_secs(3);
const RESEND: Duration = Duration::from_secs(1);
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

/// An A record query for `name`, asking the server to resolve it.
fn dns_packet(id: u16, name: &str) -> Vec<u8> {
    let mut packet = id.to_be_bytes().to_vec();
    packet.extend([1, 0, 0, 1, 0, 0, 0, 0, 0, 0]);
    for label in name.split('.') {
        packet.push(label.len() as u8);
        packet.extend(label.bytes());
    }
    packet.extend([0, 0, 1, 0, 1]);
    packet
}

/// The reply code, or `None` when `reply` does not answer `query`.
fn dns_code(query: &[u8], reply: &[u8]) -> Option<u8> {
    if reply.len() < 12 {
        return None;
    }
    // Servers may leave the question out of an error.
    let code = reply[3] & 0x0f;
    if reply[..2] == query[..2] && reply[2] & 0x80 != 0 && reply[4..6] == [0, 0] && code != 0 {
        return Some(code);
    }
    let question = &query[12..];
    let echoed = reply.get(12..12 + question.len())?;
    (reply[..2] == query[..2]
        && reply[2] & 0x80 != 0
        && reply[4..6] == [0, 1]
        && echoed.eq_ignore_ascii_case(question))
    .then_some(code)
}

/// Asks one DNS server directly, resending once in case a packet went missing.
fn dns_query(server: SocketAddr, name: &str) -> DnsReply {
    let query = dns_packet(RandomState::new().hash_one(name) as u16, name);
    let Ok(socket) = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)) else {
        return DnsReply::NotSent;
    };
    let start = Instant::now();
    if socket.connect(server).and_then(|()| socket.send(&query)).is_err() {
        return DnsReply::NotSent;
    }
    let mut resent = false;
    let mut reply = [0; 512];
    loop {
        let elapsed = start.elapsed();
        if elapsed >= TIMEOUT {
            return DnsReply::TimedOut;
        }
        if !resent && elapsed >= RESEND {
            // The first query is still waiting for its answer, so a failure here is silence.
            let _ = socket.send(&query);
            resent = true;
        }
        let until = if resent { TIMEOUT } else { RESEND };
        let wait = until.saturating_sub(elapsed).max(Duration::from_millis(1));
        if socket.set_read_timeout(Some(wait)).is_err() {
            return DnsReply::NotSent;
        }
        // An ICMP error or a stray packet is not an answer; keep waiting.
        let Ok(n) = socket.recv(&mut reply) else { continue };
        match dns_code(&query, &reply[..n]) {
            Some(0 | 3) => return DnsReply::Answered(start.elapsed().as_secs_f64() * 1000.0),
            Some(_) => return DnsReply::Failed,
            None => {}
        }
    }
}

fn dns_ms() -> Option<f64> {
    static WAITING: AtomicU32 = AtomicU32::new(0);
    // A stuck resolver would otherwise collect one more thread per check. A few are allowed, so
    // that one slow lookup does not count against the next check.
    if WAITING.fetch_add(1, Ordering::Relaxed) >= 4 {
        WAITING.fetch_sub(1, Ordering::Relaxed);
        return None;
    }
    let (tx, rx) = mpsc::channel();
    // The system resolver has no timeout parameter, so wait on it from outside.
    thread::spawn(move || {
        let start = Instant::now();
        let ok = ("speed.cloudflare.com", 443).to_socket_addrs().is_ok_and(|mut a| a.next().is_some());
        WAITING.fetch_sub(1, Ordering::Relaxed);
        let _ = tx.send(ok.then(|| start.elapsed().as_secs_f64() * 1000.0));
    });
    rx.recv_timeout(TIMEOUT).ok().flatten()
}

pub fn check() -> Check {
    let ts = now();
    let link = Link::current();
    let gateway = link.gateway;
    let downloading = lock::is_downloading().ok();
    // A name nobody has asked for before, so no cache can answer for the server.
    let name = format!("p{:016x}.example.com", RandomState::new().hash_one(ts));
    let name = name.as_str();
    thread::scope(|s| {
        let router = s.spawn(move || {
            gateway.map_or(DnsReply::NotMeasured, |g| dns_query((g, 53).into(), name))
        });
        let public = s.spawn(move || dns_query((Ipv4Addr::new(8, 8, 8, 8), 53).into(), name));
        let gw = s.spawn(move || gateway.and_then(|g| tcp_ms((g, 80).into())));
        let a = s.spawn(|| tcp_ms((Ipv4Addr::new(1, 1, 1, 1), 443).into()));
        let b = s.spawn(|| tcp_ms((Ipv4Addr::new(8, 8, 8, 8), 443).into()));
        let dns_ms = dns_ms();
        let gateway_ms = gw.join().ok().flatten();
        let inet_a_ms = a.join().ok().flatten();
        let inet_b_ms = b.join().ok().flatten();
        let dns_router = router.join().unwrap_or_default();
        let dns_public = public.join().unwrap_or_default();
        // Read again only now, so a test that started during the probes is seen.
        let during_test =
            downloading.zip(lock::is_downloading().ok()).map(|(before, after)| before || after);
        Check {
            ts,
            gateway_ms,
            inet_a_ms,
            inet_b_ms,
            dns_ms,
            link,
            dns_router,
            dns_public,
            during_test,
            on_ac: link::on_ac(),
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
    let mut watch = SleepWatch::start();
    // Only marks overlapping checks, so a lock failure does not stop the test.
    let marker = lock::start_download();
    let d = download(endpoint.url, Duration::from_secs(secs));
    drop(marker);
    let slept = !watch.slept().is_zero();
    let received = link.rx_bytes().saturating_sub(before);
    // Wi-Fi lowers its rate when idle, so read it again straight after the download.
    let after = Link::current();
    let moved = !after.same_as(&link);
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
        error: slept
            .then(|| "the laptop slept during the test".into())
            .or(d.error)
            .or_else(|| moved.then(|| "network link changed".into())),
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

    /// A DNS server that ignores the first `ignore` queries and then replies with `rcode`,
    /// spoiling the id when `wrong_id` is set.
    fn dns_server(ignore: usize, rcode: u8, wrong_id: bool) -> SocketAddr {
        let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
        let addr = socket.local_addr().unwrap();
        thread::spawn(move || {
            let mut buf = [0; 512];
            for seen in 0.. {
                let Ok((n, from)) = socket.recv_from(&mut buf) else { break };
                if seen < ignore {
                    continue;
                }
                let mut reply = buf[..n].to_vec();
                reply[0] ^= u8::from(wrong_id);
                reply[2] |= 0x80;
                reply[3] = 0x80 | rcode;
                socket.send_to(&reply, from).unwrap();
            }
        });
        addr
    }

    #[test]
    fn any_lookup_result_is_an_answer_and_a_server_error_is_not() {
        let ask = |rcode| dns_query(dns_server(0, rcode, false), "a1.example.com");
        assert!(matches!(ask(0), DnsReply::Answered(_)));
        assert!(matches!(ask(3), DnsReply::Answered(_)));
        assert_eq!(ask(2), DnsReply::Failed);
    }

    #[test]
    fn an_error_without_the_question_still_counts() {
        let query = dns_packet(7, "a1.example.com");
        let header = |code: u8| [query[0], query[1], 0x81, 0x80 | code, 0, 0, 0, 0, 0, 0, 0, 0];
        assert_eq!(dns_code(&query, &header(2)), Some(2));
        assert_eq!(dns_code(&query, &header(0)), None);
        assert_eq!(dns_code(&query, &[]), None);
    }

    #[test]
    fn a_reply_with_the_wrong_id_is_silence() {
        let reply = dns_query(dns_server(0, 0, true), "a1.example.com");
        assert_eq!(reply, DnsReply::TimedOut);
    }

    #[test]
    fn a_lost_query_is_sent_again() {
        let reply = dns_query(dns_server(1, 0, false), "a1.example.com");
        assert!(matches!(reply, DnsReply::Answered(ms) if ms >= 1000.0), "{reply:?}");
    }

    #[test]
    fn server_refusal_is_an_error_not_a_speed() {
        let d = download(&serve("429 Too Many Requests", 0, 0), Duration::from_secs(2));
        assert!(d.error.is_some());
        assert_eq!(d.total_bytes, 0);
    }
}
