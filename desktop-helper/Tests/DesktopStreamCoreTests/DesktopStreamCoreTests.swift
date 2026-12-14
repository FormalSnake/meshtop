import XCTest

@testable import DesktopStreamCore

final class ProtocolTests: XCTestCase {
  func testInputLimits() {
    XCTAssertEqual(InputEvent.wheelDelta(1e10), -10_000)
    XCTAssertEqual(InputEvent.wheelDelta(-1e10), 10_000)
    XCTAssertEqual(InputEvent.wheelDelta(.nan), 0)
    XCTAssertEqual(InputEvent.wheelDelta(.infinity), 0)
    for type in ["t", "c"] {
      var event = InputEvent(t: type, text: String(repeating: "é", count: 32_768))
      XCTAssertEqual(event.boundedText, event.text)
      event.text?.append("!")
      XCTAssertNil(event.boundedText)
    }
  }

  func testModeChangesCoalesceAndViewOnlyReleasesImmediately() {
    var request = Configure(
      display: "A", viewport: .init(width: 800, height: 600), scale: "nan",
      mode: .init(width: 1280, height: 800), viewOnly: true)
    XCTAssertEqual(request.scaleFactor, 1)
    request.scale = "inf"
    XCTAssertEqual(request.scaleFactor, 1)
    var modes = ModeRequests()
    var widths: [Int?] = []
    func update(_ now: Double, fellBack: Bool = false) {
      _ = modes.update(request, display: 1, fellBack: fellBack, now: now) {
        widths.append($0?.width)
        return true
      }
    }
    update(0)
    request.viewOnly = false
    update(0, fellBack: true)
    XCTAssertTrue(widths.isEmpty)
    update(0)
    request.mode?.width = 1440
    update(0.2)
    request.mode?.width = 1600
    update(0.4)
    XCTAssertTrue(modes.deferred)
    XCTAssertEqual(widths, [1280])
    update(1)
    request.viewOnly = true
    update(1.1)
    update(3)
    XCTAssertEqual(widths, [1280, 1600, nil])
  }

  func testFramesSurviveArbitrarySplits() throws {
    let header = VideoHeader(flags: VideoHeader.keyFlag, sequence: 7, captureMicros: 1_234_567, inputSequence: 3)
    let video = header.encoded() + Data([0, 0, 0, 1, 0x65])
    let stream = encodeFrame(.video, video) + encodeJSON(.stats, Stats(bitrate: 1, fps: 2, scale: 1))
    for size in [1, 3, 5, stream.count] {
      var parser = FrameParser()
      var frames: [Frame] = []
      var offset = 0
      while offset < stream.count {
        let end = min(stream.count, offset + size)
        frames += try parser.push(stream.subdata(in: offset..<end))
        offset = end
      }
      XCTAssertEqual(frames.map(\.type), [MessageType.video.rawValue, MessageType.stats.rawValue])
      XCTAssertEqual(frames[0].payload, video)
    }
  }

  func testALengthOutsideTheLimitsIsRefused() {
    var parser = FrameParser()
    XCTAssertThrowsError(try parser.push(Data([0, 0, 0, 0, 1])))
    var other = FrameParser()
    XCTAssertThrowsError(try other.push(Data([0xff, 0xff, 0xff, 0xff])))
  }

  func testAckReadsSequenceAndQueue() {
    let ack = Ack(Data([0, 0, 1, 2, 9]))
    XCTAssertEqual(ack?.sequence, 258)
    XCTAssertEqual(ack?.decodeQueue, 9)
    XCTAssertNil(Ack(Data([1, 2])))
  }
}

/// A link with a fixed rate and round trip: frames queue behind each other the way TCP does.
private struct Link {
  let bitsPerSecond: Double
  let roundTrip: Double
  var freeAt = 0.0
  var pending: [(sequence: UInt32, ackAt: Double)] = []

  mutating func send(sequence: UInt32, bytes: Int, now: Double) {
    freeAt = max(freeAt, now) + Double(bytes * 8) / bitsPerSecond
    pending.append((sequence, freeAt + roundTrip))
  }
}

final class CaptureTests: XCTestCase {
  func testResizeDuringStartAndUpdateAppliesOnlyTheLatestSize() {
    var capture = CaptureSize(width: 800, height: 600)
    XCTAssertNil(capture.resize(width: 600, height: 800))
    XCTAssertNil(capture.resize(width: 900, height: 1200))
    XCTAssertEqual(capture.completed(), .init(width: 900, height: 1200))
    XCTAssertNil(capture.resize(width: 1200, height: 900))
    XCTAssertEqual(capture.completed(), .init(width: 1200, height: 900))
    XCTAssertNil(capture.completed())
    XCTAssertEqual(capture.resize(width: 800, height: 600), .init(width: 800, height: 600))
  }
}

final class RateControllerTests: XCTestCase {
  func testResizeKeepsOutstandingKeyFrameUntilAcknowledged() {
    var controller = RateController(pixels: 1_000_000)
    var link = Link(bitsPerSecond: 2_500_000, roundTrip: 0.06)
    controller.frameSent(sequence: 7, bytes: 150_000, now: 0)
    link.send(sequence: 7, bytes: 150_000, now: 0)
    for step in 1...20 {
      controller.resize(pixels: 800 * (600 + step))
      XCTAssertFalse(controller.canSend(now: Double(step) / 100))
    }
    let ack = link.pending[0]
    controller.acknowledged(sequence: ack.sequence, decodeQueue: 0, now: ack.ackAt)
    XCTAssertTrue(controller.canSend(now: ack.ackAt))
    XCTAssertEqual(controller.baseDelay, ack.ackAt)
  }

  private func run(bitsPerSecond: Double, roundTrip: Double, seconds: Double, pixels: Int = 1_600 * 1_200)
    -> (controller: RateController, worstDelay: Double, frames: Int)
  {
    var controller = RateController(pixels: pixels)
    var link = Link(bitsPerSecond: bitsPerSecond, roundTrip: roundTrip)
    var sentAt: [UInt32: Double] = [:]
    var sequence: UInt32 = 0
    var nextFrame = 0.0
    var worst = 0.0
    var frames = 0
    var now = 0.0
    while now < seconds {
      while let first = link.pending.first, first.ackAt <= now {
        link.pending.removeFirst()
        controller.acknowledged(sequence: first.sequence, decodeQueue: 0, now: now)
        if now > 5, let at = sentAt[first.sequence] { worst = max(worst, now - at) }
        sentAt[first.sequence] = nil
      }
      controller.tick(now: now)
      let plan = controller.plan(now: now)
      if now >= nextFrame, controller.canSend(now: now) {
        let bytes = sequence == 0 ? 150_000 : max(200, plan.bitrate / 8 / plan.fps)
        controller.frameSent(sequence: sequence, bytes: bytes, now: now)
        link.send(sequence: sequence, bytes: bytes, now: now)
        sentAt[sequence] = now
        sequence += 1
        frames += 1
        nextFrame = now + 1 / Double(plan.fps)
      }
      now += 0.001
    }
    return (controller, worst, frames)
  }

  func testASlowLinkGetsItsRateAndABoundedDelay() {
    let result = run(bitsPerSecond: 2_500_000, roundTrip: 0.06, seconds: 30)
    XCTAssertGreaterThan(result.controller.bitrate, 1_200_000)
    XCTAssertLessThan(result.controller.bitrate, 2_700_000)
    XCTAssertLessThan(result.worstDelay, 0.06 + 0.35)
    XCTAssertGreaterThanOrEqual(result.frames, 15 * 25)
  }

  func testAFastLinkClimbsToTheCeilingWithinSeconds() {
    let result = run(bitsPerSecond: 400_000_000, roundTrip: 0.004, seconds: 6)
    XCTAssertEqual(result.controller.bitrate, result.controller.ceiling)
    XCTAssertLessThan(result.worstDelay, 0.05)
  }

  func testNothingIsSentWhileTheViewerHasNotCaughtUp() {
    var controller = RateController(pixels: 1_000_000)
    XCTAssertTrue(controller.canSend(now: 0))
    controller.frameSent(sequence: 0, bytes: 400_000, now: 0)
    XCTAssertFalse(controller.canSend(now: 0.01))
    controller.acknowledged(sequence: 0, decodeQueue: 0, now: 0.5)
    XCTAssertTrue(controller.canSend(now: 0.5))
  }

  func testALinkTooSlowForFullSizeSendsFewerPixels() {
    var controller = RateController(pixels: 3_200 * 2_000)
    var now = 0.0
    var sequence: UInt32 = 0
    // Acknowledgements that keep arriving late pull the rate down towards the floor.
    while now < 20 {
      controller.frameSent(sequence: sequence, bytes: 4_000, now: now)
      controller.acknowledged(sequence: sequence, decodeQueue: 0, now: now + (sequence < 3 ? 0.02 : 0.4))
      _ = controller.plan(now: now)
      sequence += 1
      now += 0.1
    }
    let plan = controller.plan(now: now)
    XCTAssertLessThan(plan.bitrate, 400_000)
    XCTAssertEqual(plan.scale, 0.5)
    XCTAssertGreaterThanOrEqual(plan.fps, 10)
  }

  func testASlowDecoderHalvesTheFrameRate() {
    var controller = RateController(pixels: 100_000)
    var now = 0.0
    for sequence in 0..<200 {
      controller.frameSent(sequence: UInt32(sequence), bytes: 30_000, now: now)
      controller.acknowledged(sequence: UInt32(sequence), decodeQueue: 6, now: now + 0.005)
      now += 0.016
    }
    XCTAssertLessThanOrEqual(controller.plan(now: now).fps, 30)
  }
}
