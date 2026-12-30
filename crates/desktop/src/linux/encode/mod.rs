//! Video encoders of the hardware. Each takes NV12 from the processor and gives one frame for each it
//! gets, at once: no frame waits for a later one, and only the first is a key frame unless one is asked for.

#[cfg(target_arch = "x86_64")]
mod nvenc;
#[cfg(target_arch = "x86_64")]
mod nvenc_sys;
mod sets;
mod v4l2;

use crate::protocol::Codec;

/// The largest picture of a codec, which the macOS helper has as well.
pub fn largest(codec: Codec) -> (f64, f64) {
    match codec {
        Codec::H264 => (4096., 2304.),
        Codec::Hevc => (8192., 4320.),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rate {
    pub bitrate: u32,
    pub fps: u32,
}

/// Where the encoder wants the next picture: rows of brightness, and from `colour` on those of colour.
pub struct Room<'a> {
    pub bytes: &'a mut [u8],
    pub stride: usize,
    pub colour: usize,
}

pub struct Packet {
    /// Annex B, with the parameter sets in front of every key frame. Empty if the encoder dropped the picture.
    pub bytes: Vec<u8>,
    pub is_key: bool,
}

pub trait Encoder {
    /// After an error it can still have the picture, so it is not used again.
    fn encode(&mut self, fill: &mut dyn FnMut(Room), key: bool) -> Result<Packet, String>;
    fn set_rate(&mut self, rate: Rate) -> Result<(), String>;
    /// The next frames are not encoded finer than this quantizer.
    fn coarsen(&mut self, finest: u32) -> Result<(), String>;
}

/// An encoder for this codec, of whichever hardware has one.
pub fn open(codec: Codec, size: (u32, u32), rate: Rate) -> Result<Box<dyn Encoder>, String> {
    #[cfg(target_arch = "x86_64")]
    let nvidia = match nvenc::Nvenc::open(codec, size, rate) {
        Ok(encoder) => return Ok(Box::new(encoder)),
        Err(failure) => failure + "; ",
    };
    #[cfg(not(target_arch = "x86_64"))]
    let nvidia = "";
    match v4l2::V4l2::open(codec, size, rate) {
        Ok(encoder) => Ok(Box::new(encoder)),
        Err(failure) => Err(format!("{nvidia}{failure}")),
    }
}

pub use sets::{Sets, codec_string, finish};
