//! The thread that turns pictures into video, so that the session goes on hearing the viewer while the
//! GPU and the encoder are at it.

use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    rc::Rc,
    sync::{
        Arc,
        mpsc::{Receiver, Sender},
    },
};

use wayland_client::protocol::wl_buffer::WlBuffer;

use super::{
    Event,
    encode::{self, Encoder, Rate, Room, Sets},
    gpu::{Frame, Gpu, Picture, Place},
    wl::{Constraints, Wayland},
};
use crate::protocol::Codec;

/// One is being drawn into while another is encoded and a third waits for that.
pub const PICTURES: usize = 3;

pub enum Job {
    /// Begins another stream. All pictures of the last one are gone.
    Build {
        build: u32,
        size: (u32, u32),
        codec: Codec,
        rate: Rate,
    },
    /// Makes the pictures that a capture is drawn into.
    Attach {
        part: u32,
        constraints: Constraints,
    },
    Rate(Rate),
    Encode(Order),
}

/// A frame to encode. Without new pictures it is the last one again.
pub struct Order {
    pub build: u32,
    pub about: About,
    pub drawn: Vec<Drawn>,
}

#[derive(Clone, Copy)]
pub struct About {
    pub sequence: u32,
    pub key: bool,
    pub refine: bool,
    pub micros: u64,
    pub input_sequence: u32,
    /// The finest quantizer for it.
    pub finest: u32,
    /// How many of its pixels are new.
    pub changed: u32,
}

pub struct Drawn {
    pub part: u32,
    pub slot: usize,
    pub transform: u32,
    pub place: Place,
}

pub struct Encoded {
    pub build: u32,
    pub about: About,
    pub drawn: Vec<Drawn>,
    pub frame: Result<Coded, Trouble>,
}

pub enum Trouble {
    /// A GPU did not do its part. It may never answer again.
    Gpu(String),
    /// The next picture gets another encoder.
    Encoder(String),
}

pub struct Coded {
    /// Empty if the encoder dropped it.
    pub bytes: Vec<u8>,
    pub is_key: bool,
    /// What the stream is called, with every key frame that a decoder can begin with.
    pub codec: Option<String>,
}

impl Coded {
    /// Whether a viewer can show it. `has_begun` is that it has had a key frame of this stream.
    pub fn is_shown(&self, has_begun: bool) -> bool {
        if self.is_key { self.codec.is_some() } else { has_begun }
    }
}

struct Part {
    device: u64,
    pictures: Vec<Picture>,
    buffers: Vec<WlBuffer>,
}

struct Worker {
    wayland: Arc<Wayland>,
    size: (u32, u32),
    codec: Codec,
    rate: Rate,
    encoder: Option<(Box<dyn Encoder>, Sets)>,
    parts: HashMap<u32, Part>,
    /// The whole picture as each GPU has made it, which is only right where its own displays are.
    frames: BTreeMap<u64, Frame>,
    places: BTreeMap<u32, (u64, Place)>,
    /// Opening one takes longer than a frame, so they stay.
    gpus: HashMap<u64, Rc<Gpu>>,
}

pub fn run(wayland: Arc<Wayland>, jobs: Receiver<Job>, events: Sender<Event>) {
    let mut worker = Worker {
        wayland,
        size: (0, 0),
        codec: Codec::H264,
        rate: Rate { bitrate: 0, fps: 0 },
        encoder: None,
        parts: HashMap::new(),
        frames: BTreeMap::new(),
        places: BTreeMap::new(),
        gpus: HashMap::new(),
    };
    let mut waiting = VecDeque::new();
    loop {
        if waiting.is_empty() {
            let Ok(job) = jobs.recv() else { return };
            waiting.push_back(job);
        }
        waiting.extend(jobs.try_iter());
        // Nobody waits for what comes before the newest stream.
        if let Some(newest) = waiting.iter().rposition(|job| matches!(job, Job::Build { .. })) {
            waiting.drain(..newest);
        }
        let Some(job) = waiting.pop_front() else { continue };
        let event = match job {
            Job::Build { build, size, codec, rate } => Event::Built(build, worker.build(size, codec, rate)),
            Job::Attach { part, constraints } => Event::Attached(part, worker.attach(part, &constraints)),
            Job::Rate(rate) => {
                worker.rate = rate;
                // One that cannot change its rate goes on with the last.
                worker.encoder.as_mut().map(|(encoder, _)| encoder.set_rate(rate));
                continue;
            }
            Job::Encode(Order { build, about, drawn }) => {
                let frame = worker.encode(about, &drawn);
                Event::Encoded(Encoded { build, about, drawn, frame })
            }
        };
        if events.send(event).is_err() {
            return;
        }
    }
}

impl Worker {
    fn build(&mut self, size: (u32, u32), codec: Codec, rate: Rate) -> Result<(), String> {
        for part in self.parts.drain().map(|(_, part)| part) {
            part.buffers.iter().for_each(WlBuffer::destroy);
        }
        self.places.clear();
        self.frames.clear();
        // Some can only have so many at once.
        self.encoder = None;
        (self.size, self.codec, self.rate) = (size, codec, rate);
        self.open()
    }

    fn open(&mut self) -> Result<(), String> {
        self.encoder = Some((encode::open(self.codec, self.size, self.rate)?, Sets::default()));
        Ok(())
    }

    fn attach(&mut self, number: u32, constraints: &Constraints) -> Result<Vec<WlBuffer>, String> {
        let failed = |error| format!("gpu: {error}");
        let device = constraints.device;
        let gpu = match self.gpus.get(&device) {
            Some(gpu) => gpu.clone(),
            None => {
                let gpu = Rc::new(Gpu::open(device).map_err(failed)?);
                self.gpus.insert(device, gpu.clone());
                gpu
            }
        };
        let pictures: Vec<_> =
            (0..PICTURES).map(|_| gpu.picture(constraints)).collect::<Result<_, _>>().map_err(failed)?;
        if !self.frames.contains_key(&device) {
            self.frames.insert(device, gpu.frame(self.size.0, self.size.1).map_err(failed)?);
        }
        let buffer = |picture: &Picture| {
            self.wayland.buffer(&picture.shared, &picture.planes, picture.size, picture.format, picture.modifier)
        };
        let buffers: Vec<_> = pictures.iter().map(buffer).collect();
        self.parts.insert(number, Part { device, pictures, buffers: buffers.clone() });
        Ok(buffers)
    }

    fn encode(&mut self, about: About, drawn: &[Drawn]) -> Result<Coded, Trouble> {
        self.convert(drawn).map_err(Trouble::Gpu)?;
        let coded = self.code(about);
        if coded.is_err() {
            self.encoder = None;
        }
        coded.map_err(Trouble::Encoder)
    }

    fn convert(&mut self, drawn: &[Drawn]) -> Result<(), String> {
        for one in drawn {
            let part = self.parts.get(&one.part).ok_or("no such part")?;
            let frame = self.frames.get_mut(&part.device).ok_or("no such frame")?;
            let picture = part.pictures.get(one.slot).ok_or("no such picture")?;
            frame.convert(picture, one.transform, one.place).map_err(|error| format!("gpu: {error}"))?;
            self.places.insert(one.part, (part.device, one.place));
        }
        Ok(())
    }

    fn code(&mut self, about: About) -> Result<Coded, String> {
        if self.encoder.is_none() {
            self.open()?;
        }
        let (encoder, sets) = self.encoder.as_mut().ok_or("no encoder")?;
        let codec = self.codec;
        let (size, frames, places) = (self.size, &self.frames, &self.places);
        encoder.coarsen(about.finest)?;
        let packet = encoder.encode(&mut |room| fill(room, size, frames, places), about.key)?;
        let is_key = packet.is_key && !packet.bytes.is_empty();
        let bytes = if is_key { sets.complete(codec, encode::finish(codec, packet.bytes)) } else { packet.bytes };
        let codec = if is_key && sets.is_whole(codec) { encode::codec_string(codec, &bytes) } else { None };
        Ok(Coded { bytes, is_key, codec })
    }
}

/// Copies what each GPU has made to where the encoder wants it.
fn fill(room: Room, (width, height): (u32, u32), frames: &BTreeMap<u64, Frame>, places: &BTreeMap<u32, (u64, Place)>) {
    let whole = Place { x: 0, y: 0, width, height };
    let (bright, colour) = room.bytes.split_at_mut(room.colour);
    let mut copy = |frame: &Frame, place: Place| {
        let left = (place.x.min(width)) as usize;
        let count = (place.width.min(width - left as u32)) as usize;
        let bottom = (place.y + place.height).min(height) as usize;
        let from = frame.bytes();
        let rows = |to: &mut [u8], from: &[u8], rows: std::ops::Range<usize>| {
            for row in rows {
                let source = &from[row * frame.stride + left..][..count];
                to[row * room.stride + left..][..count].copy_from_slice(source);
            }
        };
        rows(bright, from, place.y as usize..bottom);
        rows(colour, &from[frame.colour..], place.y as usize / 2..bottom / 2);
    };
    // The first one also has the black around the displays, so only those of other GPUs come on top.
    let Some((first, frame)) = frames.first_key_value() else { return };
    copy(frame, whole);
    for (device, place) in places.values().filter(|(device, _)| device != first) {
        copy(&frames[device], *place);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_key_frame_that_lacks_its_sets_is_never_shown() {
        let coded = |is_key, codec: Option<&str>| Coded { bytes: vec![1], is_key, codec: codec.map(str::to_owned) };
        assert!(coded(true, Some("avc1.4D0034")).is_shown(false));
        assert!(!coded(true, None).is_shown(false) && !coded(true, None).is_shown(true));
        assert!(coded(false, None).is_shown(true) && !coded(false, None).is_shown(false));
    }
}
