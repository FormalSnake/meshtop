//! The parameter sets in front of a key frame: what a decoder is told of the stream before it begins.

use std::collections::BTreeMap;

use crate::protocol::Codec;

const H264_SPS: u8 = 7;
const HEVC_SPS: u8 = 33;

/// The profiles whose H.264 parameter set also says how colour is sampled.
const HIGH_PROFILES: [u8; 13] = [100, 110, 122, 244, 44, 83, 86, 118, 128, 138, 139, 134, 135];

/// The units of an Annex B stream, without the start codes.
fn units(stream: &[u8]) -> impl Iterator<Item = &[u8]> {
    let mut starts = Vec::new();
    let mut at = 0;
    while let Some(found) = stream.get(at..).and_then(|rest| rest.windows(3).position(|three| three == [0, 0, 1])) {
        starts.push(at + found + 3);
        at += found + 3;
    }
    (0..starts.len()).map(move |index| {
        let end = starts.get(index + 1).map_or(stream.len(), |next| next - 3);
        let unit = &stream[starts[index]..end];
        &unit[..unit.iter().rposition(|byte| *byte != 0).map_or(0, |last| last + 1)]
    })
}

fn kind(codec: Codec, unit: &[u8]) -> Option<u8> {
    let first = unit.first()?;
    Some(match codec {
        Codec::H264 => first & 31,
        Codec::Hevc => first >> 1 & 63,
    })
}

fn is_sps(codec: Codec, unit: &[u8]) -> bool {
    kind(codec, unit) == Some(if codec == Codec::H264 { H264_SPS } else { HEVC_SPS })
}

/// The last parameter sets of an encoder, for one that only writes them when they change. A viewer that
/// asks for a key frame may have lost them.
#[derive(Default)]
pub struct Sets(BTreeMap<u8, Vec<u8>>);

impl Sets {
    /// A key frame with all of its sets in front.
    pub fn complete(&mut self, codec: Codec, frame: Vec<u8>) -> Vec<u8> {
        let own: BTreeMap<_, _> = units(&frame)
            .filter_map(|unit| Some((kind(codec, unit)?, unit)))
            .take_while(|(kind, _)| !is_picture(codec, *kind))
            .filter(|(kind, _)| is_set(codec, *kind))
            .collect();
        self.0.extend(own.iter().map(|(kind, unit)| (*kind, unit.to_vec())));
        if self.0.len() == own.len() {
            return frame;
        }
        let sets = self.0.values().flat_map(|unit| [&[0, 0, 0, 1], &unit[..]].concat());
        sets.chain(frame.iter().copied()).collect()
    }

    /// Whether the key frames it completes have all that a decoder needs.
    pub fn is_whole(&self, codec: Codec) -> bool {
        needed(codec).iter().all(|kind| self.0.contains_key(kind))
    }
}

/// The kinds of sets that a decoder cannot begin without.
fn needed(codec: Codec) -> &'static [u8] {
    match codec {
        Codec::H264 => &[7, 8],
        Codec::Hevc => &[32, 33, 34],
    }
}

fn is_set(codec: Codec, kind: u8) -> bool {
    needed(codec).contains(&kind)
}

fn is_picture(codec: Codec, kind: u8) -> bool {
    match codec {
        Codec::H264 => matches!(kind, 1..=5),
        Codec::Hevc => kind < 32,
    }
}

/// The name of the stream for a decoder, by RFC 6381, from its parameter set.
pub fn codec_string(codec: Codec, stream: &[u8]) -> Option<String> {
    let sps = plain(units(stream).take(8).find(|unit| is_sps(codec, unit))?);
    match codec {
        Codec::H264 => sps.get(1..4).map(|one| format!("avc1.{:02X}{:02X}{:02X}", one[0], one[1], one[2])),
        Codec::Hevc => {
            // Two bytes of header and one of counts are in front of the profile.
            let about = sps.get(3..15)?;
            let space = ["", "A", "B", "C"][usize::from(about[0] >> 6)];
            let tier = if about[0] & 32 == 0 { 'L' } else { 'H' };
            let compatible = u32::from_be_bytes([about[1], about[2], about[3], about[4]]).reverse_bits();
            let mut name = format!("hvc1.{space}{}.{compatible:X}.{tier}{}", about[0] & 31, about[11]);
            let constraints = &about[5..11];
            let used = constraints.iter().rposition(|byte| *byte != 0).map_or(0, |last| last + 1);
            constraints[..used].iter().for_each(|byte| name.push_str(&format!(".{byte:X}")));
            Some(name)
        }
    }
}

/// Completes the H.264 parameter set of an encoder that leaves out the part about colours and order. Without
/// it a decoder has to guess the colours, and may keep back pictures in case one comes out of order.
pub fn finish(codec: Codec, stream: Vec<u8>) -> Vec<u8> {
    if codec != Codec::H264 {
        return stream;
    }
    let Some(sps) = units(&stream).take(8).find(|unit| is_sps(codec, unit)) else { return stream };
    let Some(whole) = completed(sps) else { return stream };
    let at = sps.as_ptr() as usize - stream.as_ptr() as usize;
    [&stream[..at], &whole, &stream[at + sps.len()..]].concat()
}

fn completed(sps: &[u8]) -> Option<Vec<u8>> {
    let bytes = plain(sps);
    let mut from = Reader { bytes: &bytes, at: 32 };
    from.number()?;
    if HIGH_PROFILES.contains(bytes.get(1)?) {
        if from.number()? == 3 {
            from.bit()?;
        }
        from.number()?;
        from.number()?;
        from.bit()?;
        if from.bit()? {
            return None;
        }
    }
    from.number()?;
    match from.number()? {
        0 => _ = from.number()?,
        1 => {
            from.bit()?;
            from.number()?;
            from.number()?;
            for _ in 0..from.number()? {
                from.number()?;
            }
        }
        _ => {}
    }
    let references = from.number()?;
    from.bit()?;
    from.number()?;
    from.number()?;
    if !from.bit()? {
        from.bit()?;
    }
    from.bit()?;
    if from.bit()? {
        for _ in 0..4 {
            from.number()?;
        }
    }
    let end = from.at;
    if from.bit()? {
        return None;
    }
    let mut to = Writer::default();
    let mut from = Reader { bytes: &bytes, at: 0 };
    while from.at < end {
        to.bits(u32::from(from.bit()?), 1);
    }
    to.bits(1, 1);
    // No shape of pixels and nothing on overscan. Then: any kind of video, limited range, BT.709 three times.
    to.bits(0b00, 2);
    to.bits(0b11_0101, 6);
    (0..3).for_each(|_| to.bits(1, 8));
    // Nothing on where colour is sampled, on time, on buffers (twice) and on fields.
    to.bits(0, 5);
    // Limits: motion may leave the picture, no limits on sizes, and no picture waits for another.
    to.bits(0b11, 2);
    [0, 0, 16, 16, 0, references].into_iter().for_each(|number| to.number(number));
    Some(escaped(&to.finished()))
}

/// A unit without the bytes that keep start codes out of it.
fn plain(unit: &[u8]) -> Vec<u8> {
    let mut out: Vec<u8> = Vec::with_capacity(unit.len());
    let mut zeros = 0;
    for byte in unit {
        if zeros >= 2 && *byte == 3 {
            zeros = 0;
            continue;
        }
        zeros = if *byte == 0 { zeros + 1 } else { 0 };
        out.push(*byte);
    }
    out
}

fn escaped(unit: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(unit.len() + 4);
    let mut zeros = 0;
    for byte in unit {
        if zeros >= 2 && *byte <= 3 {
            out.push(3);
            zeros = 0;
        }
        zeros = if *byte == 0 { zeros + 1 } else { 0 };
        out.push(*byte);
    }
    out
}

struct Reader<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl Reader<'_> {
    fn bit(&mut self) -> Option<bool> {
        let bit = self.bytes.get(self.at / 8)? >> (7 - self.at % 8) & 1;
        self.at += 1;
        Some(bit == 1)
    }

    /// Exp-Golomb, which has the length of the number in front of it. Signed ones have the same length.
    fn number(&mut self) -> Option<u32> {
        let mut length = 0;
        while !self.bit()? {
            length += 1;
        }
        let mut value: u64 = 1;
        for _ in 0..length {
            value = value.checked_mul(2)? | u64::from(self.bit()?);
        }
        u32::try_from(value - 1).ok()
    }
}

#[derive(Default)]
struct Writer {
    bytes: Vec<u8>,
    used: usize,
}

impl Writer {
    fn bits(&mut self, value: u32, count: usize) {
        for bit in (0..count).rev() {
            if self.used.is_multiple_of(8) {
                self.bytes.push(0);
            }
            if let Some(last) = self.bytes.last_mut() {
                *last |= ((value >> bit & 1) as u8) << (7 - self.used % 8);
            }
            self.used += 1;
        }
    }

    fn number(&mut self, value: u32) {
        let length = (value + 1).ilog2() as usize;
        self.bits(0, length);
        self.bits(value + 1, length + 1);
    }

    fn finished(mut self) -> Vec<u8> {
        self.bits(1, 1);
        self.bytes
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What the encoder of an M4 writes for 3024 by 1964.
    const APPLE: [u8; 11] = [0x27, 0x4d, 0, 0x34, 0xab, 0x40, 0x17, 0xa0, 0x7b, 0xfd, 0xa0];

    fn stream(sps: &[u8]) -> Vec<u8> {
        [&[0, 0, 0, 1], sps, &[0, 0, 0, 1, 0x28, 0xee, 0x3c, 0x80, 0, 0, 1, 0x25, 0xb8, 0x20]].concat()
    }

    #[test]
    fn a_parameter_set_without_colours_gets_them_once() {
        let done = finish(Codec::H264, stream(&APPLE));
        assert_eq!(codec_string(Codec::H264, &done).as_deref(), Some("avc1.4D0034"));
        let all: Vec<_> = units(&done).collect();
        assert_eq!(all.len(), 3);
        assert_eq!(all[2], [0x25, 0xb8, 0x20]);
        // All of it is as it was up to the flag that says there is more.
        assert_eq!(all[0][..10], APPLE[..10]);
        assert!(all[0].len() > APPLE.len());
        assert_eq!(finish(Codec::H264, done.clone()), done);
    }

    #[test]
    fn a_key_frame_gets_the_sets_that_its_encoder_wrote_before() {
        let mut sets = Sets::default();
        let first = stream(&APPLE);
        assert_eq!(sets.complete(Codec::H264, first.clone()), first);
        let kinds = |frame: &[u8]| units(frame).filter_map(|unit| kind(Codec::H264, unit)).collect::<Vec<_>>();
        let picture = vec![0, 0, 0, 1, 0x25, 0xb8, 0x20];
        assert_eq!(kinds(&sets.complete(Codec::H264, picture.clone())), [7, 8, 5]);
        // One that only repeats a part of them still gets the rest.
        let half = [&[0, 0, 0, 1, 0x28, 0xee, 0x3c, 0x81], &picture[..]].concat();
        let done = sets.complete(Codec::H264, half);
        assert!(done.windows(4).any(|bytes| bytes == [0x28, 0xee, 0x3c, 0x81]));
        assert!(!done.windows(4).any(|bytes| bytes == [0x28, 0xee, 0x3c, 0x80]));
        assert_eq!(kinds(&done)[..2], [7, 8]);
    }

    #[test]
    fn a_stream_is_whole_once_every_set_was_there() {
        let picture = [0, 0, 0, 1, 0x25, 0xb8, 0x20];
        let mut sets = Sets::default();
        sets.complete(Codec::H264, [&[0, 0, 0, 1][..], &APPLE, &picture].concat());
        assert!(!sets.is_whole(Codec::H264));
        sets.complete(Codec::H264, [&[0, 0, 0, 1, 0x28, 0xee, 0x3c, 0x80], &picture[..]].concat());
        assert!(sets.is_whole(Codec::H264));

        let unit = |kind: u8| [0, 0, 0, 1, kind << 1, 1, 0xc];
        let mut sets = Sets::default();
        sets.complete(Codec::Hevc, [unit(33), unit(34), unit(19)].concat());
        assert!(!sets.is_whole(Codec::Hevc));
        sets.complete(Codec::Hevc, [unit(32), unit(19)].concat());
        assert!(sets.is_whole(Codec::Hevc));
    }

    #[test]
    fn numbers_survive_writing_and_reading() {
        let mut to = Writer::default();
        let all = [0, 1, 2, 16, 255, 65_534];
        all.into_iter().for_each(|number| to.number(number));
        let bytes = to.finished();
        let mut from = Reader { bytes: &bytes, at: 0 };
        assert_eq!(all.map(|_| from.number().unwrap()), all);
        assert_eq!(plain(&escaped(&[0, 0, 0, 0, 1, 3])), [0, 0, 0, 0, 1, 3]);
        assert_eq!(escaped(&[0, 0, 0, 0, 1]), [0, 0, 3, 0, 0, 3, 1]);
    }

    #[test]
    fn an_hevc_stream_is_named_by_its_profile() {
        let sps = [0x42, 1, 1, 1, 0x60, 0, 0, 3, 0, 0xb0, 0, 0, 3, 0, 0, 3, 0, 150, 0xa0];
        let stream = [&[0, 0, 0, 1, 0x40, 1, 0xc, 0, 0, 0, 1][..], &sps].concat();
        assert_eq!(codec_string(Codec::Hevc, &stream).as_deref(), Some("hvc1.1.6.L150.B0"));
    }
}
