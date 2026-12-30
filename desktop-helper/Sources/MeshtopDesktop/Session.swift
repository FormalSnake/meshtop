import AppKit
import CoreGraphics
import CoreVideo
import DesktopStreamCore
import Foundation

/// What a viewer looks at: one display, or all of them as one picture.
private struct Target {
  let id: String
  /// In the host's global coordinate space, in points.
  let bounds: CGRect
  let pixelWidth: Double
  let pixelHeight: Double
  let displays: [HostDisplay]

  init(_ display: HostDisplay) {
    id = display.info.id
    bounds = display.bounds
    pixelWidth = Double(display.info.pixelWidth)
    pixelHeight = Double(display.info.pixelHeight)
    displays = [display]
  }

  init(all displays: [HostDisplay]) {
    id = allDisplays
    bounds = displays.dropFirst().reduce(displays[0].bounds) { $0.union($1.bounds) }
    // As sharp as the sharpest display, so none of them is shown below its own pixels.
    let density = displays.map { Double($0.info.pixelWidth) / Double(max(1, $0.info.width)) }.max() ?? 1
    pixelWidth = Double(bounds.width) * density
    pixelHeight = Double(bounds.height) * density
    self.displays = displays
  }

  /// Changes when the capture has to be set up again.
  var layout: String { displays.map { "\($0.id) \($0.bounds)" }.joined(separator: ",") }
}

/// One viewer: its own capture, encoder and rate controller, torn down when its socket closes.
final class Session {
  private let fd: Int32
  private let synthetic: Bool
  private let onClose: () -> Void
  private let queue = DispatchQueue(label: "meshtop.desktop.session", qos: .userInteractive)
  private let writer = DispatchQueue(label: "meshtop.desktop.session.write", qos: .userInteractive)
  private var parser = FrameParser()
  private var closed = false

  private var request: Configure?
  private var displays: [HostDisplay] = []
  private var target: Target?
  private var fellBack = false
  private let viewer = UUID()
  private var modes = ModeRequests()
  private var base = (width: 0, height: 0)
  private var controller = RateController(pixels: 1)
  private var plan = RateController.Plan(bitrate: RateController.floor, fps: 30, scale: 1)
  private var source: FrameSource?
  private var sourceLayout: String?
  private var encoder: Encoder?
  private var choice = CodecChoice()
  private var codec: String?
  private var announced: StreamConfig?
  private var forceKey = true
  private var pending: (buffer: CVPixelBuffer, micros: UInt64)?
  private var lastBuffer: CVPixelBuffer?
  private var lastCaptureAt = 0.0
  private var changedPixels = 0
  private var lastEncodeAt = 0.0
  private var encoding = 0
  private var refining = false
  private var refiner = Refiner(pixels: 1)
  private var refineFps: Int { min(30, max(10, plan.fps / 2)) }
  private var sequence: UInt32 = 0
  private var inputAllowed = false
  private var pendingCopy: (change: Int, deadline: Double)?
  private var inputs: [(sequence: UInt32, micros: UInt64)] = []
  private let injector = InputInjector()
  private var timer: DispatchSourceTimer?
  private var lastDisplayPoll = 0.0
  private var promptsBefore = Set<CGWindowID>()
  private var promptWatchUntil = 0.0
  private var lastPromptPoll = 0.0
  private var prompt: CGWindowID?
  private var lastStats: Stats?
  private var wake: DisplayWake?
  private var lastStatsAt = 0.0

  init(fd: Int32, synthetic: Bool, onClose: @escaping () -> Void) {
    self.fd = fd
    self.synthetic = synthetic
    self.onClose = onClose
  }

  private func now() -> Double { Double(hostMicros()) / 1_000_000 }

  func start() {
    queue.async {
      if !self.synthetic, !CGPreflightScreenCaptureAccess() {
        // The first request lists this app under Screen Recording; turning it on is the user's.
        CGRequestScreenCaptureAccess()
        return self.refuse("screen_recording", displays: Displays.list().map(\.info))
      }
      // A session switched to the background by fast user switching is not drawn at all.
      let onConsole = (CGSessionCopyCurrentDictionary() as? [String: Any])?[kCGSessionOnConsoleKey as String] as? Bool
      guard self.synthetic || onConsole == true else { return self.refuse("not_on_screen") }
      if !self.synthetic { self.wake = DisplayWake() }
      self.displays = self.currentDisplays()
      guard !self.displays.isEmpty else { return self.refuse("no_display") }
      self.send(encodeJSON(.hello, Hello(version: protocolVersion, displays: self.displays.map(\.info))))
      let timer = DispatchSource.makeTimerSource(queue: self.queue)
      timer.schedule(deadline: .now(), repeating: .milliseconds(20), leeway: .milliseconds(2))
      timer.setEventHandler { self.tick() }
      timer.resume()
      self.timer = timer
    }
    startReading()
  }

  private func currentDisplays() -> [HostDisplay] { synthetic ? Displays.synthetic() : Displays.list() }

  private func refuse(_ reason: String, detail: String? = nil, displays: [DisplayInfo]? = nil) {
    send(encodeJSON(.unavailable, Unavailable(reason: reason, detail: detail, displays: displays)))
    writer.async { shutdown(self.fd, SHUT_RDWR) }
  }

  private func startReading() {
    Thread.detachNewThread { [self] in
      var buffer = [UInt8](repeating: 0, count: 65_536)
      while true {
        let count = read(fd, &buffer, buffer.count)
        if count < 0, errno == EINTR { continue }
        if count <= 0 { break }
        let chunk = Data(buffer[0..<count])
        queue.sync { self.receive(chunk) }
      }
      queue.sync { self.close() }
      writer.sync {}
      Darwin.close(fd)
      onClose()
    }
  }

  private func close() {
    guard !closed else { return }
    closed = true
    timer?.cancel()
    source?.stop()
    source = nil
    if !synthetic { DisplayModes.update(viewer: viewer) }
    encoder = nil
    pending = nil
    lastBuffer = nil
    wake = nil
    injector.releaseAll()
    shutdown(fd, SHUT_RDWR)
  }

  private func send(_ data: Data) {
    writer.async { [fd] in
      data.withUnsafeBytes { raw in
        var offset = 0
        while offset < raw.count {
          let written = write(fd, raw.baseAddress! + offset, raw.count - offset)
          if written < 0, errno == EINTR { continue }
          if written <= 0 { return }
          offset += written
        }
      }
    }
  }

  private func receive(_ chunk: Data) {
    guard !closed else { return }
    guard let frames = try? parser.push(chunk) else { return close() }
    for frame in frames {
      switch MessageType(rawValue: frame.type) {
      case .configure:
        if let next = try? JSONDecoder().decode(Configure.self, from: frame.payload) { apply(next) }
      case .ack:
        if let ack = Ack(frame.payload) {
          controller.acknowledged(
            sequence: ack.sequence, decodeQueue: Int(ack.decodeQueue), loss: ack.loss, now: now())
          tryEncode()
        }
      case .input:
        if let event = try? JSONDecoder().decode(InputEvent.self, from: frame.payload) { handle(event) }
      case .keyframe:
        forceKey = true
        if pending == nil, let lastBuffer { pending = (lastBuffer, hostMicros()) }
        tryEncode()
      default:
        break
      }
    }
  }

  private func apply(_ next: Configure) {
    request = next
    choice.request(next.codecChoices)
    if next.viewOnly {
      pendingCopy = nil
      injector.releaseAll()
    } else if !inputAllowed {
      // Asked for only once the viewer wants control: watching needs no Accessibility grant.
      inputAllowed = synthetic || CGPreflightPostEventAccess() || CGRequestPostEventAccess()
    }
    reconcile()
  }

  private static func even(_ value: Double) -> Int { max(2, Int(value / 2) * 2) }

  /// Brings the display, its mode, the capture and the encoder in line with what was asked.
  private func reconcile() {
    guard let request, !displays.isEmpty else { return }
    let all = request.display == allDisplays
    let selected = displays.first { $0.info.id == request.display }
    fellBack = request.display != nil && !all && selected == nil
    let id = (selected ?? displays[0]).id
    if !synthetic, modes.update(request, display: id, fellBack: fellBack, now: now(), apply: { mode in
      DisplayModes.update(viewer: viewer, display: id, mode: mode)
    }) {
      let fresh = Displays.list()
      if !fresh.isEmpty {
        displays = fresh
        send(encodeJSON(.displays, DisplaysChanged(displays: displays.map(\.info))))
      }
    }
    let next = all && displays.count > 1
      ? Target(all: displays)
      : Target(displays.first { $0.id == id } ?? displays[0])
    target = next
    let pixelWidth = next.pixelWidth
    let pixelHeight = next.pixelHeight
    var factor: Double
    switch request.scale {
    case "native": factor = 1
    case "fit":
      factor = min(
        1, Double(max(1, request.viewport.width)) / pixelWidth, Double(max(1, request.viewport.height)) / pixelHeight)
    default: factor = request.scaleFactor
    }
    let limit = choice.codec.limit
    factor = min(factor, limit.width / pixelWidth, limit.height / pixelHeight)
    let size = (width: Session.even(pixelWidth * factor), height: Session.even(pixelHeight * factor))
    if size != base {
      base = size
      controller.resize(pixels: size.width * size.height)
      plan = controller.plan(now: now())
    }
    applyGeometry()
    announce()
  }

  private func applyGeometry() {
    guard let target else { return }
    let width = Session.even(Double(base.width) * plan.scale)
    let height = Session.even(Double(base.height) * plan.scale)
    let resized = encoder?.width != width || encoder?.height != height
    let replaced = source == nil || sourceLayout != target.layout
    if resized || replaced || encoder?.codec != choice.codec {
      guard let next = Encoder(codec: choice.codec, width: width, height: height, fps: plan.fps, bitrate: plan.bitrate)
      else {
        return settle(choice.encoderFailed())
      }
      encoder = next
      codec = nil
      refiner = Refiner(pixels: width * height)
      refining = false
      forceKey = true
      // A still screen delivers nothing new for a change of codec alone.
      pending = resized || replaced ? nil : pending ?? lastBuffer.map { ($0, hostMicros()) }
      lastBuffer = nil
    }
    if replaced {
      source?.stop()
      let synthetic = synthetic
      let one: () -> FrameSource = { synthetic ? SyntheticSource() : ScreenCapture() }
      let bounds = target.bounds
      let next: FrameSource =
        target.displays.count == 1
        ? one()
        : CompositeSource(
          parts: target.displays.map {
            CompositeSource.Part(
              display: $0.id,
              frame: CGRect(
                x: ($0.bounds.minX - bounds.minX) / bounds.width, y: ($0.bounds.minY - bounds.minY) / bounds.height,
                width: $0.bounds.width / bounds.width, height: $0.bounds.height / bounds.height))
          }, make: one)
      next.onFrame = { [weak self, weak next] buffer, micros, changed in
        self?.queue.async {
          guard let self, let next, self.source === next else { return }
          self.captured(buffer, micros, changed)
        }
      }
      next.onStop = { [weak self, weak next] failure in
        self?.queue.async {
          guard let self, let next, self.source === next else { return }
          self.failed(failure, stopped: true)
        }
      }
      source = next
      sourceLayout = target.layout
      if !synthetic {
        promptsBefore = ConsentPrompt.windows()
        promptWatchUntil = now() + 8
      }
      next.start(display: target.displays[0].id, width: width, height: height) { [weak self, weak next] failure in
        guard let failure else { return }
        self?.queue.async {
          guard let self, let next, self.source === next else { return }
          self.failed(failure, stopped: false)
        }
      }
    } else if resized {
      source?.resize(width: width, height: height)
    }
  }

  private func settle(_ failure: CodecChoice.Failure) {
    switch failure {
    case .retry: break
    case .switched: reconcile()
    case .exhausted: refuse("encoder")
    }
  }

  private func failed(_ failure: CaptureFailure, stopped: Bool) {
    // The switch was on when this session began, so a refusal now is the answer to macOS asking
    // again at the Mac.
    if failure.declined { return refuse("recording_consent") }
    refuse(stopped ? "capture_stopped" : "capture", detail: failure.detail)
  }

  /// Tells the viewer while macOS's prompt about recording is on the Mac's screen.
  private func watchPrompt(now: Double) {
    guard prompt != nil || now < promptWatchUntil, now - lastPromptPoll >= 0.5 else { return }
    lastPromptPoll = now
    let open = ConsentPrompt.windows()
    if let shown = prompt {
      guard !open.contains(shown) else { return }
      prompt = nil
      send(encodeJSON(.notice, Notice(notice: nil)))
    } else if let fresh = open.subtracting(promptsBefore).first {
      prompt = fresh
      send(encodeJSON(.notice, Notice(notice: "recording_consent")))
    }
  }

  /// The stream's description, sent again whenever any of it changes.
  private func announce() {
    guard let target, let encoder, let codec, let request else { return }
    let next = StreamConfig(
      display: target.id, width: encoder.width, height: encoder.height, codec: codec,
      input: request.viewOnly || inputAllowed, fellBack: fellBack)
    if next == announced { return }
    announced = next
    send(encodeJSON(.config, next))
  }

  private func captured(_ buffer: CVPixelBuffer, _ micros: UInt64, _ changed: Int) {
    guard !closed, let encoder, CVPixelBufferGetWidth(buffer) == encoder.width,
      CVPixelBufferGetHeight(buffer) == encoder.height
    else { return }
    // Only the newest picture waits: one that arrives while the link is busy replaces it.
    pending = (buffer, micros)
    changedPixels = min(encoder.width * encoder.height, changedPixels + changed)
    lastCaptureAt = now()
    tryEncode()
  }

  private func tryEncode() {
    guard let pending, encoder != nil, encoding < 2 else { return }
    let now = now()
    guard controller.canSend(now: now), now - lastEncodeAt >= 1 / Double(plan.fps) - 0.004 else { return }
    self.pending = nil
    lastBuffer = pending.buffer
    if refining {
      refining = false
      self.encoder?.update(bitrate: plan.bitrate, fps: plan.fps)
    }
    submit(pending.buffer, micros: pending.micros, refine: false, now: now)
  }

  private func submit(_ buffer: CVPixelBuffer, micros: UInt64, refine: Bool, now: Double) {
    guard let encoder else { return }
    let number = sequence
    sequence &+= 1
    let key = forceKey
    forceKey = false
    let inputSequence = inputs.last { $0.micros <= micros }?.sequence ?? 0
    lastEncodeAt = now
    encoding += 1
    var changed = 0
    var finest = RateController.finestQp
    if refine {
      encoder.coarsen(to: finest)
    } else {
      // Also for a key frame of a still screen, which arrives as coarse as any other large change.
      refiner.pictureChanged()
      changed = key ? encoder.width * encoder.height : changedPixels
      finest = controller.finestQp(changedPixels: changed, now: now)
      encoder.coarsen(to: finest)
      changedPixels = 0
    }
    if key {
      // The quantizer holds its size. Held to the link's rate as well, the encoder pays for it
      // with a run of almost empty repeats.
      refining = true
      encoder.update(bitrate: Refiner.bitrate, fps: refineFps)
    }
    encoder.encode(buffer, micros: micros, key: key) { [weak self, weak encoder, changed, finest] result in
      self?.queue.async {
        guard let self else { return }
        self.encoding -= 1
        guard !self.closed, let encoder, encoder === self.encoder else { return }
        var encoded: EncodedFrame?
        if case .frame(let frame) = result { encoded = frame }
        // Without its parameter sets a stream cannot start.
        guard let frame = encoded, self.codec != nil || frame.codec != nil else {
          if key || encoded != nil { self.forceKey = true }
          self.changedPixels = min(encoder.width * encoder.height, self.changedPixels + changed)
          // Tried again, but never after a newer picture that went to the encoder meanwhile. A key
          // frame that got lost is owed for whatever picture is the newest.
          if self.pending == nil, let newest = self.lastBuffer, self.forceKey || !refine && newest === buffer {
            self.pending = (newest, newest === buffer ? micros : hostMicros())
          }
          if case .dropped = result { return }
          return self.settle(self.choice.pictureFailed())
        }
        self.choice.encoded()
        if frame.key, let codec = frame.codec {
          self.codec = codec
          self.announce()
        }
        let flags = (frame.key ? VideoHeader.keyFlag : 0) | (refine ? VideoHeader.refineFlag : 0)
        let header = VideoHeader(flags: flags, sequence: number, captureMicros: micros, inputSequence: inputSequence)
        let payload = header.encoded() + frame.data
        self.controller.frameSent(sequence: number, bytes: payload.count, now: self.now())
        self.send(encodeFrame(.video, payload))
        if refine {
          self.refiner.repeated(bytes: frame.data.count)
        } else if !frame.key {
          self.controller.pictureEncoded(
            bytes: payload.count, changedPixels: changed, finestQp: finest, now: self.now())
        }
        self.tryEncode()
      }
    }
  }

  private func tick() {
    guard !closed, request != nil else { return }
    let now = now()
    // The frontmost app answers Command-C asynchronously. Never export the previous clipboard.
    if let copy = pendingCopy {
      if now >= copy.deadline {
        pendingCopy = nil
      } else if NSPasteboard.general.changeCount != copy.change,
        let text = NSPasteboard.general.string(forType: .string)
      {
        pendingCopy = nil
        if text.utf8.count <= 64 * 1024 { send(encodeFrame(.clipboard, Data(text.utf8))) }
      }
    }
    controller.tick(now: now)
    let next = controller.plan(now: now, still: now - lastCaptureAt > 0.5)
    if next != plan {
      let rescaled = next.scale != plan.scale
      plan = next
      if !refining { encoder?.update(bitrate: next.bitrate, fps: next.fps) }
      if rescaled { applyGeometry() }
    }
    let stats = Stats(bitrate: plan.bitrate, fps: plan.fps, scale: plan.scale)
    if stats != lastStats, now - lastStatsAt >= 0.5 {
      lastStats = stats
      lastStatsAt = now
      send(encodeJSON(.stats, stats))
    }
    tryEncode()
    // A picture that stopped moving is encoded again: with nothing new to describe, the encoder
    // spends those frames on detail, so text ends up sharp at any bitrate.
    if pending == nil, let lastBuffer, refiner.wantsRepeat, encoding == 0, now - lastCaptureAt > 0.1,
      now - lastEncodeAt >= 1 / Double(refineFps) - 0.004, controller.canSend(now: now)
    {
      if !refining {
        refining = true
        encoder?.update(bitrate: Refiner.bitrate, fps: refineFps)
      }
      submit(lastBuffer, micros: hostMicros(), refine: true, now: now)
    }
    watchPrompt(now: now)
    if now - lastDisplayPoll >= 1 {
      lastDisplayPoll = now
      let fresh = currentDisplays()
      if !fresh.isEmpty, fresh.map(\.info) != displays.map(\.info) {
        displays = fresh
        send(encodeJSON(.displays, DisplaysChanged(displays: fresh.map(\.info))))
        reconcile()
      } else if modes.deferred {
        reconcile()
      }
    }
  }

  private func handle(_ event: InputEvent) {
    if let number = event.n {
      inputs.append((number, hostMicros()))
      if inputs.count > 64 { inputs.removeFirst() }
    }
    // Enforced here, on the host: a viewer that is view only cannot inject whatever it sends.
    guard let request, !request.viewOnly, inputAllowed, !synthetic, let target else { return }
    switch event.t {
    case "p":
      let bounds = target.bounds
      let point = CGPoint(
        x: bounds.minX + min(1, max(0, event.x ?? 0)) * (bounds.width - 1),
        y: bounds.minY + min(1, max(0, event.y ?? 0)) * (bounds.height - 1))
      injector.pointer(at: point, buttons: event.b ?? 0, now: now())
    case "w": injector.wheel(deltaX: event.dx ?? 0, deltaY: event.dy ?? 0)
    case "k":
      guard let code = event.code else { return }
      if event.copySelection == true, code == "KeyC", event.down == true, injector.commandDown {
        pendingCopy = (NSPasteboard.general.changeCount, now() + 1)
      }
      injector.key(code: code, down: event.down ?? false)
    case "t": if let text = event.boundedText { injector.type(text) }
    case "c":
      pendingCopy = nil
      if let text = event.boundedText { injector.setClipboard(text) }
    default: break
    }
  }
}
