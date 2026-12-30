import CoreMedia
import CoreVideo
import DesktopStreamCore
import Foundation
import VideoToolbox

enum EncodeResult {
  case frame(EncodedFrame)
  /// The encoder left the picture out to hold its rate.
  case dropped
  case failed
}

struct EncodedFrame {
  /// Annex B; a key frame starts with its parameter sets.
  let data: Data
  let key: Bool
  /// The RFC 6381 codec string of the stream, read from the sequence parameter set.
  let codec: String?
}

/// Hardware H.264 or H.265 tuned for interaction: no reordering, no periodic key frames, one frame in and
/// one frame out.
final class Encoder {
  let codec: VideoCodec
  let width: Int
  let height: Int
  private let session: VTCompressionSession
  private var floor = 0
  private static let startCode = Data([0, 0, 0, 1])

  init?(codec: VideoCodec, width: Int, height: Int, fps: Int, bitrate: Int) {
    self.codec = codec
    self.width = width
    self.height = height
    let specification = [kVTVideoEncoderSpecification_EnableLowLatencyRateControl: kCFBooleanTrue] as CFDictionary
    var created: VTCompressionSession?
    let status = VTCompressionSessionCreate(
      allocator: nil, width: Int32(width), height: Int32(height),
      codecType: codec == .hevc ? kCMVideoCodecType_HEVC : kCMVideoCodecType_H264,
      encoderSpecification: specification, imageBufferAttributes: nil, compressedDataAllocator: nil,
      outputCallback: nil, refcon: nil, compressionSessionOut: &created)
    guard status == noErr, let created else { return nil }
    session = created
    set(kVTCompressionPropertyKey_RealTime, kCFBooleanTrue)
    set(
      kVTCompressionPropertyKey_ProfileLevel,
      codec == .hevc ? kVTProfileLevel_HEVC_Main_AutoLevel : kVTProfileLevel_H264_High_AutoLevel)
    set(kVTCompressionPropertyKey_AllowFrameReordering, kCFBooleanFalse)
    // A key frame costs many times a normal one; they are sent only when the viewer asks.
    set(kVTCompressionPropertyKey_MaxKeyFrameInterval, NSNumber(value: Int32.max))
    set(kVTCompressionPropertyKey_MaxKeyFrameIntervalDuration, NSNumber(value: 0))
    update(bitrate: bitrate, fps: fps)
    guard VTCompressionSessionPrepareToEncodeFrames(session) == noErr else { return nil }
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

  /// The next frames are not encoded finer than `floor`. The encoder has no limit on the size of a
  /// frame: a new page comes out at full quality, and a slow link shows nothing until all of it is
  /// through.
  func coarsen(to floor: Int) {
    guard floor != self.floor else { return }
    self.floor = floor
    set(kVTCompressionPropertyKey_MinAllowedFrameQP, NSNumber(value: floor))
  }

  /// `completion` runs on a VideoToolbox thread, once per frame and in order.
  func encode(_ buffer: CVPixelBuffer, micros: UInt64, key: Bool, completion: @escaping (EncodeResult) -> Void) {
    let properties = key ? [kVTEncodeFrameOptionKey_ForceKeyFrame: kCFBooleanTrue] as CFDictionary : nil
    let status = VTCompressionSessionEncodeFrame(
      session, imageBuffer: buffer, presentationTimeStamp: CMTime(value: CMTimeValue(micros), timescale: 1_000_000),
      duration: .invalid, frameProperties: properties, infoFlagsOut: nil
    ) { [codec] status, _, sample in
      guard status == noErr else { return completion(.failed) }
      guard let sample else { return completion(.dropped) }
      completion(Encoder.frame(from: sample, codec: codec).map(EncodeResult.frame) ?? .failed)
    }
    if status != noErr { completion(.failed) }
  }

  private static func frame(from sample: CMSampleBuffer, codec: VideoCodec) -> EncodedFrame? {
    guard let block = CMSampleBufferGetDataBuffer(sample) else { return nil }
    let attachments =
      CMSampleBufferGetSampleAttachmentsArray(sample, createIfNecessary: false) as? [[CFString: Any]]
    let key = !((attachments?.first?[kCMSampleAttachmentKey_NotSync] as? Bool) ?? false)
    var out = Data()
    var name: String?
    if key, let format = CMSampleBufferGetFormatDescription(sample) {
      for nal in parameterSets(format, codec: codec) {
        // H.265 puts its video parameter set (type 32) before the sequence one (33).
        if name == nil, codec == .h264 || nal[0] >> 1 == 33 { name = codec.string(parameterSet: nal) }
        out.append(startCode)
        out.append(contentsOf: nal)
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
    return EncodedFrame(data: out, key: key, codec: name)
  }

  private static func parameterSets(_ format: CMFormatDescription, codec: VideoCodec) -> [[UInt8]] {
    let read = codec == .hevc
      ? CMVideoFormatDescriptionGetHEVCParameterSetAtIndex : CMVideoFormatDescriptionGetH264ParameterSetAtIndex
    var count = 0
    _ = read(format, 0, nil, nil, &count, nil)
    return (0..<count).compactMap { index in
      var pointer: UnsafePointer<UInt8>?
      var size = 0
      guard read(format, index, &pointer, &size, nil, nil) == noErr, let pointer, size > 0 else { return nil }
      return Array(UnsafeBufferPointer(start: pointer, count: size))
    }
  }
}
