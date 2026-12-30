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

  func testTheViewersCodecsArePickedInItsOrderAndEndAtH264() throws {
    func choices(_ json: String) throws -> [VideoCodec] {
      let text = "{\"viewport\":{\"width\":1,\"height\":1},\"scale\":\"fit\",\"viewOnly\":true\(json)}"
      return try JSONDecoder().decode(Configure.self, from: Data(text.utf8)).codecChoices
    }
    XCTAssertEqual(try choices(""), [.h264])
    XCTAssertEqual(try choices(",\"codecs\":[\"av1\",\"hevc\"]"), [.hevc, .h264])
    XCTAssertEqual(try choices(",\"codecs\":[\"h264\",\"hevc\"]"), [.h264, .hevc])
  }

  func testCodecStringsComeFromTheParameterSets() {
    XCTAssertEqual(VideoCodec.h264.string(parameterSet: [0x67, 0x64, 0x00, 0x28, 0xAC]), "avc1.640028")
    // Main profile, main tier, level 5; the 3s after two zeros are emulation prevention.
    let main: [UInt8] = [0x42, 0x01, 0x01, 0x01, 0x60, 0x00, 0x00, 0x03, 0x00, 0xB0, 0x00, 0x00, 0x03, 0x00, 0x00, 0x03, 0x00, 0x96, 0xA0]
    XCTAssertEqual(VideoCodec.hevc.string(parameterSet: main), "hvc1.1.6.L150.B0")
    XCTAssertNil(VideoCodec.hevc.string(parameterSet: [0x42, 0x01]))
  }

  func testAckReadsSequenceAndQueue() {
    let ack = Ack(Data([0, 0, 1, 2, 9]))
    XCTAssertEqual(ack?.sequence, 258)
    XCTAssertEqual(ack?.decodeQueue, 9)
    XCTAssertNil(ack?.loss)
    XCTAssertEqual(Ack(Data([0, 0, 1, 2, 9, 12]))?.loss, 0.12)
    XCTAssertNil(Ack(Data([1, 2])))
  }
}

final class RefinerTests: XCTestCase {
  private func repeats(_ sizes: [Int], pixels: Int = 1_600_000) -> Int {
    var refiner = Refiner(pixels: pixels)
    refiner.pictureChanged()
    var sent = 0
    while refiner.wantsRepeat, sent < 1_000 {
      sent += 1
      refiner.repeated(bytes: sizes[min(sent, sizes.count) - 1])
    }
    return sent
  }

  func testRepeatsThatGrowOrStallAtTheLinksPaceDoNotEndRefining() {
    XCTAssertEqual(repeats([430, 4_900, 32_000, 38_000, 48_000, 48_000, 47_000, 5_000, 900]), 13)
    let large = [430, 4_900, 32_000, 90_000, 200_000, 260_000, 40_000, 9_000, 1_500]
    XCTAssertGreaterThan(repeats(large, pixels: 5_120 * 2_880), large.count)
  }

  func testRefiningEndsOnceRepeatsAddNothing() {
    XCTAssertEqual(repeats([23_000, 6_000, 2_100, 2_000]), 8)
    XCTAssertLessThan(repeats([12_000]), 100)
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

final class CodecChoiceTests: XCTestCase {
  func testAnEncoderThatKeepsFailingGivesWayToH264AndThenEndsTheStream() {
    var choice = CodecChoice()
    choice.request([.hevc, .h264])
    XCTAssertEqual(choice.pictureFailed(), .retry)
    choice.encoded()
    XCTAssertEqual((0..<3).map { _ in choice.pictureFailed() }, [.retry, .retry, .switched])
    XCTAssertEqual(choice.codec, .h264)
    // The viewer asks for H.265 on every resize.
    choice.request([.hevc, .h264])
    XCTAssertEqual(choice.codec, .h264)
    XCTAssertEqual((0..<3).map { _ in choice.pictureFailed() }, [.retry, .retry, .exhausted])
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
    XCTAssertEqual(controller.inflightFrames, 0)
  }

  private func run(bitsPerSecond: Double, roundTrip: Double, seconds: Double, pixels: Int = 1_600 * 1_200)
    -> (controller: RateController, worstDelay: Double, frames: Int, lowest: Int)
  {
    var controller = RateController(pixels: pixels)
    var link = Link(bitsPerSecond: bitsPerSecond, roundTrip: roundTrip)
    var sentAt: [UInt32: Double] = [:]
    var sequence: UInt32 = 0
    var nextFrame = 0.0
    var worst = 0.0
    var frames = 0
    var lowest = Int.max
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
      lowest = min(lowest, plan.bitrate)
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
    return (controller, worst, frames, lowest)
  }

  func testASlowLinkGetsItsRateAndABoundedDelay() {
    let result = run(bitsPerSecond: 2_500_000, roundTrip: 0.06, seconds: 30)
    XCTAssertGreaterThan(result.controller.bitrate, 1_200_000)
    XCTAssertLessThan(result.controller.bitrate, 3_000_000)
    XCTAssertLessThan(result.worstDelay, 0.06 + 0.35)
    XCTAssertGreaterThanOrEqual(result.frames, 15 * 25)
  }

  func testAKeyFrameOnItsWayDoesNotCollapseTheRate() {
    let result = run(bitsPerSecond: 1_000_000, roundTrip: 0.06, seconds: 3)
    XCTAssertGreaterThan(result.lowest, 600_000)
    XCTAssertLessThan(result.controller.bitrate, 1_100_000)
  }

  func testAFarLinkIsNotTakenForASlowOne() {
    let result = run(bitsPerSecond: 100_000_000, roundTrip: 0.25, seconds: 8)
    XCTAssertGreaterThan(result.controller.bitrate, 8_000_000)
  }

  func testLargeFramesAloneDoNotPassForAFastLink() {
    var controller = RateController(pixels: 5_184_000)
    var free = 0.0
    var highest = 0
    // A 1 Mbit/s link that only ever sees large frames, two at a time.
    for pair in 0..<20 {
      let sent = free + 0.1
      let first = UInt32(pair * 2)
      controller.frameSent(sequence: first, bytes: 60_000, now: sent)
      controller.frameSent(sequence: first + 1, bytes: 60_000, now: sent + 0.01)
      free = sent + 0.96
      // Every third pair is acknowledged in one go.
      controller.acknowledged(sequence: first, decodeQueue: 0, now: pair % 3 == 0 ? free + 0.06 : sent + 0.54)
      controller.acknowledged(sequence: first + 1, decodeQueue: 0, now: free + 0.061)
      highest = max(highest, controller.bitrate)
    }
    XCTAssertLessThan(highest, 1_600_000)
    XCTAssertGreaterThan(controller.bitrate, 600_000)
  }

  func testAFrameJustBelowLargeDoesNotPassForTheRoundTrip() {
    var controller = RateController(pixels: 5_184_000)
    // A 1 Mbit/s link with a 60 ms round trip. By the last frame only the second is recent.
    for (sequence, frame) in [(23_000, 0.0), (23_000, 11), (24_000, 12)].enumerated() {
      controller.frameSent(sequence: UInt32(sequence), bytes: frame.0, now: frame.1)
      let ack = frame.1 + 0.06 + Double(frame.0 * 8) / 1_000_000
      controller.acknowledged(sequence: UInt32(sequence), decodeQueue: 0, now: ack)
    }
    XCTAssertLessThan(controller.bitrate, 1_600_000)
  }

  func testAFarLinkWithoutSmallFramesStillClimbs() {
    let result = run(bitsPerSecond: 100_000_000, roundTrip: 0.25, seconds: 25)
    XCTAssertGreaterThan(result.controller.bitrate, 12_000_000)
  }

  func testAnAcknowledgementAcrossTheWrapOfTheNumbersRetiresWhatCameBefore() {
    var controller = RateController(pixels: 1_000_000)
    for sequence in [UInt32.max - 1, .max, 0, 1] { controller.frameSent(sequence: sequence, bytes: 1_000, now: 0) }
    controller.acknowledged(sequence: .max, decodeQueue: 0, now: 0.1)
    XCTAssertEqual(controller.inflightFrames, 2)
    controller.acknowledged(sequence: .max, decodeQueue: 0, now: 0.1)
    XCTAssertEqual(controller.inflightFrames, 2)
    controller.acknowledged(sequence: 1, decodeQueue: 0, now: 0.1)
    XCTAssertEqual(controller.inflightFrames, 0)
  }

  func testMotionAfterARestStartsWithWhatTcpSendsInOneRoundTrip() {
    func afterRest(loss: Double?) -> (rested: Int, later: Int) {
      var controller = RateController(pixels: 1_600_000)
      var sequence: UInt32 = 0
      func send(from: Double, to: Double) {
        var acks: [(UInt32, Double)] = []
        for step in 0... {
          let now = from + Double(step) / 60
          if now >= to { break }
          while let ack = acks.first, ack.1 <= now {
            controller.acknowledged(sequence: ack.0, decodeQueue: 0, loss: loss, now: ack.1)
            acks.removeFirst()
          }
          controller.tick(now: now)
          controller.frameSent(sequence: sequence, bytes: controller.plan(now: now).bitrate / 480, now: now)
          acks.append((sequence, now + 0.24))
          sequence += 1
        }
        for ack in acks { controller.acknowledged(sequence: ack.0, decodeQueue: 0, loss: loss, now: ack.1) }
      }
      send(from: 0, to: 8)
      controller.tick(now: 12)
      let rested = controller.plan(now: 12).bitrate
      send(from: 12, to: 13.5)
      return (rested, controller.plan(now: 13.5).bitrate)
    }
    let tcp = afterRest(loss: nil)
    XCTAssertLessThan(tcp.rested, 500_000)
    XCTAssertGreaterThan(tcp.later, 5_000_000)
    XCTAssertGreaterThan(afterRest(loss: 0).rested, 5_000_000)
  }

  func testLossTakesTheRateToWhatGetsThrough() {
    var controller = RateController(pixels: 1_600_000)
    // 2 Mbit/s sent, a quarter of it lost, with no delay to show for it.
    for frame in 0..<600 {
      let now = Double(frame) / 60
      controller.frameSent(sequence: UInt32(frame), bytes: 4_166, now: now)
      controller.acknowledged(
        sequence: UInt32(frame), decodeQueue: 0, loss: controller.bitrate > 1_600_000 ? 0.25 : 0, now: now + 0.01)
    }
    XCTAssertGreaterThan(controller.bitrate, 1_000_000)
    XCTAssertLessThan(controller.bitrate, 2_100_000)
  }

  func testLossThatALowerRateDoesNotCureLeavesTheRateAlone() {
    var controller = RateController(pixels: 1_600_000)
    for frame in 0..<1_800 {
      let now = Double(frame) / 60
      controller.frameSent(sequence: UInt32(frame), bytes: controller.plan(now: now).bitrate / 480, now: now)
      controller.acknowledged(sequence: UInt32(frame), decodeQueue: 0, loss: 0.12, now: now + 0.01)
    }
    XCTAssertGreaterThan(controller.bitrate, 5_000_000)
  }

  func testTheSwingsOfALossTakenOverFewPacketsDoNotLowerTheRate() {
    var controller = RateController(pixels: 1_600_000)
    // Half of the rate in use, so it does not grow.
    func send(from: Int, to: Int, loss: Double) {
      for frame in from..<to {
        let now = Double(frame) / 60
        controller.frameSent(sequence: UInt32(frame), bytes: 1_500, now: now)
        controller.acknowledged(sequence: UInt32(frame), decodeQueue: 0, loss: loss, now: now + 0.01)
      }
    }
    send(from: 0, to: 120, loss: 0.16)
    XCTAssertLessThan(controller.bitrate, 1_500_000)
    send(from: 120, to: 360, loss: 0.1)
    XCTAssertEqual(controller.bitrate, 1_500_000)
    send(from: 360, to: 370, loss: 0.04)
    send(from: 370, to: 490, loss: 0.15)
    XCTAssertEqual(controller.bitrate, 1_500_000)
  }

  func testLossAlsoCountsWhenEveryFrameIsLarge() {
    var controller = RateController(pixels: 1_600_000)
    for frame in 0..<30 {
      let now = Double(frame) / 10
      controller.frameSent(sequence: UInt32(frame), bytes: 25_000, now: now)
      controller.acknowledged(sequence: UInt32(frame), decodeQueue: 0, loss: 0.25, now: now + 0.06)
      XCTAssertLessThanOrEqual(controller.bitrate, 1_500_000)
    }
    XCTAssertLessThan(controller.bitrate, 1_500_000)
  }

  func testTheRateBeforeALossStaysUnderTheCeilingOfASmallerPicture() {
    var controller = RateController(pixels: 1_600_000)
    controller.frameSent(sequence: 0, bytes: 400_000, now: 0)
    controller.acknowledged(sequence: 0, decodeQueue: 0, now: 0.01)
    XCTAssertGreaterThan(controller.bitrate, 10_000_000)
    for frame in 1..<360 {
      let now = Double(frame) / 60
      if frame == 120 { controller.resize(pixels: 300_000) }
      controller.frameSent(sequence: UInt32(frame), bytes: 4_000, now: now)
      controller.acknowledged(sequence: UInt32(frame), decodeQueue: 0, loss: 0.14, now: now + 0.01)
      if frame >= 120 { XCTAssertLessThanOrEqual(controller.bitrate, controller.ceiling) }
    }
  }

  func testFramesOfAScrollGetCoarserAndASinglePageDoesNot() {
    var controller = RateController(pixels: 1_600_000)
    let page = 1_600_000
    // What a page of text costs at a quantizer.
    func size(_ qp: Int) -> Int { Int(280_000 * pow(0.5, Double(qp - 22) / 7)) }
    let once = controller.finestQp(changedPixels: page, now: 0)
    controller.pictureEncoded(bytes: size(once), changedPixels: page, finestQp: once, now: 0)
    let next = controller.finestQp(changedPixels: page, now: 0.1)
    XCTAssertLessThanOrEqual(Double(size(next)), Double(controller.bitrate) / 8 * 0.1)
    XCTAssertEqual(controller.finestQp(changedPixels: 20_000, now: 0.1), RateController.finestQp)
    // The encoder finds the page back where it moved to, and the text can be finer again.
    for frame in 0..<120 {
      let now = 0.2 + Double(frame) / 60
      let qp = controller.finestQp(changedPixels: page, now: now)
      controller.pictureEncoded(bytes: 1_000, changedPixels: page, finestQp: qp, now: now)
    }
    XCTAssertEqual(controller.finestQp(changedPixels: page, now: 2.2), once)
  }

  func testOnlyAChangeTooLargeForTheLinkIsSentCoarse() {
    var controller = RateController(pixels: 1_600_000)
    XCTAssertEqual(controller.finestQp(changedPixels: 20_000, now: 0), RateController.finestQp)
    XCTAssertGreaterThan(controller.finestQp(changedPixels: 1_600_000, now: 0), 30)
    controller.frameSent(sequence: 0, bytes: 200_000, now: 0)
    controller.acknowledged(sequence: 0, decodeQueue: 0, now: 0.01)
    XCTAssertEqual(controller.finestQp(changedPixels: 1_600_000, now: 0), RateController.finestQp)
  }

  func testAStillPictureGoesBackToFullSize() {
    var controller = RateController(pixels: 6_400_000)
    var now = 0.0
    while now < 3 { _ = controller.plan(now: now); now += 0.05 }
    XCTAssertEqual(controller.plan(now: now).scale, 1)
    XCTAssertEqual(controller.plan(now: now).fps, 60)
    // Only a link that turned out to be slow gets a smaller picture.
    controller.frameSent(sequence: 0, bytes: 60_000, now: now)
    controller.acknowledged(sequence: 0, decodeQueue: 0, now: now + 0.8)
    while now < 8 { _ = controller.plan(now: now); now += 0.05 }
    XCTAssertLessThan(controller.plan(now: now).scale, 1)
    while now < 10 { _ = controller.plan(now: now, still: true); now += 0.05 }
    XCTAssertEqual(controller.plan(now: now, still: true).scale, 1)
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
