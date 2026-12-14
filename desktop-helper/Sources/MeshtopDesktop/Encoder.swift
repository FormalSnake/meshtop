import CoreMedia
import CoreVideo
import Foundation
import VideoToolbox

struct EncodedFrame {
  /// Annex B; a key frame starts with its parameter sets.
  let data: Data
  let key: Bool
  /// The RFC 6381 codec string of the stream, read from the sequence parameter set.
  let codec: String?
}

/// Hardware H.264 tuned for interaction: no reordering, no periodic key frames, one frame in and
/// one frame out.
final class Encoder {
  let width: Int
  let height: Int
  private let session: VTCompressionSession
  private static let startCode = Data([0, 0, 0, 1])

  init?(width: Int, height: Int, fps: Int, bitrate: Int) {
    self.width = width
    self.height = height
    let specification = [kVTVideoEncoderSpecification_EnableLowLatencyRateControl: kCFBooleanTrue] as CFDictionary
    var created: VTCompressionSession?
    let status = VTCompressionSessionCreate(
      allocator: nil, width: Int32(width), height: Int32(height), codecType: kCMVideoCodecType_H264,
      encoderSpecification: specification, imageBufferAttributes: nil, compressedDataAllocator: nil,
      outputCallback: nil, refcon: nil, compressionSessionOut: &created)
    guard status == noErr, let created else { return nil }
    session = created
    set(kVTCompressionPropertyKey_RealTime, kCFBooleanTrue)
    set(kVTCompressionPropertyKey_ProfileLevel, kVTProfileLevel_H264_High_AutoLevel)
    set(kVTCompressionPropertyKey_AllowFrameReordering, kCFBooleanFalse)
    // A key frame costs many times a normal one; they are sent only when the viewer asks.
    set(kVTCompressionPropertyKey_MaxKeyFrameInterval, NSNumber(value: Int32.max))
    set(kVTCompressionPropertyKey_MaxKeyFrameIntervalDuration, NSNumber(value: 0))
    update(bitrate: bitrate, fps: fps)
    VTCompressionSessionPrepareToEncodeFrames(session)
  }

  deinit {
    VTCompressionSessionInvalidate(session)
  }

  private func set(_ key: CFString, _ value: CFTypeRef) {
    VTSessionSetProperty(session, key: key, value: value)
  }

  func update(bitrate: Int, fps: Int) {
    set(kVTCompressionPropertyKey_AverageBitRate, NSNumber(value: bitrate))
    set(kVTCompressionPropertyKey_ExpectedFrameRate, NSNumber(value: fps))
  }

  /// `completion` runs on a VideoToolbox thread, once per frame and in order; nil when the
  /// encoder dropped the frame.
  func encode(_ buffer: CVPixelBuffer, micros: UInt64, key: Bool, completion: @escaping (EncodedFrame?) -> Void) {
    let properties = key ? [kVTEncodeFrameOptionKey_ForceKeyFrame: kCFBooleanTrue] as CFDictionary : nil
    let status = VTCompressionSessionEncodeFrame(
      session, imageBuffer: buffer, presentationTimeStamp: CMTime(value: CMTimeValue(micros), timescale: 1_000_000),
      duration: .invalid, frameProperties: properties, infoFlagsOut: nil
    ) { status, _, sample in
      guard status == noErr, let sample else { return completion(nil) }
      completion(Encoder.frame(from: sample))
    }
    if status != noErr { completion(nil) }
  }

  private static func frame(from sample: CMSampleBuffer) -> EncodedFrame? {
    guard let block = CMSampleBufferGetDataBuffer(sample) else { return nil }
    let attachments =
      CMSampleBufferGetSampleAttachmentsArray(sample, createIfNecessary: false) as? [[CFString: Any]]
    let key = !((attachments?.first?[kCMSampleAttachmentKey_NotSync] as? Bool) ?? false)
    var out = Data()
    var codec: String?
    if key, let format = CMSampleBufferGetFormatDescription(sample) {
      var count = 0
      CMVideoFormatDescriptionGetH264ParameterSetAtIndex(
        format, parameterSetIndex: 0, parameterSetPointerOut: nil, parameterSetSizeOut: nil,
        parameterSetCountOut: &count, nalUnitHeaderLengthOut: nil)
      for index in 0..<count {
        var pointer: UnsafePointer<UInt8>?
        var size = 0
        guard
          CMVideoFormatDescriptionGetH264ParameterSetAtIndex(
            format, parameterSetIndex: index, parameterSetPointerOut: &pointer, parameterSetSizeOut: &size,
            parameterSetCountOut: nil, nalUnitHeaderLengthOut: nil) == noErr, let pointer
        else { continue }
        if index == 0, size >= 4 {
          codec = String(format: "avc1.%02X%02X%02X", pointer[1], pointer[2], pointer[3])
        }
        out.append(startCode)
        out.append(pointer, count: size)
      }
    }
    let length = CMBlockBufferGetDataLength(block)
    var bytes = Data(count: length)
    let copied = bytes.withUnsafeMutableBytes {
      CMBlockBufferCopyDataBytes(block, atOffset: 0, dataLength: length, destination: $0.baseAddress!)
    }
    guard copied == noErr else { return nil }
    // VideoToolbox emits each NAL unit behind a four byte length; decoders on the other end read
    // start codes.
    var offset = 0
    while offset + 4 <= length {
      let size = bytes[offset..<offset + 4].reduce(0) { ($0 << 8) | Int($1) }
      guard size > 0, offset + 4 + size <= length else { break }
      out.append(startCode)
      out.append(bytes[offset + 4..<offset + 4 + size])
      offset += 4 + size
    }
    return EncodedFrame(data: out, key: key, codec: codec)
  }
}
