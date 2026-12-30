//! A port of `CodecChoice.swift` in `desktop-helper/Sources/DesktopStreamCore`: a change of one belongs in both.

use crate::protocol::Codec;

/// The codec of a session: the viewer's best one that this host has not failed at.
pub struct CodecChoice {
    pub codec: Codec,
    wanted: Vec<Codec>,
    unusable: Vec<Codec>,
    failures: u32,
    drops: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Failure {
    Retry,
    /// `codec` is another one now.
    Switched,
    Exhausted,
}

/// One error can be a hiccup; this many in a row are not.
const TOLERATED: u32 = 3;
/// An encoder drops a few to hold its rate. One that drops this many in a row makes no video.
const DROPS: u32 = 30;

impl CodecChoice {
    pub fn new() -> Self {
        Self { codec: Codec::H264, wanted: vec![Codec::H264], unusable: Vec::new(), failures: 0, drops: 0 }
    }

    pub fn request(&mut self, codecs: Vec<Codec>) {
        self.wanted = codecs;
        self.choose();
    }

    pub fn encoded(&mut self) {
        (self.failures, self.drops) = (0, 0);
    }

    /// The encoder took a picture and gave nothing for it.
    pub fn picture_dropped(&mut self) -> Failure {
        self.drops += 1;
        if self.drops < DROPS { Failure::Retry } else { self.encoder_failed() }
    }

    /// A picture could not be encoded. One the encoder dropped to hold its rate is no failure.
    pub fn picture_failed(&mut self) -> Failure {
        self.failures += 1;
        if self.failures < TOLERATED { Failure::Retry } else { self.encoder_failed() }
    }

    pub fn encoder_failed(&mut self) -> Failure {
        self.unusable.push(self.codec);
        if self.unusable.contains(&Codec::H264) {
            return Failure::Exhausted;
        }
        self.choose();
        Failure::Switched
    }

    fn choose(&mut self) {
        let next = self.wanted.iter().copied().find(|codec| !self.unusable.contains(codec)).unwrap_or(Codec::H264);
        if next != self.codec {
            (self.failures, self.drops) = (0, 0);
        }
        self.codec = next;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_encoder_that_keeps_failing_gives_way_to_h264_and_then_ends_the_stream() {
        let mut choice = CodecChoice::new();
        choice.request(vec![Codec::Hevc, Codec::H264]);
        assert_eq!(choice.picture_failed(), Failure::Retry);
        choice.encoded();
        let thrice = |choice: &mut CodecChoice| [(); 3].map(|()| choice.picture_failed());
        assert_eq!(thrice(&mut choice), [Failure::Retry, Failure::Retry, Failure::Switched]);
        assert_eq!(choice.codec, Codec::H264);
        // The viewer asks for H.265 on every resize.
        choice.request(vec![Codec::Hevc, Codec::H264]);
        assert_eq!(choice.codec, Codec::H264);
        assert_eq!(thrice(&mut choice), [Failure::Retry, Failure::Retry, Failure::Exhausted]);
    }

    #[test]
    fn an_encoder_that_drops_every_picture_gives_way_and_one_that_drops_a_few_does_not() {
        let mut choice = CodecChoice::new();
        choice.request(vec![Codec::Hevc, Codec::H264]);
        let drop = |choice: &mut CodecChoice, count| (0..count).map(|_| choice.picture_dropped()).collect::<Vec<_>>();
        assert!(drop(&mut choice, DROPS - 1).iter().all(|outcome| *outcome == Failure::Retry));
        choice.encoded();
        assert!(drop(&mut choice, DROPS - 1).iter().all(|outcome| *outcome == Failure::Retry));
        assert_eq!(drop(&mut choice, 1), [Failure::Switched]);
        assert_eq!(choice.codec, Codec::H264);
        assert_eq!(drop(&mut choice, DROPS).last(), Some(&Failure::Exhausted));
    }
}
