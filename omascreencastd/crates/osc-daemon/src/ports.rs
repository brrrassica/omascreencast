//! GameStream port preflight (M6-T6).
//!
//! A host that binds the HTTPS port and then fails on RTSP leaves the user with
//! half a server and an error that names no port. This module checks the whole
//! inbound set **before** anything starts, so a conflict is reported once, with
//! the exact port and transport, and the daemon exits instead of half-binding.
//!
//! Port `0` means "ask the OS" and is never a conflict.

use std::net::{Ipv4Addr, TcpListener, UdpSocket};

/// How a GameStream port is used.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Transport {
    /// A TCP listener.
    Tcp,
    /// A UDP socket.
    Udp,
}

impl Transport {
    /// The name used in messages.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Tcp => "tcp",
            Self::Udp => "udp",
        }
    }
}

/// One port the host needs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PortSpec {
    /// Port number; `0` asks the OS and is always free.
    pub port: u16,
    /// TCP or UDP.
    pub transport: Transport,
    /// What the port is for, shown in the conflict message.
    pub purpose: &'static str,
}

impl PortSpec {
    /// Build a spec.
    #[must_use]
    pub const fn new(port: u16, transport: Transport, purpose: &'static str) -> Self {
        Self {
            port,
            transport,
            purpose,
        }
    }
}

/// Why a port could not be used.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PortProblem {
    /// Something else is already listening.
    InUse,
    /// Binding failed for another reason.
    Other(String),
}

impl std::fmt::Display for PortProblem {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InUse => f.write_str("already in use"),
            Self::Other(reason) => write!(f, "{reason}"),
        }
    }
}

/// One unusable port.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PortConflict {
    /// The port that could not be bound.
    pub spec: PortSpec,
    /// Why it could not be bound.
    pub problem: PortProblem,
}

impl std::fmt::Display for PortConflict {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} port {} ({}): {}",
            self.spec.transport.as_str(),
            self.spec.port,
            self.spec.purpose,
            self.problem
        )
    }
}

/// The inbound set for a GameStream host, in the order the daemon binds it.
///
/// Only ports the host actually binds are included. Video and audio RTP go to
/// the client's ports, negotiated in `SETUP`, so a process on the host using
/// the conventional client ports is not a conflict.
#[must_use]
pub fn gamestream_ports(https: u16, http: u16, rtsp: u16, control: u16) -> Vec<PortSpec> {
    vec![
        PortSpec::new(https, Transport::Tcp, "HTTPS control"),
        PortSpec::new(http, Transport::Tcp, "plaintext discovery"),
        PortSpec::new(rtsp, Transport::Tcp, "RTSP"),
        PortSpec::new(control, Transport::Udp, "control channel"),
    ]
}

/// Bind every port on `bind` briefly and collect the conflicts.
///
/// The probe sockets are dropped before returning, so this is a preflight, not
/// a reservation: the daemon's real bind follows immediately and would still
/// fail cleanly if another process won the race.
#[must_use]
pub fn check_ports(bind: Ipv4Addr, specs: &[PortSpec]) -> Vec<PortConflict> {
    let mut conflicts = Vec::new();
    for spec in specs {
        if spec.port == 0 {
            continue;
        }
        let result = match spec.transport {
            Transport::Tcp => TcpListener::bind((bind, spec.port)).map(drop),
            Transport::Udp => UdpSocket::bind((bind, spec.port)).map(drop),
        };
        if let Err(error) = result {
            let problem = match error.kind() {
                std::io::ErrorKind::AddrInUse => PortProblem::InUse,
                _ => PortProblem::Other(error.to_string()),
            };
            conflicts.push(PortConflict {
                spec: *spec,
                problem,
            });
        }
    }
    conflicts
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_free_port_reports_no_conflict() {
        // Port 0 asks the OS, and ephemeral binds are reliably free.
        assert!(
            check_ports(
                Ipv4Addr::LOCALHOST,
                &[PortSpec::new(0, Transport::Tcp, "test")]
            )
            .is_empty()
        );
    }

    #[test]
    fn an_occupied_tcp_port_is_reported() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let conflicts = check_ports(
            Ipv4Addr::LOCALHOST,
            &[PortSpec::new(port, Transport::Tcp, "HTTPS")],
        );
        assert_eq!(conflicts.len(), 1);
        assert_eq!(conflicts[0].spec.port, port);
        assert_eq!(conflicts[0].problem, PortProblem::InUse);
        assert!(conflicts[0].to_string().contains("HTTPS"));
    }

    #[test]
    fn an_occupied_udp_port_is_reported() {
        let socket = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = socket.local_addr().unwrap().port();
        let conflicts = check_ports(
            Ipv4Addr::LOCALHOST,
            &[PortSpec::new(port, Transport::Udp, "video")],
        );
        assert_eq!(conflicts.len(), 1);
        assert_eq!(conflicts[0].problem, PortProblem::InUse);
    }

    #[test]
    fn every_conflict_is_collected_not_just_the_first() {
        let tcp = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let udp = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let conflicts = check_ports(
            Ipv4Addr::LOCALHOST,
            &[
                PortSpec::new(tcp.local_addr().unwrap().port(), Transport::Tcp, "a"),
                PortSpec::new(udp.local_addr().unwrap().port(), Transport::Udp, "b"),
            ],
        );
        assert_eq!(conflicts.len(), 2);
    }
}
