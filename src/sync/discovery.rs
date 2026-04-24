//! mDNS-SD service registration for the media sync server.
//!
//! Registers `_mediasync._tcp.local.` so clients on the LAN can find
//! the server without any manual IP configuration. No reelcast-specific
//! types leak into this module — it only needs a port and a hostname.

use mdns_sd::{ServiceDaemon, ServiceInfo};
use tracing::{info, warn};

/// Service type used for discovery. Clients browse for this.
pub const SERVICE_TYPE: &str = "_mediasync._tcp.local.";

/// UDP broadcast port used as fallback when mDNS is unavailable.
pub const BROADCAST_PORT: u16 = 47721;

/// Advertise this server over mDNS-SD.
///
/// Returns the daemon handle — keep it alive for the duration of the process.
/// Dropping it deregisters the service.
pub fn advertise(hostname: &str, port: u16, instance_name: &str) -> Option<ServiceDaemon> {
    let daemon = match ServiceDaemon::new() {
        Ok(d) => d,
        Err(e) => {
            warn!("mDNS daemon failed to start: {} — discovery will use UDP broadcast only", e);
            return None;
        }
    };

    // TXT record: version + port hint for the client
    let properties = [
        ("version", env!("CARGO_PKG_VERSION")),
        ("port", &port.to_string()),
    ];

    let fqdn_host = if hostname.ends_with('.') {
        hostname.to_string()
    } else {
        format!("{}.", hostname)
    };

    let info = match ServiceInfo::new(
        SERVICE_TYPE,
        instance_name,
        &fqdn_host,
        (),   // let mdns-sd resolve local IPs
        port,
        &properties[..],
    ) {
        Ok(i) => i,
        Err(e) => {
            warn!("mDNS ServiceInfo construction failed: {}", e);
            return None;
        }
    };

    match daemon.register(info) {
        Ok(_) => info!(
            "mDNS: advertising {} as \"{}\" on port {}",
            SERVICE_TYPE, instance_name, port
        ),
        Err(e) => {
            warn!("mDNS register failed: {}", e);
            return None;
        }
    }

    Some(daemon)
}

/// Spawn a UDP broadcast beacon as fallback for networks where mDNS multicast
/// is filtered. Sends a short announce packet every 5 seconds to the subnet
/// broadcast address on BROADCAST_PORT.
///
/// Payload: `MEDIASYNC <port> <instance_name>\n`
pub fn spawn_broadcast_beacon(port: u16, instance_name: String) {
    std::thread::spawn(move || {
        use std::net::UdpSocket;
        let sock = match UdpSocket::bind("0.0.0.0:0") {
            Ok(s) => s,
            Err(e) => {
                warn!("UDP broadcast socket failed: {}", e);
                return;
            }
        };
        if let Err(e) = sock.set_broadcast(true) {
            warn!("UDP set_broadcast failed: {}", e);
            return;
        }
        let msg = format!("MEDIASYNC {} {}\n", port, instance_name);
        let addr = format!("255.255.255.255:{}", BROADCAST_PORT);
        info!("UDP broadcast beacon → {} every 5s", addr);
        loop {
            let _ = sock.send_to(msg.as_bytes(), &addr);
            std::thread::sleep(std::time::Duration::from_secs(5));
        }
    });
}
