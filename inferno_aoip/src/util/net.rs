use log::{error, info, warn};

use std::net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4};
use tokio::{net::UdpSocket, select, sync::broadcast::Receiver};

pub const MTU: usize = 1500;
const PACKET_BUFFER_SIZE: usize = MTU;
pub const MAX_PAYLOAD_BYTES: usize = 1400; // ???

pub struct ReceiveBuffer {
  buff: [u8; PACKET_BUFFER_SIZE],
}

impl ReceiveBuffer {
  pub fn new() -> Self {
    Self { buff: [0u8; PACKET_BUFFER_SIZE] }
  }
}

pub struct UdpSocketWrapper {
  socket: Option<UdpSocket>,
  listen_addr: Ipv4Addr,
  listen_port: u16,
  shutdown: Receiver<()>,
  dowork: bool,
  recv_buff: [u8; PACKET_BUFFER_SIZE],
}

impl UdpSocketWrapper {
  /// Listens on `listen_addr` (default: all addresses) and `listen_port` (0: any free port).
  pub async fn bind(
    listen_addr: Option<Ipv4Addr>,
    listen_port: u16,
    shutdown: Receiver<()>,
  ) -> std::io::Result<UdpSocketWrapper> {
    let listen_addr = listen_addr.unwrap_or(Ipv4Addr::new(0, 0, 0, 0));
    let socket = UdpSocket::bind(SocketAddr::new(std::net::IpAddr::V4(listen_addr), listen_port)).await?;
    let listen_port = socket.local_addr()?.port();
    Ok(UdpSocketWrapper {
      listen_addr,
      socket: Some(socket),
      listen_port,
      shutdown,
      dowork: true,
      recv_buff: [0; PACKET_BUFFER_SIZE],
    })
  }

  pub fn should_work(&self) -> bool {
    self.dowork
  }

  pub fn port(&self) -> u16 {
    self.listen_port
  }

  pub async fn recv<'a>(&mut self, recv_buff: &'a mut ReceiveBuffer) -> Option<(SocketAddr, &'a [u8])> {
    let socket = match &self.socket {
      Some(s) => s,
      None => {
        return None;
      }
    };
    select! {
      r = socket.recv_from(&mut recv_buff.buff) => {
        match r {
          Ok((len_recv, src)) => {
            return Some((src, &recv_buff.buff[..len_recv]));
          },
          Err(e) => {
            error!("error receiving from socket: {e:?}");
            return None;
          }
        }
      },
      _ = self.shutdown.recv() => {
        self.dowork = false;
        return None;
      }
    };
  }

  pub async fn send(&self, dst: &SocketAddr, packet: &[u8]) {
    let socket = match &self.socket {
      Some(s) => s,
      None => {
        info!("shutting down, discarding message to send");
        return;
      }
    };
    if let Err(e) = socket.send_to(packet, dst).await {
      error!("send error (ignoring): {e:?}");
    }
  }
}

pub async fn create_tokio_udp_socket(self_ip: Ipv4Addr) -> tokio::io::Result<(UdpSocket, u16)> {
  let socket = UdpSocket::bind(SocketAddr::new(IpAddr::V4(self_ip), 0)).await?;
  let port = socket.local_addr()?.port();
  return Ok((socket, port));
}

pub fn create_mio_udp_socket(self_ip: Ipv4Addr) -> std::io::Result<(mio::net::UdpSocket, u16)> {
  let socket = mio::net::UdpSocket::bind(SocketAddr::new(IpAddr::V4(self_ip), 0))?;
  let port = socket.local_addr()?.port();
  return Ok((socket, port));
}

/// DSCP priority marks as Dante devices use them, for switches that favour marked packets: EF for audio,
/// CS7 for PTP's time-critical messages.
pub const DSCP_AUDIO: u32 = 46;
pub const DSCP_PTP: u32 = 56;

/// Marks the packets sent from `socket` with priority `dscp`. Without the mark they're sent just the same, so
/// failing to set it isn't an error. Windows 11 24H2 applies the mark. Windows 10 and Server 2022 accept it, but
/// send the packets unmarked: only a policy can mark them there (see README, Networking).
pub fn set_dscp(socket: &std::net::UdpSocket, dscp: u32) {
  // the upper 6 bits of the byte that was once the type of service
  let set = |dscp: u32| socket2::SockRef::from(socket).set_tos_v4(dscp << 2);
  // Windows 11 lets only administrators use CS7: EF is the next best
  if let Err(e) = set(dscp).or_else(|_| set(DSCP_AUDIO)) {
    warn!("can't mark packets with DSCP {dscp}: {e}");
  }
}

#[cfg(test)]
mod dscp_tests {
  use super::*;

  /// The clock's mark, or the next best, also without administrator rights.
  #[test]
  fn clock_packets_are_marked_by_any_user() {
    let socket = std::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    set_dscp(&socket, DSCP_PTP);
    let dscp = socket2::SockRef::from(&socket).tos_v4().unwrap() >> 2;
    assert!([DSCP_PTP, DSCP_AUDIO].contains(&dscp), "sent with {dscp}");
  }
}

/// A non-blocking socket receiving multicast group `group` on the interface with address `interface_ip`.
/// Other sockets on this host (other devices, other software) can receive the same group and port too.
pub fn multicast_receiver(
  group: SocketAddrV4,
  interface_ip: Ipv4Addr,
) -> std::io::Result<std::net::UdpSocket> {
  use socket2::{Domain, Socket, Type};
  let socket = Socket::new(Domain::IPV4, Type::DGRAM, None)?;
  // each receiver gets a copy of the group's packets
  socket.set_reuse_address(true)?;
  // Windows can't bind to a multicast address, and macOS lets processes without root privileges bind ports
  // below 1024 (PTP's) only to the unspecified address: those receive other joined groups' packets on this
  // port too (and unicast)
  let unspecified = cfg!(windows) || (cfg!(target_os = "macos") && group.port() < 1024);
  if unspecified {
    // on macOS several sockets bound to the unspecified address share a port only with SO_REUSEPORT
    #[cfg(target_os = "macos")]
    socket.set_reuse_port(true)?;
    socket.bind(&SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, group.port()).into())?;
  } else {
    // bound to the group address: only this group's packets, not other groups' on the same port
    socket.bind(&group.into())?;
  }
  socket.join_multicast_v4(group.ip(), &interface_ip)?;
  socket.set_nonblocking(true)?;
  Ok(socket.into())
}

#[cfg(test)]
mod multicast_tests {
  use super::*;
  use std::time::{Duration, Instant};

  /// Two receivers of `group` on the loopback interface, both getting a packet sent to it.
  fn two_receivers_get(group: SocketAddrV4) {
    let lo = Ipv4Addr::LOCALHOST;
    let a = multicast_receiver(group, lo).expect("first receiver");
    let b = multicast_receiver(group, lo).expect("second receiver of the same group and port");

    let sender = socket2::Socket::new(socket2::Domain::IPV4, socket2::Type::DGRAM, None).unwrap();
    sender.bind(&SocketAddrV4::new(lo, 0).into()).unwrap();
    sender.set_multicast_if_v4(&lo).unwrap();
    sender.set_multicast_loop_v4(true).unwrap();
    sender.send_to(b"media", &group.into()).unwrap();

    for (name, socket) in [("first", &a), ("second", &b)] {
      let mut buf = [0u8; 16];
      let deadline = Instant::now() + Duration::from_secs(2);
      loop {
        match socket.recv(&mut buf) {
          Ok(n) => {
            assert_eq!(&buf[..n], b"media");
            break;
          }
          Err(e) if e.kind() == std::io::ErrorKind::WouldBlock && Instant::now() < deadline => {
            std::thread::sleep(Duration::from_millis(10));
          }
          Err(e) => panic!("{name} receiver got nothing: {e}"),
        }
      }
    }
  }

  /// Several devices (or other software) on one host receive the same multicast flow.
  #[test]
  fn two_receivers_of_one_multicast_group_on_one_host() {
    two_receivers_get(SocketAddrV4::new(Ipv4Addr::new(239, 255, 77, 1), 4321));
  }

  /// PTP's multicast group on its event port, below 1024: macOS lets processes without root privileges use
  /// those ports on the unspecified address only (Linux not at all, by default).
  #[test]
  #[cfg(target_os = "macos")]
  fn privileged_ports_without_root() {
    two_receivers_get(SocketAddrV4::new(Ipv4Addr::new(224, 0, 1, 129), 319));
  }
}
