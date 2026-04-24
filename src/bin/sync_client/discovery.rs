//! Client-side LAN discovery.
//!
//! Strategy:
//!   1. Browse mDNS-SD for `_mediasync._tcp.local.` — resolves to IP:port.
//!   2. If mDNS yields nothing within the timeout, fall back to listening for
//!      UDP broadcast beacons on BROADCAST_PORT.
//!
//! Returns the first server found as an HTTP URL string.

use std::net::UdpSocket;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use mdns_sd::{ServiceDaemon, ServiceEvent};
use tracing::{debug, info, warn};

const SERVICE_TYPE: &str = "_mediasync._tcp.local.";
const BROADCAST_PORT: u16 = 47721;

/// Try mDNS first, then UDP broadcast. Returns `http://<ip>:<port>` or None.
pub fn find_server(timeout: Duration) -> Option<String> {
    // Spawn both discovery methods concurrently via a shared channel
    let (tx, rx) = mpsc::channel::<String>();

    // ── mDNS browse ──────────────────────────────────────────────────────────
    {
        let tx = tx.clone();
        std::thread::spawn(move || {
            if let Some(url) = mdns_browse(timeout) {
                let _ = tx.send(url);
            }
        });
    }

    // ── UDP broadcast listen ──────────────────────────────────────────────────
    {
        let tx = tx.clone();
        std::thread::spawn(move || {
            if let Some(url) = udp_listen(timeout) {
                let _ = tx.send(url);
            }
        });
    }

    // First one to answer wins
    rx.recv_timeout(timeout + Duration::from_secs(1)).ok()
}

fn mdns_browse(timeout: Duration) -> Option<String> {
    let daemon = match ServiceDaemon::new() {
        Ok(d) => d,
        Err(e) => {
            warn!("mDNS daemon unavailable: {} — will rely on UDP broadcast", e);
            return None;
        }
    };

    let receiver = match daemon.browse(SERVICE_TYPE) {
        Ok(r) => r,
        Err(e) => {
            warn!("mDNS browse failed: {}", e);
            return None;
        }
    };

    info!("mDNS: browsing for {} …", SERVICE_TYPE);
    let deadline = Instant::now() + timeout;

    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            debug!("mDNS browse timed out");
            return None;
        }

        match receiver.recv_timeout(remaining) {
            Ok(ServiceEvent::ServiceResolved(info)) => {
                let addrs = info.get_addresses();
                let port = info.get_port();
                if let Some(addr) = addrs.iter().next() {
                    let url = format!("http://{}:{}", addr, port);
                    info!("mDNS: resolved {} → {}", info.get_fullname(), url);
                    return Some(url);
                }
            }
            Ok(ServiceEvent::ServiceFound(svc_type, fullname)) => {
                debug!("mDNS: found {} ({}), waiting for resolve…", fullname, svc_type);
            }
            Ok(_) => {}
            Err(_) => {
                // Timeout or channel closed
                return None;
            }
        }
    }
}

fn udp_listen(timeout: Duration) -> Option<String> {
    let sock = match UdpSocket::bind(format!("0.0.0.0:{}", BROADCAST_PORT)) {
        Ok(s) => s,
        Err(e) => {
            warn!("UDP broadcast listen bind failed: {}", e);
            return None;
        }
    };

    if let Err(e) = sock.set_read_timeout(Some(Duration::from_secs(1))) {
        warn!("set_read_timeout failed: {}", e);
    }

    info!("UDP: listening for broadcast beacons on port {} …", BROADCAST_PORT);
    let deadline = Instant::now() + timeout;
    let mut buf = [0u8; 256];

    loop {
        if Instant::now() >= deadline {
            debug!("UDP broadcast listen timed out");
            return None;
        }

        match sock.recv_from(&mut buf) {
            Ok((n, src)) => {
                let msg = String::from_utf8_lossy(&buf[..n]);
                // Expected format: "MEDIASYNC <port> <instance_name>\n"
                if let Some(url) = parse_beacon(&msg, src.ip().to_string()) {
                    info!("UDP broadcast: received beacon from {} → {}", src, url);
                    return Some(url);
                }
            }
            Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock
                || e.kind() == std::io::ErrorKind::TimedOut =>
            {
                // Normal timeout on recv, loop again
            }
            Err(e) => {
                warn!("UDP recv error: {}", e);
                return None;
            }
        }
    }
}

fn parse_beacon(msg: &str, src_ip: String) -> Option<String> {
    // "MEDIASYNC <port> <instance_name>\n"
    let line = msg.trim();
    let mut parts = line.splitn(3, ' ');
    if parts.next() != Some("MEDIASYNC") {
        return None;
    }
    let port: u16 = parts.next()?.parse().ok()?;
    Some(format!("http://{}:{}", src_ip, port))
}
