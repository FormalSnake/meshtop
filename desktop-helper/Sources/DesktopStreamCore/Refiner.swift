/// Decides how long a picture that stopped changing is encoded again.
///
/// Repeats run on `bitrate`, not on the link's rate: held to a slow link's rate the encoder pays
/// for a large frame by starving or dropping the next ones, and a tiny repeat then means nothing.
/// The acknowledgements still pace them. The encoder sharpens a step per repeat, so they grow
/// first and collapse once the picture is as fine as it gets.
public struct Refiner {
  public static let bitrate = 30_000_000

  private let pixels: Int
  private var last = 0
  private var settled = 0
  private var spent = 0

  public private(set) var wantsRepeat = false

  public init(pixels: Int) {
    self.pixels = max(1, pixels)
  }

  public mutating func pictureChanged() {
    wantsRepeat = true
    last = 0
    settled = 0
    spent = 0
  }

  public mutating func repeated(bytes: Int) {
    let nothing = bytes * 1200 < pixels
    // Some content costs a little on every repeat.
    let level = bytes * 300 < pixels && bytes * 10 > last * 9
    settled = nothing || level ? settled + 1 : 0
    last = bytes
    spent += bytes
    // Grain that never settles must not keep a still screen streaming.
    if settled == 3 || spent * 2 > pixels { wantsRepeat = false }
  }
}
