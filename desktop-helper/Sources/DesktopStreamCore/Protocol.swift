import Foundation

/// The wire format of `meshtop desktop stream`, documented in docs/desktop-stream.md.
/// Every message is `u32 length (big endian) | u8 type | payload`; length counts the type byte.
public enum MessageType: UInt8 {
  case hello = 1
  case config = 2
  case video = 3
  case stats = 4
  case unavailable = 5
  case displays = 6
  case notice = 7
  case clipboard = 8
  case configure = 16
  case ack = 17
  case input = 18
  case keyframe = 19
}

public let protocolVersion = 1
public let maxFrameLength = 16 * 1024 * 1024

public struct Frame: Equatable {
  public let type: UInt8
  public let payload: Data

  public init(type: UInt8, payload: Data) {
    self.type = type
    self.payload = payload
  }
}

public enum FrameError: Error, Equatable {
  case badLength(Int)
}

public func encodeFrame(_ type: MessageType, _ payload: Data) -> Data {
  var out = Data(capacity: 5 + payload.count)
  var length = UInt32(payload.count + 1).bigEndian
  withUnsafeBytes(of: &length) { out.append(contentsOf: $0) }
  out.append(type.rawValue)
  out.append(payload)
  return out
}

public func encodeJSON<T: Encodable>(_ type: MessageType, _ value: T) -> Data {
  encodeFrame(type, (try? JSONEncoder().encode(value)) ?? Data("{}".utf8))
}

/// Reassembles frames from a byte stream that arrives in arbitrary pieces.
public struct FrameParser {
  private var buffer = Data()

  public init() {}

  public mutating func push(_ chunk: Data) throws -> [Frame] {
    buffer.append(chunk)
    var frames: [Frame] = []
    var offset = buffer.startIndex
    while buffer.endIndex - offset >= 4 {
      let length = buffer[offset..<offset + 4].reduce(0) { ($0 << 8) | Int($1) }
      guard length >= 1, length <= maxFrameLength else { throw FrameError.badLength(length) }
      guard buffer.endIndex - offset >= 4 + length else { break }
      let type = buffer[offset + 4]
      frames.append(Frame(type: type, payload: Data(buffer[offset + 5..<offset + 4 + length])))
      offset += 4 + length
    }
    buffer = Data(buffer[offset...])
    return frames
  }
}

public struct VideoHeader: Equatable {
  public static let size = 17
  public static let keyFlag: UInt8 = 1
  /// A frame that only sharpens a picture that stopped moving.
  public static let refineFlag: UInt8 = 2

  public var flags: UInt8
  public var sequence: UInt32
  /// Host monotonic time of the capture, in microseconds.
  public var captureMicros: UInt64
  /// The last input message the host had applied when this picture was captured.
  public var inputSequence: UInt32

  public init(flags: UInt8, sequence: UInt32, captureMicros: UInt64, inputSequence: UInt32) {
    self.flags = flags
    self.sequence = sequence
    self.captureMicros = captureMicros
    self.inputSequence = inputSequence
  }

  public func encoded() -> Data {
    var out = Data(capacity: VideoHeader.size)
    out.append(flags)
    appendBigEndian(sequence, to: &out)
    appendBigEndian(captureMicros, to: &out)
    appendBigEndian(inputSequence, to: &out)
    return out
  }
}

public struct Ack: Equatable {
  public static let size = 5
  public var sequence: UInt32
  /// Frames the client holds that it has not decoded yet.
  public var decodeQueue: UInt8
  /// Share of the packets lost lately, from a hop that sends the video as datagrams.
  public var loss: Double?

  public init?(_ payload: Data) {
    guard payload.count >= Ack.size else { return nil }
    let bytes = [UInt8](payload.prefix(Ack.size))
    sequence = bytes[0..<4].reduce(0) { ($0 << 8) | UInt32($1) }
    decodeQueue = bytes[4]
    loss = payload.dropFirst(Ack.size).first.map { min(1, Double($0) / 100) }
  }
}

func appendBigEndian<T: FixedWidthInteger>(_ value: T, to data: inout Data) {
  var big = value.bigEndian
  withUnsafeBytes(of: &big) { data.append(contentsOf: $0) }
}

public struct DisplayMode: Codable, Equatable {
  /// The size the desktop is laid out at, in points.
  public var width: Int
  public var height: Int
  public var pixelWidth: Int
  public var pixelHeight: Int
  public var current: Bool

  public init(width: Int, height: Int, pixelWidth: Int, pixelHeight: Int, current: Bool) {
    self.width = width
    self.height = height
    self.pixelWidth = pixelWidth
    self.pixelHeight = pixelHeight
    self.current = current
  }
}

public struct DisplayInfo: Codable, Equatable {
  public var id: String
  public var name: String
  public var main: Bool
  /// Position and size in the host's global coordinate space, in points.
  public var x: Int
  public var y: Int
  public var width: Int
  public var height: Int
  public var pixelWidth: Int
  public var pixelHeight: Int
  public var modes: [DisplayMode]

  public init(
    id: String, name: String, main: Bool, x: Int, y: Int, width: Int, height: Int,
    pixelWidth: Int, pixelHeight: Int, modes: [DisplayMode]
  ) {
    self.id = id
    self.name = name
    self.main = main
    self.x = x
    self.y = y
    self.width = width
    self.height = height
    self.pixelWidth = pixelWidth
    self.pixelHeight = pixelHeight
    self.modes = modes
  }
}

public struct Hello: Codable {
  public var version: Int
  public var displays: [DisplayInfo]
  /// The loss byte of an acknowledgement is understood.
  public var lossReports = true
  public init(version: Int, displays: [DisplayInfo]) {
    self.version = version
    self.displays = displays
  }
}

public struct DisplaysChanged: Codable {
  public var displays: [DisplayInfo]
  public init(displays: [DisplayInfo]) { self.displays = displays }
}

/// `Configure.display` and `StreamConfig.display` for every display as one picture.
public let allDisplays = "all"

/// Why this host cannot stream; the viewer falls back to VNC and shows the reason.
public struct Unavailable: Codable {
  public var reason: String
  public var detail: String?
  /// Sent when they are known, so a viewer on VNC can still show one display of several.
  public var displays: [DisplayInfo]?
  public init(reason: String, detail: String? = nil, displays: [DisplayInfo]? = nil) {
    self.reason = reason
    self.detail = detail
    self.displays = displays
  }
}

public struct StreamConfig: Codable, Equatable {
  public var display: String
  public var width: Int
  public var height: Int
  public var codec: String
  /// False when the host may not inject input: the viewer has to stay view only.
  public var input: Bool
  /// The display that was asked for is gone and the main one is shown instead.
  public var fellBack: Bool
  public init(display: String, width: Int, height: Int, codec: String, input: Bool, fellBack: Bool) {
    self.display = display
    self.width = width
    self.height = height
    self.codec = codec
    self.input = input
    self.fellBack = fellBack
  }
}

/// Something at the host that a viewer should say; a missing `notice` takes the last one back.
public struct Notice: Codable, Equatable {
  public var notice: String?
  public init(notice: String?) {
    self.notice = notice
  }
}

public struct Stats: Codable, Equatable {
  public var bitrate: Int
  public var fps: Int
  public var scale: Double
  public init(bitrate: Int, fps: Int, scale: Double) {
    self.bitrate = bitrate
    self.fps = fps
    self.scale = scale
  }
}

public struct Configure: Codable, Equatable {
  public struct Size: Codable, Equatable {
    public var width: Int
    public var height: Int
  }
  public struct Mode: Codable, Equatable {
    public var width: Int
    public var height: Int
  }
  /// Null asks for the main display.
  public var display: String?
  /// The viewer's drawing area in device pixels.
  public var viewport: Size
  /// "fit", "native", or a fraction of the display's pixels such as "0.5".
  public var scale: String
  /// A display mode to switch the host to while this session lasts.
  public var mode: Mode?
  public var viewOnly: Bool
  /// The codecs the viewer decodes, best first; missing means H.264 only.
  public var codecs: [String]?

  /// Names this host does not know are skipped, and H.264 is always the last resort.
  public var codecChoices: [VideoCodec] {
    let known = (codecs ?? []).compactMap(VideoCodec.init(rawValue:))
    return known.contains(.h264) ? known : known + [.h264]
  }

  public var scaleFactor: Double {
    guard let factor = Double(scale), factor.isFinite else { return 1 }
    return min(1, max(0.1, factor))
  }
}

public struct ModeRequests {
  private var lastChange = -Double.infinity
  private var active: (display: UInt32, mode: Configure.Mode)?
  public private(set) var deferred = false

  public init() {}

  /// Releases are immediate. A burst of changes settles on the most recent request.
  public mutating func update(
    _ request: Configure, display: UInt32, fellBack: Bool, now: Double,
    apply: (Configure.Mode?) -> Bool
  ) -> Bool {
    deferred = false
    guard !request.viewOnly, !fellBack, request.display != allDisplays, let mode = request.mode else {
      guard active != nil else { return false }
      active = nil
      return apply(nil)
    }
    if active?.display == display && active?.mode == mode { return false }
    if now - lastChange < 1 {
      deferred = true
      if let previous = active, previous.display != display {
        active = nil
        return apply(nil)
      }
      return false
    }
    lastChange = now
    active = (display, mode)
    return apply(mode)
  }
}

public struct InputEvent: Codable {
  /// "p" pointer, "w" wheel, "k" key, "t" text, "c" clipboard.
  public var t: String
  public var n: UInt32?
  /// Pointer position as a fraction of the streamed display, 0 to 1.
  public var x: Double?
  public var y: Double?
  /// Buttons held: 1 primary, 2 secondary, 4 middle.
  public var b: Int?
  public var dx: Double?
  public var dy: Double?
  /// A DOM `KeyboardEvent.code`.
  public var code: String?
  public var down: Bool?
  /// Return the text newly copied by this Command-C keystroke.
  public var copySelection: Bool?
  public var text: String?

  public var boundedText: String? {
    guard let text, text.utf8.count <= 64 * 1024 else { return nil }
    return text
  }

  public static func wheelDelta(_ value: Double?) -> Int32 {
    guard let value, value.isFinite else { return 0 }
    return Int32(min(10_000, max(-10_000, -value)))
  }
}
