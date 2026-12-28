//! Notices when the PC wakes from sleep or moves to another network, so the receiver can restart and
//! announce itself again (UxPlay only advertises on the addresses it saw at startup).

use std::net::{IpAddr, UdpSocket};
use std::time::Duration;

/// Why the receiver should restart.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Restart {
    Resumed,
    NetworkChanged { from: Option<IpAddr>, to: Option<IpAddr> },
}

/// One observation by the watcher.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Sample {
    /// Wall-clock time that passed since the previous sample (the watcher ticks every few seconds;
    /// a much larger gap means the machine was asleep).
    pub wall_gap: Duration,
    pub primary_ip: Option<IpAddr>,
}

/// A wall-clock gap longer than this between ticks means the PC was asleep.
pub const SLEEP_GAP: Duration = Duration::from_secs(20);

/// Remember offline samples too, so reconnecting at the same address is a change.
pub fn decide(ip: &mut Option<IpAddr>, now: Sample) -> Option<Restart> {
    let from = std::mem::replace(ip, now.primary_ip);
    now.primary_ip?;
    if now.wall_gap >= SLEEP_GAP {
        Some(Restart::Resumed)
    } else if from != now.primary_ip {
        Some(Restart::NetworkChanged { from, to: now.primary_ip })
    } else {
        None
    }
}

/// UDP connect picks a route without sending packets.
fn route(bind: &str, destination: &str) -> Option<IpAddr> {
    let socket = UdpSocket::bind(bind).ok()?;
    socket.connect(destination).ok()?;
    let ip = socket.local_addr().ok()?.ip();
    (!ip.is_unspecified()).then_some(ip)
}

pub fn primary_ip() -> Option<IpAddr> {
    route("0.0.0.0:0", "192.0.2.1:9").or_else(|| route("[::]:0", "[2001:db8::1]:9"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    const HOME: Option<IpAddr> = Some(IpAddr::V4(Ipv4Addr::new(192, 168, 1, 199)));
    const CAFE: Option<IpAddr> = Some(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 23)));
    const TICK: Duration = Duration::from_secs(3);

    #[test]
    fn nothing_happens_on_a_normal_tick() {
        let mut ip = HOME;
        assert_eq!(decide(&mut ip, Sample { wall_gap: TICK, primary_ip: HOME }), None);
    }

    #[test]
    fn a_long_wall_clock_gap_means_the_pc_slept() {
        let mut ip = HOME;
        assert_eq!(decide(&mut ip, Sample { wall_gap: Duration::from_secs(600), primary_ip: HOME }), Some(Restart::Resumed));
    }

    #[test]
    fn a_new_primary_address_means_a_new_network() {
        let mut ip = HOME;
        assert_eq!(
            decide(&mut ip, Sample { wall_gap: TICK, primary_ip: CAFE }),
            Some(Restart::NetworkChanged { from: HOME, to: CAFE })
        );
    }

    #[test]
    fn reconnecting_with_the_same_ip_restarts_once() {
        let mut ip = HOME;
        assert_eq!(decide(&mut ip, Sample { wall_gap: TICK, primary_ip: None }), None);
        assert_eq!(decide(&mut ip, Sample { wall_gap: SLEEP_GAP, primary_ip: None }), None);
        assert_eq!(decide(&mut ip, Sample { wall_gap: TICK, primary_ip: HOME }),
            Some(Restart::NetworkChanged { from: None, to: HOME }));
        assert_eq!(decide(&mut ip, Sample { wall_gap: TICK, primary_ip: HOME }), None);
    }

    #[test]
    fn the_ipv6_probe_uses_an_ipv6_source() {
        if UdpSocket::bind("[::1]:0").is_ok() {
            assert_eq!(route("[::]:0", "[::1]:9"), Some(IpAddr::V6(std::net::Ipv6Addr::LOCALHOST)));
        }
    }

    #[test]
    fn waking_on_a_different_network_is_reported_as_a_resume() {
        let mut ip = HOME;
        assert_eq!(decide(&mut ip, Sample { wall_gap: Duration::from_secs(3600), primary_ip: CAFE }), Some(Restart::Resumed));
    }

    #[test]
    fn primary_ip_is_a_real_local_address_when_online() {
        // Can't assume a network in every environment; only check what we get is sane.
        if let Some(ip) = primary_ip() {
            assert!(!ip.is_unspecified() && !ip.is_multicast());
        }
    }
}
