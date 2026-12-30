import AppKit
import CoreGraphics
import CoreMedia
import CoreText
import CoreVideo
import DesktopStreamCore
import Foundation
import IOKit.pwr_mgt
import ScreenCaptureKit

func hostMicros() -> UInt64 { DispatchTime.now().uptimeNanoseconds / 1000 }

/// Wakes the displays and keeps them awake while a viewer watches, as a VNC server does: a
/// sleeping display is not drawn, and ScreenCaptureKit does not list it.
final class DisplayWake {
  private var assertion: IOPMAssertionID = 0

  init() {
    var activity: IOPMAssertionID = 0
    IOPMAssertionDeclareUserActivity("Meshtop Desktop viewer" as CFString, kIOPMUserActiveLocal, &activity)
    IOPMAssertionCreateWithName(
      kIOPMAssertPreventUserIdleDisplaySleep as CFString, IOPMAssertionLevel(kIOPMAssertionLevelOn),
      "Meshtop Desktop viewer" as CFString, &assertion)
  }

  deinit {
    if assertion != 0 { IOPMAssertionRelease(assertion) }
  }
}

/// Why a source has no picture. `declined` is someone at the Mac saying no to a macOS prompt.
struct CaptureFailure {
  let declined: Bool
  let detail: String

  init(_ detail: String) {
    declined = false
    self.detail = detail
  }

  init(_ error: Error) {
    let error = error as NSError
    declined = error.domain == SCStreamErrorDomain && error.code == SCStreamError.Code.userDeclined.rawValue
    detail = error.localizedDescription
  }
}

/// About every 30 days macOS asks at the Mac whether this app may go on recording without the
/// system's window picker. Recording runs while the prompt is up; nothing reports it, so it is
/// recognised as a window of the system's alert process that came up with the capture.
enum ConsentPrompt {
  static func windows() -> Set<CGWindowID> {
    let list = CGWindowListCopyWindowInfo([.optionOnScreenOnly], kCGNullWindowID) as? [[String: Any]] ?? []
    var found = Set<CGWindowID>()
    for window in list {
      guard let pid = window[kCGWindowOwnerPID as String] as? pid_t,
        let id = window[kCGWindowNumber as String] as? CGWindowID,
        NSRunningApplication(processIdentifier: pid)?.bundleIdentifier == "com.apple.UserNotificationCenter"
      else { continue }
      found.insert(id)
    }
    return found
  }
}

protocol FrameSource: AnyObject {
  /// Called off the session queue with each new picture, the host time it was captured at and how
  /// many of its pixels changed.
  var onFrame: ((CVPixelBuffer, UInt64, Int) -> Void)? { get set }
  var onStop: ((CaptureFailure) -> Void)? { get set }
  /// `completion` gets nil once frames will come, or why they will not.
  func start(display: CGDirectDisplayID, width: Int, height: Int, completion: @escaping (CaptureFailure?) -> Void)
  func resize(width: Int, height: Int)
  func stop()
}

/// One display through ScreenCaptureKit, scaled to the requested size before it leaves the GPU.
final class ScreenCapture: NSObject, FrameSource, SCStreamOutput, SCStreamDelegate {
  var onFrame: ((CVPixelBuffer, UInt64, Int) -> Void)?
  var onStop: ((CaptureFailure) -> Void)?
  private var stream: SCStream?
  private let queue = DispatchQueue(label: "meshtop.desktop.capture", qos: .userInteractive)

  private static func configuration(width: Int, height: Int) -> SCStreamConfiguration {
    let configuration = SCStreamConfiguration()
    configuration.width = width
    configuration.height = height
    configuration.minimumFrameInterval = CMTime(value: 1, timescale: 60)
    configuration.pixelFormat = kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange
    configuration.colorMatrix = CGDisplayStream.yCbCrMatrix_ITU_R_709_2
    configuration.showsCursor = true
    configuration.scalesToFit = true
    configuration.capturesAudio = false
    // The session keeps the newest frame to sharpen it later; the pool must outlast that.
    configuration.queueDepth = 6
    return configuration
  }

  private var size: CaptureSize?

  func start(display: CGDirectDisplayID, width: Int, height: Int, completion: @escaping (CaptureFailure?) -> Void) {
    queue.async {
      self.size = CaptureSize(width: width, height: height)
      self.find(display, width: width, height: height, attemptsLeft: 40, completion: completion)
    }
  }

  private func find(
    _ display: CGDirectDisplayID, width: Int, height: Int, attemptsLeft: Int, completion: @escaping (CaptureFailure?) -> Void
  ) {
    guard size != nil else { return }
    SCShareableContent.getExcludingDesktopWindows(false, onScreenWindowsOnly: true) { content, error in
      self.queue.async {
        guard self.size != nil else { return }
        guard let content else { return completion(error.map(CaptureFailure.init) ?? CaptureFailure("no shareable content")) }
        guard let target = content.displays.first(where: { $0.displayID == display }) else {
          // A sleeping display can take seven seconds to appear after wake.
          guard attemptsLeft > 0 else { return completion(CaptureFailure("display \(display) is asleep or gone")) }
          return self.queue.asyncAfter(deadline: .now() + 0.3) {
            self.find(display, width: width, height: height, attemptsLeft: attemptsLeft - 1, completion: completion)
          }
        }
        let stream = SCStream(
          filter: SCContentFilter(display: target, excludingWindows: []),
          configuration: ScreenCapture.configuration(width: width, height: height), delegate: self)
        do {
          try stream.addStreamOutput(self, type: .screen, sampleHandlerQueue: self.queue)
        } catch {
          return completion(CaptureFailure(error))
        }
        stream.startCapture { error in
          self.queue.async {
            guard self.size != nil else {
              if error == nil { stream.stopCapture { _ in } }
              return
            }
            if let error { return completion(CaptureFailure(error)) }
            self.stream = stream
            let next = self.size?.completed()
            self.update(next)
            completion(nil)
          }
        }
      }
    }
  }

  func resize(width: Int, height: Int) {
    queue.async {
      let next = self.size?.resize(width: width, height: height)
      self.update(next)
    }
  }

  private func update(_ next: CaptureSize.Size?) {
    guard let next, let stream else { return }
    stream.updateConfiguration(ScreenCapture.configuration(width: next.width, height: next.height)) { error in
      self.queue.async {
        guard self.size != nil else { return }
        if let error {
          self.onStop?(CaptureFailure(error))
          return
        }
        let pending = self.size?.completed()
        self.update(pending)
      }
    }
  }

  func stop() {
    queue.async {
      self.size = nil
      self.onFrame = nil
      self.onStop = nil
      self.stream?.stopCapture { _ in }
      self.stream = nil
    }
  }

  func stream(_ stream: SCStream, didOutputSampleBuffer sampleBuffer: CMSampleBuffer, of type: SCStreamOutputType) {
    guard type == .screen, sampleBuffer.isValid,
      let attachments = CMSampleBufferGetSampleAttachmentsArray(sampleBuffer, createIfNecessary: false)
        as? [[SCStreamFrameInfo: Any]],
      let status = attachments.first?[.status] as? Int, status == SCFrameStatus.complete.rawValue,
      let buffer = sampleBuffer.imageBuffer
    else { return }
    let seconds = CMTimeGetSeconds(sampleBuffer.presentationTimeStamp)
    let whole = CVPixelBufferGetWidth(buffer) * CVPixelBufferGetHeight(buffer)
    let changed = (attachments.first?[.dirtyRects] as? [Any])?.reduce(0.0) { sum, item in
      guard let rect = CGRect(dictionaryRepresentation: item as! CFDictionary) else { return sum }
      return sum + Double(rect.width * rect.height)
    }
    onFrame?(
      buffer, seconds.isFinite ? UInt64(seconds * 1_000_000) : hostMicros(), changed.map { Int($0) } ?? whole)
  }

  func stream(_ stream: SCStream, didStopWithError error: Error) {
    queue.async { self.onStop?(CaptureFailure(error)) }
  }
}

/// Several displays as one picture, each captured at its own place in the desktop's layout.
/// ScreenCaptureKit records one display per stream, so the pieces are joined here.
final class CompositeSource: FrameSource {
  struct Part {
    let display: CGDirectDisplayID
    /// Where the display sits in the whole picture, as fractions of it.
    let frame: CGRect
  }

  var onFrame: ((CVPixelBuffer, UInt64, Int) -> Void)?
  var onStop: ((CaptureFailure) -> Void)?
  private let parts: [Part]
  private let make: () -> FrameSource
  private let queue = DispatchQueue(label: "meshtop.desktop.composite", qos: .userInteractive)
  private var sources: [FrameSource] = []
  private var latest: [CVPixelBuffer?] = []
  private var rects: [(x: Int, y: Int, width: Int, height: Int)] = []
  private var size = (width: 0, height: 0)
  private var pool: CVPixelBufferPool?
  private var laidOutAt: UInt64 = 0
  private var composed = false

  init(parts: [Part], make: @escaping () -> FrameSource) {
    self.parts = parts
    self.make = make
  }

  private static func even(_ value: CGFloat) -> Int { Int(value / 2) * 2 }

  private func layOut(width: Int, height: Int) {
    size = (width, height)
    pool = nil
    laidOutAt = hostMicros()
    composed = false
    latest = parts.map { _ in nil }
    rects = parts.map { part in
      let x = min(CompositeSource.even(part.frame.minX * CGFloat(width)), width - 2)
      let y = min(CompositeSource.even(part.frame.minY * CGFloat(height)), height - 2)
      return (
        x, y, max(2, min(CompositeSource.even(part.frame.width * CGFloat(width)), width - x)),
        max(2, min(CompositeSource.even(part.frame.height * CGFloat(height)), height - y))
      )
    }
  }

  func start(display: CGDirectDisplayID, width: Int, height: Int, completion: @escaping (CaptureFailure?) -> Void) {
    queue.async { [weak self] in
      guard let self else { return }
      self.layOut(width: width, height: height)
      self.composeLate()
      var waiting = self.parts.count
      var failed: CaptureFailure?
      self.sources = self.parts.enumerated().map { index, part in
        let source = self.make()
        source.onFrame = { [weak self] buffer, micros, changed in
          self?.queue.async { self?.joined(index, buffer, micros, changed) }
        }
        source.onStop = { [weak self] failure in self?.queue.async { self?.onStop?(failure) } }
        source.start(display: part.display, width: self.rects[index].width, height: self.rects[index].height) {
          problem in
          self.queue.async {
            failed = failed ?? problem
            waiting -= 1
            if waiting == 0 { completion(failed) }
          }
        }
        return source
      }
    }
  }

  func resize(width: Int, height: Int) {
    queue.async {
      self.layOut(width: width, height: height)
      self.composeLate()
      for (index, source) in self.sources.enumerated() {
        source.resize(width: self.rects[index].width, height: self.rects[index].height)
      }
    }
  }

  func stop() {
    queue.async {
      self.onFrame = nil
      self.onStop = nil
      for source in self.sources { source.stop() }
      self.sources = []
      self.latest = []
    }
  }

  private func joined(_ index: Int, _ buffer: CVPixelBuffer, _ micros: UInt64, _ changed: Int) {
    guard index < latest.count, CVPixelBufferGetWidth(buffer) == rects[index].width,
      CVPixelBufferGetHeight(buffer) == rects[index].height
    else { return }
    latest[index] = buffer
    // The first picture waits a moment for every display: a key frame with one of them still
    // black is paid for again when that display arrives.
    if !composed, latest.contains(where: { $0 == nil }), hostMicros() - laidOutAt < 500_000 { return }
    compose(like: buffer, micros, changed: composed ? changed : size.width * size.height)
  }

  /// A display that never delivers must not hold back the ones that did and then went still.
  private func composeLate() {
    queue.asyncAfter(deadline: .now() + 0.55) { [weak self] in
      guard let self, !self.composed, let any = self.latest.compactMap({ $0 }).first else { return }
      self.compose(like: any, hostMicros(), changed: self.size.width * self.size.height)
    }
  }

  private func compose(like buffer: CVPixelBuffer, _ micros: UInt64, changed: Int) {
    composed = true
    if pool == nil {
      let attributes: [CFString: Any] = [
        kCVPixelBufferPixelFormatTypeKey: CVPixelBufferGetPixelFormatType(buffer),
        kCVPixelBufferWidthKey: size.width,
        kCVPixelBufferHeightKey: size.height,
        kCVPixelBufferIOSurfacePropertiesKey: [:] as CFDictionary,
      ]
      CVPixelBufferPoolCreate(nil, nil, attributes as CFDictionary, &pool)
    }
    var whole: CVPixelBuffer?
    guard let pool, CVPixelBufferPoolCreatePixelBuffer(nil, pool, &whole) == kCVReturnSuccess, let whole else { return }
    CVBufferPropagateAttachments(buffer, whole)
    CVPixelBufferLockBaseAddress(whole, [])
    let planar = CVPixelBufferIsPlanar(whole)
    for plane in 0..<max(1, CVPixelBufferGetPlaneCount(whole)) {
      // Biplanar 4:2:0 keeps one byte of luma per pixel, then two of chroma per two by two.
      let chroma = planar && plane == 1
      let element = planar ? (chroma ? 2 : 1) : 4
      let shift = chroma ? 1 : 0
      guard let target = planar ? CVPixelBufferGetBaseAddressOfPlane(whole, plane) : CVPixelBufferGetBaseAddress(whole)
      else { continue }
      let stride = planar ? CVPixelBufferGetBytesPerRowOfPlane(whole, plane) : CVPixelBufferGetBytesPerRow(whole)
      let rows = planar ? CVPixelBufferGetHeightOfPlane(whole, plane) : size.height
      // Black where no display is: video range luma 16 and neutral chroma, or zeroed BGRA.
      memset(target, planar ? (chroma ? 128 : 16) : 0, stride * rows)
      for (index, piece) in latest.enumerated() {
        guard let piece, CVPixelBufferIsPlanar(piece) == planar else { continue }
        CVPixelBufferLockBaseAddress(piece, .readOnly)
        if let source = planar ? CVPixelBufferGetBaseAddressOfPlane(piece, plane) : CVPixelBufferGetBaseAddress(piece) {
          let sourceStride =
            planar ? CVPixelBufferGetBytesPerRowOfPlane(piece, plane) : CVPixelBufferGetBytesPerRow(piece)
          let length = (rects[index].width >> shift) * element
          let left = (rects[index].x >> shift) * element
          let top = rects[index].y >> shift
          for row in 0..<min(rects[index].height >> shift, rows - top) {
            memcpy(target + (top + row) * stride + left, source + row * sourceStride, length)
          }
        }
        CVPixelBufferUnlockBaseAddress(piece, .readOnly)
      }
    }
    CVPixelBufferUnlockBaseAddress(whole, [])
    onFrame?(whole, micros, changed)
  }
}

/// A drawn desktop for measuring the pipeline on a machine that may not record its screen: a
/// text window that moves for four seconds, then rests for three.
final class SyntheticSource: FrameSource {
  var onFrame: ((CVPixelBuffer, UInt64, Int) -> Void)?
  var onStop: ((CaptureFailure) -> Void)?
  private let queue = DispatchQueue(label: "meshtop.desktop.synthetic")
  private var timer: DispatchSourceTimer?
  private var pool: CVPixelBufferPool?
  private var background: CGImage?
  private var window: CGImage?
  private var size = (width: 0, height: 0)
  private var started = hostMicros()
  private var lastOffset = CGPoint(x: -1, y: -1)
  private var second = false

  func start(display: CGDirectDisplayID, width: Int, height: Int, completion: @escaping (CaptureFailure?) -> Void) {
    queue.async {
      self.second = display != 1
      self.prepare(width: width, height: height)
      let timer = DispatchSource.makeTimerSource(queue: self.queue)
      timer.schedule(deadline: .now(), repeating: .milliseconds(16), leeway: .milliseconds(1))
      timer.setEventHandler { self.draw() }
      timer.resume()
      self.timer = timer
      completion(nil)
    }
  }

  func resize(width: Int, height: Int) {
    queue.async { self.prepare(width: width, height: height) }
  }

  func stop() {
    queue.async {
      self.onFrame = nil
      self.timer?.cancel()
      self.timer = nil
    }
  }

  private func prepare(width: Int, height: Int) {
    size = (width, height)
    lastOffset = CGPoint(x: -1, y: -1)
    let attributes: [CFString: Any] = [
      kCVPixelBufferPixelFormatTypeKey: kCVPixelFormatType_32BGRA,
      kCVPixelBufferWidthKey: width,
      kCVPixelBufferHeightKey: height,
      kCVPixelBufferIOSurfacePropertiesKey: [:] as CFDictionary,
    ]
    pool = nil
    CVPixelBufferPoolCreate(nil, nil, attributes as CFDictionary, &pool)
    let scale = CGFloat(width) / 1600
    background = SyntheticSource.page(
      width: width, height: height, fill: CGColor(red: second ? 0.3 : 0.16, green: 0.22, blue: second ? 0.18 : 0.34, alpha: 1),
      ink: CGColor(gray: 0.85, alpha: 1), fontSize: 13 * scale, title: nil)
    window = SyntheticSource.page(
      width: Int(900 * scale), height: Int(600 * scale), fill: CGColor(gray: 1, alpha: 1),
      ink: CGColor(gray: 0.1, alpha: 1), fontSize: 12 * scale, title: "desktop stream measurement")
  }

  private static func page(width: Int, height: Int, fill: CGColor, ink: CGColor, fontSize: CGFloat, title: String?)
    -> CGImage?
  {
    guard
      let context = CGContext(
        data: nil, width: width, height: height, bitsPerComponent: 8, bytesPerRow: 0,
        space: CGColorSpace(name: CGColorSpace.sRGB)!,
        bitmapInfo: CGImageAlphaInfo.premultipliedFirst.rawValue | CGBitmapInfo.byteOrder32Little.rawValue)
    else { return nil }
    context.setFillColor(fill)
    context.fill(CGRect(x: 0, y: 0, width: width, height: height))
    let font = CTFontCreateWithName("Menlo" as CFString, fontSize, nil)
    var y = CGFloat(height) - fontSize * 2
    var line = 0
    if let title {
      context.setFillColor(CGColor(gray: 0.88, alpha: 1))
      context.fill(CGRect(x: 0, y: CGFloat(height) - fontSize * 2.4, width: CGFloat(width), height: fontSize * 2.4))
      draw(title, at: CGPoint(x: fontSize, y: CGFloat(height) - fontSize * 1.6), font: font, ink: ink, in: context)
      y -= fontSize * 2
    }
    while y > 0 {
      draw(
        "line \(line): the quick brown fox jumps over the lazy dog 0123456789 {}[]();",
        at: CGPoint(x: fontSize, y: y), font: font, ink: ink, in: context)
      y -= fontSize * 1.5
      line += 1
    }
    return context.makeImage()
  }

  private static func draw(_ text: String, at point: CGPoint, font: CTFont, ink: CGColor, in context: CGContext) {
    let attributed = NSAttributedString(
      string: text,
      attributes: [
        NSAttributedString.Key(kCTFontAttributeName as String): font,
        NSAttributedString.Key(kCTForegroundColorAttributeName as String): ink,
      ])
    context.textPosition = point
    CTLineDraw(CTLineCreateWithAttributedString(attributed), context)
  }

  private func draw() {
    guard let pool, let background, let window else { return }
    let elapsed = Double(hostMicros() - started) / 1_000_000
    let phase = elapsed.truncatingRemainder(dividingBy: 7)
    let moving = min(phase, 4) + floor(elapsed / 7) * 4
    let angle = moving * 2.5
    let scale = CGFloat(size.width) / 1600
    let offset = CGPoint(
      x: (450 + sin(angle) * 250) * scale, y: CGFloat(size.height) - CGFloat(window.height) - (150 - cos(angle) * 150) * scale)
    // Like a real screen, a picture that did not change is not delivered again.
    if offset == lastOffset { return }
    lastOffset = offset
    var buffer: CVPixelBuffer?
    guard CVPixelBufferPoolCreatePixelBuffer(nil, pool, &buffer) == kCVReturnSuccess, let buffer else { return }
    CVPixelBufferLockBaseAddress(buffer, [])
    if let context = CGContext(
      data: CVPixelBufferGetBaseAddress(buffer), width: size.width, height: size.height, bitsPerComponent: 8,
      bytesPerRow: CVPixelBufferGetBytesPerRow(buffer), space: CGColorSpace(name: CGColorSpace.sRGB)!,
      bitmapInfo: CGImageAlphaInfo.premultipliedFirst.rawValue | CGBitmapInfo.byteOrder32Little.rawValue)
    {
      context.interpolationQuality = .none
      context.draw(background, in: CGRect(x: 0, y: 0, width: size.width, height: size.height))
      context.draw(window, in: CGRect(x: offset.x, y: offset.y, width: CGFloat(window.width), height: CGFloat(window.height)))
    }
    CVPixelBufferUnlockBaseAddress(buffer, [])
    onFrame?(buffer, hostMicros(), window.width * window.height)
  }
}
