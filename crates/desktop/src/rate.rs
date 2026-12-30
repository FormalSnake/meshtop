//! Decides how much video to send from what the viewer acknowledges. A port of
//! `RateController.swift` and `Refiner.swift` in `desktop-helper/Sources/DesktopStreamCore`: a change of one
//! belongs in both.
//!
//! The stream rides TCP hops (ssh, a WebSocket, maybe a tunnel), so a link that is too slow shows up as
//! acknowledgements that come back later. Only a hop over datagrams reports loss, which its sender repairs. The
//! controller keeps the bytes in flight under what the link carries in about a tenth of a second: a frame that
//! would exceed that is not encoded at all, so delay stays bounded instead of building a backlog.

use std::collections::VecDeque;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Plan {
    pub bitrate: u32,
    pub fps: u32,
    pub scale: f64,
}

pub const FLOOR: u32 = 250_000;
const SCALES: [f64; 3] = [1., 0.75, 0.5];
/// Bits per pixel per frame below which moving desktop content turns to mush.
const MOTION_BITS_PER_PIXEL: f64 = 0.022;
const LARGE_FRAME_BYTES: usize = 24_000;
/// With no more than this in flight, a frame's delay is the link's own to within an eighth of what a large frame
/// takes.
const PROBE_BYTES: usize = LARGE_FRAME_BYTES / 8;
/// Finer than this costs bits that text on a screen does not show.
pub const FINEST_QP: u32 = 20;
/// TCP starts with ten packets, also after a rest, and doubles that every round trip.
const FIRST_WINDOW: f64 = 14_000.;
/// What a frame may take while the picture keeps moving.
const MOTION_FRAME_TIME: f64 = 0.08;
/// Stands in for a round trip that was never measured.
const LIKELY_ROUND_TRIP: f64 = 0.1;

pub struct RateController {
    pub bitrate: u32,
    pub base_delay: Option<f64>,
    pixels: u32,
    max_fps: u32,
    fps_cap: u32,
    inflight: VecDeque<Sent>,
    inflight_bytes: usize,
    /// What TCP was last seen to send in one round trip, in bytes, and when.
    window: (f64, f64),
    /// The video goes over datagrams, whose sender has no such window.
    is_datagrams: bool,
    /// Since when something has been in flight without a pause.
    busy_since: f64,
    delay_samples: Vec<(f64, f64)>,
    smoothed_delay: Option<f64>,
    probes: Vec<(f64, f64)>,
    /// The last known round trip, which may be out of date.
    round_trip: Option<f64>,
    acked: Vec<(f64, usize)>,
    sent: Vec<(f64, usize)>,
    slow_start: bool,
    /// The share of packets the link loses at any rate.
    own_loss: f64,
    last_loss_at: f64,
    loss_cut: Option<LossCut>,
    /// When the last large frame's transfer was measured, and what it gave in bits per second.
    measured: Option<(f64, f64)>,
    last_ack_at: f64,
    /// What the link last proved to carry: growth is quick below it and careful above.
    knee: f64,
    last_decrease: f64,
    last_increase: f64,
    scale: f64,
    scale_candidate: Option<(f64, f64)>,
    last_scale_change: f64,
    busy_acks: u32,
    calm_since: Option<f64>,
    /// The finest quantizer that keeps the frames of a scroll or a video small enough, and until when.
    motion: (u32, f64),
}

/// A decrease for loss, and what it started from.
struct LossCut {
    at: f64,
    loss: f64,
    bitrate: u32,
}

struct Sent {
    sequence: u32,
    bytes: usize,
    /// Bytes in flight once it was sent, itself included.
    ahead: usize,
    at: f64,
}

impl RateController {
    pub fn new(pixels: u32, max_fps: u32) -> Self {
        Self {
            bitrate: 1_500_000,
            base_delay: None,
            pixels: pixels.max(1),
            max_fps,
            fps_cap: max_fps,
            inflight: VecDeque::new(),
            inflight_bytes: 0,
            window: (FIRST_WINDOW, f64::NEG_INFINITY),
            is_datagrams: false,
            busy_since: f64::NEG_INFINITY,
            delay_samples: Vec::new(),
            smoothed_delay: None,
            probes: Vec::new(),
            round_trip: None,
            acked: Vec::new(),
            sent: Vec::new(),
            slow_start: true,
            own_loss: 0.,
            last_loss_at: 0.,
            loss_cut: None,
            measured: None,
            last_ack_at: f64::NEG_INFINITY,
            knee: f64::INFINITY,
            last_decrease: f64::NEG_INFINITY,
            last_increase: f64::NEG_INFINITY,
            scale: 1.,
            scale_candidate: None,
            last_scale_change: f64::NEG_INFINITY,
            busy_acks: 0,
            calm_since: None,
            motion: (0, f64::NEG_INFINITY),
        }
    }

    pub fn ceiling(&self) -> u32 {
        ((f64::from(self.pixels) * 60. * 0.12) as u32).clamp(2_000_000, 40_000_000)
    }

    pub fn resize(&mut self, pixels: u32) {
        self.pixels = pixels.max(1);
        self.bitrate = self.bitrate.min(self.ceiling());
    }

    pub fn frame_sent(&mut self, sequence: u32, bytes: usize, now: f64) {
        if self.inflight.is_empty() {
            self.busy_since = now;
        }
        self.inflight_bytes += bytes;
        self.inflight.push_back(Sent { sequence, bytes, ahead: self.inflight_bytes, at: now });
        self.sent.push((now, bytes));
        trim(&mut self.sent, now, 1.);
    }

    /// `loss`: the share of the packets lost lately, from a hop that sends the video as datagrams.
    pub fn acknowledged(&mut self, sequence: u32, decode_queue: u8, loss: Option<f64>, now: f64) {
        self.is_datagrams = loss.is_some();
        self.note_decode_queue(decode_queue, now);
        // Found by its own number: numbers wrap, so an older frame can have the larger one.
        let Some(index) = self.inflight.iter().position(|sent| sent.sequence == sequence) else { return };
        let Sent { bytes, ahead, at, .. } = self.inflight[index];
        let previous_ack = std::mem::replace(&mut self.last_ack_at, now);
        for sent in self.inflight.drain(..=index) {
            self.inflight_bytes -= sent.bytes;
            self.acked.push((now, sent.bytes));
        }
        trim(&mut self.acked, now, 1.);

        let delay = now - at;
        let window = self.window.0;
        if ahead as f64 > window / 2. {
            self.window = ((window + bytes as f64).min(1e8), now);
        }
        if ahead <= PROBE_BYTES {
            self.probes.push((now, delay));
        }
        trim(&mut self.probes, now, 10.);
        let fresh_round_trip = self.probes.iter().map(|(_, delay)| *delay).reduce(f64::min);
        self.round_trip = fresh_round_trip.or(self.round_trip);
        let excess_loss = self.note_loss(loss.unwrap_or(0.), now);
        let mut is_ordinary = true;
        if bytes >= LARGE_FRAME_BYTES {
            // A large frame's delay is mostly its own transfer time, which measures the link rather than a
            // queue: it sets the rate and is left out of the congestion signal. Frames before it had to drain
            // first, so its own transfer starts at their acknowledgement. Acknowledgements can arrive in a
            // bunch, which makes that look instant: everything that was in flight also had to fit in the time
            // since the frame was sent.
            let link_rate = |round_trip: f64| {
                let since_sent = delay - round_trip;
                let alone = since_sent.min(now - previous_ack).max(0.004);
                (bytes as f64 / alone).min(ahead as f64 / since_sent.max(0.004)) * 8.
            };
            let transfer = |rate: f64| (bytes * 8) as f64 / rate;
            // Without a recent round trip the rate is only raised on what is certain, and only lowered on what
            // the last known one does not explain. More than TCP sends at once takes several.
            let at_least = link_rate(fresh_round_trip.unwrap_or(0.));
            if at_least * 0.7 > f64::from(self.bitrate) && excess_loss < 0.05 {
                // Over datagrams the acknowledgement is a forecast, which misses the queue the frame itself makes.
                let most = if self.is_datagrams { f64::from(self.bitrate) * 1.25 } else { f64::INFINITY };
                self.bitrate = ((at_least * 0.7).min(most) as u32).min(self.ceiling());
                return;
            }
            let rounds = if self.is_datagrams { 1. } else { (ahead as f64 / window + 1.).log2().ceil().max(1.) };
            let likely = link_rate(self.round_trip.unwrap_or(LIKELY_ROUND_TRIP) * rounds);
            // Shorter ones are mostly jitter.
            if transfer(likely) > 0.15 {
                self.measured = Some((now, likely));
                if likely * 0.9 < f64::from(self.bitrate) {
                    self.lower(likely * 0.9, now);
                }
            }
            // On a fast link this is an ordinary frame, whose delay says as much as any other.
            is_ordinary = transfer(at_least) <= 0.05;
        }
        if is_ordinary {
            self.delay_samples.push((now, delay));
            trim(&mut self.delay_samples, now, 10.);
            self.base_delay = self.delay_samples.iter().map(|(_, delay)| *delay).reduce(f64::min);
            self.smoothed_delay = Some(self.smoothed_delay.map_or(delay, |before| before * 0.75 + delay * 0.25));
        }
        let queueing = self.smoothed_delay.unwrap_or(0.) - self.base_delay.unwrap_or(0.);
        let bitrate = f64::from(self.bitrate);
        if let Some(loss) = loss.filter(|_| excess_loss > 0.1) {
            // A buffer too short to show as delay: what the link does not carry is dropped.
            let through = rate(&self.acked, now, 1.) * (1. - loss);
            if now - self.last_decrease > 1. && self.loss_cut.is_none() && through < bitrate {
                self.loss_cut = Some(LossCut { at: now, loss, bitrate: self.bitrate });
                self.lower(through.max(bitrate * 0.5), now);
            }
        } else if !is_ordinary {
            // It says nothing about a queue.
        } else if queueing > 0.1 {
            self.decrease(now);
        } else if queueing < 0.03
            && excess_loss < 0.05
            && now - self.last_decrease > 1.
            && now - self.last_increase >= 0.25
            && rate(&self.sent, now, 0.5) >= bitrate * 0.7
        {
            let is_quick = self.slow_start || bitrate < self.knee * 0.85;
            let next = if is_quick { bitrate * 1.25 } else { bitrate * 1.05 + 20_000. };
            self.bitrate = (next as u32).min(self.ceiling());
            self.last_increase = now;
        }
    }

    /// Call a few times a second: catches a link that stopped acknowledging altogether.
    pub fn tick(&mut self, now: f64) {
        // TCP gives up half of a window it does not fill for as long as a retransmission would take.
        let patience = self.base_delay.unwrap_or(0.05) + 0.2;
        let (window, used_at) = self.window;
        if now - used_at > patience {
            let halvings = ((now - used_at) / patience).floor().min(20.);
            self.window = ((window * 0.5_f64.powf(halvings)).max(FIRST_WINDOW), now);
        }
        let Some(oldest) = self.inflight.front() else { return };
        // A key frame takes its time on a slow link; only what the rate does not explain is a stall.
        let expected = (self.inflight_bytes * 8) as f64 / f64::from(self.bitrate);
        if now - oldest.at > self.base_delay.unwrap_or(0.05) + 0.5 + expected {
            self.decrease(now);
        }
    }

    /// False while the viewer has not caught up: the next frame is skipped, not queued.
    pub fn can_send(&self, now: f64) -> bool {
        let Some(oldest) = self.inflight.front() else { return true };
        let base = self.base_delay.unwrap_or(0.05);
        if now - oldest.at > base + 0.35 {
            return false;
        }
        let budget = (f64::from(self.bitrate) / 8. * (base + 0.12)) as usize;
        self.inflight_bytes < budget.max(12_000)
    }

    /// The finest quantizer for a picture in which this many pixels are new. One such change arrives within about
    /// a fifth of a second, and the repeats that follow bring the detail. While they keep coming it is as coarse as
    /// the last ones turned out to need.
    pub fn finest_qp(&self, changed_pixels: u32, now: f64) -> u32 {
        let once = self.finest_qp_once(changed_pixels);
        let (held, until) = self.motion;
        let is_large = page_bytes(changed_pixels) > self.motion_bytes();
        if is_large && now < until { once.max(held) } else { once }
    }

    /// Call for every new picture that is not a key frame. One that takes too long in the middle of a scroll makes
    /// the next one as large: by then the content has moved further than the encoder looks.
    pub fn picture_encoded(&mut self, bytes: usize, changed_pixels: u32, finest_qp: u32, now: f64) {
        let coarser = (7. * (bytes.max(1) as f64 / self.motion_bytes()).log2()).ceil() as i32;
        let needed = finest_qp.saturating_add_signed(coarser);
        if needed > self.finest_qp_once(changed_pixels) {
            let (held, until) = self.motion;
            let held = if now < until { held } else { 0 };
            self.motion = (needed.max(held.saturating_sub(1)).min(51), now + 1.);
        }
    }

    fn finest_qp_once(&self, changed_pixels: u32) -> u32 {
        let excess = page_bytes(changed_pixels) / (f64::from(self.available()) / 8. * 0.2);
        if excess > 1. { (22 + (7. * excess.log2()) as u32).min(42) } else { FINEST_QP }
    }

    fn motion_bytes(&self) -> f64 {
        f64::from(self.available()) / 8. * MOTION_FRAME_TIME
    }

    /// `is_still`: nothing on the screen has changed for a moment. Scaling down only buys motion, so a still
    /// picture goes back to full size, however slow the link.
    pub fn plan(&mut self, now: f64, is_still: bool) -> Plan {
        let moving = || SCALES.into_iter().find(|scale| self.frames_per_second(*scale) >= 20.).unwrap_or(0.5);
        let wanted = if is_still { 1. } else { moving() };
        if wanted == self.scale {
            self.scale_candidate = None;
        } else if self.scale_candidate.is_none_or(|(scale, _)| scale != wanted) {
            self.scale_candidate = Some((wanted, now));
        }
        let (patience, rest) = match is_still {
            true => (0., 1.),
            false => (if wanted < self.scale { 2. } else { 5. }, 4.),
        };
        let is_due = self.scale_candidate.is_some_and(|(_, since)| now - since >= patience);
        if is_due && now - self.last_scale_change >= rest {
            self.scale = wanted;
            self.scale_candidate = None;
            self.last_scale_change = now;
        }
        let possible = self.frames_per_second(self.scale);
        let ladder = [60, 30, 20, 15].into_iter().find(|fps| f64::from(*fps) <= possible * 1.1).unwrap_or(10);
        Plan { bitrate: self.available(), fps: ladder.min(self.fps_cap), scale: self.scale }
    }

    /// The bitrate, held to what TCP sends in a fifth of a second while its window doubles every round trip: more
    /// only waits in the socket, and the viewer gets it in bursts with a still picture between them.
    fn available(&self) -> u32 {
        if self.is_datagrams {
            return self.bitrate;
        }
        let soon = self.window.0 * ((0.2 / self.base_delay.unwrap_or(0.05)).exp2() - 1.);
        (f64::from(self.bitrate).min(soon * 8. / 0.2) as u32).max(FLOOR)
    }

    fn frames_per_second(&self, scale: f64) -> f64 {
        // A screen with little on it never measures the link, so its low rate is no limit.
        if self.slow_start {
            return f64::INFINITY;
        }
        f64::from(self.bitrate) / (f64::from(self.pixels) * scale * scale * MOTION_BITS_PER_PIXEL)
    }

    fn decrease(&mut self, now: f64) {
        if now - self.last_decrease <= (2. * self.smoothed_delay.unwrap_or(0.15)).max(0.3) {
            return;
        }
        let bitrate = f64::from(self.bitrate);
        let mut next = bitrate * 0.75;
        // The time before the first acknowledgement after a rest is not the link's doing.
        let busy = (now - self.busy_since - self.base_delay.unwrap_or(0.)).min(1.);
        if let Some((_, rate)) = self.measured.filter(|(at, _)| now - at < 3.) {
            next = next.min(rate * 0.9);
        } else if busy > 0.1 && rate(&self.sent, now, busy) >= bitrate * 0.5 {
            // What got through while the link was the limit is the link's rate. With a large frame still on
            // its way nothing got through yet, which says nothing.
            next = next.min((rate(&self.acked, now, busy) * 0.85).max(bitrate * 0.5));
        }
        self.lower(next, now);
    }

    /// Returns the loss beyond the link's own: what a lower rate did not cure is not a full buffer.
    fn note_loss(&mut self, loss: f64, now: f64) -> f64 {
        // The loss is reported over two seconds, so an earlier look still holds the higher rate. Few packets make a
        // rough share, and a cut comes at a peak of it: a full buffer loses far less.
        if let Some(cut) = self.loss_cut.take_if(|cut| now - cut.at > 3.)
            && loss > cut.loss * 0.5
        {
            self.own_loss = loss.min(0.15);
            self.bitrate = self.bitrate.max(cut.bitrate).min(self.ceiling());
        }
        self.own_loss = self.own_loss.min(loss.max(self.own_loss - (now - self.last_loss_at) * 0.01));
        self.last_loss_at = now;
        loss - self.own_loss
    }

    fn lower(&mut self, next: f64, now: f64) {
        self.knee = next / 0.9;
        self.bitrate = (next as u32).max(FLOOR);
        self.slow_start = false;
        self.last_decrease = now;
    }

    fn note_decode_queue(&mut self, queue: u8, now: f64) {
        if queue >= 4 {
            self.calm_since = None;
            self.busy_acks += 1;
            if self.busy_acks >= 15 {
                self.busy_acks = 0;
                self.fps_cap = (self.fps_cap / 2).max(15);
            }
            return;
        }
        self.busy_acks = 0;
        if queue > 1 || self.fps_cap >= self.max_fps {
            self.calm_since = None;
        } else if now - *self.calm_since.get_or_insert(now) >= 10. {
            self.fps_cap = (self.fps_cap * 2).min(self.max_fps);
            self.calm_since = Some(now);
        }
    }
}

/// Decides how long a picture that stopped changing is encoded again.
///
/// Repeats run on `Refiner::BITRATE`, not on the link's rate: held to a slow link's rate the encoder pays for a
/// large frame by starving or dropping the next ones, and a tiny repeat then means nothing. The
/// acknowledgements still pace them. The encoder sharpens a step per repeat, so they grow first and collapse
/// once the picture is as fine as it gets. Growth is therefore never a sign that it is done, and the first ones
/// can still be starved by the frame before them.
pub struct Refiner {
    pub wants_repeat: bool,
    pixels: usize,
    last: usize,
    settled: u32,
    spent: usize,
}

impl Refiner {
    pub const BITRATE: u32 = 30_000_000;
    /// Repeats in a row that have to add nothing. Up to two starved ones were seen before real detail.
    const ENOUGH: u32 = 5;

    pub fn new(pixels: u32) -> Self {
        Self { wants_repeat: false, pixels: pixels.max(1) as usize, last: 0, settled: 0, spent: 0 }
    }

    pub fn picture_changed(&mut self) {
        *self = Self { wants_repeat: true, last: 0, settled: 0, spent: 0, ..*self };
    }

    pub fn repeated(&mut self, bytes: usize) {
        let is_empty = bytes * 6000 < self.pixels;
        let is_growing = bytes * 10 > self.last * 11;
        let is_small = bytes * 1200 < self.pixels;
        // Some content costs a little on every repeat.
        let is_level = bytes * 300 < self.pixels && bytes * 10 > self.last * 9;
        self.settled = if is_empty || !is_growing && (is_small || is_level) { self.settled + 1 } else { 0 };
        self.last = bytes;
        self.spent += bytes;
        // Grain that never settles must not keep a still screen streaming.
        if self.settled == Self::ENOUGH || self.spent * 2 > self.pixels {
            self.wants_repeat = false;
        }
    }
}

/// Measured on pages of text at a quantizer of 22; every 7 more halve it.
fn page_bytes(pixels: u32) -> f64 {
    f64::from(pixels) * 0.175
}

fn rate(samples: &[(f64, usize)], now: f64, window: f64) -> f64 {
    let bytes: usize = samples.iter().filter(|(at, _)| now - at <= window).map(|(_, bytes)| bytes).sum();
    (bytes * 8) as f64 / window
}

fn trim<T>(samples: &mut Vec<(f64, T)>, now: f64, window: f64) {
    samples.retain(|(at, _)| now - at <= window);
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;

    /// A link with a fixed rate and round trip: frames queue behind each other the way TCP does.
    struct Link {
        bits_per_second: f64,
        round_trip: f64,
        free_at: f64,
        pending: VecDeque<(u32, f64)>,
    }

    impl Link {
        fn new(bits_per_second: f64, round_trip: f64) -> Self {
            Self { bits_per_second, round_trip, free_at: 0., pending: VecDeque::new() }
        }

        fn send(&mut self, sequence: u32, bytes: usize, now: f64) {
            self.free_at = self.free_at.max(now) + (bytes * 8) as f64 / self.bits_per_second;
            self.pending.push_back((sequence, self.free_at + self.round_trip));
        }
    }

    #[test]
    fn a_resize_keeps_an_outstanding_key_frame_until_it_is_acknowledged() {
        let mut controller = RateController::new(1_000_000, 60);
        let mut link = Link::new(2_500_000., 0.06);
        controller.frame_sent(7, 150_000, 0.);
        link.send(7, 150_000, 0.);
        for step in 1..=20 {
            controller.resize(800 * (600 + step));
            assert!(!controller.can_send(f64::from(step) / 100.));
        }
        let (sequence, at) = link.pending[0];
        controller.acknowledged(sequence, 0, None, at);
        assert!(controller.can_send(at));
        assert!(controller.inflight.is_empty());
    }

    fn run(bits_per_second: f64, round_trip: f64, seconds: f64) -> (RateController, f64, u32, u32) {
        let mut controller = RateController::new(1_600 * 1_200, 60);
        let mut link = Link::new(bits_per_second, round_trip);
        let mut sent_at = HashMap::new();
        let (mut sequence, mut next_frame, mut worst, mut now) = (0, 0., 0_f64, 0.);
        let mut lowest = u32::MAX;
        while now < seconds {
            while let Some((acked, _)) = link.pending.pop_front_if(|(_, at)| *at <= now) {
                controller.acknowledged(acked, 0, None, now);
                if let Some(at) = sent_at.remove(&acked)
                    && now > 5.
                {
                    worst = worst.max(now - at);
                }
            }
            controller.tick(now);
            let plan = controller.plan(now, false);
            lowest = lowest.min(plan.bitrate);
            if now >= next_frame && controller.can_send(now) {
                let bytes = if sequence == 0 { 150_000 } else { (plan.bitrate / 8 / plan.fps).max(200) as usize };
                controller.frame_sent(sequence, bytes, now);
                link.send(sequence, bytes, now);
                sent_at.insert(sequence, now);
                sequence += 1;
                next_frame = now + 1. / f64::from(plan.fps);
            }
            now += 0.001;
        }
        (controller, worst, sequence, lowest)
    }

    #[test]
    fn a_slow_link_gets_its_rate_and_a_bounded_delay() {
        let (controller, worst, frames, _) = run(2_500_000., 0.06, 30.);
        assert!((1_200_000..3_000_000).contains(&controller.bitrate), "{}", controller.bitrate);
        assert!(worst < 0.06 + 0.35, "{worst}");
        assert!(frames >= 15 * 25, "{frames}");
    }

    #[test]
    fn a_key_frame_on_its_way_does_not_collapse_the_rate() {
        let (controller, .., lowest) = run(1_000_000., 0.06, 3.);
        assert!(lowest > 600_000, "{lowest}");
        assert!(controller.bitrate < 1_100_000, "{}", controller.bitrate);
    }

    #[test]
    fn a_frame_just_below_large_does_not_pass_for_the_round_trip() {
        let mut controller = RateController::new(5_184_000, 60);
        // A 1 Mbit/s link with a 60 ms round trip. By the last frame only the second is recent.
        for (sequence, (bytes, at)) in (0..).zip([(23_000, 0.), (23_000, 11.), (24_000, 12.)]) {
            controller.frame_sent(sequence, bytes, at);
            controller.acknowledged(sequence, 0, None, at + 0.06 + (bytes * 8) as f64 / 1_000_000.);
        }
        assert!(controller.bitrate < 1_600_000, "{}", controller.bitrate);
    }

    #[test]
    fn a_far_link_without_small_frames_still_climbs() {
        let (controller, ..) = run(100_000_000., 0.25, 25.);
        assert!(controller.bitrate > 12_000_000, "{}", controller.bitrate);
    }

    #[test]
    fn a_far_link_is_not_taken_for_a_slow_one() {
        let (controller, ..) = run(100_000_000., 0.25, 8.);
        assert!(controller.bitrate > 8_000_000, "{}", controller.bitrate);
    }

    #[test]
    fn large_frames_alone_do_not_pass_for_a_fast_link() {
        let mut controller = RateController::new(5_184_000, 60);
        let (mut free, mut highest) = (0., 0);
        // A 1 Mbit/s link that only ever sees large frames, two at a time.
        for pair in 0..20 {
            let sent = free + 0.1;
            let first = pair * 2;
            controller.frame_sent(first, 60_000, sent);
            controller.frame_sent(first + 1, 60_000, sent + 0.01);
            free = sent + 0.96;
            // Every third pair is acknowledged in one go.
            controller.acknowledged(first, 0, None, if pair % 3 == 0 { free + 0.06 } else { sent + 0.54 });
            controller.acknowledged(first + 1, 0, None, free + 0.061);
            highest = highest.max(controller.bitrate);
        }
        assert!(highest < 1_600_000, "{highest}");
        assert!(controller.bitrate > 600_000, "{}", controller.bitrate);
    }

    #[test]
    fn an_acknowledgement_across_the_wrap_of_the_numbers_retires_what_came_before() {
        let mut controller = RateController::new(1_000_000, 60);
        for sequence in [u32::MAX - 1, u32::MAX, 0, 1] {
            controller.frame_sent(sequence, 1_000, 0.);
        }
        for (sequence, left) in [(u32::MAX, 2), (u32::MAX, 2), (1, 0)] {
            controller.acknowledged(sequence, 0, None, 0.1);
            assert_eq!(controller.inflight.len(), left);
        }
    }

    #[test]
    fn motion_after_a_rest_starts_with_what_tcp_sends_in_one_round_trip() {
        let after_rest = |loss: Option<f64>| {
            let mut controller = RateController::new(1_600_000, 60);
            let mut sequence = 0;
            let mut send = |controller: &mut RateController, from: f64, to: f64| {
                let mut acks = VecDeque::new();
                for now in (0..).map(|step| from + f64::from(step) / 60.).take_while(|now| *now < to) {
                    while let Some((acked, at)) = acks.pop_front_if(|(_, at)| *at <= now) {
                        controller.acknowledged(acked, 0, loss, at);
                    }
                    controller.tick(now);
                    let bytes = controller.plan(now, false).bitrate / 480;
                    controller.frame_sent(sequence, bytes as usize, now);
                    acks.push_back((sequence, now + 0.24));
                    sequence += 1;
                }
                acks.into_iter().for_each(|(acked, at)| controller.acknowledged(acked, 0, loss, at));
            };
            send(&mut controller, 0., 8.);
            controller.tick(12.);
            let rested = controller.plan(12., false).bitrate;
            send(&mut controller, 12., 13.5);
            (rested, controller.plan(13.5, false).bitrate)
        };
        let (rested, later) = after_rest(None);
        assert!(rested < 500_000, "{rested}");
        assert!(later > 5_000_000, "{later}");
        assert!(after_rest(Some(0.)).0 > 5_000_000);
    }

    #[test]
    fn loss_takes_the_rate_to_what_gets_through() {
        let mut controller = RateController::new(1_600_000, 60);
        // 2 Mbit/s sent, a quarter of it lost, with no delay to show for it.
        for frame in 0..600 {
            let now = f64::from(frame) / 60.;
            controller.frame_sent(frame, 4_166, now);
            let loss = if controller.bitrate > 1_600_000 { 0.25 } else { 0. };
            controller.acknowledged(frame, 0, Some(loss), now + 0.01);
        }
        assert!((1_000_001..2_100_000).contains(&controller.bitrate), "{}", controller.bitrate);
    }

    #[test]
    fn loss_that_a_lower_rate_does_not_cure_leaves_the_rate_alone() {
        let mut controller = RateController::new(1_600_000, 60);
        for frame in 0..1_800 {
            let now = f64::from(frame) / 60.;
            let bytes = controller.plan(now, false).bitrate / 480;
            controller.frame_sent(frame, bytes as usize, now);
            controller.acknowledged(frame, 0, Some(0.12), now + 0.01);
        }
        assert!(controller.bitrate > 5_000_000, "{}", controller.bitrate);
    }

    #[test]
    fn the_swings_of_a_loss_taken_over_few_packets_do_not_lower_the_rate() {
        let mut controller = RateController::new(1_600_000, 60);
        // Half of the rate in use, so it does not grow.
        let mut send = |frames: std::ops::Range<u32>, loss: f64| {
            for frame in frames {
                let now = f64::from(frame) / 60.;
                controller.frame_sent(frame, 1_500, now);
                controller.acknowledged(frame, 0, Some(loss), now + 0.01);
            }
            controller.bitrate
        };
        assert!(send(0..120, 0.16) < 1_500_000);
        assert_eq!(send(120..360, 0.1), 1_500_000);
        send(360..370, 0.04);
        assert_eq!(send(370..490, 0.15), 1_500_000);
    }

    #[test]
    fn loss_also_counts_when_every_frame_is_large() {
        let mut controller = RateController::new(1_600_000, 60);
        for frame in 0..30 {
            let now = f64::from(frame) / 10.;
            controller.frame_sent(frame, 25_000, now);
            controller.acknowledged(frame, 0, Some(0.25), now + 0.06);
            assert!(controller.bitrate <= 1_500_000, "{}", controller.bitrate);
        }
        assert!(controller.bitrate < 1_500_000);
    }

    #[test]
    fn the_rate_before_a_loss_stays_under_the_ceiling_of_a_smaller_picture() {
        let mut controller = RateController::new(1_600_000, 60);
        controller.frame_sent(0, 400_000, 0.);
        controller.acknowledged(0, 0, None, 0.01);
        assert!(controller.bitrate > 10_000_000);
        for frame in 1..360 {
            let now = f64::from(frame) / 60.;
            if frame == 120 {
                controller.resize(300_000);
            }
            controller.frame_sent(frame, 4_000, now);
            controller.acknowledged(frame, 0, Some(0.14), now + 0.01);
            assert!(frame < 120 || controller.bitrate <= controller.ceiling());
        }
    }

    #[test]
    fn frames_of_a_scroll_get_coarser_and_a_single_page_does_not() {
        let mut controller = RateController::new(1_600_000, 60);
        let page = 1_600_000;
        // What a page of text costs at a quantizer.
        let size = |qp: u32| 280_000. * 0.5_f64.powf((f64::from(qp) - 22.) / 7.);
        let once = controller.finest_qp(page, 0.);
        controller.picture_encoded(size(once) as usize, page, once, 0.);
        let next = controller.finest_qp(page, 0.1);
        assert!(size(next) <= f64::from(controller.bitrate) / 8. * 0.1, "{next}");
        assert_eq!(controller.finest_qp(20_000, 0.1), FINEST_QP);
        // The encoder finds the page back where it moved to, and the text can be finer again.
        for now in (0..120).map(|frame| 0.2 + f64::from(frame) / 60.) {
            let qp = controller.finest_qp(page, now);
            controller.picture_encoded(1_000, page, qp, now);
        }
        assert_eq!(controller.finest_qp(page, 2.2), once);
    }

    #[test]
    fn only_a_change_too_large_for_the_link_is_sent_coarse() {
        let mut controller = RateController::new(1_600_000, 60);
        assert_eq!(controller.finest_qp(20_000, 0.), FINEST_QP);
        assert!(controller.finest_qp(1_600_000, 0.) > 30);
        controller.frame_sent(0, 200_000, 0.);
        controller.acknowledged(0, 0, None, 0.01);
        assert_eq!(controller.finest_qp(1_600_000, 0.), FINEST_QP);
    }

    #[test]
    fn a_still_picture_goes_back_to_full_size() {
        let mut controller = RateController::new(6_400_000, 60);
        let steps = |from: i32, to: i32| (from..to).map(|step| f64::from(step) / 20.);
        steps(0, 60).for_each(|now| _ = controller.plan(now, false));
        let plan = controller.plan(3., false);
        assert_eq!((plan.scale, plan.fps), (1., 60));
        // Only a link that turned out to be slow gets a smaller picture.
        controller.frame_sent(0, 60_000, 3.);
        controller.acknowledged(0, 0, None, 3.8);
        steps(60, 160).for_each(|now| _ = controller.plan(now, false));
        assert!(controller.plan(8., false).scale < 1.);
        steps(160, 200).for_each(|now| _ = controller.plan(now, true));
        assert_eq!(controller.plan(10., true).scale, 1.);
    }

    fn repeats(sizes: &[usize], pixels: u32) -> usize {
        let mut refiner = Refiner::new(pixels);
        refiner.picture_changed();
        let mut sent = 0;
        while refiner.wants_repeat && sent < 1_000 {
            sent += 1;
            refiner.repeated(sizes[sent.min(sizes.len()) - 1]);
        }
        sent
    }

    #[test]
    fn repeats_that_grow_or_stall_at_the_links_pace_do_not_end_refining() {
        let sizes = [430, 4_900, 32_000, 38_000, 48_000, 48_000, 47_000, 5_000, 900];
        assert_eq!(repeats(&sizes, 1_600_000), 13);
        let large = [430, 4_900, 32_000, 90_000, 200_000, 260_000, 40_000, 9_000, 1_500];
        assert!(repeats(&large, 5_120 * 2_880) > large.len());
    }

    #[test]
    fn refining_ends_once_repeats_add_nothing() {
        assert_eq!(repeats(&[23_000, 6_000, 2_100, 2_000], 1_600_000), 8);
        assert!(repeats(&[12_000], 1_600_000) < 100);
    }

    #[test]
    fn a_fast_link_climbs_to_the_ceiling_within_seconds() {
        let (controller, worst, ..) = run(400_000_000., 0.004, 6.);
        assert_eq!(controller.bitrate, controller.ceiling());
        assert!(worst < 0.05, "{worst}");
    }

    #[test]
    fn nothing_is_sent_while_the_viewer_has_not_caught_up() {
        let mut controller = RateController::new(1_000_000, 60);
        assert!(controller.can_send(0.));
        controller.frame_sent(0, 400_000, 0.);
        assert!(!controller.can_send(0.01));
        controller.acknowledged(0, 0, None, 0.5);
        assert!(controller.can_send(0.5));
    }

    #[test]
    fn a_link_too_slow_for_full_size_sends_fewer_pixels() {
        let mut controller = RateController::new(3_200 * 2_000, 60);
        let (mut now, mut sequence) = (0., 0);
        // Acknowledgements that keep arriving late pull the rate down towards the floor.
        while now < 20. {
            controller.frame_sent(sequence, 4_000, now);
            controller.acknowledged(sequence, 0, None, now + if sequence < 3 { 0.02 } else { 0.4 });
            controller.plan(now, false);
            sequence += 1;
            now += 0.1;
        }
        let plan = controller.plan(now, false);
        assert!(plan.bitrate < 400_000, "{plan:?}");
        assert_eq!(plan.scale, 0.5);
        assert!(plan.fps >= 10);
    }

    #[test]
    fn a_slow_decoder_halves_the_frame_rate() {
        let mut controller = RateController::new(100_000, 60);
        let mut now = 0.;
        for sequence in 0..200 {
            controller.frame_sent(sequence, 30_000, now);
            controller.acknowledged(sequence, 6, None, now + 0.005);
            now += 0.016;
        }
        assert!(controller.plan(now, false).fps <= 30);
    }
}
