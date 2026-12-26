use std::net::{IpAddr, Ipv4Addr, UdpSocket};
use std::num::Wrapping;
use std::sync::atomic::{AtomicBool, AtomicUsize};
use std::sync::{Arc, RwLock};
use std::thread::JoinHandle;
use std::{collections::BTreeMap, net::SocketAddr, sync::atomic::AtomicU32, time::Duration};

use atomic::Ordering;
use futures::FutureExt;
use itertools::Itertools;
use rand::rngs::SmallRng;
use rand::{thread_rng, Rng, SeedableRng};
use tokio::sync::watch;
use tokio::{select, sync::mpsc};

use super::samples_utils::*;
use super::stream_anchor::StreamAnchor;
use super::tx_multicasts::MEDIA_PORT;
use crate::device_server::TransferNotifier;
use crate::media_clock::async_clock_receiver_to_realtime;
use crate::ring_buffer::{ProxyToSamplesBuffer, RBOutput};
use crate::util::os::set_current_thread_audio;
use crate::util::real_time_box_channel::RealTimeBoxReceiver;
use crate::util::thread::run_future_in_new_thread;
use crate::{
  common::Sample,
  media_clock::{ClockOverlay, MediaClock},
  net_utils::{set_dscp, DSCP_AUDIO, MTU},
  protocol::flows_control::FlowHandle,
};
use crate::{common::*, device_info::DeviceInfo};

pub const FPP_MIN: u16 = 2;
pub const FPP_MAX: u16 = 256;
pub const FPP_MAX_ADVERTISED: u16 = 32;
pub const MAX_FLOWS: u32 = 32;
pub const MAX_CHANNELS_IN_FLOW: u16 = 8;
pub const KEEPALIVE_TIMEOUT_SECONDS: Clock = 4;
pub const DISCONTINUITY_THRESHOLD_SAMPLES: usize = 192000;
const BUFFERED_SAMPLES_PER_CHANNEL: usize = 65536;
pub const SELECT_THRESHOLD: Duration = Duration::from_millis(100);
pub const PROCESS_EVENTS_INTERVAL: Duration = Duration::from_millis(33);
pub const MIN_SLEEP: Duration = Duration::from_millis(0); // to save CPU cycles, TODO: make it configurable via some "eco mode" flag

// it's better to have the clock in the past than in the future - otherwise Dante devices receiving from us go mad and fart
/// Default TX timestamp offset: packets are stamped 500 µs in the past. Configurable with
/// `TX_CLOCK_OFFSET_NS`; a smaller (less negative) offset can reduce late packets at low latency
/// settings, but risks timestamps in the future for receivers whose clock is behind ours.
pub(crate) const DEFAULT_CLOCK_OFFSET_NS: ClockDiff = -500_000;

pub type SamplesRequestCallback = Box<dyn FnMut(Clock, usize, &mut [Sample]) + Send + 'static>;

struct Flow {
  socket: UdpSocket,
  channel_indices: Vec<Option<usize>>,
  next_ts: LongClock,
  fpp: usize,
  bytes_per_sample: usize,
  expires: Option<Clock>,
  expired: Arc<AtomicBool>,
  /// failed sends in a row
  failures: u32,
  /// when to try again after a failed send
  retry_at: Option<LongClock>,
}

impl Flow {
  fn bootstrap_next_ts(&mut self, now: LongClock) {
    let remainder = now % (self.fpp as LongClock);
    self.next_ts = now.wrapping_add(self.fpp as LongClock - remainder);
    self.retry_at = None;
  }
  /// When the TX thread must handle the flow next.
  fn due(&self) -> LongClock {
    self.retry_at.unwrap_or(self.next_ts)
  }
  /// Sends the packet of `next_ts`, and goes on to the next one if that worked. Otherwise the same packet is due
  /// again a packet later (until it's too old): the network may be gone, for long, and meanwhile the TX thread
  /// must neither spin nor hold up the other flows, the keepalives' timeout and the commands.
  fn send(&mut self, packet: &[u8], now: LongClock) {
    match self.socket.send(packet) {
      Ok(written) if written == packet.len() => {
        if self.failures > 0 {
          info!(
            "sending to {:?} works again after {} failures",
            self.socket.peer_addr().ok(),
            self.failures
          );
          self.failures = 0;
        }
        self.next_ts = self.next_ts.wrapping_add(self.fpp as LongClock);
        self.retry_at = None;
      }
      result => {
        self.failures = self.failures.saturating_add(1);
        if self.failures.is_power_of_two() {
          let peer = self.socket.peer_addr().ok();
          warn!("can't send to {peer:?} ({} times in a row): {result:?}", self.failures);
        }
        self.retry_at = Some(now.wrapping_add(self.fpp as LongClock));
      }
    }
  }
  fn keep_alive(&mut self, now: Clock, sample_rate: u32) {
    self.expires.as_mut().map(|expires| {
      *expires = now.wrapping_add(KEEPALIVE_TIMEOUT_SECONDS * sample_rate as Clock);
    });
  }
}

struct NewSources {
  /// `Vec<RBOutput<Sample, P>>` of the transmitter's own buffer type (the command type isn't generic)
  sources: Box<dyn std::any::Any + Send>,
  anchor: StreamAnchor,
  current_timestamp: Arc<AtomicUsize>,
  on_transfer: Option<TransferNotifier>,
}

impl std::fmt::Debug for NewSources {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    f.debug_struct("NewSources").finish_non_exhaustive()
  }
}

#[derive(Debug)]
enum Command {
  NoOp,
  Shutdown,
  AddFlow {
    index: usize,
    socket: UdpSocket,
    channel_indices: Vec<Option<usize>>,
    fpp: usize,
    bytes_per_sample: usize,
    needs_keepalives: bool,
    expired: Arc<AtomicBool>,
  },
  RemoveFlow {
    index: usize,
  },
  /// Switch to other sources without touching the flows.
  SetSources(NewSources),
  SetChannels {
    index: usize,
    channel_indices: Vec<Option<usize>>,
  },
}

struct FlowsTransmitterInternal<P: ProxyToSamplesBuffer> {
  commands_receiver: mpsc::Receiver<Command>,
  clock_recv: RealTimeBoxReceiver<Option<ClockOverlay>>,
  sample_rate: u32,
  flows: Vec<Option<Flow>>,
  clock: MediaClock,
  channels_sources: Vec<RBOutput<Sample, P>>,
  send_latency_samples: usize,
  clock_offset_samples: LongClockDiff,
  max_lag_samples: usize,
  timestamp_shift: ClockDiff,
  tx_source_bit_depth: u8,
  current_timestamp: Arc<AtomicUsize>,
  on_transfer: Option<TransferNotifier>,
  anchor: StreamAnchor,
  /// start time currently applied to `timestamp_shift`, `None` when paused (silence is sent)
  start_time: Option<Clock>,
  //callback: SamplesRequestCallback,
}

impl<P: ProxyToSamplesBuffer + 'static> FlowsTransmitterInternal<P> {
  #[inline(always)]
  fn should_dither(&self, output_bit_depth: u8) -> bool {
    self.tx_source_bit_depth > output_bit_depth
  }

  fn now(&self) -> Option<LongClock> {
    self.clock.now_in_timebase(self.sample_rate as u64)
  }

  fn publish_latency(&self) {
    // a sample at buffer position p is sent at media time start_time+p+send_latency, stamped earlier
    // by clock_offset; receivers play it out after (at least) the latency we advertise to them
    self.anchor.set_network_latency_samples(
      (self.max_lag_samples as LongClockDiff + self.clock_offset_samples).max(0) as usize,
    );
  }

  fn apply_anchor(&mut self) {
    let start_time = self.anchor.start_time();
    if start_time != self.start_time {
      if let Some(start_time) = start_time {
        self.timestamp_shift = (0 as ClockDiff)
          .wrapping_sub_unsigned(start_time)
          .wrapping_sub_unsigned(self.send_latency_samples);
        self.anchor.activate(start_time);
      }
      self.start_time = start_time;
    }
  }

  #[inline(always)]
  fn transmit(&mut self, dither_rng: &mut SmallRng, now: LongClock, process_events: bool) {
    self.apply_anchor();
    let paused = self.start_time.is_none();
    let mut tmp_samples = [0 as Sample; FPP_MAX as usize];
    let mut pbuff = [0u8; MTU];
    let sample_rate = self.sample_rate;
    let max_awake_time_samples = (self.sample_rate / 200) as ClockDiff;
    let max_lag_samples = self.max_lag_samples;
    let mut iterations = 0;
    let mut yielded = false;
    let mut max_missing_samples = 0;
    // pause silence must stay digital silence
    let dither_16 = !paused && self.should_dither(16);
    let dither_24 = !paused && self.should_dither(24);
    for flow in &mut self.flows.iter_mut().filter_map(|opt| opt.as_mut()) {
      if flow.expired.load(Ordering::Relaxed) {
        continue;
      }
      let channels_in_flow = flow.channel_indices.len();
      let stride = channels_in_flow * flow.bytes_per_sample;
      let lag = wrapped_diff(now as Clock, flow.next_ts as Clock);
      if lag > max_lag_samples as ClockDiff {
        // (failed sends have been reported)
        if flow.failures == 0 {
          error!("tx lag of {} samples detected, or media clock jumped, dropout occurs!", lag);
        }
        flow.bootstrap_next_ts(now);
      }
      if lag < -(DISCONTINUITY_THRESHOLD_SAMPLES as ClockDiff) {
        error!("media clock jumped: {}", lag);
        flow.bootstrap_next_ts(now);
      }
      pbuff[9..9 + stride * flow.fpp].fill(0);
      while wrapped_diff(now as Clock, flow.due() as Clock) >= 0 {
        pbuff[0] = 2u8; // ???
        let packet_ts = flow.next_ts.wrapping_add_signed(self.clock_offset_samples) /* .wrapping_sub(flow.fpp) */; // ???
        let seconds = packet_ts / (sample_rate as LongClock);
        let subsec_samples = packet_ts % (sample_rate as LongClock);
        pbuff[1..5].copy_from_slice(&(seconds as u32).to_be_bytes());
        pbuff[5..9].copy_from_slice(&(subsec_samples as u32).to_be_bytes());
        let start_ts = (flow.next_ts as Clock).wrapping_add_signed(self.timestamp_shift);
        for (index_in_flow, &ch_opt) in flow.channel_indices.iter().enumerate() {
          if let Some(ch_index) = ch_opt {
            //(self.callback)(flow.next_ts, ch_index, &mut tmp_samples[0..flow.fpp]);
            // TODO remove not really necessary copy to tmp_samples, write_*_samples could read directly from ring buffer
            if paused {
              // keep flows alive so that receivers neither mute nor drop the subscription
              tmp_samples[0..flow.fpp].fill(0);
            } else {
              // right after a start, a packet may begin before the stream: nothing was written there
              // (the buffer still holds the previous run's audio)
              let skip = samples_before_start(start_ts as usize, flow.fpp, max_lag_samples);
              tmp_samples[0..skip].fill(0);
              let r = self.channels_sources[ch_index]
                .read_at((start_ts as usize).wrapping_add(skip), &mut tmp_samples[skip..flow.fpp]);
              let (useful_start, useful_end) = (skip + r.useful_start_index, skip + r.useful_end_index);
              if useful_start != 0 || useful_end != flow.fpp {
                /* error!(
                    "didn't have enough samples, transmitting silence. {} {}",
                    useful_start,
                    flow.fpp - useful_end
                ); */

                tmp_samples[skip..useful_start].fill(0);
                tmp_samples[useful_end..flow.fpp].fill(0);

                let missing_samples = useful_start + flow.fpp - useful_end;
                max_missing_samples = max_missing_samples.max(missing_samples);
              }
            }
            let start = 9 + index_in_flow * flow.bytes_per_sample;
            let samples = &tmp_samples[0..flow.fpp];
            match flow.bytes_per_sample {
              2 => write_s16_samples::<_, SmallRng>(
                samples,
                &mut pbuff,
                start,
                stride,
                if dither_16 { Some(dither_rng) } else { None },
              ),
              3 => write_s24_samples::<_, SmallRng>(
                samples,
                &mut pbuff,
                start,
                stride,
                if dither_24 { Some(dither_rng) } else { None },
              ),
              4 => write_s32_samples::<_, SmallRng>(samples, &mut pbuff, start, stride, None),
              other => {
                error!("BUG: unsupported bytes per sample {}", other);
              }
            }
          }
        }
        let to_send = 9 + stride * flow.fpp;
        flow.send(&pbuff[0..to_send], now);
        iterations += 1;
        // catching up is bounded (by `now`, and `max_lag_samples` above): let other threads run meanwhile, but
        // don't stop, the packets due are needed, and the other flows' too
        if (iterations % 16) == 0 && !yielded {
          if let Some(real_now) = self.clock.wrapping_now_in_timebase(self.sample_rate as u64) {
            let diff = wrapped_diff(real_now.try_into().unwrap(), now as Clock);
            if diff > max_awake_time_samples {
              warn!("transmitting for {diff} samples (catching up), yielding");
              std::thread::yield_now();
              yielded = true;
            }
          }
        }
      }
      if process_events && flow.expires.is_some() {
        if let Ok(_) = flow.socket.recv(&mut pbuff) {
          flow.keep_alive(now as Clock, sample_rate);
        } else if wrapped_diff(flow.expires.unwrap(), now as Clock) < 0 {
          flow.expired.store(true, Ordering::Release);
          info!("flow dst {:?} expired (no keepalives received)", flow.socket.peer_addr().ok());
        }
      }
    }
  }

  async fn run(&mut self) {
    let sample_rate = self.sample_rate;
    let process_events_interval = (sample_rate / 30) as Clock;
    let mut dither_rng = SmallRng::from_rng(rand::thread_rng()).unwrap();

    self.publish_latency();

    // the clock may not be available yet right after start: wait for it, complain only if it doesn't come
    let waiting_since = std::time::Instant::now();
    let mut next_complaint = waiting_since + Duration::from_secs(2);
    let now = loop {
      self.clock_recv.update();
      if let Some(clkovl) = self.clock_recv.get() {
        let had_clock = self.clock.is_ready(); // TODO simplify
        self.clock.update_overlay(*clkovl);
        if !had_clock {
          let now = self.now().unwrap();
          for flow in &mut self.flows.iter_mut().filter_map(|opt| opt.as_mut()) {
            flow.bootstrap_next_ts(now);
            flow.keep_alive(now as Clock, self.sample_rate);
          }
        }
      }
      let now_opt = self.now();
      if let Some(now) = now_opt {
        break now;
      } else {
        if self.commands_receiver.is_closed() {
          return; // stopped before the clock came
        }
        if std::time::Instant::now() >= next_complaint {
          error!("clock unavailable, can't transmit. is the PTP daemon running? (@init)");
          next_complaint += Duration::from_secs(1);
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
      }
    };
    let mut next_on_transfer = now as Clock;
    let mut next_process_events = now as Clock;
    drop(now);

    if let Err(e) = set_current_thread_audio(81) {
      warn!("unable to set realtime priority of flows TX thread ({e:?}), expect dropouts. See README: Audio stability tips");
    }
    loop {
      let earliest = |ts: fn(&Flow) -> LongClock| {
        self
          .flows
          .iter()
          .filter_map(|opt| opt.as_ref())
          .filter(|flow| !flow.expired.load(Ordering::Relaxed))
          .map(|flow| ts(flow) as Clock)
          .min_by(|&a, &b| wrapped_diff(a, b).cmp(&0))
      };
      let min_next_ts = earliest(|flow| flow.next_ts);

      let sleep_until =
        [earliest(Flow::due), if self.on_transfer.is_some() { Some(next_on_transfer) } else { None }]
          .into_iter()
          .filter_map(|opt| opt)
          .min_by(|&a, &b| wrapped_diff(a as Clock, b as Clock).cmp(&0));

      if self.clock_recv.update() {
        if let Some(ovl) = self.clock_recv.get() {
          self.clock.update_overlay(*ovl);
        }
      }
      let now = if let Some(now) = self.now() {
        now
      } else {
        error!("clock unavailable, can't transmit. is the PTP daemon running? (@get now)");
        tokio::time::sleep(Duration::from_secs(1)).await;
        continue;
      };

      let sleep_duration = sleep_until
        .and_then(|ts| self.clock.system_clock_duration_from_until(now as Clock, ts, sample_rate as u64))
        .unwrap_or(std::time::Duration::from_secs(20))
        .max(MIN_SLEEP);

      let command = if sleep_duration < SELECT_THRESHOLD {
        // on_transfer callback must be called to notify about transmission in previous iteration,
        // after updating current timestamp, before waiting
        let cur_ts_opt =
          min_next_ts.map(|n| n as usize).map(|n| if n == usize::MAX { usize::MAX - 1 } else { n });
        self
          .current_timestamp
          .store(cur_ts_opt.unwrap_or(usize::MAX), Ordering::SeqCst /*TODO: really needed?*/);
        self.on_transfer.as_ref().map(|transfer| transfer.notify_at(Some(now as Clock)));

        if !sleep_duration.is_zero() {
          std::thread::sleep(sleep_duration);
        }
        if let Some(now) = self.now() {
          let process_events = wrapped_diff(now as Clock, next_process_events) >= 0;
          self.transmit(&mut dither_rng, now, process_events);
          if process_events {
            next_process_events = (now as Clock).wrapping_add(process_events_interval);
            self.commands_receiver.try_recv().unwrap_or(Command::NoOp)
          } else {
            Command::NoOp
          }
        } else {
          error!("clock unavailable, can't transmit. is the PTP daemon running? (@non-select)");
          self.commands_receiver.try_recv().unwrap_or(Command::NoOp)
        }
      } else {
        // on_transfer callback must be called to notify about transmission in previous iteration,
        // after updating current timestamp, before waiting
        self.current_timestamp.store(usize::MAX, Ordering::SeqCst);
        self.on_transfer.as_ref().map(|transfer| (transfer.callback)());

        select! {
          recv_opt = self.commands_receiver.recv() => {
            recv_opt.unwrap_or(Command::Shutdown)
          },
          _ = tokio::time::sleep(sleep_duration) => {
            if let Some(now) = self.now() {
              self.transmit(&mut dither_rng, now, true);
            } else {
              error!("clock unavailable, can't transmit. is the PTP daemon running? (@select)");
            }
            Command::NoOp
          }
        }
      };

      let now_opt = if self.on_transfer.is_some() { self.now() } else { None };
      if let Some(transfer) = self.on_transfer.as_ref() {
        if let Some(now) = now_opt {
          if wrapped_diff(next_on_transfer, now as Clock) <= 0 {
            // TODO: /2 is a HACK
            next_on_transfer = next_on_transfer.wrapping_add(transfer.max_interval_samples / 2);
            let diff = wrapped_diff(next_on_transfer, now as Clock);
            if diff < 0 || diff > (transfer.max_interval_samples * 2).try_into().unwrap() {
              warn!("clock jumped, sanitizing next_on_transfer");
              next_on_transfer = (now as Clock).wrapping_add(transfer.max_interval_samples);
            }
          } else {
            next_on_transfer = (now as Clock).wrapping_add(transfer.max_interval_samples);
          }
        } else {
          error!(
            "clock unavailable, can't set next transfer notification time. is the PTP daemon running?"
          );
        }
      }

      match command {
        Command::Shutdown => {
          break;
        }
        Command::AddFlow {
          index,
          socket,
          channel_indices,
          fpp,
          bytes_per_sample,
          needs_keepalives,
          expired,
        } => {
          let mut flow = Flow {
            socket,
            channel_indices,
            next_ts: 0,
            fpp,
            bytes_per_sample,
            expires: if needs_keepalives { Some(0) } else { None },
            expired,
            failures: 0,
            retry_at: None,
          };
          if let Some(now) = self.now() {
            flow.bootstrap_next_ts(now);
            if needs_keepalives {
              flow.keep_alive(now as Clock, self.sample_rate);
            }
          }
          let previous = std::mem::replace(&mut self.flows[index], Some(flow));
          debug_assert!(previous.is_none());
        }
        Command::RemoveFlow { index } => {
          self.flows[index] = None; // TODO is freeing memory in realtime thread safe???
        }
        Command::SetChannels { index, channel_indices } => {
          let now_opt = self.now();
          let flow = self.flows[index].as_mut().unwrap();
          flow.channel_indices = channel_indices;
          if let Some(now) = now_opt {
            flow.keep_alive(now as Clock, self.sample_rate);
          }
          if flow.expired.load(Ordering::Relaxed) {
            info!("resuscitating expired flow index={index}");
            if let Some(now) = now_opt {
              flow.bootstrap_next_ts(now);
            }
            flow.expired.store(false, Ordering::Release);
          }
        }
        Command::SetSources(NewSources { sources, anchor, current_timestamp, on_transfer }) => {
          match sources.downcast::<Vec<RBOutput<Sample, P>>>() {
            Ok(sources) => {
              // TODO is freeing memory in realtime thread safe???
              self.channels_sources = *sources;
              self.anchor = anchor;
              // apply (and activate) the new anchor in the next transmission
              self.start_time = None;
              self.current_timestamp = current_timestamp;
              self.on_transfer = on_transfer;
              self.publish_latency();
            }
            Err(_) => error!("BUG: transmitter sources of a different buffer type"),
          }
        }
        Command::NoOp => {}
      }
    }
  }
}

struct FlowData {
  cookie: u16,
  remote: SocketAddr,
  expired: Arc<AtomicBool>,
  // the TX thread's packet layout, needed to validate later channel changes
  fpp: usize,
  bytes_per_sample: usize,
}

/// Media packet header (type byte, seconds, subsecond samples) before the samples.
const MEDIA_HEADER_BYTES: usize = 9;

/// Why a flow (requested over the network, or created for multicast) cannot be sent.
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum FlowLayoutError {
  #[error("unsupported bytes per sample: {0}")]
  BytesPerSample(usize),
  #[error("frames per packet {0} outside {FPP_MIN}..={FPP_MAX}")]
  FramesPerPacket(usize),
  #[error("channel index {index} but only {channels} TX channels")]
  ChannelIndex { index: usize, channels: usize },
  #[error("packet of {0} bytes does not fit the {MTU}-byte buffer")]
  PacketTooLarge(usize),
}

/// Checks a flow before it reaches the TX thread, which slices its MTU-sized
/// packet buffer with `channels * bytes_per_sample * fpp`, indexes its channel
/// sources with the channel indices and advances each flow by `fpp` frames per
/// packet (0 would never advance): all of these come from network requests.
/// The channel count itself is bounded only by the packet size.
pub fn validate_flow_layout(
  channel_indices: &[Option<usize>],
  fpp: usize,
  bytes_per_sample: usize,
  num_channels: usize,
) -> Result<(), FlowLayoutError> {
  if !(2..=4).contains(&bytes_per_sample) {
    return Err(FlowLayoutError::BytesPerSample(bytes_per_sample));
  }
  if !(FPP_MIN as usize..=FPP_MAX as usize).contains(&fpp) {
    return Err(FlowLayoutError::FramesPerPacket(fpp));
  }
  if let Some(&index) = channel_indices.iter().flatten().find(|&&i| i >= num_channels) {
    return Err(FlowLayoutError::ChannelIndex { index, channels: num_channels });
  }
  let packet_bytes = MEDIA_HEADER_BYTES + channel_indices.len() * bytes_per_sample * fpp;
  if packet_bytes > MTU {
    return Err(FlowLayoutError::PacketTooLarge(packet_bytes));
  }
  Ok(())
}

fn invalid_input(e: FlowLayoutError) -> std::io::Error {
  error!("rejecting flow: {e}");
  std::io::Error::new(std::io::ErrorKind::InvalidInput, e)
}

#[derive(Debug)]
pub struct FlowInfo {
  pub rx_hostname: Option<String>,
  pub rx_flow_name: Option<String>,
  pub dst_addr: Ipv4Addr,
  pub dst_port: u16,
  pub local_channel_indices: Vec<Option<usize>>,
}

impl FlowInfo {
  fn is_multicast(&self) -> bool {
    self.rx_hostname.is_none() && self.rx_flow_name.is_none()
  }
}

impl FlowsTransmitter {
  /// Switches the running transmitter to other sources (e.g. another application buffer), keeping its flows.
  pub async fn set_sources<P: ProxyToSamplesBuffer + Send + Sync + 'static>(
    &self,
    sources: Vec<RBOutput<Sample, P>>,
    anchor: StreamAnchor,
    current_timestamp: Arc<AtomicUsize>,
    on_transfer: Option<TransferNotifier>,
  ) {
    self
      .commands_sender
      .send(Command::SetSources(NewSources {
        sources: Box::new(sources),
        anchor,
        current_timestamp,
        on_transfer,
      }))
      .await
      .log_and_forget();
  }
}

pub struct FlowsTransmitter {
  self_info: Arc<DeviceInfo>,
  flow_seq_id: AtomicU32,
  flows: BTreeMap<u32, FlowData>,
  ip_port_to_id: BTreeMap<SocketAddr, u32>,
  commands_sender: mpsc::Sender<Command>,
  flows_info: Vec<Option<FlowInfo>>,
  // number of channel sources the TX thread reads from
  num_channels: usize,
}

fn split_handle(h: FlowHandle) -> (u32, u16) {
  (u32::from_be_bytes(h[0..4].try_into().unwrap()), u16::from_be_bytes(h[4..6].try_into().unwrap()))
}

impl FlowsTransmitter {
  async fn run<P: ProxyToSamplesBuffer + 'static>(
    rx: mpsc::Receiver<Command>,
    tx_source_bit_depth: u8,
    clock_recv: RealTimeBoxReceiver<Option<ClockOverlay>>,
    sample_rate: u32,
    latency_ns: usize,
    clock_offset_ns: ClockDiff,
    max_lag_samples: usize,
    channels_outputs: Vec<RBOutput<Sample, P>>,
    anchor: StreamAnchor,
    current_timestamp: Arc<AtomicUsize>,
    on_transfer: Option<TransferNotifier>,
  ) {
    let latency: u32 = (latency_ns as u64 * sample_rate as u64 / 1_000_000_000u64).try_into().unwrap();
    let mut internal = FlowsTransmitterInternal {
      commands_receiver: rx,
      clock_recv,
      sample_rate,
      flows: (0..MAX_FLOWS).map(|_| None).collect_vec(),
      clock: MediaClock::new(false /* TODO */),
      channels_sources: channels_outputs,
      send_latency_samples: latency.try_into().unwrap(), // TODO in ALSA plugin should be 0, the more the worse because aplay wants to fill the whole buffer
      max_lag_samples,
      timestamp_shift: (0 as ClockDiff).wrapping_sub_unsigned(latency.try_into().unwrap()),
      tx_source_bit_depth,
      clock_offset_samples: (clock_offset_ns as i64 * sample_rate as i64 / 1_000_000_000i64)
        .try_into()
        .unwrap(),
      current_timestamp,
      on_transfer,
      anchor,
      start_time: None,
    };
    internal.run().await;
  }
  pub fn start<P: ProxyToSamplesBuffer + Send + Sync + 'static>(
    self_info: Arc<DeviceInfo>,
    tx_latency_ns: usize,
    clock_offset_ns: ClockDiff,
    tx_source_bit_depth: u8,
    clock_recv: RealTimeBoxReceiver<Option<ClockOverlay>>,
    channels_outputs: Vec<RBOutput<Sample, P>>,
    anchor: StreamAnchor,
    current_timestamp: Arc<AtomicUsize>,
    on_transfer: Option<TransferNotifier>,
  ) -> (Self, JoinHandle<()>) {
    let (tx, rx) = mpsc::channel(100);
    let tx1 = tx.clone();
    let srate = self_info.sample_rate;
    let num_channels = channels_outputs.len();
    // TODO dehardcode latency_ns
    let thread_join = run_future_in_new_thread("flows TX", move || {
      Self::run(
        rx,
        tx_source_bit_depth,
        clock_recv,
        srate,
        0, /*LATENCY TODO*/
        clock_offset_ns,
        // we set max_lag_samples to tx latency because it doesn't make sense to send samples older than that
        (tx_latency_ns as u64 * srate as u64 / 1_000_000_000u64).try_into().unwrap(),
        channels_outputs,
        anchor,
        current_timestamp,
        on_transfer,
      )
      .boxed_local()
    });
    return (
      Self {
        commands_sender: tx,
        self_info: self_info.clone(),
        flow_seq_id: 0.into(),
        flows: BTreeMap::new(),
        ip_port_to_id: BTreeMap::new(),
        flows_info: (0..MAX_FLOWS).map(|_| None).collect_vec(),
        num_channels,
      },
      thread_join,
    );
  }
  pub async fn shutdown(&self) {
    self.commands_sender.send(Command::Shutdown).await.log_and_forget();
  }

  pub fn destination_exists(&self, dst_addr: Ipv4Addr, dst_port: u16) -> bool {
    let socket_addr = SocketAddr::new(IpAddr::V4(dst_addr), dst_port);
    self.ip_port_to_id.contains_key(&socket_addr)
  }
  pub async fn add_flow(
    &mut self,
    flow_info: FlowInfo,
    fpp: usize,
    bytes_per_sample: usize,
    requested_flow_index: Option<u32>,
    is_multicast: bool,
  ) -> Result<(usize, FlowHandle), std::io::Error> {
    let channel_indices = flow_info.local_channel_indices.clone();
    if let Some(index) = requested_flow_index {
      if index >= MAX_FLOWS {
        error!("requested flow index out of range: {index}");
        return Err(std::io::Error::from(std::io::ErrorKind::InvalidInput));
      }
    }
    let dst_addr = SocketAddr::new(IpAddr::V4(flow_info.dst_addr), flow_info.dst_port);
    let (flow_index, cookie) = match self.ip_port_to_id.get(&dst_addr) {
      None => {
        validate_flow_layout(&channel_indices, fpp, bytes_per_sample, self.num_channels)
          .map_err(invalid_input)?;
        self.scan_expired().await;
        let mut counter = 0;
        let flow_index = loop {
          let flow_index = requested_flow_index
            .unwrap_or_else(|| self.flow_seq_id.fetch_add(1, atomic::Ordering::AcqRel) % MAX_FLOWS);
          if !self.flows.contains_key(&flow_index) {
            if requested_flow_index.is_some() && self.flows_info[flow_index as usize].is_some() {
              error!("requested flow index which is reserved: {flow_index}");
              return Err(std::io::Error::from(std::io::ErrorKind::ResourceBusy));
            } else {
              break flow_index;
            }
          }
          if requested_flow_index.is_some() {
            error!("requested flow index which is already in use: {flow_index}");
            return Err(std::io::Error::from(std::io::ErrorKind::ResourceBusy));
          }
          counter += 1;
          if counter > MAX_FLOWS {
            error!("ran out of flows! {MAX_FLOWS}");
            return Err(std::io::Error::from(std::io::ErrorKind::OutOfMemory));
          }
        };
        let flow = FlowData {
          cookie: thread_rng().gen(),
          remote: dst_addr.clone(),
          // we're adding multicast flow as 'expired' to give it grace period for multicast address collission detection
          expired: Arc::new(AtomicBool::new(is_multicast)),
          fpp,
          bytes_per_sample,
        };

        let socket = UdpSocket::bind(SocketAddr::new(IpAddr::V4(self.self_info.ip_address), 0))?;
        socket.connect(dst_addr)?;
        socket.set_nonblocking(true)?;
        set_dscp(&socket, DSCP_AUDIO);
        //socket.set_read_timeout(Some(Duration::from_micros(1)))?;

        self
          .commands_sender
          .send(Command::AddFlow {
            index: flow_index as usize,
            socket,
            channel_indices: channel_indices.clone(),
            fpp,
            bytes_per_sample,
            needs_keepalives: !is_multicast,
            expired: flow.expired.clone(),
          })
          .await
          .map_err(|_| std::io::Error::from(std::io::ErrorKind::BrokenPipe))?;

        let cookie = flow.cookie;
        self.flows.insert(flow_index, flow);
        (flow_index, cookie)
      }
      Some(&flow_index) => {
        warn!("got add flow request for already existing flow, setting channels instead");
        // TODO FIXME what if fpp or bytes_per_sample change?
        // the TX thread keeps the existing flow's layout, so validate against that
        let existing = self.flows.get(&flow_index).ok_or(std::io::ErrorKind::NotFound)?;
        validate_flow_layout(
          &channel_indices,
          existing.fpp,
          existing.bytes_per_sample,
          self.num_channels,
        )
        .map_err(invalid_input)?;
        let cookie = existing.cookie;
        self
          .commands_sender
          .send(Command::SetChannels {
            index: flow_index as usize,
            channel_indices: channel_indices.clone(),
          })
          .await
          .map_err(|_| std::io::Error::from(std::io::ErrorKind::BrokenPipe))?;
        (flow_index, cookie)
      }
    };

    self.ip_port_to_id.insert(dst_addr, flow_index);

    let mut flow_handle = [0u8; 6];
    flow_handle[0..4].copy_from_slice(&flow_index.to_be_bytes());
    flow_handle[4..6].copy_from_slice(&cookie.to_be_bytes());

    self.flows_info[flow_index as usize] = Some(flow_info);

    Ok((flow_index as usize, flow_handle))
  }
  /// Called for multicast flows after the grace period. Returns false when the
  /// flow no longer exists (it was deleted during the grace period).
  pub fn activate_multicast_flow(&mut self, flow_index: u32) -> bool {
    match self.flows.get(&flow_index) {
      Some(flow) => {
        flow.expired.store(false, Ordering::Release);
        true
      }
      None => false,
    }
  }
  pub fn random_multicast_destination(&self) -> (Ipv4Addr, u16) {
    loop {
      let port = MEDIA_PORT;
      let ip = Ipv4Addr::new(239, 255, thread_rng().gen(), thread_rng().gen());
      if !self.destination_exists(ip, port) {
        return (ip, port);
      }
    }
  }

  fn get_flow(&self, handle: FlowHandle) -> Option<(u32, &FlowData)> {
    let (id, cookie) = split_handle(handle);
    self.flows.get(&id).filter(|flow| flow.cookie == cookie).map(|flow| (id, flow))
  }
  async fn remove_flow_internal(&mut self, index: u32) {
    if let Some(flow) = self.flows.remove(&index) {
      self.ip_port_to_id.remove(&flow.remote);
    }
    self.flows_info[index as usize] = None;
    self.commands_sender.send(Command::RemoveFlow { index: index as usize }).await.unwrap();
  }
  pub async fn remove_flow(&mut self, handle: FlowHandle) -> Result<usize, std::io::Error> {
    if let Some((id, _)) = self.get_flow(handle) {
      self.remove_flow_internal(id).await;
      Ok(id as usize)
    } else {
      Err(std::io::Error::from(std::io::ErrorKind::NotFound))
    }
  }
  pub async fn remove_multicast_flow(&mut self, index: u32) -> Result<(), std::io::Error> {
    if let Some(Some(info)) = self.flows_info.get(index as usize).as_ref() {
      if info.rx_flow_name.is_none() && info.rx_hostname.is_none() {
        self.remove_flow_internal(index).await;
        Ok(())
      } else {
        error!("trying to remove non-multicast flow which can be only managed using a handle");
        Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied))
      }
    } else {
      Err(std::io::Error::from(std::io::ErrorKind::NotFound))
    }
  }
  pub async fn set_channels(
    &mut self,
    handle: FlowHandle,
    channel_indices: impl IntoIterator<Item = Option<usize>>,
  ) -> Result<usize, std::io::Error> {
    if let Some((index, flow)) = self.get_flow(handle) {
      let channel_indices = channel_indices.into_iter().collect_vec();
      validate_flow_layout(&channel_indices, flow.fpp, flow.bytes_per_sample, self.num_channels)
        .map_err(invalid_input)?;
      self
        .commands_sender
        .send(Command::SetChannels { index: index as usize, channel_indices: channel_indices.clone() })
        .await
        .map_err(|_| std::io::Error::from(std::io::ErrorKind::BrokenPipe))?;

      self.flows_info[index as usize].as_mut().unwrap().local_channel_indices = channel_indices;
      Ok(index as usize)
    } else {
      Err(std::io::Error::from(std::io::ErrorKind::NotFound))
    }
  }
  async fn scan_expired(&mut self) {
    let expired_ids: Vec<u32> = self
      .flows
      .iter()
      .filter_map(|(index, flow)| {
        if flow.expired.load(Ordering::Acquire)
          && !self.flows_info[*index as usize].as_ref().unwrap().is_multicast()
        {
          info!("removing expired flow (internal id {index}) dst {}", flow.remote);
          Some(*index)
        } else {
          None
        }
      })
      .collect_vec();
    for id in expired_ids {
      self.remove_flow_internal(id).await;
    }
  }
  pub fn is_empty(&self) -> bool {
    self.flows.is_empty()
  }
  pub fn get_flows_info(&self) -> &Vec<Option<FlowInfo>> {
    &self.flows_info
  }
}

/// Number of samples at the beginning of a packet at stream position `position` (frames since the
/// stream's start, wrapping) which precede the start. A packet can begin before the start by less than
/// the maximum lag plus a packet, so larger distances are positions after a wrap-around instead.
fn samples_before_start(position: usize, fpp: usize, max_lag_samples: usize) -> usize {
  let before = position.wrapping_neg();
  if before != 0 && before <= max_lag_samples + fpp {
    before.min(fpp)
  } else {
    0
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  /// A flow due since 100 samples, and what it sends to.
  fn flow() -> (Flow, UdpSocket) {
    let receiver = UdpSocket::bind("127.0.0.1:0").unwrap();
    // Loopback delivery can lag the successful send on macOS.
    receiver.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
    let flow = Flow {
      socket: UdpSocket::bind("127.0.0.1:0").unwrap(), // not connected: sending fails
      channel_indices: vec![None],
      next_ts: 960,
      fpp: 32,
      bytes_per_sample: 3,
      expires: Some(0),
      expired: Default::default(),
      failures: 0,
      retry_at: None,
    };
    (flow, receiver)
  }

  #[test]
  fn a_failed_send_is_tried_again_a_packet_later() {
    let (mut flow, receiver) = flow();
    flow.send(&[1; 105], 1060);
    assert_eq!((flow.next_ts, flow.due(), flow.failures), (960, 1060 + 32, 1));
    flow.send(&[1; 105], 1092);
    assert_eq!((flow.next_ts, flow.due(), flow.failures), (960, 1092 + 32, 2));

    flow.socket.connect(receiver.local_addr().unwrap()).unwrap(); // the network is back
    flow.send(&[1; 105], 1124);
    assert_eq!((flow.next_ts, flow.due(), flow.failures), (992, 992, 0));
    assert_eq!(receiver.recv(&mut [0; 200]).unwrap(), 105);
  }

  #[test]
  fn a_flow_whose_sends_fail_still_expires() {
    let (flow, _receiver) = flow();
    flow.socket.set_nonblocking(true).unwrap();
    let expired = flow.expired.clone();
    let (_commands, commands_receiver) = mpsc::channel(1);
    let (_clock, clock_recv) = crate::util::real_time_box_channel::channel(Box::new(None));
    let mut transmitter =
      FlowsTransmitterInternal::<crate::ring_buffer::OwnedBuffer<atomic::Atomic<Sample>>> {
        commands_receiver,
        clock_recv,
        sample_rate: 48000,
        flows: vec![Some(flow)],
        clock: MediaClock::new(false),
        channels_sources: vec![],
        send_latency_samples: 0,
        clock_offset_samples: 0,
        max_lag_samples: 240,
        timestamp_shift: 0,
        tx_source_bit_depth: 24,
        current_timestamp: Default::default(),
        on_transfer: None,
        anchor: StreamAnchor::new_started(0),
        start_time: None,
      };
    // returns, rather than trying for ever
    transmitter.transmit(&mut SmallRng::seed_from_u64(0), 1060, true);
    assert!(expired.load(Ordering::Relaxed));
  }

  #[test]
  fn packet_partly_before_the_start() {
    assert_eq!(samples_before_start(0usize.wrapping_sub(5), 32, 480), 5);
    assert_eq!(samples_before_start(0usize.wrapping_sub(1), 32, 480), 1);
  }

  #[test]
  fn packet_entirely_before_the_start() {
    assert_eq!(samples_before_start(0usize.wrapping_sub(100), 32, 480), 32);
  }

  #[test]
  fn packets_after_the_start() {
    assert_eq!(samples_before_start(0, 32, 480), 0);
    assert_eq!(samples_before_start(1000, 32, 480), 0);
    // just before the position counter wraps around: long after the start
    assert_eq!(samples_before_start(usize::MAX / 2 + 7, 32, 480), 0);
    assert_eq!(samples_before_start(0usize.wrapping_sub(10_000), 32, 480), 0);
  }
}

#[cfg(test)]
mod layout_tests {
  use super::*;

  #[test]
  fn accepts_typical_flows() {
    assert_eq!(validate_flow_layout(&[Some(0), Some(1)], 16, 3, 2), Ok(()));
    assert_eq!(validate_flow_layout(&[Some(7), None, Some(0)], 32, 4, 8), Ok(()));
    // multicast: 15 channels of 24-bit at 32 fpp still fit one packet
    assert_eq!(validate_flow_layout(&vec![Some(0); 15], 32, 3, 1), Ok(()));
  }

  #[test]
  fn rejects_what_would_panic_or_stall_the_tx_thread() {
    use FlowLayoutError::*;
    assert_eq!(validate_flow_layout(&[Some(0)], 16, 0, 1), Err(BytesPerSample(0)));
    assert_eq!(validate_flow_layout(&[Some(0)], 16, 536870911, 1), Err(BytesPerSample(536870911)));
    assert_eq!(validate_flow_layout(&[Some(0)], 0, 3, 1), Err(FramesPerPacket(0)));
    assert_eq!(validate_flow_layout(&[Some(0)], FPP_MAX as usize + 1, 3, 1), Err(FramesPerPacket(257)));
    assert_eq!(validate_flow_layout(&[Some(2)], 16, 3, 2), Err(ChannelIndex { index: 2, channels: 2 }));
    assert_eq!(
      validate_flow_layout(&[None, Some(usize::MAX)], 16, 3, 2),
      Err(ChannelIndex { index: usize::MAX, channels: 2 })
    );
    // 8 channels of 24-bit at FPP_MAX: within the old fpp check, but 6153 bytes
    assert_eq!(validate_flow_layout(&vec![Some(0); 8], 256, 3, 1), Err(PacketTooLarge(6153)));
    assert_eq!(validate_flow_layout(&vec![None; 700], 2, 4, 1), Err(PacketTooLarge(5609)));
  }

  #[test]
  fn packet_size_limit_is_exact() {
    // 9 + n * 4 * 2 <= MTU  =>  n = 186 fits, 187 does not
    assert_eq!(validate_flow_layout(&vec![None; 186], 2, 4, 1), Ok(()));
    assert!(validate_flow_layout(&vec![None; 187], 2, 4, 1).is_err());
  }
}
