import Foundation

/// Decides how much video to send from what the viewer acknowledges.
///
/// The stream rides TCP hops (ssh, a WebSocket, maybe a tunnel), so a link that is too slow shows
/// up as acknowledgements that come back later. Only a hop over datagrams reports loss, which its
/// sender repairs. The controller keeps the bytes in
/// flight under what the link carries in about a tenth of a second: a frame that would exceed
/// that is not encoded at all, so delay stays bounded instead of building a backlog.
public struct RateController {
  public struct Plan: Equatable {
    public var bitrate: Int
    public var fps: Int
    public var scale: Double

    public init(bitrate: Int, fps: Int, scale: Double) {
      self.bitrate = bitrate
      self.fps = fps
      self.scale = scale
    }
  }

  public static let floor = 250_000
  static let scales = [1.0, 0.75, 0.5]
  /// Bits per pixel per frame below which moving desktop content turns to mush.
  static let motionBitsPerPixel = 0.022
  static let largeFrameBytes = 24_000
  static let motionFrameTime = 0.08
  /// With no more than this in flight, a frame's delay is the link's own to within an eighth of
  /// what a large frame takes.
  static let probeBytes = largeFrameBytes / 8

  public var ceiling: Int { min(40_000_000, max(2_000_000, Int(Double(pixels) * 60 * 0.12))) }
  public private(set) var bitrate: Int
  public private(set) var baseDelay: Double?

  /// TCP starts with ten packets, also after a rest, and doubles that every round trip.
  static let firstWindow = 14_000.0
  /// Stands in for a round trip that was never measured.
  static let likelyRoundTrip = 0.1

  private var pixels: Int
  private let maxFps: Int
  private var fpsCap: Int
  /// `ahead`: bytes in flight once the frame was sent, itself included.
  private var inflight: [(sequence: UInt32, bytes: Int, ahead: Int, sentAt: Double)] = []
  private var inflightBytes = 0
  /// What TCP was last seen to send in one round trip.
  private var window = (bytes: RateController.firstWindow, usedAt: -Double.infinity)
  /// The video goes over datagrams, whose sender has no such window.
  private var datagrams = false
  /// Since when something has been in flight without a pause.
  private var busySince = -Double.infinity
  private var delaySamples: [(at: Double, delay: Double)] = []
  private var smoothedDelay: Double?
  private var probes: [(at: Double, delay: Double)] = []
  /// The last known round trip, which may be out of date.
  private var roundTrip: Double?
  private var acked: [(at: Double, bytes: Int)] = []
  private var sent: [(at: Double, bytes: Int)] = []
  private var slowStart = true
  /// The share of packets the link loses at any rate.
  private var ownLoss = 0.0
  private var lastLossAt = 0.0
  /// The last decrease for loss, and the loss and the bitrate it started from.
  private var lossCut: (at: Double, loss: Double, bitrate: Int)?
  /// What the last large frame's transfer measured, in bits per second.
  private var measured: (at: Double, rate: Double)?
  private var lastAckAt = -Double.infinity
  /// What the link last proved to carry: growth is quick below it and careful above.
  private var knee = Double.infinity
  private var lastDecrease = -Double.infinity
  private var lastIncrease = -Double.infinity
  private var scale = 1.0
  private var scaleCandidate: (scale: Double, since: Double)?
  private var lastScaleChange = -Double.infinity
  private var busyAcks = 0
  private var calmSince: Double?
  /// The finest quantizer that keeps the frames of a scroll or a video small enough, and until when.
  private var motion = (qp: 0, until: -Double.infinity)

  public init(pixels: Int, maxFps: Int = 60) {
    self.pixels = max(1, pixels)
    self.maxFps = maxFps
    fpsCap = maxFps
    bitrate = 1_500_000
  }

  public mutating func resize(pixels: Int) {
    self.pixels = max(1, pixels)
    bitrate = min(ceiling, bitrate)
  }

  public var inflightFrames: Int { inflight.count }

  public mutating func frameSent(sequence: UInt32, bytes: Int, now: Double) {
    if inflight.isEmpty { busySince = now }
    inflightBytes += bytes
    inflight.append((sequence, bytes, inflightBytes, now))
    sent.append((now, bytes))
    trim(&sent, now: now, window: 1)
  }

  public mutating func acknowledged(sequence: UInt32, decodeQueue: Int, loss: Double? = nil, now: Double) {
    datagrams = loss != nil
    noteDecodeQueue(decodeQueue, now: now)
    // Found by its own number: numbers wrap, so an older frame can have the larger one.
    guard let index = inflight.firstIndex(where: { $0.sequence == sequence }) else { return }
    let (_, bytes, ahead, sentAt) = inflight[index]
    let delay = now - sentAt
    let previousAck = lastAckAt
    lastAckAt = now
    for frame in inflight[...index] {
      inflightBytes -= frame.bytes
      acked.append((now, frame.bytes))
    }
    inflight.removeSubrange(...index)
    trim(&acked, now: now, window: 1)

    let window = self.window
    if Double(ahead) > window.bytes / 2 { self.window = (min(1e8, window.bytes + Double(bytes)), now) }
    if ahead <= RateController.probeBytes { probes.append((now, delay)) }
    probes.removeAll { now - $0.at > 10 }
    let freshRoundTrip = probes.map(\.delay).min()
    roundTrip = freshRoundTrip ?? roundTrip
    let excessLoss = noteLoss(loss ?? 0, now: now)
    var ordinary = true
    if bytes >= RateController.largeFrameBytes {
      // A large frame's delay is mostly its own transfer time, which measures the link rather
      // than a queue: it sets the rate and is left out of the congestion signal.
      // Frames before it had to drain first, so its own transfer starts at their acknowledgement.
      // Acknowledgements can arrive in a bunch, which makes that look instant: everything that was
      // in flight also had to fit in the time since the frame was sent.
      func linkRate(roundTrip: Double) -> Double {
        let sinceSent = delay - roundTrip
        let alone = max(min(sinceSent, now - previousAck), 0.004)
        return min(Double(bytes) / alone, Double(ahead) / max(sinceSent, 0.004)) * 8
      }
      // Without a recent round trip the rate is only raised on what is certain, and only lowered
      // on what the last known one does not explain. More than TCP sends at once takes several.
      let atLeast = linkRate(roundTrip: freshRoundTrip ?? 0)
      if atLeast * 0.7 > Double(bitrate), excessLoss < 0.05 {
        // Over datagrams the acknowledgement is a forecast, which misses the queue the frame itself
        // makes.
        let most = datagrams ? Double(bitrate) * 1.25 : .infinity
        bitrate = min(ceiling, Int(min(atLeast * 0.7, most)))
        return
      }
      let transfer = Double(bytes * 8) / atLeast
      let rounds = datagrams ? 1 : max(1, log2(Double(ahead) / window.bytes + 1).rounded(.up))
      let likely = linkRate(roundTrip: (roundTrip ?? RateController.likelyRoundTrip) * rounds)
      // Shorter ones are mostly jitter.
      if Double(bytes * 8) / likely > 0.15 {
        measured = (now, likely)
        if likely * 0.9 < Double(bitrate) { lower(to: likely * 0.9, now: now) }
      }
      // On a fast link this is an ordinary frame, whose delay says as much as any other.
      ordinary = transfer <= 0.05
    }
    if ordinary {
      delaySamples.append((now, delay))
      delaySamples.removeAll { now - $0.at > 10 }
      baseDelay = delaySamples.map(\.delay).min()
      smoothedDelay = smoothedDelay.map { $0 * 0.75 + delay * 0.25 } ?? delay
    }
    let queueing = (smoothedDelay ?? 0) - (baseDelay ?? 0)
    if let loss, excessLoss > 0.1 {
      // A buffer too short to show as delay: what the link does not carry is dropped.
      let through = rate(acked, now: now, window: 1) * (1 - loss)
      guard now - lastDecrease > 1, lossCut == nil, through < Double(bitrate) else { return }
      lossCut = (now, loss, bitrate)
      lower(to: max(through, Double(bitrate) * 0.5), now: now)
    } else if !ordinary {
      return
    } else if queueing > 0.1 {
      decrease(now: now)
    } else if queueing < 0.03, excessLoss < 0.05, now - lastDecrease > 1, now - lastIncrease >= 0.25,
      rate(sent, now: now, window: 0.5) >= Double(bitrate) * 0.7
    {
      let quick = slowStart || Double(bitrate) < knee * 0.85
      bitrate = min(ceiling, quick ? Int(Double(bitrate) * 1.25) : Int(Double(bitrate) * 1.05) + 20_000)
      lastIncrease = now
    }
  }

  /// Call a few times a second: catches a link that stopped acknowledging altogether.
  public mutating func tick(now: Double) {
    // TCP gives up half of a window it does not fill for as long as a retransmission would take.
    let patience = (baseDelay ?? 0.05) + 0.2
    if now - window.usedAt > patience {
      let halvings = min(20, ((now - window.usedAt) / patience).rounded(.down))
      window = (max(RateController.firstWindow, window.bytes * pow(0.5, halvings)), now)
    }
    guard let oldest = inflight.first else { return }
    // A key frame takes its time on a slow link; only what the rate does not explain is a stall.
    let expected = Double(inflightBytes * 8) / Double(bitrate)
    if now - oldest.sentAt > (baseDelay ?? 0.05) + 0.5 + expected { decrease(now: now) }
  }

  /// False while the viewer has not caught up: the next frame is skipped, not queued.
  public func canSend(now: Double) -> Bool {
    guard let oldest = inflight.first else { return true }
    let base = baseDelay ?? 0.05
    if now - oldest.sentAt > base + 0.35 { return false }
    let budget = max(12_000, Int(Double(bitrate) / 8 * (base + 0.12)))
    return inflightBytes < budget
  }

  /// Finer than this costs bits that text on a screen does not show.
  public static let finestQp = 20

  /// The finest quantizer for a picture in which this many pixels are new. One such change arrives
  /// within about a fifth of a second, and the repeats that follow bring the detail. While they keep
  /// coming it is as coarse as the last ones turned out to need.
  public func finestQp(changedPixels: Int, now: Double) -> Int {
    let once = finestQp(once: changedPixels)
    let large = RateController.pageBytes(changedPixels) > motionBytes
    return large && now < motion.until ? max(once, motion.qp) : once
  }

  /// Call for every new picture that is not a key frame. One that takes too long in the middle of a
  /// scroll makes the next one as large: by then the content has moved further than the encoder looks.
  public mutating func pictureEncoded(bytes: Int, changedPixels: Int, finestQp: Int, now: Double) {
    let needed = finestQp + Int((7 * log2(Double(max(1, bytes)) / motionBytes)).rounded(.up))
    guard needed > self.finestQp(once: changedPixels) else { return }
    let held = now < motion.until ? motion.qp : 0
    motion = (min(51, max(needed, held - 1)), now + 1)
  }

  private func finestQp(once changedPixels: Int) -> Int {
    let excess = RateController.pageBytes(changedPixels) / (Double(available) / 8 * 0.2)
    return excess > 1 ? min(42, 22 + Int(7 * log2(excess))) : RateController.finestQp
  }

  /// Measured on pages of text at a quantizer of 22; every 7 more halve it.
  private static func pageBytes(_ pixels: Int) -> Double { Double(pixels) * 0.175 }

  /// What a frame may take while the picture keeps moving.
  private var motionBytes: Double { Double(available) / 8 * RateController.motionFrameTime }

  /// `still`: nothing on the screen has changed for a moment. Scaling down only buys motion, so a
  /// still picture goes back to full size, however slow the link.
  public mutating func plan(now: Double, still: Bool = false) -> Plan {
    let wanted = still ? 1 : RateController.scales.first { framesPerSecond(at: $0) >= 20 } ?? 0.5
    if wanted == scale {
      scaleCandidate = nil
    } else if scaleCandidate?.scale != wanted {
      scaleCandidate = (wanted, now)
    }
    if let candidate = scaleCandidate, now - candidate.since >= (still ? 0 : wanted < scale ? 2 : 5),
      now - lastScaleChange >= (still ? 1 : 4)
    {
      scale = wanted
      scaleCandidate = nil
      lastScaleChange = now
    }
    let possible = framesPerSecond(at: scale)
    let bitrate = available
    let ladder = [60, 30, 20, 15].first { Double($0) <= possible * 1.1 } ?? 10
    return Plan(bitrate: bitrate, fps: min(ladder, fpsCap), scale: scale)
  }

  /// The bitrate, held to what TCP sends in a fifth of a second while its window doubles every
  /// round trip: more only waits in the socket, and the viewer gets it in bursts with a still
  /// picture between them.
  private var available: Int {
    if datagrams { return bitrate }
    let soon = window.bytes * (pow(2, 0.2 / (baseDelay ?? 0.05)) - 1)
    return max(RateController.floor, Int(min(Double(bitrate), soon * 8 / 0.2)))
  }

  private func framesPerSecond(at scale: Double) -> Double {
    // A screen with little on it never measures the link, so its low rate is no limit.
    if slowStart { return .infinity }
    return Double(bitrate) / (Double(pixels) * scale * scale * RateController.motionBitsPerPixel)
  }

  private mutating func decrease(now: Double) {
    guard now - lastDecrease > max(0.3, 2 * (smoothedDelay ?? 0.15)) else { return }
    var next = Double(bitrate) * 0.75
    // The time before the first acknowledgement after a rest is not the link's doing.
    let busy = min(1, now - busySince - (baseDelay ?? 0))
    if let measured, now - measured.at < 3 {
      next = min(next, measured.rate * 0.9)
    } else if busy > 0.1, rate(sent, now: now, window: busy) >= Double(bitrate) * 0.5 {
      // What got through while the link was the limit is the link's rate. With a large frame
      // still on its way nothing got through yet, which says nothing.
      next = min(next, max(Double(bitrate) * 0.5, rate(acked, now: now, window: busy) * 0.85))
    }
    lower(to: next, now: now)
  }

  /// Returns the loss beyond the link's own: what a lower rate did not cure is not a full buffer.
  private mutating func noteLoss(_ loss: Double, now: Double) -> Double {
    // The loss is reported over two seconds, so an earlier look still holds the higher rate. Few
    // packets make a rough share, and a cut comes at a peak of it: a full buffer loses far less.
    if let cut = lossCut, now - cut.at > 3 {
      if loss > cut.loss * 0.5 {
        ownLoss = min(0.15, loss)
        bitrate = min(ceiling, max(bitrate, cut.bitrate))
      }
      lossCut = nil
    }
    ownLoss = min(ownLoss, max(loss, ownLoss - (now - lastLossAt) * 0.01))
    lastLossAt = now
    return loss - ownLoss
  }

  private mutating func lower(to next: Double, now: Double) {
    knee = next / 0.9
    bitrate = max(RateController.floor, Int(next))
    slowStart = false
    lastDecrease = now
  }

  private mutating func noteDecodeQueue(_ queue: Int, now: Double) {
    if queue >= 4 {
      calmSince = nil
      busyAcks += 1
      if busyAcks >= 15 {
        busyAcks = 0
        fpsCap = max(15, fpsCap / 2)
      }
      return
    }
    busyAcks = 0
    guard queue <= 1, fpsCap < maxFps else {
      calmSince = nil
      return
    }
    if let since = calmSince {
      if now - since >= 10 {
        fpsCap = min(maxFps, fpsCap * 2)
        calmSince = now
      }
    } else {
      calmSince = now
    }
  }

  private func rate(_ samples: [(at: Double, bytes: Int)], now: Double, window: Double) -> Double {
    Double(samples.filter { now - $0.at <= window }.reduce(0) { $0 + $1.bytes } * 8) / window
  }

  private func trim(_ samples: inout [(at: Double, bytes: Int)], now: Double, window: Double) {
    samples.removeAll { now - $0.at > window }
  }
}
