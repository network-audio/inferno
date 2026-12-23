use super::samples_utils::*;
use super::stream_anchor::StreamAnchor;
use crate::device_info::DeviceInfo;
use crate::device_server::TransferNotifier;
use crate::net_utils::MTU;
use crate::ring_buffer::{ProxyToSamplesBuffer, RBInput, RingBufferShared};
use crate::util::os::set_current_thread_audio;
use crate::util::real_time_box_channel::RealTimeBoxReceiver;
use crate::{common::*, media_clock::MediaClock};

use std::io::ErrorKind::WouldBlock;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicI32, AtomicU32, AtomicUsize};
use std::sync::{Arc, RwLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use atomic::Ordering;
use bool_vec::{boolvec, BoolVec};
use itertools::Itertools;
use mio::net::UdpSocket;
use tokio::sync::mpsc;
use tokio::sync::mpsc::error::TryRecvError;
use crate::clock::ClockOverlay;

pub const MAX_FLOWS: usize = 32;
const WAKE_TOKEN: mio::Token = mio::Token(MAX_FLOWS);
pub const KEEPALIVE_INTERVAL: Duration = Duration::from_millis(250);
pub const CLOSING_SAMPLES_INTERVAL: Duration = Duration::from_millis(1);
const KEEPALIVE_CONTENT: [u8; 2] = [0x13, 0x37];

const SILENCE_BURST_LEN: usize = 64;
const SILENCE_SAMPLES: [Sample; SILENCE_BURST_LEN] = [0; SILENCE_BURST_LEN];

//pub type PacketCallback = Box<dyn FnMut(SocketAddr, &[u8]) + Send + 'static>;

struct Channel<P: ProxyToSamplesBuffer> {
  sinks: Vec<RBInput<Sample, P>>,
  timestamp_shift: ClockDiff,
  latency_samples: usize,
}

struct SocketData<P: ProxyToSamplesBuffer> {
  socket: UdpSocket,
  send_keepalives: bool,
  last_source: Option<SocketAddr>,
  last_packet_time: Arc<AtomicUsize>, // timebase: seconds since ref_instant
  bytes_per_sample: usize,
  latency_samples: usize,
  channels: Vec<Option<Channel<P>>>,
  empty_sinks_vecs: Vec<Vec<RBInput<Sample, P>>>,
  actual_latency_samples: Arc<AtomicI32>,
  late_packets: Arc<AtomicU32>,
}

struct SilenceWriter<P: ProxyToSamplesBuffer> {
  sink: RBInput<Sample, P>,
  end_timestamp: Clock,
}

enum Command<P: ProxyToSamplesBuffer> {
  NoOp,
  Shutdown,
  AddSocket {
    index: usize,
    socket: SocketData<P>,
  },
  RemoveSocket {
    index: usize,
  },
  ConnectChannel {
    socket_index: usize,
    channel_in_flow: usize,
    sink: RBInput<Sample, P>,
  },
  DisconnectChannel {
    socket_index: usize,
    channel_in_flow: usize,
    rb_shared: Arc<RingBufferShared<Sample, P>>,
  },
  /// Switch to other buffers (e.g. the application reconfigured its buffer) and stream, keeping flows and
  /// subscriptions: sinks of the first ring buffer of each pair write to the second one from now on.
  SwitchBuffers {
    replacements: Vec<RingReplacement<P>>,
    hole_fix_wait: usize,
    anchor: StreamAnchor,
    current_timestamp: Arc<AtomicUsize>,
    on_transfer: Option<TransferNotifier>,
  },
}

/// (replaced ring buffer, its replacement)
type RingReplacement<P> = (Arc<RingBufferShared<Sample, P>>, Arc<RingBufferShared<Sample, P>>);

struct FlowsReceiverInternal<P: ProxyToSamplesBuffer> {
  commands_receiver: mpsc::Receiver<Command<P>>,
  poll: mio::Poll,
  sockets: Vec<Option<SocketData<P>>>,
  silence_writers: Vec<SilenceWriter<P>>,
  sample_rate: u32,
  clock: MediaClock,
  clock_recv: RealTimeBoxReceiver<Option<ClockOverlay>>,
  ref_instant: Instant,
  on_transfer: Option<TransferNotifier>,
  current_timestamp: Arc<AtomicUsize>,
  anchor: StreamAnchor,
  /// start time currently applied to ring buffers, `None` when paused
  start_timestamp: Option<Clock>,
  default_latency_samples: usize,
  /// ring buffers replaced by SwitchBuffers: commands sent before the switch may still refer to them
  replaced: Vec<RingReplacement<P>>,
  replacement_hole_fix_wait: usize,
}

impl<P: ProxyToSamplesBuffer> FlowsReceiverInternal<P> {
  /// The ring buffer currently used instead of `rb`, if it has been replaced.
  fn replacement_of(
    &self,
    rb: &Arc<RingBufferShared<Sample, P>>,
  ) -> Option<Arc<RingBufferShared<Sample, P>>> {
    self.replaced.iter().find(|(old, _)| Arc::ptr_eq(old, rb)).map(|(_, new)| new.clone())
  }
  fn switch_buffers(&mut self, replacements: Vec<RingReplacement<P>>, hole_fix_wait: usize) {
    // earlier replacements now lead to the new buffers
    for (_, target) in self.replaced.iter_mut() {
      if let Some((_, new)) = replacements.iter().find(|(old, _)| Arc::ptr_eq(old, target)) {
        *target = new.clone();
      }
    }
    self.replaced.extend(replacements);
    self.replacement_hole_fix_wait = hole_fix_wait;
    let replaced = std::mem::take(&mut self.replaced);
    let find = |rb: &Arc<RingBufferShared<Sample, P>>| {
      replaced.iter().find(|(old, _)| Arc::ptr_eq(old, rb)).map(|(_, new)| new.clone())
    };
    // TODO is freeing memory in realtime thread safe???
    for sd in self.sockets.iter_mut().filter_map(|opt| opt.as_mut()) {
      for ch in sd.channels.iter_mut().filter_map(|opt| opt.as_mut()) {
        for sink in &mut ch.sinks {
          if let Some(new) = find(sink.shared()) {
            *sink = RBInput::new(new, hole_fix_wait);
          }
        }
      }
    }
    for sw in &mut self.silence_writers {
      if let Some(new) = find(sw.sink.shared()) {
        sw.sink = RBInput::new(new, hole_fix_wait);
      }
    }
    self.replaced = replaced;
  }
  /// Keeps filling a disconnected sink's buffer with silence for a while.
  fn start_silence_writer(&mut self, sink: RBInput<Sample, P>, timestamp_shift: ClockDiff) {
    if let Some(now) = self.clock.wrapping_now_in_timebase(self.sample_rate.into()) {
      let rb_size = sink.ring_buffer_size();
      let writer = SilenceWriter {
        sink,
        end_timestamp: now
          .wrapping_add(rb_size + rb_size / 2 /*TODO: ???*/)
          .wrapping_add_signed(timestamp_shift),
      };
      self.silence_writers.push(writer);
    } else {
      warn!("no media clock, unable to initialize SilenceWriter");
    }
  }
  /// How often missing samples are closed, see `run`.
  fn closing_samples_interval(&self) -> Duration {
    self
      .on_transfer
      .as_ref()
      .map(|transfer| {
        Duration::from_nanos(
          // TODO: /2 is a HACK
          (transfer.max_interval_samples as u64 * 1_000_000_000u64 / self.sample_rate as u64) / 2,
        )
      })
      .unwrap_or(CLOSING_SAMPLES_INTERVAL)
      // closing ahead (below) must stay within what packets already write (latency ahead), otherwise the
      // closed silence would overwrite samples readers haven't read yet
      .min(Duration::from_nanos(
        self.min_latency_samples() as u64 * 1_000_000_000 / self.sample_rate as u64 / 4,
      ))
  }
  /// The lowest latency in use: flows' may be lower than the configured one, if it was set by a controller.
  fn min_latency_samples(&self) -> usize {
    self
      .sockets
      .iter()
      .flatten()
      .map(|sd| sd.latency_samples)
      .fold(self.default_latency_samples, usize::min)
  }
  #[inline(always)]
  fn receive(
    sd: &mut SocketData<P>,
    sample_rate: u32,
    clock: &mut MediaClock,
    ref_instant: Instant,
    write: bool,
  ) -> Command<P> {
    let mut buf = [0; MTU];
    loop {
      match sd.socket.recv_from(&mut buf) {
        Ok((recv_size, src)) => {
          if recv_size < 9 {
            error!("received corrupted (too small) packet on flow socket");
            return Command::NoOp;
          }
          let timestamp = (u32::from_be_bytes([buf[1], buf[2], buf[3], buf[4]]) as usize)
            .wrapping_mul(sample_rate as usize)
            .wrapping_add(u32::from_be_bytes([buf[5], buf[6], buf[7], buf[8]]) as usize)
            as Clock;
          // TODO: add timestamp sanity checks with PTP clock

          // TODO: optimize, fetching the hardware clock so often is suboptimal
          // fetch it every n packets or use timestamped_socket and kernel-level timestamps instead

          // can be wrapping because used only for relative calculations
          let now_opt = clock.wrapping_now_in_timebase(sample_rate.into());
          if let Some(now) = now_opt {
            let latency = wrapped_diff(now, timestamp).clamp(0, i32::MAX as _);
            sd.actual_latency_samples.fetch_max(latency as _, Ordering::Relaxed);
          }

          if write {
            let num_channels = sd.channels.len();
            sd.last_packet_time.store(ref_instant.elapsed().as_secs() as _, Ordering::Relaxed);

            let _total_num_samples = (recv_size - 9) / sd.bytes_per_sample;
            //let audio_bytes = &buf[9..9+total_num_samples*sd.bytes_per_sample];
            let audio_bytes = &buf[9..recv_size];

            let stride = num_channels * sd.bytes_per_sample;
            let samples_count = audio_bytes.len() / stride;
            //info!("first byte = {}, assuming {} samples in {} channels", buf[0], samples_count, num_channels);
            let mut dropped_late = false;
            for (i, ch) in sd.channels.iter_mut().enumerate() {
              if let Some(ch) = ch {
                // Too late, the reader is already past it. Writing it would only risk landing (modulo the
                // ring buffer) on positions about to be read, e.g. packets queued while we were stalled.
                if now_opt
                  .is_some_and(|now| packet_is_late(now, timestamp, ch.latency_samples, samples_count))
                {
                  dropped_late = true;
                  continue;
                }
                let ts = timestamp.wrapping_add_signed(ch.timestamp_shift);
                ch.sinks.iter_mut().for_each(|sink| {
                  let reader = SamplesReader {
                    bytes: audio_bytes,
                    read_pos: i * sd.bytes_per_sample,
                    stride,
                    remaining_samples: samples_count,
                  };
                  match sd.bytes_per_sample {
                    2 => sink.write_from_at(ts as usize, S16ReaderIterator(reader)),
                    3 => sink.write_from_at(ts as usize, S24ReaderIterator(reader)),
                    4 => sink.write_from_at(ts as usize, S32ReaderIterator(reader)),
                    other => {
                      panic!("unsupported bytes per sample {}", other);
                    }
                  };
                });
              }
            }
            if dropped_late {
              let count = sd.late_packets.fetch_add(1, Ordering::Relaxed) + 1;
              if count.is_power_of_two() {
                let late = now_opt.map(|now| wrapped_diff(now, timestamp));
                warn!(
                  "dropped a packet arriving too late to be played: {late:?} samples after its timestamp, \
                   network latency {} samples ({count} late packets so far)",
                  sd.latency_samples
                );
              }
            }
            //(sd.callback)(src, &buf[..recv_size]);
          }
          sd.last_source = Some(src);
        }
        Err(e) => {
          if e.kind() != WouldBlock {
            error!("flow socket receive error: {:?}", e);
            // TODO recreate socket?
          }
          break;
        }
      }
    }
    return Command::NoOp;
  }
  /// Re-addresses all ring buffers so that buffer position 0 is at media time `start_time`.
  /// The buffer up to the network latency is closed with silence, as no packets will arrive for it.
  /// Returns false if the clock isn't available yet.
  fn reanchor(&mut self, start_time: Clock) -> bool {
    let Some(now) = self.clock.wrapping_now_in_timebase(self.sample_rate.into()) else {
      return false;
    };
    let app_pos = now.wrapping_sub(start_time);
    for sd in self.sockets.iter_mut().filter_map(|opt| opt.as_mut()) {
      for ch in sd.channels.iter_mut().filter_map(|opt| opt.as_mut()) {
        ch.timestamp_shift = (ch.latency_samples as ClockDiff).wrapping_sub_unsigned(start_time);
        for sink in &mut ch.sinks {
          sink.shared().reset(app_pos);
          sink.close_items_until(app_pos.wrapping_add(ch.latency_samples));
        }
      }
    }
    for sw in &mut self.silence_writers {
      sw.sink.shared().reset(app_pos);
      let rb_size = sw.sink.ring_buffer_size();
      sw.end_timestamp = app_pos.wrapping_add(rb_size + rb_size / 2);
    }
    true
  }

  fn publish_latency(&self) {
    let max_connected = self
      .sockets
      .iter()
      .filter_map(|opt| opt.as_ref())
      .flat_map(|sd| sd.channels.iter().filter_map(|opt| opt.as_ref()))
      .filter(|ch| !ch.sinks.is_empty())
      .map(|ch| ch.latency_samples)
      .max();
    self.anchor.set_network_latency_samples(max_connected.unwrap_or(self.default_latency_samples));
  }

  async fn take_command(receiver: &mut mpsc::Receiver<Command<P>>) -> Command<P> {
    receiver.recv().await.unwrap_or(Command::Shutdown)
  }
  fn run(&mut self) {
    let keepalive_interval_between_flows = KEEPALIVE_INTERVAL / self.sockets.len().try_into().unwrap();
    let mut next_keepalive = Instant::now() + keepalive_interval_between_flows;
    let mut keepalive_index = 0usize;
    let mut closing_samples_interval = self.closing_samples_interval();
    let mut next_closing_samples = Instant::now() + closing_samples_interval;
    // Readers may read up to the current time at any moment, so each closing pass must close beyond it,
    // until (at least) the next pass. Two intervals leave slack for a late wakeup.
    let closing_ahead = |interval: Duration, sample_rate: u32| {
      (2 * interval.as_nanos() * sample_rate as u128 / 1_000_000_000) as usize
    };
    let mut closing_ahead_samples = closing_ahead(closing_samples_interval, self.sample_rate);
    let mut events = mio::Events::with_capacity(MAX_FLOWS + 1); // +1 because of waker, TODO: really necessary?
    let mut may_have_command = false;
    self.publish_latency();

    if let Err(e) = set_current_thread_audio(80) {
      warn!("unable to set realtime priority of flows RX thread ({e:?}), expect dropouts. See README: Audio stability tips");
    }
    loop {
      let write_to_rbs =
        self.sockets.iter().find(|opt| opt.is_some()).is_some() || self.silence_writers.len() > 0;
      let timeout = if may_have_command || write_to_rbs || self.on_transfer.is_some() {
        Some(closing_samples_interval)
      } else {
        self.current_timestamp.store(usize::MAX, Ordering::Release);
        None
      };
      self.poll.poll(&mut events, timeout).log_and_forget();

      if self.clock_recv.update() {
        if let Some(ovl) = self.clock_recv.get() {
          self.clock.update_overlay(*ovl);
        }
      }

      // ring buffer positions are relative to the stream start (e.g. ALSA starts counting from 0)
      let anchored_start = self.anchor.start_time();
      if anchored_start != self.start_timestamp {
        // if the clock isn't ready, stay paused and retry in the next iteration
        if anchored_start.map_or(true, |start_time| self.reanchor(start_time)) {
          self.start_timestamp = anchored_start;
          if let Some(start_time) = anchored_start {
            self.anchor.activate(start_time);
          }
        }
      }
      let writing = self.start_timestamp.is_some();

      for event in &events {
        if event.token() == WAKE_TOKEN {
          may_have_command = true;
        } else {
          // received a packet from the network
          let socket_index = event.token().0;
          if let Some(socket_data) = &mut self.sockets[socket_index] {
            // always run receive, even when paused, to prevent network queue fill
            // because network queue is harmful when working at realtime priority
            Self::receive(socket_data, self.sample_rate, &mut self.clock, self.ref_instant, writing);
          } else {
            warn!("got token not bound to any existing socket");
          }
        }
      }
      //if start_time_rx.is_none() {
      if let Some(transfer) = &self.on_transfer {
        transfer.notify_at(self.clock.wrapping_now_in_timebase(self.sample_rate as u64));
      }
      //} XXX

      if may_have_command {
        match self.commands_receiver.try_recv() {
          Ok(command) => match command {
            Command::Shutdown => break,
            // MAYBE TODO: register/deregister appear to be thread safe so maybe they could be moved to non-real-time thread?
            Command::AddSocket { index, mut socket } => {
              debug!("adding socket");
              self
                .poll
                .registry()
                .register(&mut socket.socket, mio::Token(index), mio::Interest::READABLE)
                .unwrap();
              let previous = std::mem::replace(&mut self.sockets[index], Some(socket));
              debug_assert!(previous.is_none());
              closing_samples_interval = self.closing_samples_interval();
              closing_ahead_samples = closing_ahead(closing_samples_interval, self.sample_rate);
            }
            Command::RemoveSocket { index } => {
              self.poll.registry().deregister(&mut self.sockets[index].as_mut().unwrap().socket).unwrap();
              let socket = self.sockets[index].take().unwrap();
              // Channels may still be connected: their disconnection is sent from a separate task and may
              // arrive later. Their buffers must be filled with silence like after disconnecting them.
              for ch in socket.channels.into_iter().flatten() {
                for sink in ch.sinks {
                  self.start_silence_writer(sink, ch.timestamp_shift);
                }
              }
            }
            Command::ConnectChannel { socket_index, channel_in_flow, mut sink } => {
              // made before a buffer switch
              if let Some(new) = self.replacement_of(sink.shared()) {
                sink = RBInput::new(new, self.replacement_hole_fix_wait);
              }
              if cfg!(debug_assertions) {
                for sd in self.sockets.iter().filter_map(|opt| opt.as_ref()) {
                  for ch in sd.channels.iter().filter_map(|opt| opt.as_ref()) {
                    for existing_sink in &ch.sinks {
                      assert!(!Arc::ptr_eq(sink.shared(), existing_sink.shared()));
                    }
                  }
                }
              }
              let socket = self.sockets[socket_index].as_mut().unwrap();

              let timestamp_shift = (socket.latency_samples as ClockDiff)
                .wrapping_sub_unsigned(self.start_timestamp.unwrap_or(0));

              // prefer existing sink - this ensures that buffer is erased properly but not excessively
              let sink = if let Some(existing_index) =
                self.silence_writers.iter().position(|sw| Arc::ptr_eq(sw.sink.shared(), sink.shared()))
              {
                self.silence_writers.swap_remove(existing_index).sink
                // TODO: previous sink is dropped. is freeing memory in realtime thread safe???
              } else {
                // when paused, the ring buffer will be reset on re-anchoring
                if self.start_timestamp.is_some() {
                  if let Some(now) = self.clock.wrapping_now_in_timebase(self.sample_rate.into()) {
                    sink.shared().reset(now.wrapping_add_signed(timestamp_shift));
                  } else {
                    error!("clock not available, unable to reset ringbuffer when connecting channel");
                  }
                }
                sink
              };

              let channel_opt = &mut socket.channels[channel_in_flow];

              if channel_opt.is_none() {
                let mut sinks = socket.empty_sinks_vecs.pop().expect("ran out of empty sinks");
                debug_assert!(sinks.is_empty());
                debug_assert!(sinks.capacity() > 0);
                sinks.push(sink);
                *channel_opt =
                  Some(Channel { sinks, latency_samples: socket.latency_samples, timestamp_shift });
              } else {
                let channel = channel_opt.as_mut().unwrap();
                debug_assert!(channel.sinks.capacity() > channel.sinks.len());
                channel.sinks.push(sink);
              }
              self.publish_latency();
            }
            Command::DisconnectChannel { socket_index, channel_in_flow, rb_shared } => {
              let rb_shared = self.replacement_of(&rb_shared).unwrap_or(rb_shared);
              if let Some(sd) = self.sockets[socket_index].as_mut() {
                if let Some(ch) = sd.channels[channel_in_flow].as_mut() {
                  let sink_index_opt =
                    ch.sinks.iter().position(|sink| Arc::ptr_eq(sink.shared(), &rb_shared));
                  if let Some(sink_index) = sink_index_opt {
                    let sink = ch.sinks.swap_remove(sink_index);
                    let timestamp_shift = ch.timestamp_shift;
                    self.start_silence_writer(sink, timestamp_shift);
                  }
                }
              }
              self.publish_latency();
            }
            Command::SwitchBuffers {
              replacements,
              hole_fix_wait,
              anchor,
              current_timestamp,
              on_transfer,
            } => {
              self.switch_buffers(replacements, hole_fix_wait);
              self.anchor = anchor;
              // re-anchored (and activated) in the next iteration
              self.start_timestamp = None;
              self.current_timestamp = current_timestamp;
              self.on_transfer = on_transfer;
              closing_samples_interval = self.closing_samples_interval();
              closing_ahead_samples = closing_ahead(closing_samples_interval, self.sample_rate);
              self.publish_latency();
            }
            Command::NoOp => {}
          },
          Err(TryRecvError::Empty) => {
            may_have_command = false;
          }
          Err(TryRecvError::Disconnected) => {
            break;
          }
        };
      }

      let now = Instant::now();

      if writing && now >= next_closing_samples {
        if let Some(now_ts) = self.clock.wrapping_now_in_timebase(self.sample_rate.into()) {
          let ts = now_ts.wrapping_sub(self.start_timestamp.unwrap()).wrapping_add(closing_ahead_samples);

          // Normally this position will be already written because in self.receive we are writing into future
          // (write position is increased by latency_samples)
          // However, if the stream breaks, it will ensure that buffer is filled with zeros
          // (packets arriving later still overwrite them)
          for sd in self.sockets.iter_mut().filter_map(|opt| opt.as_mut()) {
            for ch in sd.channels.iter_mut().filter_map(|opt| opt.as_mut()) {
              for sink in &mut ch.sinks {
                sink.close_items_until(ts);
              }
            }
          }

          let mut finished = None;
          for (index, sw) in self.silence_writers.iter_mut().enumerate() {
            sw.sink.close_items_until(ts);
            if wrapped_diff(ts, sw.end_timestamp) >= 0 {
              finished = Some(index);
            }
          }
          //self.current_timestamp.store(if now_ts!=usize::MAX { now_ts } else { usize::MAX-1 }, Ordering::Release);

          if let Some(finished_index) = finished {
            self.silence_writers.swap_remove(finished_index);
          }
        } else {
          self.current_timestamp.store(usize::MAX, Ordering::Release);
        }

        next_closing_samples += closing_samples_interval;
        if next_closing_samples <= now {
          next_closing_samples = now + closing_samples_interval;
        }
      }

      if now >= next_keepalive {
        if let Some(sd) = &self.sockets[keepalive_index] {
          if sd.send_keepalives {
            if let Some(src) = sd.last_source {
              if let Err(e) = sd.socket.send_to(&KEEPALIVE_CONTENT, src) {
                error!("failed to send keepalive to {src:?}: {e:?}");
              } else {
                trace!("sent keepalive");
              }
            }
          }
        }
        next_keepalive += keepalive_interval_between_flows;
        if next_keepalive <= now {
          // nothing was received for very long, in that case don't spam with keepalives
          next_keepalive = now + keepalive_interval_between_flows;
        }
        keepalive_index += 1;
        if keepalive_index >= self.sockets.len() {
          keepalive_index = 0;
        }
      }
    }
  }
}

#[derive(Debug)]
pub struct FlowInfo {
  pub rx_port: u16,
  pub channels_map: Vec<BoolVec>,
  pub latency_samples: u32,
  pub actual_latency_samples: Arc<AtomicI32>,
  /// packets dropped because they arrived after their playout time, since the flow was added
  pub late_packets: Arc<AtomicU32>,
}

pub struct FlowsReceiver<P: ProxyToSamplesBuffer> {
  commands_sender: mpsc::Sender<Command<P>>,
  waker: mio::Waker,
  max_channels: usize,
  pub flows_info: Arc<RwLock<Vec<Option<FlowInfo>>>>,
}

impl<P: ProxyToSamplesBuffer + Send + Sync + 'static> FlowsReceiver<P> {
  fn run(
    rx: mpsc::Receiver<Command<P>>,
    poll: mio::Poll,
    sample_rate: u32,
    ref_instant: Instant,
    clock_recv: RealTimeBoxReceiver<Option<ClockOverlay>>,
    anchor: StreamAnchor,
    on_transfer: Option<TransferNotifier>,
    current_timestamp: Arc<AtomicUsize>,
    max_channels: usize,
    default_latency_samples: usize,
  ) {
    let mut internal = FlowsReceiverInternal {
      commands_receiver: rx,
      sockets: (0..MAX_FLOWS).map(|_| None).collect_vec(),
      silence_writers: Vec::with_capacity(max_channels),
      poll,
      sample_rate,
      clock: MediaClock::new(false /* TODO */),
      clock_recv,
      ref_instant,
      on_transfer,
      current_timestamp,
      anchor,
      start_timestamp: None,
      default_latency_samples,
      replaced: vec![],
      replacement_hole_fix_wait: 0,
    };
    internal.run();
  }
  pub fn start(
    self_info: Arc<DeviceInfo>,
    clock_recv: RealTimeBoxReceiver<Option<ClockOverlay>>,
    ref_instant: Instant,
    anchor: StreamAnchor,
    current_timestamp: Arc<AtomicUsize>,
    on_transfer: Option<TransferNotifier>,
  ) -> (Self, JoinHandle<()>) {
    let (tx, rx) = mpsc::channel(100);
    let poll = mio::Poll::new().unwrap();
    let waker = mio::Waker::new(poll.registry(), WAKE_TOKEN).unwrap();
    let srate = self_info.sample_rate;
    let max_channels = self_info.rx_channels.len();
    let default_latency_samples = self_info.latency_samples();
    let thread_join = std::thread::Builder::new()
      .name("flows RX".to_owned())
      .spawn(move || {
        Self::run(
          rx,
          poll,
          srate,
          ref_instant,
          clock_recv,
          anchor,
          on_transfer,
          current_timestamp,
          max_channels,
          default_latency_samples,
        );
      })
      .unwrap();
    return (
      Self {
        commands_sender: tx,
        waker,
        max_channels,
        flows_info: Arc::new(RwLock::new((0..MAX_FLOWS).map(|_| None).collect_vec())),
      },
      thread_join,
    );
  }
  pub async fn shutdown(&self) {
    self.commands_sender.send(Command::Shutdown).await.log_and_forget();
    self.waker.wake().log_and_forget();
  }
  pub async fn add_socket(
    &self,
    local_index: usize,
    socket: UdpSocket,
    send_keepalives: bool,
    bytes_per_sample: usize,
    channels_count: usize,
    latency_samples: usize,
    last_packet_time_arc: Arc<AtomicUsize>,
  ) {
    // TODO: it would be more logical to move socket creation here from channels_subscriber.rs which is already convoluted
    debug!("adding flow receiver local index={local_index}");
    let empty_sinks_vecs = (0..channels_count)
      .map(|_| {
        let mut v = vec![];
        v.reserve_exact(self.max_channels);
        v
      })
      .collect_vec();
    let port = socket.local_addr().unwrap().port();
    let als: Arc<AtomicI32> = Arc::new(0.into());
    let late_packets: Arc<AtomicU32> = Arc::new(0.into());
    self.flows_info.write().unwrap()[local_index] = Some(FlowInfo {
      rx_port: port,
      channels_map: (0..channels_count).map(|_| boolvec![false; self.max_channels]).collect(),
      latency_samples: latency_samples.try_into().unwrap(),
      actual_latency_samples: als.clone(),
      late_packets: late_packets.clone(),
    });
    self
      .commands_sender
      .send(Command::AddSocket {
        index: local_index,
        socket: SocketData {
          socket,
          send_keepalives,
          last_source: None,
          last_packet_time: last_packet_time_arc,
          bytes_per_sample,
          latency_samples,
          channels: (0..channels_count).map(|_| None).collect(),
          empty_sinks_vecs,
          actual_latency_samples: als,
          late_packets,
        },
      })
      .await
      .log_and_forget();
    self.waker.wake().log_and_forget();
  }
  pub async fn remove_socket(&self, local_index: usize) {
    debug!("removing flow receiver local index={local_index}");
    self.flows_info.write().unwrap()[local_index] = None;
    self.commands_sender.send(Command::RemoveSocket { index: local_index }).await.log_and_forget();
    self.waker.wake().log_and_forget();
  }
  pub async fn connect_channel(
    &self,
    local_flow_index: usize,
    channel_in_flow: usize,
    local_channel_index: usize,
    sink: RBInput<Sample, P>,
  ) {
    debug!("connecting channel: flow index={local_flow_index}, channel in flow: {channel_in_flow}");

    {
      let mut flows_info = self.flows_info.write().unwrap();
      flows_info[local_flow_index].as_mut().unwrap().channels_map[channel_in_flow]
        .set(local_channel_index, true);
    }

    self
      .commands_sender
      .send(Command::ConnectChannel { socket_index: local_flow_index, channel_in_flow, sink })
      .await
      .log_and_forget();
    self.waker.wake().log_and_forget();
  }
  /// Switches to other buffers and stream anchor, keeping flows: sinks writing to the first ring buffer of each
  /// pair write to the second one from now on.
  pub async fn switch_buffers(
    &self,
    replacements: Vec<RingReplacement<P>>,
    hole_fix_wait: usize,
    anchor: StreamAnchor,
    current_timestamp: Arc<AtomicUsize>,
    on_transfer: Option<TransferNotifier>,
  ) {
    self
      .commands_sender
      .send(Command::SwitchBuffers {
        replacements,
        hole_fix_wait,
        anchor,
        current_timestamp,
        on_transfer,
      })
      .await
      .log_and_forget();
    self.waker.wake().log_and_forget();
  }
  pub async fn disconnect_channel(
    &self,
    local_flow_index: usize,
    channel_in_flow: usize,
    local_channel_index: usize,
    rb_shared: Arc<RingBufferShared<Sample, P>>,
  ) {
    debug!("disconnecting channel: flow index={local_flow_index}, channel in flow: {channel_in_flow}");

    // the flow may have been removed already (its socket is removed from a separate task)
    if let Some(flow_info) = self.flows_info.write().unwrap()[local_flow_index].as_mut() {
      flow_info.channels_map[channel_in_flow].set(local_channel_index, false);
    }

    self
      .commands_sender
      .send(Command::DisconnectChannel { socket_index: local_flow_index, channel_in_flow, rb_shared })
      .await
      .log_and_forget();
    self.waker.wake().log_and_forget();
  }
}

/// Whether a packet of `samples_count` samples with `timestamp` has been completely read already at media
/// time `now`: its samples are read `latency_samples` after their timestamps.
fn packet_is_late(now: Clock, timestamp: Clock, latency_samples: usize, samples_count: usize) -> bool {
  wrapped_diff(timestamp.wrapping_add(latency_samples).wrapping_add(samples_count), now) <= 0
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn packet_read_before_it_arrives_is_late() {
    // a 32-sample packet, played out (read) 480 samples after its timestamp
    assert!(!packet_is_late(1000, 1000, 480, 32), "just arrived");
    assert!(!packet_is_late(1500, 1000, 480, 32), "partly read: the rest is still useful");
    assert!(packet_is_late(1512, 1000, 480, 32), "completely read already");
    // queued during a stall of the receiver, seconds old
    assert!(packet_is_late(1000 + 48000 * 3, 1000, 480, 32));
  }

  /// The socket of a flow may be removed before its channels are disconnected (both are sent from separate
  /// tasks). The channels' buffers must still be filled with silence afterwards, not keep the last audio.
  #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
  async fn socket_removed_before_its_channels_leaves_silence() {
    use crate::device_server::settings::Settings;
    use crate::device_server::AtomicSample;
    use crate::ring_buffer::{shared_from_external, ExternalBufferParameters};
    use crate::util::real_time_box_channel;
    use std::collections::BTreeMap;

    let mut config = BTreeMap::new();
    config.insert("SAMPLE_RATE".to_string(), "48000".to_string());
    let mut settings =
      Settings::new("flows_rx_test", "flows_rx_test", Some(std::net::Ipv4Addr::LOCALHOST), &config);
    settings.make_rx_channels(1);
    let overlay =
      ClockOverlay::monotonic();
    let (clock_tx, clock_rx) = real_time_box_channel::channel(Box::new(None));
    clock_tx.send(Box::new(Some(overlay)));
    let (rx, rx_thread) = FlowsReceiver::start(
      Arc::new(settings.self_info.clone()),
      clock_rx,
      Instant::now(),
      StreamAnchor::new_started(0),
      Arc::new(AtomicUsize::new(usize::MAX)),
      None,
    );

    // the last audio received
    let buffer: Arc<Vec<AtomicSample>> = Arc::new((0..1024).map(|_| AtomicSample::new(7)).collect());
    let valid = crate::ring_buffer::BuffersValid::new(true);
    let params = unsafe { ExternalBufferParameters::new(buffer.as_ptr(), buffer.len(), 1, valid, None) };
    let ring = shared_from_external(&params, 0);

    let socket = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    socket.set_nonblocking(true).unwrap();
    rx.add_socket(0, UdpSocket::from_std(socket), false, 3, 1, 480, Arc::new(AtomicUsize::new(0))).await;
    rx.connect_channel(0, 0, 0, RBInput::new(ring.clone(), 100)).await;
    rx.remove_socket(0).await;
    rx.disconnect_channel(0, 0, 0, ring.clone()).await;

    tokio::time::sleep(Duration::from_millis(300)).await;
    let left = buffer.iter().filter(|s| s.load(Ordering::Relaxed) != 0).count();
    rx.shutdown().await;
    rx_thread.join().unwrap();
    assert_eq!(left, 0, "{left} samples of the last audio left in the buffer");
  }

  /// Missing samples are closed with silence less than the flow's latency ahead, also if that is lower than the
  /// configured one (set by a controller): further on, packets are still to be written.
  #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
  async fn silence_stays_within_a_low_latency_flow() {
    use crate::device_server::settings::Settings;
    use crate::device_server::AtomicSample;
    use crate::ring_buffer::{shared_from_external, ExternalBufferParameters, PositionReportDestination};
    use crate::util::real_time_box_channel;
    use std::collections::BTreeMap;

    const LATENCY: usize = 48; // 1 ms; 10 ms are configured
    let mut config = BTreeMap::new();
    config.insert("SAMPLE_RATE".to_string(), "48000".to_string());
    config.insert("RX_LATENCY_NS".to_string(), "10000000".to_string());
    let mut settings =
      Settings::new("flows_rx_low", "flows_rx_low", Some(std::net::Ipv4Addr::LOCALHOST), &config);
    settings.make_rx_channels(1);
    let overlay = ClockOverlay::monotonic();
    let (clock_tx, clock_rx) = real_time_box_channel::channel(Box::new(None));
    clock_tx.send(Box::new(Some(overlay)));
    let (rx, rx_thread) = FlowsReceiver::start(
      Arc::new(settings.self_info.clone()),
      clock_rx,
      Instant::now(),
      StreamAnchor::new_started(0),
      Arc::new(AtomicUsize::new(usize::MAX)),
      None,
    );
    let buffer: Vec<AtomicSample> = (0..4096).map(|_| AtomicSample::new(0)).collect();
    let valid = crate::ring_buffer::BuffersValid::new(true);
    let closed = Arc::new(vec![AtomicUsize::new(0)]);
    let report = PositionReportDestination::new(closed.clone(), 0);
    let params =
      unsafe { ExternalBufferParameters::new(buffer.as_ptr(), buffer.len(), 1, valid, Some(report)) };
    let ring = shared_from_external(&params, 0);
    let socket = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    socket.set_nonblocking(true).unwrap();
    rx.add_socket(0, UdpSocket::from_std(socket), false, 3, 1, LATENCY, Arc::new(AtomicUsize::new(0))).await;
    rx.connect_channel(0, 0, 0, RBInput::new(ring.clone(), 100)).await;
    tokio::time::sleep(Duration::from_millis(50)).await;

    let mut clock = MediaClock::new(false);
    clock.update_overlay(overlay);
    let mut max_ahead = ClockDiff::MIN;
    let until = Instant::now() + Duration::from_millis(200);
    while Instant::now() < until {
      let closed = closed[0].load(Ordering::Acquire);
      // read after `closed`, so a pause in between can't make it look further ahead
      let now = clock.wrapping_now_in_timebase(48000).unwrap();
      max_ahead = max_ahead.max(wrapped_diff(closed, now));
    }
    rx.shutdown().await;
    rx_thread.join().unwrap();
    assert!(max_ahead <= LATENCY as ClockDiff, "closed {max_ahead} samples ahead");
    assert!(max_ahead > 0, "nothing closed ahead: {max_ahead}");
  }

  /// Packets dropped because they arrived after their playout time are counted per flow, once per packet.
  #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
  async fn late_packets_are_counted_per_flow() {
    use crate::device_server::settings::Settings;
    use crate::device_server::AtomicSample;
    use crate::ring_buffer::{shared_from_external, ExternalBufferParameters};
    use crate::util::real_time_box_channel;
    use std::collections::BTreeMap;

    const RATE: usize = 48000;
    let mut config = BTreeMap::new();
    config.insert("SAMPLE_RATE".to_string(), RATE.to_string());
    let mut settings =
      Settings::new("flows_rx_late", "flows_rx_late", Some(std::net::Ipv4Addr::LOCALHOST), &config);
    settings.make_rx_channels(2);
    let overlay =
      ClockOverlay::monotonic();
    let (clock_tx, clock_rx) = real_time_box_channel::channel(Box::new(None));
    clock_tx.send(Box::new(Some(overlay)));
    let (rx, rx_thread) = FlowsReceiver::start(
      Arc::new(settings.self_info.clone()),
      clock_rx,
      Instant::now(),
      StreamAnchor::new_started(0),
      Arc::new(AtomicUsize::new(usize::MAX)),
      None,
    );

    let buffers: Vec<Arc<Vec<AtomicSample>>> =
      (0..2).map(|_| Arc::new((0..4096).map(|_| AtomicSample::new(0)).collect())).collect();
    let valid = crate::ring_buffer::BuffersValid::new(true);
    let socket = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let port = socket.local_addr().unwrap().port();
    socket.set_nonblocking(true).unwrap();
    rx.add_socket(0, UdpSocket::from_std(socket), false, 3, 2, 480, Arc::new(AtomicUsize::new(0))).await;
    for (ch, buffer) in buffers.iter().enumerate() {
      let params =
        unsafe { ExternalBufferParameters::new(buffer.as_ptr(), buffer.len(), 1, valid.clone(), None) };
      rx.connect_channel(0, ch, ch, RBInput::new(shared_from_external(&params, 0), 100)).await;
    }
    let late_packets = rx.flows_info.read().unwrap()[0].as_ref().unwrap().late_packets.clone();

    let mut clock = MediaClock::new(false);
    clock.update_overlay(overlay);
    let sender = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let send = |timestamp: usize| {
      let mut packet = vec![0u8; 9 + 32 * 2 * 3];
      packet[1..5].copy_from_slice(&((timestamp / RATE) as u32).to_be_bytes());
      packet[5..9].copy_from_slice(&((timestamp % RATE) as u32).to_be_bytes());
      sender.send_to(&packet, ("127.0.0.1", port)).unwrap();
    };
    let now = || clock.wrapping_now_in_timebase(RATE as u64).unwrap() as usize;
    send(now()); // in time
    send(now() - RATE); // a second late
    send(now() - RATE / 2);
    tokio::time::sleep(Duration::from_millis(200)).await;
    let counted = late_packets.load(Ordering::Relaxed);
    rx.shutdown().await;
    rx_thread.join().unwrap();
    assert_eq!(counted, 2, "late packets counted");
  }

  #[test]
  fn lateness_across_the_clock_wrap() {
    let ts = usize::MAX - 100;
    assert!(!packet_is_late(ts.wrapping_add(200), ts, 480, 32));
    assert!(packet_is_late(ts.wrapping_add(600), ts, 480, 32));
  }
}
