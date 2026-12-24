//! Opt-in LAN console discovery: scan local /24 for FTP port 21 (rate-limited).

use std::io::Read;
use std::net::{Ipv4Addr, SocketAddr, TcpStream};
use std::time::Duration;

use serde::Serialize;

use crate::ftp;

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct DiscoveredConsole {
    pub host: String,
    pub port: u16,
    pub banner: String,
}

const TIMEOUT: Duration = Duration::from_millis(500);
/// A console that's busy (loading a game) can take a moment to greet.
const GREETING: Duration = Duration::from_millis(1500);

/// Guess this machine's IPv4 address (best effort).
pub fn local_ipv4() -> Option<Ipv4Addr> {
    let s = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    s.connect("8.8.8.8:80").ok()?;
    s.local_addr().ok().and_then(|a| match a.ip() {
        std::net::IpAddr::V4(v) => Some(v),
        _ => None,
    })
}

/// Hosts tried at the same time. One by one, a /24 of unused addresses took a minute and a half.
const AT_ONCE: usize = 16;

/// Scan `base.1` … `base.254` except `skip_host` (usually this machine), a few at a time. LAN only.
pub fn discover(base: Ipv4Addr, skip_host: Option<Ipv4Addr>, port: u16) -> Vec<DiscoveredConsole> {
    if !ftp::is_lan_ip(base) {
        return vec![];
    }
    let o = base.octets();
    let hosts: Vec<Ipv4Addr> = (1u8..=254)
        .map(|last| Ipv4Addr::new(o[0], o[1], o[2], last))
        .filter(|ip| skip_host != Some(*ip) && ftp::is_lan_ip(*ip))
        .collect();
    scan(&hosts, port)
}

fn scan(hosts: &[Ipv4Addr], port: u16) -> Vec<DiscoveredConsole> {
    use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
    let next = AtomicUsize::new(0);
    let found = std::sync::Mutex::new(Vec::<(usize, DiscoveredConsole)>::new());
    std::thread::scope(|sc| {
        for _ in 0..AT_ONCE.min(hosts.len()) {
            sc.spawn(|| loop {
                let i = next.fetch_add(1, Relaxed);
                let Some(ip) = hosts.get(i) else { break };
                if let Some(c) = probe(*ip, port) {
                    found.lock().unwrap_or_else(|p| p.into_inner()).push((i, c));
                }
            });
        }
    });
    let mut v = found.into_inner().unwrap_or_else(|p| p.into_inner());
    v.sort_by_key(|(i, _)| *i);
    v.into_iter().map(|(_, c)| c).take(8).collect()
}

fn probe(ip: Ipv4Addr, port: u16) -> Option<DiscoveredConsole> {
    let addr = SocketAddr::new(std::net::IpAddr::V4(ip), port);
    let mut s = TcpStream::connect_timeout(&addr, TIMEOUT).ok()?;
    s.set_read_timeout(Some(GREETING)).ok();
    let mut buf = [0u8; 256];
    let n = s.read(&mut buf).unwrap_or(0);
    let banner = String::from_utf8_lossy(&buf[..n]).trim().to_string();
    (banner.starts_with("220") || banner.to_ascii_lowercase().contains("ftp")).then(|| {
        DiscoveredConsole {
            host: ip.to_string(),
            port,
            banner,
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn skips_non_lan_base() {
        assert!(discover("8.8.8.8".parse().unwrap(), None, 21).is_empty());
    }

    /// Every host is tried once and only the FTP server is reported (loopback stands in for a LAN).
    #[test]
    fn finds_the_ftp_server_among_other_hosts() {
        use std::io::Write;
        let l = std::net::TcpListener::bind("127.0.0.7:0").unwrap();
        let port = l.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for mut c in l.incoming().flatten() {
                let _ = c.write_all(b"220 Aurora\r\n");
            }
        });
        let hosts: Vec<Ipv4Addr> = (1..=40).map(|n| Ipv4Addr::new(127, 0, 0, n)).collect();
        let v = scan(&hosts, port);
        assert_eq!(v.iter().map(|c| c.host.as_str()).collect::<Vec<_>>(), ["127.0.0.7"]);
    }
}
