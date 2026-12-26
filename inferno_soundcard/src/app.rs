//! Runs the configured sound cards: the engine, and how the cards reach the operating system's audio (the
//! transport): on Windows, a USB/IP server exporting a USB audio device per card, attached through
//! usbip-win2; on macOS, the memory shared with the Core Audio plug-in. Rebuilt whenever the configuration
//! changes.

use std::{
  net::{IpAddr, Ipv4Addr, UdpSocket},
  sync::{mpsc, Arc, Mutex},
  time::{Duration, Instant},
};

use inferno_driver_core::DeviceError;
use log::{error, info, warn};
use serde::Serialize;

#[cfg(target_os = "macos")]
use crate::coreaudio as transport;
#[cfg(not(target_os = "macos"))]
use crate::usbip as transport;
use crate::{config::Config, engine::Engine};

/// Waiting for the device's clock, how long before trying again (with a fresh device).
const CLOCK_TIMEOUT: Duration = Duration::from_secs(60);
/// How often to check that the running device still has its network address.
const NETWORK_CHECK: Duration = Duration::from_millis(250);
/// How long the network must be back before the cards restart.
const NETWORK_SETTLED: Duration = Duration::from_secs(1);

pub enum Command {
  /// the configuration was saved: apply it
  Reload,
  Quit,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct Status {
  /// starting, waiting for the clock, running, or the error
  pub state: String,
  pub running: bool,
  /// the device's name on the Dante network
  pub device_name: Option<String>,
  pub sample_rate: Option<u32>,
  pub cards: Vec<CardStatus>,
}

#[derive(Clone, Debug, Serialize)]
pub struct CardStatus {
  pub name: String,
  pub playback_channels: u16,
  pub capture_channels: u16,
  /// the device's TX channels the card plays to (1-based, inclusive), if any
  pub tx_channels: Option<(usize, usize)>,
  /// the device's RX channels the card records from
  pub rx_channels: Option<(usize, usize)>,
  /// the usbip-win2 port it's attached to (Windows)
  #[serde(skip_serializing_if = "Option::is_none")]
  pub usbip_port: Option<u32>,
}

pub type SharedStatus = Arc<Mutex<Status>>;

/// The running cards: the transport is stopped first, then the engine.
struct Running {
  _transport: transport::Exported,
  _engine: Engine,
  network: Network,
}

fn set_state(status: &SharedStatus, state: impl Into<String>) {
  let mut status = status.lock().unwrap();
  status.state = state.into();
  status.running = false;
}

/// Starts the cards of `config`. Waits for the clock, unless a command arrives first (returned as the error).
fn start(
  config: &Config,
  status: &SharedStatus,
  commands: &mpsc::Receiver<Command>,
) -> Result<Running, Option<Command>> {
  let fail = |e: String| {
    error!("{e}");
    set_state(status, e);
    None
  };
  config.validate().map_err(fail)?;
  let settings = config.device_settings().map_err(fail)?;
  let device_name = settings.self_info.friendly_hostname.clone();
  let device_id: String =
    settings.self_info.factory_device_id.iter().map(|b| format!("{b:02x}")).collect();
  let sample_rate = settings.self_info.sample_rate;
  let network = Network::of(settings.self_info.ip_address);
  let lead = config.playback_lead(sample_rate);
  let mut engine =
    Engine::with_memory(settings, &config.region_cards(&device_id), lead, None, transport::allocate())
      .map_err(|e| fail(e.to_string()))?;

  set_state(status, "waiting for the clock");
  let waiting = Instant::now();
  let clock = loop {
    match engine.start() {
      Ok(clock) => break clock,
      Err(DeviceError::NoClock(why)) if waiting.elapsed() < CLOCK_TIMEOUT => {
        if network.is_lost() {
          set_state(status, "network lost while waiting for the clock");
          return Err(None); // let the supervisor wait for a command or retry after a delay
        }
        set_state(status, format!("waiting for the clock: {why}"));
        match commands.recv_timeout(Duration::from_millis(500)) {
          Ok(command) => return Err(Some(command)),
          Err(mpsc::RecvTimeoutError::Timeout) => {}
          Err(mpsc::RecvTimeoutError::Disconnected) => return Err(Some(Command::Quit)),
        }
      }
      Err(e) => return Err(fail(e.to_string())),
    }
  };

  let (mut rx, mut tx) = (0, 0);
  let mut cards: Vec<CardStatus> = config
    .cards
    .iter()
    .map(|card| {
      let range = |start: usize, count: u16| (count > 0).then(|| (start + 1, start + count as usize));
      let status = CardStatus {
        name: card.name.trim().into(),
        playback_channels: card.playback_channels,
        capture_channels: card.capture_channels,
        tx_channels: range(tx, card.playback_channels),
        rx_channels: range(rx, card.capture_channels),
        usbip_port: None,
      };
      (rx, tx) = (rx + card.capture_channels as usize, tx + card.playback_channels as usize);
      status
    })
    .collect();
  let (exported, state) =
    transport::export(&engine, clock, config, &device_id, &mut cards, status).map_err(fail)?;
  let mut s = status.lock().unwrap();
  *s = Status {
    state,
    running: true,
    device_name: Some(device_name),
    sample_rate: Some(sample_rate),
    cards,
  };
  info!("{}", s.state);
  Ok(Running { _transport: exported, _engine: engine, network })
}

/// Whether the host has this address now: it can be bound to.
fn has_address(ip: Ipv4Addr) -> bool {
  UdpSocket::bind((ip, 0)).is_ok()
}

/// What a device's sockets depend on.
struct Network {
  ip: Ipv4Addr,
  /// the name of the interface with this address
  interface: Option<String>,
  /// a connected socket (to itself), as those of the device's flows, and as old
  socket: Option<UdpSocket>,
}

impl Network {
  fn of(ip: Ipv4Addr) -> Self {
    let interface = addresses().into_iter().find(|(_, address)| *address == ip).map(|(name, _)| name);
    let to_itself = || {
      let socket = UdpSocket::bind((ip, 0))?;
      socket.connect(socket.local_addr()?)?;
      socket.set_nonblocking(true)?;
      std::io::Result::Ok(socket)
    };
    Self { ip, interface, socket: to_itself().ok() }
  }

  /// Whether the address is gone, or (on Windows) has been: connected sockets then don't work again, however
  /// shortly it was away.
  fn is_lost(&self) -> bool {
    let works = |socket: &UdpSocket| {
      let sent = socket.send(&[0]).is_ok();
      while socket.recv(&mut [0]).is_ok() {}
      sent
    };
    !has_address(self.ip) || (cfg!(windows) && !self.socket.as_ref().is_some_and(works))
  }

  /// The address a new device would have, if the host has a network. Without BIND_IP that's the default route's, or
  /// without one the same interface's: any other adapter (e.g. a virtual one, which stays when the network goes)
  /// could be the wrong one.
  fn address_now(&self, config: &Config) -> Option<Ipv4Addr> {
    if has_address(self.ip) {
      return Some(self.ip);
    }
    let setting = config.settings.iter().find(|(key, _)| key.eq_ignore_ascii_case("BIND_IP"));
    if let Some(value) =
      setting.map(|(_, ip)| ip.clone()).or_else(|| std::env::var("INFERNO_BIND_IP").ok())
    {
      if value.parse::<Ipv4Addr>().is_ok() {
        return None; // always this address
      }
      return config.device_settings().ok().map(|s| s.self_info.ip_address).filter(|ip| has_address(*ip));
    }
    let default_route = match local_ip_address::local_ip() {
      Ok(IpAddr::V4(ip)) => Some(ip),
      _ => None,
    };
    let same_interface = || {
      addresses().into_iter().find(|(name, _)| Some(name) == self.interface.as_ref()).map(|(_, ip)| ip)
    };
    default_route.or_else(same_interface).filter(|ip| has_address(*ip))
  }
}

/// The names and IPv4 addresses of the host's interfaces.
fn addresses() -> Vec<(String, Ipv4Addr)> {
  let all = local_ip_address::list_afinet_netifas().unwrap_or_default().into_iter();
  all.filter_map(|(name, ip)| if let IpAddr::V4(ip) = ip { Some((name, ip)) } else { None }).collect()
}

/// Until the next command while the cards run. When the network address went away (a cable pulled, a switch or an
/// adapter restarted, sleep), the cards need a new device: connected sockets stay useless on Windows, and with
/// another address or adapter all of them are. So once the network is back, that's a `Reload`. Until then the cards
/// stay, for the applications using them.
fn next_command(
  commands: &mpsc::Receiver<Command>,
  status: &SharedStatus,
  ip: Ipv4Addr,
  is_lost: impl Fn() -> bool,
  address_now: impl Fn() -> Option<Ipv4Addr>,
) -> Command {
  let mut lost = false;
  let mut back: Option<(Ipv4Addr, Instant)> = None;
  loop {
    match commands.recv_timeout(NETWORK_CHECK) {
      Ok(command) => return command,
      Err(mpsc::RecvTimeoutError::Disconnected) => return Command::Quit,
      Err(mpsc::RecvTimeoutError::Timeout) => {}
    }
    if !lost {
      if is_lost() {
        warn!("the network address {ip} is gone: the cards restart when there's a network again");
        set_state(status, format!("no network: {ip} is gone"));
        lost = true;
      }
      continue;
    }
    back = match (address_now(), back) {
      (Some(address), Some((same, since))) if address == same => {
        if since.elapsed() >= NETWORK_SETTLED {
          info!("the network is back, with address {address}");
          return Command::Reload;
        }
        back
      }
      (address, _) => address.map(|address| (address, Instant::now())),
    };
  }
}

/// Runs the configured cards until `Command::Quit`.
pub fn supervise(status: SharedStatus, commands: mpsc::Receiver<Command>) {
  loop {
    set_state(&status, "starting");
    let config = Config::load();
    let started = match &config {
      Ok(config) => start(config, &status, &commands),
      Err(e) => {
        error!("{e}");
        set_state(&status, e.clone());
        Err(None)
      }
    };
    let command = match started {
      Ok(running) => {
        let is_lost = || running.network.is_lost();
        let address_now = || running.network.address_now(config.as_ref().ok()?);
        let command = next_command(&commands, &status, running.network.ip, is_lost, address_now);
        drop(running);
        command
      }
      Err(Some(command)) => command,
      // failed: wait for a new configuration (or try again, e.g. after the clock appeared)
      Err(None) => match commands.recv_timeout(Duration::from_secs(10)) {
        Ok(command) => command,
        Err(mpsc::RecvTimeoutError::Timeout) => Command::Reload,
        Err(mpsc::RecvTimeoutError::Disconnected) => Command::Quit,
      },
    };
    if let Command::Quit = command {
      set_state(&status, "stopped");
      return;
    }
    info!("applying the configuration");
  }
}

#[cfg(test)]
mod tests {
  use std::cell::Cell;

  use super::*;

  const IP: Ipv4Addr = Ipv4Addr::new(192, 0, 2, 1);
  const OTHER: Ipv4Addr = Ipv4Addr::new(192, 0, 2, 2);

  /// The command after the network was lost, with the address a new device would have at each check after that (the
  /// last one from then on), and how many checks it took.
  fn run(addresses: &[Option<Ipv4Addr>]) -> (Command, usize, SharedStatus) {
    let (_commands, receiver) = mpsc::channel();
    let status = SharedStatus::default();
    let checks = Cell::new(0);
    let address_now = || {
      let now = checks.get();
      checks.set(now + 1);
      addresses[now.min(addresses.len() - 1)]
    };
    let command = next_command(&receiver, &status, IP, || true, address_now);
    (command, checks.get(), status)
  }
  const SETTLED: usize = (NETWORK_SETTLED.as_millis() / NETWORK_CHECK.as_millis()) as usize;

  #[test]
  fn restarts_once_the_address_is_back() {
    let (command, checks, status) = run(&[None, None, Some(IP)]);
    assert!(matches!(command, Command::Reload));
    assert!(checks > 2 + SETTLED, "{checks}");
    assert!(status.lock().unwrap().state.contains("no network"));
  }

  #[test]
  fn restarts_when_the_address_has_settled() {
    let (command, checks, _) = run(&[Some(IP), Some(IP), None, Some(OTHER)]);
    assert!(matches!(command, Command::Reload));
    assert!(checks > 3 + SETTLED, "{checks}");
  }

  #[test]
  fn the_network_of_a_running_device() {
    let network = Network::of(Ipv4Addr::LOCALHOST);
    assert!(!network.is_lost());
    assert_eq!(network.address_now(&Config::default()), Some(Ipv4Addr::LOCALHOST));
    assert!(Network::of(IP).is_lost());
  }

  #[test]
  fn commands_while_the_network_is_gone() {
    let (commands, receiver) = mpsc::channel();
    let sender = std::thread::spawn(move || {
      std::thread::sleep(NETWORK_CHECK * 3);
      let _ = commands.send(Command::Quit);
    });
    let command = next_command(&receiver, &SharedStatus::default(), IP, || true, || None);
    assert!(matches!(command, Command::Quit));
    sender.join().unwrap();
  }
}
