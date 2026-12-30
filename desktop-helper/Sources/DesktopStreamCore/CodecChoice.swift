/// The codec of a session: the viewer's best one that this host has not failed at.
public struct CodecChoice {
  public enum Failure: Equatable {
    case retry
    /// `codec` is another one now.
    case switched
    case exhausted
  }

  /// One error can be a hiccup; this many in a row are not.
  static let tolerated = 3

  public private(set) var codec = VideoCodec.h264
  private var wanted = [VideoCodec.h264]
  private var unusable = Set<VideoCodec>()
  private var failures = 0

  public init() {}

  public mutating func request(_ codecs: [VideoCodec]) {
    wanted = codecs
    choose()
  }

  public mutating func encoded() { failures = 0 }

  /// A picture could not be encoded. One the encoder dropped to hold its rate is no failure.
  public mutating func pictureFailed() -> Failure {
    failures += 1
    return failures < CodecChoice.tolerated ? .retry : encoderFailed()
  }

  public mutating func encoderFailed() -> Failure {
    unusable.insert(codec)
    guard !unusable.contains(.h264) else { return .exhausted }
    choose()
    return .switched
  }

  private mutating func choose() {
    let next = wanted.first { !unusable.contains($0) } ?? .h264
    if next != codec { failures = 0 }
    codec = next
  }
}
