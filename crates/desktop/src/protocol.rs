//! The wire format of `meshtop desktop stream`, documented in docs/desktop-stream.md. Every message is
//! `u32 length (big endian) | u8 type | payload`; the length counts the type byte.

use serde::{Deserialize, Serialize};

pub const VERSION: u32 = 1;
pub const MAX_FRAME_LENGTH: usize = 16 * 1024 * 1024;
/// The most text a `t`, `c` or clipboard message carries, in bytes of UTF-8.
pub const MAX_TEXT: usize = 64 * 1024;
/// `Configure::display` and `StreamConfig::display` for every display as one picture.
pub const ALL_DISPLAYS: &str = "all";

pub mod kind {
    pub const HELLO: u8 = 1;
    pub const CONFIG: u8 = 2;
    pub const VIDEO: u8 = 3;
    pub const STATS: u8 = 4;
    pub const UNAVAILABLE: u8 = 5;
    pub const DISPLAYS: u8 = 6;
    pub const CLIPBOARD: u8 = 8;
    pub const CONFIGURE: u8 = 16;
    pub const ACK: u8 = 17;
    pub const INPUT: u8 = 18;
    pub const KEYFRAME: u8 = 19;
}

#[derive(Debug, PartialEq, Eq)]
pub struct Frame {
    pub kind: u8,
    pub payload: Vec<u8>,
}

pub fn encode(kind: u8, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(5 + payload.len());
    out.extend_from_slice(&(payload.len() as u32 + 1).to_be_bytes());
    out.push(kind);
    out.extend_from_slice(payload);
    out
}

pub fn encode_json(kind: u8, value: &impl Serialize) -> Vec<u8> {
    encode(kind, &serde_json::to_vec(value).unwrap_or_default())
}

/// A length outside the limits: the stream makes no sense any more.
#[derive(Debug, PartialEq, Eq)]
pub struct BadLength(pub usize);

#[derive(Default)]
pub struct FrameParser {
    buffer: Vec<u8>,
}

impl FrameParser {
    pub fn push(&mut self, bytes: &[u8]) -> Result<Vec<Frame>, BadLength> {
        self.buffer.extend_from_slice(bytes);
        let mut frames = Vec::new();
        let mut rest = &self.buffer[..];
        while let Some((length, body)) = rest.split_first_chunk::<4>() {
            let length = u32::from_be_bytes(*length) as usize;
            if !(1..=MAX_FRAME_LENGTH).contains(&length) {
                return Err(BadLength(length));
            }
            if body.len() < length {
                break;
            }
            frames.push(Frame { kind: body[0], payload: body[1..length].to_vec() });
            rest = &body[length..];
        }
        let used = self.buffer.len() - rest.len();
        self.buffer.drain(..used);
        Ok(frames)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VideoHeader {
    pub key: bool,
    /// The frame only sharpens a picture that stopped moving.
    pub refine: bool,
    pub sequence: u32,
    /// Host monotonic time of the capture, in microseconds.
    pub capture_micros: u64,
    /// The last input message the host had applied when this picture was captured.
    pub input_sequence: u32,
}

impl VideoHeader {
    pub const SIZE: usize = 17;

    pub fn encoded(&self) -> [u8; Self::SIZE] {
        let mut out = [0; Self::SIZE];
        out[0] = u8::from(self.key) | u8::from(self.refine) << 1;
        out[1..5].copy_from_slice(&self.sequence.to_be_bytes());
        out[5..13].copy_from_slice(&self.capture_micros.to_be_bytes());
        out[13..].copy_from_slice(&self.input_sequence.to_be_bytes());
        out
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Ack {
    pub sequence: u32,
    /// Frames the viewer holds that it has not decoded yet.
    pub decode_queue: u8,
    /// Share of the packets lost lately, from a hop that sends the video as datagrams.
    pub loss: Option<f64>,
}

impl Ack {
    pub fn parse(payload: &[u8]) -> Option<Self> {
        let (sequence, rest) = payload.split_first_chunk::<4>()?;
        let loss = rest.get(1).map(|percent| (f64::from(*percent) / 100.).min(1.));
        Some(Self { sequence: u32::from_be_bytes(*sequence), decode_queue: *rest.first()?, loss })
    }
}

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DisplayMode {
    /// The size the desktop is laid out at, in points.
    pub width: i32,
    pub height: i32,
    pub pixel_width: i32,
    pub pixel_height: i32,
    pub current: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DisplayInfo {
    pub id: String,
    pub name: String,
    pub main: bool,
    /// Position and size on the desktop, in points.
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
    pub pixel_width: i32,
    pub pixel_height: i32,
    pub modes: Vec<DisplayMode>,
}

#[derive(Serialize)]
pub struct Hello<'a> {
    pub version: u32,
    pub displays: &'a [DisplayInfo],
    /// The loss byte of an acknowledgement is understood.
    #[serde(rename = "lossReports")]
    pub loss_reports: bool,
}

#[derive(Serialize)]
pub struct DisplaysChanged<'a> {
    pub displays: &'a [DisplayInfo],
}

#[derive(Serialize)]
pub struct Unavailable<'a> {
    pub reason: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub displays: Option<&'a [DisplayInfo]>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StreamConfig {
    pub display: String,
    pub width: u32,
    pub height: u32,
    pub codec: String,
    /// False when the host may not inject input: the viewer has to stay view only.
    pub input: bool,
    /// The display that was asked for is gone and the main one is shown instead.
    pub fell_back: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
pub struct Stats {
    pub bitrate: u32,
    pub fps: u32,
    pub scale: f64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
pub struct Size {
    pub width: i32,
    pub height: i32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Codec {
    H264,
    Hevc,
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Configure {
    /// None asks for the main display.
    pub display: Option<String>,
    /// The viewer's drawing area in device pixels.
    pub viewport: Size,
    /// `fit`, `native`, or a fraction of the display's pixels such as `0.5`.
    pub scale: String,
    /// A display mode to switch the host to while this session lasts.
    pub mode: Option<Size>,
    pub view_only: bool,
    /// What the viewer can decode, best first. A viewer that does not say takes H.264.
    pub codecs: Option<Vec<String>>,
}

impl Configure {
    pub fn scale_factor(&self) -> f64 {
        self.scale.parse::<f64>().ok().filter(|factor| factor.is_finite()).map_or(1., |factor| factor.clamp(0.1, 1.))
    }

    /// The codecs to try, in order. H.264 is always the last resort.
    pub fn codecs(&self) -> Vec<Codec> {
        let mut known: Vec<Codec> = self
            .codecs
            .iter()
            .flatten()
            .filter_map(|name| match name.as_str() {
                "h264" => Some(Codec::H264),
                "hevc" => Some(Codec::Hevc),
                _ => None,
            })
            .collect();
        if !known.contains(&Codec::H264) {
            known.push(Codec::H264);
        }
        known
    }
}

/// Which mode a session holds a display at, and when it may change that again.
#[derive(Default)]
pub struct ModeRequests {
    last_change: Option<f64>,
    active: Option<(String, Size)>,
    /// A change was asked for too soon and has to be asked for again.
    pub deferred: bool,
}

impl ModeRequests {
    /// Releases are immediate. A burst of changes settles on the most recent request.
    pub fn update(
        &mut self,
        request: &Configure,
        display: &str,
        fell_back: bool,
        now: f64,
        mut apply: impl FnMut(Option<Size>) -> bool,
    ) -> bool {
        self.deferred = false;
        let held = !request.view_only && !fell_back && request.display.as_deref() != Some(ALL_DISPLAYS);
        let Some(mode) = request.mode.filter(|_| held) else {
            return self.active.take().is_some() && apply(None);
        };
        if self.active.as_ref().is_some_and(|(on, active)| on == display && *active == mode) {
            return false;
        }
        if self.last_change.is_some_and(|last| now - last < 1.) {
            self.deferred = true;
            return self.active.take_if(|(on, _)| on != display).is_some() && apply(None);
        }
        self.last_change = Some(now);
        self.active = Some((display.to_owned(), mode));
        apply(Some(mode))
    }
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InputEvent {
    /// `p` pointer, `w` wheel, `k` key, `t` text, `c` clipboard.
    pub t: String,
    pub n: Option<u32>,
    /// Pointer position as a fraction of the streamed picture, 0 to 1.
    pub x: Option<f64>,
    pub y: Option<f64>,
    /// Buttons held: 1 primary, 2 secondary, 4 middle.
    pub b: Option<u32>,
    pub dx: Option<f64>,
    pub dy: Option<f64>,
    /// A DOM `KeyboardEvent.code`.
    pub code: Option<String>,
    pub down: Option<bool>,
    /// Return the text newly copied by this keystroke.
    pub copy_selection: Option<bool>,
    pub text: Option<String>,
}

impl InputEvent {
    pub fn bounded_text(&self) -> Option<&str> {
        self.text.as_deref().filter(|text| text.len() <= MAX_TEXT)
    }

    /// The same for typing, where each kind of line ending is one Enter.
    pub fn typed_text(&self) -> Option<String> {
        Some(self.bounded_text()?.replace("\r\n", "\n").replace('\r', "\n"))
    }
}

/// A DOM wheel delta that a broken viewer cannot turn into a jump.
pub fn wheel_delta(value: Option<f64>) -> f64 {
    value.filter(|value| value.is_finite()).map_or(0., |value| value.clamp(-10_000., 10_000.))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn input_has_limits() {
        assert_eq!(wheel_delta(Some(1e10)), 10_000.);
        assert_eq!(wheel_delta(Some(-1e10)), -10_000.);
        assert_eq!(wheel_delta(Some(f64::NAN)), 0.);
        assert_eq!(wheel_delta(Some(f64::INFINITY)), 0.);
        let mut event = InputEvent { text: Some("é".repeat(32_768)), ..InputEvent::default() };
        assert_eq!(event.bounded_text(), event.text.as_deref());
        event.text.as_mut().unwrap().push('!');
        assert_eq!(event.bounded_text(), None);
        event.text = Some("a\r\nb\rc\n".to_owned());
        assert_eq!(event.typed_text().as_deref(), Some("a\nb\nc\n"));
    }

    fn configure() -> Configure {
        serde_json::from_str(
            r#"{"display":"A","viewport":{"width":800,"height":600},"scale":"nan","mode":{"width":1280,"height":800},"viewOnly":true}"#,
        )
        .unwrap()
    }

    #[test]
    fn a_viewer_that_names_no_codec_gets_h264() {
        let mut request = configure();
        assert_eq!(request.scale_factor(), 1.);
        assert_eq!(request.codecs(), [Codec::H264]);
        request.codecs = Some(["av1", "hevc"].map(String::from).to_vec());
        assert_eq!(request.codecs(), [Codec::Hevc, Codec::H264]);
        let nothing = r#"{"viewport":{"width":1,"height":1},"scale":"fit","viewOnly":true,"codecs":null}"#;
        assert_eq!(serde_json::from_str::<Configure>(nothing).unwrap().codecs(), [Codec::H264]);
    }

    #[test]
    fn mode_changes_coalesce_and_view_only_releases_at_once() {
        let mut request = configure();
        let mut modes = ModeRequests::default();
        let mut widths = Vec::new();
        let mut update = |modes: &mut ModeRequests, request: &Configure, now, fell_back| {
            modes.update(request, "A", fell_back, now, |mode| {
                widths.push(mode.map(|mode| mode.width));
                true
            });
        };
        update(&mut modes, &request, 0., false);
        request.view_only = false;
        update(&mut modes, &request, 0., true);
        update(&mut modes, &request, 0., false);
        request.mode = Some(Size { width: 1440, height: 800 });
        update(&mut modes, &request, 0.2, false);
        request.mode = Some(Size { width: 1600, height: 800 });
        update(&mut modes, &request, 0.4, false);
        assert!(modes.deferred);
        update(&mut modes, &request, 1., false);
        request.view_only = true;
        update(&mut modes, &request, 1.1, false);
        update(&mut modes, &request, 3., false);
        assert_eq!(widths, [Some(1280), Some(1600), None]);
    }

    #[test]
    fn frames_survive_arbitrary_splits() {
        let header =
            VideoHeader { key: true, refine: false, sequence: 7, capture_micros: 1_234_567, input_sequence: 3 };
        let video = [&header.encoded()[..], &[0, 0, 0, 1, 0x65]].concat();
        let stats = encode_json(kind::STATS, &Stats { bitrate: 1, fps: 2, scale: 1. });
        let stream = [encode(kind::VIDEO, &video), stats].concat();
        for size in [1, 3, 5, stream.len()] {
            let mut parser = FrameParser::default();
            let frames: Vec<Frame> = stream.chunks(size).flat_map(|part| parser.push(part).unwrap()).collect();
            assert_eq!(frames.iter().map(|frame| frame.kind).collect::<Vec<_>>(), [kind::VIDEO, kind::STATS]);
            assert_eq!(frames[0].payload, video);
        }
    }

    #[test]
    fn a_length_outside_the_limits_is_refused() {
        assert_eq!(FrameParser::default().push(&[0, 0, 0, 0, 1]), Err(BadLength(0)));
        assert!(FrameParser::default().push(&[0xff; 4]).is_err());
    }

    #[test]
    fn an_ack_has_a_sequence_and_a_queue() {
        assert_eq!(Ack::parse(&[0, 0, 1, 2, 9]), Some(Ack { sequence: 258, decode_queue: 9, loss: None }));
        assert_eq!(Ack::parse(&[0, 0, 1, 2, 9, 12]).and_then(|ack| ack.loss), Some(0.12));
        assert_eq!(Ack::parse(&[1, 2]), None);
    }
}
