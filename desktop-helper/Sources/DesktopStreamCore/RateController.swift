import Foundation

/// Decides how much video to send from what the viewer acknowledges.
///
/// The stream rides TCP hops (ssh, a WebSocket, maybe a tunnel), so a link that is too slow shows
/// up as acknowledgements that come back later, never as loss. The controller keeps the bytes in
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

  public let ceiling: Int
  public private(set) var bitrate: Int
  public private(set) var baseDelay: Double?

  private let pixels: Int
  private let maxFps: Int
  private var fpsCap: Int
  private var inflight: [(sequence: UInt32, bytes: Int, sentAt: Double)] = []
  private var inflightBytes = 0
  private var delaySamples: [(at: Double, delay: Double)] = []
  private var smoothedDelay: Double?
  private var acked: [(at: Double, bytes: Int)] = []
  private var sent: [(at: Double, bytes: Int)] = []
  private var slowStart = true
  private var lastDecrease = -Double.infinity
  private var lastIncrease = -Double.infinity
  private var scale = 1.0
  private var scaleCandidate: (scale: Double, since: Double)?
  private var lastScaleChange = -Double.infinity
  private var busyAcks = 0
  private var calmSince: Double?

  /// `startingAt` carries the rate a session had already found over to a new picture size.
  public init(pixels: Int, maxFps: Int = 60, startingAt known: Int? = nil) {
    self.pixels = max(1, pixels)
    self.maxFps = maxFps
    fpsCap = maxFps
    ceiling = min(25_000_000, max(2_000_000, Int(Double(pixels) * 60 * 0.07)))
    bitrate = min(ceiling, max(RateController.floor, known ?? 1_500_000))
    slowStart = known == nil
  }

  public var inflightFrames: Int { inflight.count }

  public mutating func frameSent(sequence: UInt32, bytes: Int, now: Double) {
    inflight.append((sequence, bytes, now))
    inflightBytes += bytes
    sent.append((now, bytes))
    trim(&sent, now: now, window: 1)
  }

  public mutating func acknowledged(sequence: UInt32, decodeQueue: Int, now: Double) {
    var delay: Double?
    var bytes = 0
    while let first = inflight.first, first.sequence <= sequence {
      inflight.removeFirst()
      inflightBytes -= first.bytes
      acked.append((now, first.bytes))
      if first.sequence == sequence {
        delay = now - first.sentAt
        bytes = first.bytes
      }
    }
    trim(&acked, now: now, window: 1)
    noteDecodeQueue(decodeQueue, now: now)
    guard let delay else { return }

    delaySamples.append((now, delay))
    delaySamples.removeAll { now - $0.at > 10 }
    baseDelay = delaySamples.map(\.delay).min()
    if bytes >= RateController.largeFrameBytes {
      // A large frame's delay is mostly its own transfer time, which measures the link rather
      // than a queue: it lifts the starting rate and is left out of the congestion signal.
      if slowStart {
        let estimate = Double(bytes * 8) / max(delay, 0.004)
        bitrate = min(ceiling, max(bitrate, Int(estimate * 0.7)))
      }
      return
    }
    let smoothed = smoothedDelay.map { $0 * 0.75 + delay * 0.25 } ?? delay
    smoothedDelay = smoothed
    let queueing = smoothed - (baseDelay ?? smoothed)
    if queueing > 0.1 {
      decrease(now: now)
    } else if queueing < 0.03, now - lastDecrease > 1, now - lastIncrease >= 0.25,
      rate(sent, now: now, window: 0.5) >= Double(bitrate) * 0.5
    {
      bitrate = min(ceiling, slowStart ? Int(Double(bitrate) * 1.25) : Int(Double(bitrate) * 1.05) + 20_000)
      lastIncrease = now
    }
  }

  /// Call a few times a second: catches a link that stopped acknowledging altogether.
  public mutating func tick(now: Double) {
    guard let oldest = inflight.first else { return }
    if now - oldest.sentAt > (baseDelay ?? 0.05) + 0.5 { decrease(now: now) }
  }

  /// False while the viewer has not caught up: the next frame is skipped, not queued.
  public func canSend(now: Double) -> Bool {
    guard let oldest = inflight.first else { return true }
    let base = baseDelay ?? 0.05
    if now - oldest.sentAt > base + 0.35 { return false }
    let budget = max(12_000, Int(Double(bitrate) / 8 * (base + 0.12)))
    return inflightBytes < budget
  }

  public mutating func plan(now: Double) -> Plan {
    let wanted = RateController.scales.first { framesPerSecond(at: $0) >= 20 } ?? 0.5
    if wanted == scale {
      scaleCandidate = nil
    } else if scaleCandidate?.scale != wanted {
      scaleCandidate = (wanted, now)
    } else if let candidate = scaleCandidate,
      now - candidate.since >= (wanted < scale ? 2 : 5), now - lastScaleChange >= 4
    {
      scale = wanted
      scaleCandidate = nil
      lastScaleChange = now
    }
    let possible = framesPerSecond(at: scale)
    let ladder = [60, 30, 20, 15].first { Double($0) <= possible * 1.1 } ?? 10
    return Plan(bitrate: bitrate, fps: min(ladder, fpsCap), scale: scale)
  }

  private func framesPerSecond(at scale: Double) -> Double {
    Double(bitrate) / (Double(pixels) * scale * scale * RateController.motionBitsPerPixel)
  }

  private mutating func decrease(now: Double) {
    guard now - lastDecrease > max(0.3, 2 * (smoothedDelay ?? 0.15)) else { return }
    var next = Double(bitrate) * 0.75
    // What got through while the link was the limit is the link's rate.
    if rate(sent, now: now, window: 1) >= Double(bitrate) * 0.5 {
      next = min(next, rate(acked, now: now, window: 1) * 0.9)
    }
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
