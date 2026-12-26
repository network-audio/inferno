//! Follows the leader's time with a line fitted through recent Sync measurements: the leader's offset from
//! the local clock and their frequency difference. Software timestamps are noisy (scheduling jitter), so
//! a fit over several seconds with outlier rejection beats steering by each measurement.
//!
//! On a computer with all cores busy, messages are timestamped milliseconds late for as long as that lasts (unless
//! the kernel does it). The crystal is good to about 1 ppm meanwhile, so the clock then carries on by itself: from
//! the first Sync far off the fit, they're held back until several agree with each other. Lateness differs each
//! time, whereas good measurements, and those of a leader whose clock stepped, lie on a line.

use std::collections::VecDeque;

use crate::clock::{ClockOverlay, MONOTONIC_CLOCK_ID};

/// Sync measurements in the fit.
const WINDOW: usize = 64;
/// Sync measurements for outlier rejection, and before the clock is published...
const MIN_SAMPLES: usize = 4;
/// ...spanning at least this long (leaders send 1 to 8 Syncs per second).
const MIN_SPAN_NS: i64 = 1_500_000_000;
const DELAY_WINDOW: usize = 8;
/// A Sync this far off the fit is late, or the leader's clock stepped: held back until it's clear which.
const STEP_THRESHOLD_NS: i64 = 1_000_000;
/// The Syncs held back are judged by the last ones, at least this many (and spanning `MIN_SPAN_NS`)...
const HELD_WINDOW: usize = 8;
/// ...of which this many (and three in four) have to agree, i.e. be this close to a line: late ones don't.
const MIN_AGREEING: usize = 6;
const AGREEMENT_NS: i64 = 100_000;
/// Carrying on for this long is worth a line in the log (starting up may take a few seconds).
const LOG_AFTER_NS: i64 = 10_000_000_000;
/// Outlier rejection within the window: residuals beyond this many median absolute deviations...
const OUTLIER_MADS: f64 = 4.0;
/// ...but never closer than this (timestamps are only so precise).
const OUTLIER_MIN_NS: f64 = 20_000.0;
/// Frequency difference beyond this is a measurement error (crystals are within ~100 ppm).
const MAX_FREQ: f64 = 500e-6;

/// The leader's time (without the path delay) as a function of local time.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Fit {
  local_ref: i64,
  /// leader time minus local time at `local_ref`
  offset_ref: i64,
  freq: f64,
}

impl Fit {
  /// Leader time at which a message received at local time `local` was sent (no path delay).
  pub fn leader_without_delay(&self, local: i64) -> i64 {
    local
      .wrapping_add(self.offset_ref)
      .wrapping_add((local.wrapping_sub(self.local_ref) as f64 * self.freq).round() as i64)
  }
}

#[derive(Default)]
pub struct Servo {
  /// (local receive time, leader send time) of Syncs
  samples: VecDeque<(i64, i64)>,
  delays: VecDeque<i64>,
  fit: Option<Fit>,
  /// `fit`'s frequency to carry on with: averaged for longer than the window, 0 until there's a good one
  steady_freq: f64,
  /// the latest Syncs, held back since one was off the fit (or the start) until they agree
  held: VecDeque<(i64, i64)>,
  /// local time of the first one held back
  held_since: i64,
  /// how far the clock was moved since then, by `nudge`
  nudged: i64,
  /// the last Delay_Req since then (local time started, local time sent, leader time received): the path delay after
  /// a step, and a limit to how far the clock lags
  held_delay: Option<(i64, i64, i64)>,
  /// whether the log says that the clock carries on by itself
  logged: bool,
}

fn median(values: &mut [f64]) -> f64 {
  values.sort_by(|a, b| a.partial_cmp(b).unwrap());
  let n = values.len();
  if n % 2 == 1 {
    values[n / 2]
  } else {
    (values[n / 2 - 1] + values[n / 2]) / 2.0
  }
}

/// Whether there are enough Syncs over a long enough time to go by them.
fn enough(syncs: &VecDeque<(i64, i64)>) -> bool {
  let span = syncs.back().zip(syncs.front()).map_or(0, |(last, first)| last.0.wrapping_sub(first.0));
  syncs.len() >= MIN_SAMPLES && span >= MIN_SPAN_NS
}

/// Local time and offset of Syncs, relative to the newest one: small numbers, exact in f64.
fn relative_to(syncs: &VecDeque<(i64, i64)>, newest: (i64, i64)) -> Vec<(f64, f64)> {
  let offset_ref = newest.1.wrapping_sub(newest.0);
  syncs
    .iter()
    .map(|&(l, m)| (l.wrapping_sub(newest.0) as f64, m.wrapping_sub(l).wrapping_sub(offset_ref) as f64))
    .collect()
}

/// Least squares line `y = a + f x`.
fn fit_line(points: &[(f64, f64)]) -> (f64, f64) {
  let n = points.len() as f64;
  let mean_x = points.iter().map(|p| p.0).sum::<f64>() / n;
  let mean_y = points.iter().map(|p| p.1).sum::<f64>() / n;
  let var = points.iter().map(|p| (p.0 - mean_x).powi(2)).sum::<f64>();
  let cov = points.iter().map(|p| (p.0 - mean_x) * (p.1 - mean_y)).sum::<f64>();
  let f = if var > 0.0 { (cov / var).clamp(-MAX_FREQ, MAX_FREQ) } else { 0.0 };
  (mean_y - f * mean_x, f)
}

/// Least squares line through `points`, once the outliers are removed from them.
fn fit_without_outliers(points: &mut Vec<(f64, f64)>) -> (f64, f64) {
  let (mut a, mut f) = fit_line(points);
  if points.len() >= MIN_SAMPLES {
    let mut abs_residuals: Vec<f64> = points.iter().map(|&(x, y)| (y - a - f * x).abs()).collect();
    let limit = (OUTLIER_MADS * median(&mut abs_residuals)).max(OUTLIER_MIN_NS);
    let before = points.len();
    points.retain(|&(x, y)| (y - a - f * x).abs() <= limit);
    if points.len() != before && points.len() >= 2 {
      (a, f) = fit_line(points);
    }
  }
  (a, f)
}

impl Servo {
  pub fn new() -> Self {
    Self::default()
  }

  /// Forgets everything (e.g. another leader is followed).
  pub fn reset(&mut self) {
    *self = Self::default();
  }

  pub fn fit(&self) -> Option<Fit> {
    self.fit
  }

  /// A Sync sent at leader time `leader` was received at local time `local`.
  pub fn add_sync(&mut self, local: i64, leader: i64) {
    let residual = self.fit.map(|fit| leader.wrapping_sub(fit.leader_without_delay(local)));
    if self.held.is_empty() {
      if residual.is_some_and(|r| r.abs() <= STEP_THRESHOLD_NS) {
        self.samples.push_back((local, leader));
        self.refit();
        return;
      }
      self.held_since = local;
      self.nudged = 0;
      if let Some(fit) = &mut self.fit {
        fit.freq = self.steady_freq;
      }
    }
    self.held.push_back((local, leader));
    while self.held.len() > HELD_WINDOW && local.wrapping_sub(self.held[1].0) >= MIN_SPAN_NS {
      self.held.pop_front();
    }
    if let Some(leader_now) = self.held_agree() {
      self.synchronise(local, leader_now);
    } else {
      self.carry_on(local, leader, residual);
    }
  }

  /// Whether a full window of Syncs held back didn't agree: they're late, it wasn't just one of them or a step.
  fn late(&self) -> bool {
    self.held.len() >= HELD_WINDOW && enough(&self.held)
  }

  /// If enough of the Syncs held back agree, drops the others and returns the leader's time at the last one.
  fn held_agree(&mut self) -> Option<i64> {
    let (&last, fit) = (self.held.back()?, self.fit?);
    if !enough(&self.held) {
      return None;
    }
    let near =
      |&(l, m): &(i64, i64)| m.wrapping_sub(fit.leader_without_delay(l)).abs() <= STEP_THRESHOLD_NS;
    if (self.late() || self.samples.is_empty()) && self.held.iter().all(near) {
      // nothing stepped, measurements are just this noisy here (Wi-Fi, a virtual machine): average them
      return Some(last.1);
    }
    let points = relative_to(&self.held, last);
    let (a, f) = fit_without_outliers(&mut points.clone());
    let agrees = |&(x, y): &(f64, f64)| (y - a - f * x).abs() <= AGREEMENT_NS as f64;
    if points.iter().filter(|p| agrees(p)).count() < MIN_AGREEING.max(self.held.len() * 3 / 4) {
      return None;
    }
    let mut points = points.iter();
    self.held.retain(|_| points.next().is_some_and(agrees));
    Some(last.1.wrapping_add(a.round() as i64))
  }

  /// The Syncs held back agree that it's `leader_now` at local time `local`: go by them.
  fn synchronise(&mut self, local: i64, leader_now: i64) {
    let off = self.fit.map_or(0, |fit| leader_now.wrapping_sub(fit.leader_without_delay(local)));
    let starting = self.samples.is_empty();
    // also from where the clock was before `nudge` moved it: that's where the measurements from before belong
    let stepped =
      off.abs() > STEP_THRESHOLD_NS || off.wrapping_add(self.nudged).abs() > STEP_THRESHOLD_NS;
    if self.logged {
      log::info!("PTP messages arrive in time again: synchronised, the clock was {off} ns off");
      self.logged = false;
    } else if stepped && !starting {
      log::warn!("PTP leader's clock stepped by {off} ns, resynchronising");
    }
    if stepped || starting {
      // start over; what was measured against the old fit says nothing about the path
      self.samples.clear();
      self.delays.clear();
    }
    // else a line through these and the ones from before: the longer, the better its frequency
    self.samples.append(&mut self.held);
    let kept = self.samples[0].0..=self.samples[self.samples.len() - 1].0;
    self.refit();
    let held_delay = self.held_delay.take();
    if let Some((_, sent, received)) =
      held_delay.filter(|d| self.delays.is_empty() && kept.contains(&d.1))
    {
      self.add_delay(sent, sent, received);
    }
  }

  /// The Syncs held back don't agree (yet), so they're late. A late Sync says little about the time, except that
  /// it's at least that late: the least late ones correct a clock that lags, and quick Delay_Reqs one that's ahead
  /// (`add_delay`). So however long this lasts, the clock is off by no more than the least late messages are, as long
  /// as the leader answers Delay_Reqs.
  fn carry_on(&mut self, local: i64, leader: i64, residual: Option<i64>) {
    if self.samples.is_empty() {
      // starting up: go by the least late one so far, there's nothing better yet
      if residual.is_none_or(|r| r > 0) {
        self.fit = Some(Fit { local_ref: local, offset_ref: leader.wrapping_sub(local), freq: 0.0 });
      }
    } else if let (Some(fit), Some(residual), true) = (self.fit, residual, self.late()) {
      let on_time =
        |&&(l, m): &&(i64, i64)| m.wrapping_sub(fit.leader_without_delay(l)).abs() <= AGREEMENT_NS;
      // if several are where the clock says, it's right: a busy leader reads its own copy of a Sync late, which then
      // seems early
      if residual > AGREEMENT_NS && self.held.iter().filter(on_time).count() < 3 {
        let mut lag = residual;
        if let Some((started, _, received)) = self.held_delay {
          // a Delay_Req's time is this lag and twice the path: the path is shorter if it was measured against a wrong
          // clock (just before the leader stepped)
          let both = received.wrapping_sub(fit.leader_without_delay(started));
          lag = lag.min(both);
          let path = (both - lag) / 2;
          if path < self.delay() {
            self.delays = VecDeque::from([path]);
          }
        }
        self.nudge(lag.max(0));
      }
    }
    if !self.logged && local.wrapping_sub(self.held_since) >= LOG_AFTER_NS {
      log::info!("PTP messages arrive late (is the computer busy?): the clock carries on by itself");
      self.logged = true;
    }
  }

  /// A measurement proves that the clock is at least `off` wrong: moves it halfway.
  fn nudge(&mut self, off: i64) {
    if let Some(fit) = &mut self.fit {
      fit.offset_ref = fit.offset_ref.wrapping_add(off / 2);
      self.nudged = self.nudged.wrapping_add(off / 2);
    }
  }

  fn refit(&mut self) {
    while self.samples.len() > WINDOW {
      self.samples.pop_front();
    }
    let Some(&newest) = self.samples.back() else {
      return;
    };
    let (a, freq) = fit_without_outliers(&mut relative_to(&self.samples, newest));
    let offset_ref = newest.1.wrapping_sub(newest.0).wrapping_add(a.round() as i64);
    self.fit = Some(Fit { local_ref: newest.0, offset_ref, freq });
    // the frequency of a few Syncs is too rough to carry on with: keep none, or the one from before a step
    if self.samples.len() >= WINDOW / 4 {
      let weight = if self.samples.len() < WINDOW { 1.0 } else { 1.0 / WINDOW as f64 };
      self.steady_freq += (freq - self.steady_freq) * weight;
    }
  }

  /// A Delay_Req sent at local time `local_sent` was received by the leader at leader time `leader_received`.
  /// `local_sent` may have been read late, but it wasn't sent before `local_started`.
  pub fn add_delay(&mut self, local_started: i64, local_sent: i64, leader_received: i64) {
    let Some(fit) = self.fit else {
      return;
    };
    // leader_received = (leader time at local_sent) + delay, and leader time = fit + delay
    let delay = leader_received.wrapping_sub(fit.leader_without_delay(local_sent)) / 2;
    if !self.held.is_empty() {
      self.held_delay = Some((local_started, local_sent, leader_received));
      // quicker than the path (starting up, that's not known: than no path at all): the clock is ahead
      let starting = self.samples.is_empty();
      let path = if starting { 0 } else { self.delay() };
      let lag =
        leader_received.wrapping_sub(fit.leader_without_delay(local_started)).wrapping_sub(2 * path);
      if self.late() && lag < -AGREEMENT_NS {
        self.nudge(lag);
      }
      // the path's delay can't be told now; starting up, the quickest message tells it best
      if !starting || (!self.delays.is_empty() && delay >= self.delay()) {
        return;
      }
      self.delays.clear();
    }
    if !(-STEP_THRESHOLD_NS..=100_000_000).contains(&delay) {
      return;
    }
    self.delays.push_back(delay.max(0));
    if self.delays.len() > DELAY_WINDOW {
      self.delays.pop_front();
    }
  }

  /// Path delay from the leader (median of recent measurements), 0 until measured.
  pub fn delay(&self) -> i64 {
    if self.delays.is_empty() {
      return 0;
    }
    let mut d: Vec<f64> = self.delays.iter().map(|&d| d as f64).collect();
    median(&mut d).round() as i64
  }

  /// The leader's time over the local monotonic clock, once there are enough measurements.
  pub fn overlay(&self) -> Option<ClockOverlay> {
    let fit = self.fit?;
    if self.samples.is_empty() && !enough(&self.held) {
      return None;
    }
    Some(ClockOverlay {
      clock_id: MONOTONIC_CLOCK_ID,
      last_sync: fit.local_ref,
      shift: fit.offset_ref.wrapping_add(self.delay()),
      freq_scale: fit.freq,
    })
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  const OFFSET: i64 = 1_234_000_000_000_000_000;
  const PPM: f64 = 50.0;
  const DELAY: i64 = 30_000;

  fn leader_at(local: i64) -> i64 {
    local + OFFSET + (local as f64 * PPM * 1e-6) as i64
  }

  /// Deterministic jitter, ±`amplitude` ns.
  fn jitter(i: i64, amplitude: i64) -> i64 {
    ((i * 7919) % (2 * amplitude + 1)) - amplitude
  }

  fn feed(servo: &mut Servo, from: i64, count: i64, jitter_ns: i64) {
    for i in from..from + count {
      let local_received = 1_000_000_000 + i * 125_000_000;
      // sent at leader time t1, received `DELAY` later, timestamped with jitter
      let t1 = leader_at(local_received) - DELAY;
      servo.add_sync(local_received + jitter(i, jitter_ns), t1);
      let local_sent = local_received + 10_000_000;
      let stamp = local_sent - jitter(i + 3, jitter_ns);
      servo.add_delay(stamp, stamp, leader_at(local_sent) + DELAY);
    }
  }

  #[test]
  fn not_published_before_enough_measurements() {
    // 8 Syncs per second: published once they span 1.5 s
    let mut servo = Servo::new();
    feed(&mut servo, 0, 12, 0);
    assert!(servo.overlay().is_none());
    feed(&mut servo, 12, 1, 0);
    assert!(servo.overlay().is_some());
    // 1 Sync per second: 4 of them are enough
    let mut servo = Servo::new();
    for i in 0..4 {
      let local = 1_000_000_000 + i * 1_000_000_000;
      servo.add_sync(local, leader_at(local) - DELAY);
      assert_eq!(servo.overlay().is_some(), i == 3, "after {} Syncs", i + 1);
    }
  }

  #[test]
  fn follows_offset_frequency_and_delay() {
    let mut servo = Servo::new();
    feed(&mut servo, 0, 40, 0);
    let overlay = servo.overlay().unwrap();
    assert!((overlay.freq_scale - PPM * 1e-6).abs() < 0.1e-6, "{}", overlay.freq_scale);
    assert!((servo.delay() - DELAY).abs() < 100, "{}", servo.delay());
    let local = 1_000_000_000 + 40 * 125_000_000;
    let error = overlay.underlying_to_overlay_ns(local) - leader_at(local);
    assert!(error.abs() < 1_000, "{error} ns");
  }

  #[test]
  fn tolerates_jitter_and_outliers() {
    let mut servo = Servo::new();
    feed(&mut servo, 0, 20, 20_000);
    // one late timestamp (e.g. the thread was descheduled)
    let local = 1_000_000_000 + 20 * 125_000_000;
    servo.add_sync(local + 500_000, leader_at(local) - DELAY);
    feed(&mut servo, 21, 10, 20_000);
    let overlay = servo.overlay().unwrap();
    let local = 1_000_000_000 + 31 * 125_000_000;
    let error = overlay.underlying_to_overlay_ns(local) - leader_at(local);
    assert!(error.abs() < 30_000, "{error} ns");
    assert!((overlay.freq_scale - PPM * 1e-6).abs() < 10e-6, "{}", overlay.freq_scale);
  }

  #[test]
  fn resynchronises_when_the_leader_steps() {
    for step in [5_000_000_000, 1_200_000, -3_000_000, -5_000_000_000] {
      let mut servo = Servo::new();
      feed(&mut servo, 0, 40, 20_000);
      // 4 Syncs per second for 3 s
      for i in 0..12 {
        let local = 6_000_000_000 + i * 250_000_000;
        servo.add_sync(local + jitter(i, 20_000), leader_at(local) - DELAY + step);
      }
      let overlay = servo.overlay().unwrap();
      let local = 9_000_000_000;
      let error = overlay.underlying_to_overlay_ns(local) - (leader_at(local) + step);
      assert!(error.abs() < DELAY + 30_000, "{error} ns after a step of {step} ns");
    }
  }

  /// NTP slews the clocks of some computers.
  #[test]
  fn follows_a_change_of_frequency() {
    let mut servo = Servo::new();
    let leader =
      |local: i64| leader_at(local) + ((local - 100_000_000_000).max(0) as f64 * -200e-6) as i64;
    for i in 1..=160 {
      let local = i * 1_000_000_000;
      servo.add_sync(local, leader(local) - DELAY);
      servo.add_delay(local, local, leader(local) + DELAY);
    }
    let local = 161_000_000_000;
    let error = servo.overlay().unwrap().underlying_to_overlay_ns(local) - leader(local);
    assert!(error.abs() < 50_000, "{error} ns");
  }

  #[test]
  fn averages_permanent_jitter() {
    let mut servo = Servo::new();
    for i in 0..1200 {
      let local = 1_000_000_000 + i * 250_000_000;
      // 0.1 to 1 ms late, in both directions
      let late = |i| 100_000 + (i * 617) % 997 * 900;
      servo.add_sync(local + late(i), leader_at(local) - DELAY);
      if i % 4 == 0 {
        servo.add_delay(local, local, leader_at(local) + DELAY + late(i + 7));
      }
      if i >= 80 {
        let error = servo.overlay().unwrap().underlying_to_overlay_ns(local) - leader_at(local);
        assert!(error.abs() < 150_000, "{error} ns");
      }
    }
  }

  /// How late messages are on a Windows PC with all cores busy: 0.1 to 11 ms, half of them more than 3 ms.
  fn lateness(i: i64) -> i64 {
    let x = ((i * 617) % 997) as f64 / 997.0;
    100_000 + (11e6 * x * x) as i64
  }

  /// `seconds` of 4 Syncs and a Delay_Req per second, all late, with the leader's clock at `leader(local time)`.
  /// Returns the clock's largest error and its largest move at once.
  fn feed_late(servo: &mut Servo, from: i64, seconds: i64, leader: impl Fn(i64) -> i64) -> (i64, i64) {
    let (mut worst_error, mut worst_move) = (0, 0);
    let mut previous = servo.overlay();
    for i in 0..seconds * 4 {
      let local = from + i * 250_000_000;
      let received = local + lateness(i);
      servo.add_sync(received, leader(local) - DELAY);
      if i % 4 == 0 {
        servo.add_delay(local, local, leader(local) + DELAY + lateness(i + 500));
      }
      let Some(overlay) = servo.overlay() else {
        continue;
      };
      let time = overlay.underlying_to_overlay_ns(received);
      worst_error = worst_error.max((time - leader(received)).abs());
      worst_move =
        worst_move.max(previous.map_or(0, |p| (time - p.underlying_to_overlay_ns(received)).abs()));
      previous = Some(overlay);
    }
    (worst_error, worst_move)
  }

  #[test]
  fn carries_on_while_messages_are_late() {
    let mut servo = Servo::new();
    feed(&mut servo, 0, 160, 20_000);
    let (error, moved) = feed_late(&mut servo, 21_000_000_000, 300, leader_at);
    assert!(error < 200_000 && moved < 100_000, "error {error} ns, moved by {moved} ns");
  }

  #[test]
  fn least_late_messages_correct_drift() {
    // 3.6 ms in this hour or, started up while messages were late, not knowing the frequency: 72 ms
    for (starts_late, ppm) in [(false, 1.0), (false, -1.0), (true, 20.0 - PPM), (true, -20.0 - PPM)] {
      let mut servo = Servo::new();
      let from = 21_000_000_000;
      let leader = |local: i64| leader_at(local) + ((local - from) as f64 * ppm * 1e-6) as i64;
      if starts_late {
        feed_late(&mut servo, 1_000_000_000, 20, leader);
      } else {
        feed(&mut servo, 0, 160, 20_000);
      }
      let (error, moved) = feed_late(&mut servo, from, 3600, leader);
      assert!(error < 700_000 && moved < 250_000, "{ppm} ppm: error {error} ns, moved by {moved} ns");
    }
  }

  #[test]
  fn keeps_a_step_from_while_messages_were_late() {
    for step in [50_000_000, -50_000_000] {
      let mut servo = Servo::new();
      feed(&mut servo, 0, 160, 20_000);
      feed_late(&mut servo, 21_000_000_000, 20, leader_at);
      let stepped = |local| leader_at(local) + step;
      feed_late(&mut servo, 41_000_000_000, 20, stepped);
      // good measurements for 10 s: from 2 s on, it has synchronised and must stay right
      for i in 0..40 {
        let local = 61_000_000_000 + i * 250_000_000;
        servo.add_sync(local, stepped(local) - DELAY);
        if i % 4 == 0 {
          servo.add_delay(local, local, stepped(local) + DELAY);
        }
        let error = servo.overlay().unwrap().underlying_to_overlay_ns(local) - stepped(local);
        assert!(i < 8 || error.abs() < 50_000, "{error} ns after a step of {step} ns, Sync {i}");
      }
    }
  }

  #[test]
  fn corrects_a_path_measured_against_the_wrong_clock() {
    let mut servo = Servo::new();
    for i in 0..16 {
      let local = 1_000_000_000 + i * 250_000_000;
      servo.add_sync(local, leader_at(local) - DELAY);
    }
    // the leader stepped and the first message after that is its reply: the path seems to take 25 ms
    let stepped = |local| leader_at(local) + 50_000_000;
    servo.add_delay(4_900_000_000, 4_900_000_000, stepped(4_900_000_000) + DELAY);
    feed_late(&mut servo, 5_000_000_000, 30, stepped);
    let (error, _) = feed_late(&mut servo, 35_000_000_000, 60, stepped);
    assert!(error < 500_000, "{error} ns");
  }

  /// A busy leader reads its own copy of a Sync late, so that its Follow_Up has a later time.
  #[test]
  fn ignores_syncs_that_seem_early() {
    let mut servo = Servo::new();
    feed(&mut servo, 0, 160, 0);
    for i in 0..40 {
      let local = 21_000_000_000 + i * 250_000_000;
      servo.add_sync(local, leader_at(local) - DELAY + if i % 4 == 0 { 3_000_000 } else { 0 });
      if i % 4 == 0 {
        servo.add_delay(local, local, leader_at(local) + DELAY);
      }
      let error = servo.overlay().unwrap().underlying_to_overlay_ns(local) - leader_at(local);
      assert!(error.abs() < 100_000, "{error} ns at Sync {i}");
    }
  }

  #[test]
  fn recovers_from_starting_up_while_messages_are_late() {
    let mut servo = Servo::new();
    feed_late(&mut servo, 0, 20, leader_at);
    assert!(servo.overlay().is_some());
    // 4 s of good measurements, from 21 s on
    feed(&mut servo, 160, 32, 20_000);
    let local = 1_000_000_000 + 192 * 125_000_000;
    let error = servo.overlay().unwrap().underlying_to_overlay_ns(local) - leader_at(local);
    assert!(error.abs() < 50_000, "{error} ns");
  }
}
