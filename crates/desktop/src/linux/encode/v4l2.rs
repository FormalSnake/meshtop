//! An encoder that the kernel offers as a video device (V4L2, "memory to memory"), such as the one in
//! Apple's processors.

use std::{
    fs::{self, File, OpenOptions},
    io,
    mem::{size_of, zeroed},
    os::{fd::AsRawFd, unix::fs::OpenOptionsExt},
    path::PathBuf,
    ptr::{NonNull, null_mut},
    slice,
};

use super::{Encoder, Packet, Rate, Room};
use crate::protocol::Codec;

/// Pictures go into this queue, and what they are encoded to comes out of the other.
const PICTURES: u32 = 10;
const CODED: u32 = 9;
const MMAP: u32 = 1;
const NV12: u32 = u32::from_le_bytes(*b"NV12");
const IS_KEY: u32 = 8;
const IS_BROKEN: u32 = 0x40;
const MEMORY_TO_MEMORY: u32 = 0x4000;
/// What the encoder is told, whatever the rate is: it cannot change that later, so `set_rate` gives it
/// as many bits as make each frame as large as it should be.
const FPS: u32 = 60;
const PATIENCE: i32 = 2_000;

mod control {
    const CODEC: u32 = 0x0099_0900;
    pub const B_FRAMES: u32 = CODEC + 202;
    pub const GROUP: u32 = CODEC + 203;
    pub const BITRATE: u32 = CODEC + 207;
    pub const SETS_WITH_FRAME: u32 = CODEC + 216;
    pub const FORCE_KEY: u32 = CODEC + 229;
    pub const H264_FINEST: u32 = CODEC + 353;
    pub const HEVC_FINEST: u32 = CODEC + 600;
}

#[repr(C)]
struct Capability {
    names: [u8; 80],
    version: u32,
    all: u32,
    device: u32,
    reserved: [u32; 3],
}

#[repr(C)]
struct Described {
    index: u32,
    queue: u32,
    flags: u32,
    description: [u8; 32],
    format: u32,
    reserved: [u32; 4],
}

#[repr(C, packed)]
struct PlaneFormat {
    size: u32,
    stride: u32,
    reserved: [u16; 6],
}

#[repr(C)]
struct Format {
    queue: u32,
    padding: u32,
    width: u32,
    height: u32,
    format: u32,
    field: u32,
    colours: u32,
    planes: [PlaneFormat; 8],
    count: u8,
    flags: u8,
    matrix: u8,
    range: u8,
    transfer: u8,
    reserved: [u8; 7],
    rest: [u64; 1],
}

#[repr(C)]
struct Rectangle {
    queue: u32,
    target: u32,
    flags: u32,
    left: i32,
    top: i32,
    width: u32,
    height: u32,
    reserved: [u32; 9],
}

#[repr(C)]
struct Timing {
    queue: u32,
    capability: u32,
    mode: u32,
    numerator: u32,
    denominator: u32,
    rest: [u32; 46],
}

#[repr(C)]
struct Request {
    count: u32,
    queue: u32,
    memory: u32,
    capabilities: u32,
    flags: u32,
}

#[repr(C)]
struct Plane {
    used: u32,
    length: u32,
    offset: u64,
    data: u32,
    reserved: [u32; 11],
}

#[repr(C)]
struct Buffer {
    index: u32,
    queue: u32,
    used: u32,
    flags: u32,
    field: u32,
    padding: u32,
    time: [i64; 2],
    code: [u32; 4],
    sequence: u32,
    memory: u32,
    planes: *mut Plane,
    length: u32,
    reserved: [u32; 2],
    end: u32,
}

#[repr(C)]
struct Control {
    id: u32,
    value: i32,
}

const _: () = {
    assert!(size_of::<Capability>() == 104 && size_of::<Described>() == 64);
    assert!(size_of::<Format>() == 208 && size_of::<Rectangle>() == 64 && size_of::<Timing>() == 204);
    assert!(size_of::<Request>() == 20 && size_of::<Plane>() == 64 && size_of::<Buffer>() == 88);
};

/// The number of an ioctl of V4L2: 1 writes to the kernel, 2 reads from it, 3 does both.
const fn number(direction: u64, of: u64, size: usize) -> u64 {
    direction << 30 | (size as u64) << 16 | (b'V' as u64) << 8 | of
}

pub struct V4l2 {
    file: File,
    picture: Mapping,
    coded: Vec<Mapping>,
    stride: usize,
    height: usize,
    count: i64,
    codec: Codec,
    finest: u32,
}

struct Mapping {
    at: NonNull<u8>,
    length: usize,
}

// SAFETY: it is memory of the device that nobody else has the address of.
unsafe impl Send for Mapping {}

impl Drop for Mapping {
    fn drop(&mut self) {
        // SAFETY: it was mapped with this length, and nobody has a reference into it.
        unsafe { libc::munmap(self.at.as_ptr().cast(), self.length) };
    }
}

fn tell<T>(file: &File, direction: u64, of: u64, value: &mut T) -> io::Result<()> {
    loop {
        // SAFETY: the number has the size of `value` in it, so the kernel stays inside.
        let status =
            unsafe { libc::ioctl(file.as_raw_fd(), number(direction, of, size_of::<T>()) as _, &raw mut *value) };
        if status >= 0 {
            return Ok(());
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}

fn set(file: &File, id: u32, value: i32) -> io::Result<()> {
    tell(file, 3, 28, &mut Control { id, value })
}

/// The devices that encode to this format.
fn devices(format: u32) -> Vec<PathBuf> {
    let Ok(all) = fs::read_dir("/dev") else { return Vec::new() };
    let mut found: Vec<_> = all
        .flatten()
        .filter(|entry| entry.file_name().to_string_lossy().starts_with("video"))
        .map(|entry| entry.path())
        .filter(|path| {
            let Ok(file) = open(path) else { return false };
            // SAFETY: zeros are a valid value of both.
            let (mut about, mut one): (Capability, Described) = unsafe { (zeroed(), zeroed()) };
            if tell(&file, 2, 0, &mut about).is_err() || about.device & MEMORY_TO_MEMORY == 0 {
                return false;
            }
            one.queue = CODED;
            while tell(&file, 3, 2, &mut one).is_ok() {
                if one.format == format {
                    return true;
                }
                one.index += 1;
            }
            false
        })
        .collect();
    found.sort();
    found
}

fn open(path: &PathBuf) -> io::Result<File> {
    OpenOptions::new().read(true).write(true).custom_flags(libc::O_NONBLOCK).open(path)
}

impl V4l2 {
    pub fn open(codec: Codec, size: (u32, u32), rate: Rate) -> Result<Self, String> {
        let format = u32::from_le_bytes(if codec == Codec::H264 { *b"H264" } else { *b"HEVC" });
        let mut failure = "v4l2: no encoder".to_owned();
        for path in devices(format) {
            match Self::begin(&path, codec, format, size, rate) {
                Ok(encoder) => return Ok(encoder),
                Err(error) => failure = format!("v4l2: {} {error}", path.display()),
            }
        }
        Err(failure)
    }

    fn begin(path: &PathBuf, codec: Codec, format: u32, (width, height): (u32, u32), rate: Rate) -> io::Result<Self> {
        let file = open(path)?;
        // SAFETY: zeros are a valid value of it.
        let mut coded: Format = unsafe { zeroed() };
        (coded.queue, coded.width, coded.height, coded.format, coded.field, coded.count) =
            (CODED, width, height, format, 1, 1);
        // Room for a key frame of noise, which no codec makes smaller than the picture.
        coded.planes[0].size = width * height * 3 / 2;
        tell(&file, 3, 5, &mut coded)?;
        // SAFETY: as above.
        let mut picture: Format = unsafe { zeroed() };
        (picture.queue, picture.width, picture.height, picture.format, picture.field, picture.count) =
            (PICTURES, width, height, NV12, 1, 1);
        // BT.709 with limited range, in the numbers of V4L2.
        (picture.colours, picture.matrix, picture.range, picture.transfer) = (3, 2, 2, 1);
        tell(&file, 3, 5, &mut picture)?;
        if picture.format != NV12 || picture.width < width || picture.height < height {
            return Err(io::Error::other("does not take a picture of this size"));
        }
        // The device may ask for whole blocks. The picture is what is seen of them, if it can say so.
        // SAFETY: as above.
        let mut seen: Rectangle = unsafe { zeroed() };
        (seen.queue, seen.width, seen.height) = (PICTURES, width, height);
        let _ = tell(&file, 3, 95, &mut seen);
        // SAFETY: as above.
        let mut timing: Timing = unsafe { zeroed() };
        (timing.queue, timing.numerator, timing.denominator) = (PICTURES, 1, FPS);
        let _ = tell(&file, 3, 22, &mut timing);
        // One that has no frames out of order needs not know that there should be none.
        let _ = set(&file, control::B_FRAMES, 0);
        let _ = set(&file, control::GROUP, 65_535);
        let _ = set(&file, control::SETS_WITH_FRAME, 1);
        let this = Self {
            // It may make more than one. Only the first is ever used.
            picture: Self::buffers(&file, PICTURES, 1)?.into_iter().next().ok_or(io::ErrorKind::OutOfMemory)?,
            coded: Self::buffers(&file, CODED, 4)?,
            stride: { picture.planes[0].stride } as usize,
            height: picture.height as usize,
            count: 0,
            codec,
            finest: 0,
            file,
        };
        this.set_bitrate(rate)?;
        for index in 0..this.coded.len() {
            this.queue(CODED, index as u32, 0, 0)?;
        }
        tell(&this.file, 1, 18, &mut { CODED })?;
        tell(&this.file, 1, 18, &mut { PICTURES })?;
        Ok(this)
    }

    fn buffers(file: &File, queue: u32, count: u32) -> io::Result<Vec<Mapping>> {
        let mut request = Request { count, queue, memory: MMAP, capabilities: 0, flags: 0 };
        tell(file, 3, 8, &mut request)?;
        let map = |index| {
            let (mut buffer, mut plane) = Self::empty(queue, index);
            buffer.planes = &mut plane;
            tell(file, 3, 9, &mut buffer)?;
            let length = plane.length as usize;
            // SAFETY: the device gave this place and length for its buffer.
            let at = unsafe {
                let access = libc::PROT_READ | libc::PROT_WRITE;
                let offset = (plane.offset & u64::from(u32::MAX)) as libc::off_t;
                libc::mmap(null_mut(), length, access, libc::MAP_SHARED, file.as_raw_fd(), offset)
            };
            match NonNull::new(at.cast::<u8>()) {
                Some(at) if at.as_ptr().cast() != libc::MAP_FAILED => Ok(Mapping { at, length }),
                _ => Err(io::Error::last_os_error()),
            }
        };
        (0..request.count).map(map).collect()
    }

    fn empty(queue: u32, index: u32) -> (Buffer, Plane) {
        // SAFETY: zeros are a valid value of both.
        let (mut buffer, plane): (Buffer, Plane) = unsafe { (zeroed(), zeroed()) };
        (buffer.queue, buffer.index, buffer.memory, buffer.length, buffer.field) = (queue, index, MMAP, 1, 1);
        (buffer, plane)
    }

    fn queue(&self, queue: u32, index: u32, used: usize, time: i64) -> io::Result<()> {
        let (mut buffer, mut plane) = Self::empty(queue, index);
        plane.used = used as u32;
        buffer.time = [time, 0];
        buffer.planes = &mut plane;
        tell(&self.file, 3, 15, &mut buffer)
    }

    /// The next buffer the device is done with: its number, what is used of it, and its flags.
    fn take(&self, queue: u32) -> io::Result<(usize, usize, usize, u32)> {
        let waits = if queue == CODED { libc::POLLIN } else { libc::POLLOUT };
        loop {
            let (mut buffer, mut plane) = Self::empty(queue, 0);
            buffer.planes = &mut plane;
            match tell(&self.file, 3, 17, &mut buffer) {
                Ok(()) => return Ok((buffer.index as usize, plane.data as usize, plane.used as usize, buffer.flags)),
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                Err(error) => return Err(error),
            }
            let mut wait = libc::pollfd { fd: self.file.as_raw_fd(), events: waits, revents: 0 };
            // SAFETY: it is one descriptor.
            if unsafe { libc::poll(&mut wait, 1, PATIENCE) } == 0 {
                return Err(io::Error::from(io::ErrorKind::TimedOut));
            }
        }
    }

    fn set_bitrate(&self, rate: Rate) -> io::Result<()> {
        let bits = u64::from(rate.bitrate) * u64::from(FPS) / u64::from(rate.fps.max(1));
        set(&self.file, control::BITRATE, bits.clamp(100_000, 100_000_000) as i32)
    }

    fn turn(&mut self, fill: &mut dyn FnMut(Room), key: bool) -> io::Result<Packet> {
        let colour = self.stride * self.height;
        let used = (colour + colour / 2).min(self.picture.length);
        // SAFETY: the device is done with the picture before, so nobody else reads or writes it.
        let bytes = unsafe { slice::from_raw_parts_mut(self.picture.at.as_ptr(), used) };
        fill(Room { bytes, stride: self.stride, colour });
        if key {
            set(&self.file, control::FORCE_KEY, 1)?;
        }
        self.count += 1;
        self.queue(PICTURES, 0, used, self.count)?;
        let (index, from, used, flags) = self.take(CODED)?;
        let coded = &self.coded[index];
        // SAFETY: the device gave the buffer back, and what it says it used is inside.
        let bytes = unsafe { slice::from_raw_parts(coded.at.as_ptr(), used.min(coded.length)) };
        let bytes = bytes.get(from..).unwrap_or_default().to_vec();
        self.queue(CODED, index as u32, 0, 0)?;
        self.take(PICTURES)?;
        if flags & IS_BROKEN != 0 {
            return Err(io::Error::other("the encoder gave a broken picture"));
        }
        Ok(Packet { bytes, is_key: flags & IS_KEY != 0 })
    }
}

impl Encoder for V4l2 {
    fn encode(&mut self, fill: &mut dyn FnMut(Room), key: bool) -> Result<Packet, String> {
        self.turn(fill, key).map_err(|error| format!("v4l2: {error}"))
    }

    fn set_rate(&mut self, rate: Rate) -> Result<(), String> {
        self.set_bitrate(rate).map_err(|error| format!("v4l2: {error}"))
    }

    fn coarsen(&mut self, finest: u32) -> Result<(), String> {
        if finest != self.finest {
            self.finest = finest;
            let which = if self.codec == Codec::H264 { control::H264_FINEST } else { control::HEVC_FINEST };
            // One that cannot be told keeps to its bitrate alone.
            let _ = set(&self.file, which, finest as i32);
        }
        Ok(())
    }
}
