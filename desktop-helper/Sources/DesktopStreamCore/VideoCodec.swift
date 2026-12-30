import Foundation

public enum VideoCodec: String {
  case h264
  case hevc

  /// The largest picture the hardware encoders take.
  public var limit: (width: Double, height: Double) {
    switch self {
    case .h264: return (4096, 2304)
    case .hevc: return (8192, 4320)
    }
  }

  /// The RFC 6381 codec string for a sequence parameter set, given as a NAL unit.
  public func string(parameterSet nal: [UInt8]) -> String? {
    switch self {
    case .h264:
      guard nal.count >= 4 else { return nil }
      return String(format: "avc1.%02X%02X%02X", nal[1], nal[2], nal[3])
    case .hevc:
      // The profile fields are mostly zeros, so they carry emulation prevention bytes.
      var bytes: [UInt8] = []
      for byte in nal {
        if byte == 3, bytes.suffix(2) == [0, 0] { continue }
        bytes.append(byte)
        if bytes.count == 15 { break }
      }
      // Two header bytes and one of ids come before profile_tier_level.
      guard bytes.count == 15 else { return nil }
      let space = ["", "A", "B", "C"][Int(bytes[3] >> 6)]
      let tier = bytes[3] & 0x20 == 0 ? "L" : "H"
      let compatibility = bytes[4..<8].reduce(UInt32(0)) { ($0 << 8) | UInt32($1) }
      let reversed = (0..<32).reduce(UInt32(0)) { $0 | ((compatibility >> UInt32($1)) & 1) << UInt32(31 - $1) }
      var constraints = Array(bytes[8..<14])
      while constraints.last == 0 { constraints.removeLast() }
      let head = "hvc1.\(space)\(bytes[3] & 0x1F).\(String(reversed, radix: 16, uppercase: true)).\(tier)\(bytes[14])"
      return ([head] + constraints.map { String($0, radix: 16, uppercase: true) }).joined(separator: ".")
    }
  }
}
