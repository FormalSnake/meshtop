//! NVIDIA's encoder, through the two libraries that come with its driver.

use std::{
    ffi::{CStr, c_int, c_void},
    mem::zeroed,
    ptr::null_mut,
    slice,
};

use libloading::{Library, Symbol};

use super::{Encoder, Packet, Rate, Room, nvenc_sys as nv};
use crate::protocol::Codec;

pub struct Nvenc {
    functions: nv::Functions,
    encoder: *mut c_void,
    /// The encoder works in it.
    _context: Context,
    input: *mut c_void,
    output: *mut c_void,
    initialize: nv::Initialize,
    /// `initialize` points to it.
    config: Box<nv::Config>,
    size: (u32, u32),
    count: u32,
    _library: Library,
}

struct Context {
    handle: *mut c_void,
    cuda: Library,
}

impl Context {
    fn new() -> Result<Self, String> {
        let failed = |what: &str| format!("cuda: {what}");
        // SAFETY: these are the signatures of `cuda.h`, and what they write to is here.
        unsafe {
            let cuda = Library::new("libcuda.so.1").map_err(|_| failed("no library"))?;
            let mut handle = null_mut();
            {
                let old = |_| failed("too old");
                let init: Symbol<unsafe extern "C" fn(u32) -> c_int> = cuda.get(b"cuInit\0").map_err(old)?;
                let device: Symbol<unsafe extern "C" fn(*mut c_int, c_int) -> c_int> =
                    cuda.get(b"cuDeviceGet\0").map_err(old)?;
                let create: Symbol<unsafe extern "C" fn(*mut *mut c_void, u32, c_int) -> c_int> =
                    cuda.get(b"cuCtxCreate_v2\0").map_err(old)?;
                let mut first = 0;
                if init(0) != 0 || device(&mut first, 0) != 0 {
                    return Err(failed("no device"));
                }
                // The thread sleeps while it waits for the GPU.
                const BLOCKING: u32 = 4;
                if create(&mut handle, BLOCKING, first) != 0 {
                    return Err(failed("no context"));
                }
            }
            Ok(Self { handle, cuda })
        }
    }
}

impl Drop for Context {
    fn drop(&mut self) {
        // SAFETY: the encoder that used it is gone, since `Nvenc` ends it first.
        unsafe {
            if let Ok(destroy) = self.cuda.get::<unsafe extern "C" fn(*mut c_void) -> c_int>(b"cuCtxDestroy_v2\0") {
                destroy(self.handle);
            }
        }
    }
}

macro_rules! call {
    ($self:ident.$name:ident($($argument:expr),*)) => {{
        let status = $self.functions.$name.map_or(-1, |function| function($self.encoder, $($argument),*));
        if status == 0 { Ok(()) } else { Err($self.failure(stringify!($name), status)) }
    }};
}

impl Nvenc {
    pub fn open(codec: Codec, size: (u32, u32), rate: Rate) -> Result<Self, String> {
        let context = Context::new()?;
        // SAFETY: a zero is a valid value of each struct, as NVENC's documentation asks for them. What is
        // passed lives until the call returns, and `config` for as long as the encoder.
        unsafe {
            let library = Library::new("libnvidia-encode.so.1").map_err(|_| "nvenc: no library")?;
            let mut functions: nv::Functions = zeroed();
            functions.version = nv::FUNCTIONS_VERSION;
            let status = library
                .get::<unsafe extern "C" fn(*mut nv::Functions) -> c_int>(b"NvEncodeAPICreateInstance\0")
                .map_err(|_| "nvenc: no entry")?(&mut functions);
            if status != 0 {
                return Err(format!("nvenc: the driver is too old ({status})"));
            }
            let mut session: nv::Session = zeroed();
            session.version = nv::SESSION_VERSION;
            session.kind = nv::DEVICE_CUDA;
            session.device = context.handle;
            session.api = nv::API;
            let mut encoder = null_mut();
            let status = functions.open.map_or(-1, |open| open(&mut session, &mut encoder));
            let mut this = Self {
                functions,
                encoder,
                _context: context,
                input: null_mut(),
                output: null_mut(),
                initialize: zeroed(),
                config: Box::new(zeroed()),
                size,
                count: 0,
                _library: library,
            };
            if status != 0 {
                return Err(this.failure("open", status));
            }
            this.begin(codec, rate)?;
            Ok(this)
        }
    }

    unsafe fn begin(&mut self, codec: Codec, rate: Rate) -> Result<(), String> {
        // SAFETY: as in `open`.
        unsafe {
            let kind = if codec == Codec::H264 { nv::H264 } else { nv::HEVC };
            let mut preset: Box<nv::Preset> = Box::new(zeroed());
            preset.version = nv::PRESET_VERSION;
            preset.config.version = nv::CONFIG_VERSION;
            call!(self.preset(kind, nv::PRESET_P4, nv::ULTRA_LOW_LATENCY, &mut *preset))?;
            *self.config = preset.config;
            self.config.version = nv::CONFIG_VERSION;
            self.config.group = nv::ENDLESS;
            self.config.interval = 1;
            self.config.rate.mode = nv::CONSTANT_BITRATE;
            self.config.rate.passes = nv::TWO_PASS_QUARTER;
            let vui = if codec == Codec::H264 {
                self.config.profile = nv::H264_HIGH;
                let h264 = &mut self.config.codec.h264;
                h264.flags |= nv::H264_REPEAT_SETS;
                h264.idr_period = nv::ENDLESS;
                &mut h264.vui
            } else {
                self.config.profile = nv::HEVC_MAIN;
                let hevc = &mut self.config.codec.hevc;
                hevc.flags |= nv::HEVC_REPEAT_SETS;
                hevc.idr_period = nv::ENDLESS;
                &mut hevc.vui
            };
            (vui.has_signal_type, vui.video_format, vui.full_range) = (1, 5, 0);
            // BT.709 is 1 in all three.
            (vui.has_colours, vui.primaries, vui.transfer, vui.matrix) = (1, 1, 1, 1);
            vui.has_restrictions = 1;
            let (width, height) = self.size;
            self.initialize.version = nv::INITIALIZE_VERSION;
            self.initialize.codec = kind;
            self.initialize.preset = nv::PRESET_P4;
            self.initialize.tuning = nv::ULTRA_LOW_LATENCY;
            (self.initialize.width, self.initialize.height) = self.size;
            self.initialize.shape = [width, height];
            self.initialize.decides_types = 1;
            self.initialize.config = &mut *self.config;
            self.apply(rate);
            let mut initialize = self.initialize;
            call!(self.initialize(&mut initialize))?;
            let mut input: nv::Input = zeroed();
            input.version = nv::INPUT_VERSION;
            (input.width, input.height, input.format) = (width, height, nv::NV12);
            call!(self.create_input(&mut input))?;
            self.input = input.buffer;
            let mut output: nv::Bitstream = zeroed();
            output.version = nv::BITSTREAM_VERSION;
            call!(self.create_bitstream(&mut output))?;
            self.output = output.buffer;
            Ok(())
        }
    }

    fn apply(&mut self, rate: Rate) {
        let fps = rate.fps.max(1);
        (self.initialize.fps, self.initialize.per_seconds) = (fps, 1);
        let control = &mut self.config.rate;
        (control.average, control.most) = (rate.bitrate, rate.bitrate);
        // A frame may be as large as four usual ones, which a change of the whole picture needs. More
        // would hold up the frames behind it for longer than a viewer does not notice.
        control.buffer = rate.bitrate / fps * 4;
        control.buffer_begins = control.buffer;
    }

    fn change(&mut self) -> Result<(), String> {
        // SAFETY: as in `open`.
        unsafe {
            let mut next: nv::Reconfigure = zeroed();
            next.version = nv::RECONFIGURE_VERSION;
            next.initialize = self.initialize;
            call!(self.reconfigure(&mut next))
        }
    }

    fn failure(&self, what: &str, status: c_int) -> String {
        // SAFETY: the text belongs to the encoder and is copied at once.
        let more = unsafe {
            let text = self.functions.last_error.filter(|_| !self.encoder.is_null()).map(|ask| ask(self.encoder));
            text.filter(|text| !text.is_null()).map(|text| CStr::from_ptr(text).to_string_lossy().into_owned())
        };
        format!("nvenc: {what} gave {status} {}", more.unwrap_or_default())
    }
}

impl Encoder for Nvenc {
    fn encode(&mut self, fill: &mut dyn FnMut(Room), key: bool) -> Result<Packet, String> {
        // SAFETY: as in `open`. Both buffers belong to this encoder, and each is only read or written
        // between its lock and its unlock.
        unsafe {
            let mut lock: nv::LockInput = zeroed();
            lock.version = nv::LOCK_INPUT_VERSION;
            lock.buffer = self.input;
            call!(self.lock_input(&mut lock))?;
            let (stride, colour) = (lock.pitch as usize, lock.pitch as usize * self.size.1 as usize);
            let bytes = slice::from_raw_parts_mut(lock.at.cast::<u8>(), colour + colour / 2);
            fill(Room { bytes, stride, colour });
            call!(self.unlock_input(self.input))?;

            let mut picture: nv::Picture = zeroed();
            picture.version = nv::PICTURE_VERSION;
            (picture.width, picture.height, picture.pitch) = (self.size.0, self.size.1, lock.pitch);
            picture.flags = if key { nv::FORCE_IDR | nv::OUTPUT_SETS } else { 0 };
            (picture.index, picture.time) = (self.count, self.count.into());
            self.count = self.count.wrapping_add(1);
            (picture.input, picture.output) = (self.input, self.output);
            (picture.format, picture.fields) = (nv::NV12, nv::WHOLE_FRAME);
            call!(self.encode(&mut picture))?;

            let mut lock: nv::LockBitstream = zeroed();
            lock.version = nv::LOCK_BITSTREAM_VERSION;
            lock.buffer = self.output;
            call!(self.lock_bitstream(&mut lock))?;
            let bytes = slice::from_raw_parts(lock.at.cast::<u8>(), lock.size as usize).to_vec();
            call!(self.unlock_bitstream(self.output))?;
            Ok(Packet { bytes, is_key: lock.kind == nv::TYPE_IDR })
        }
    }

    fn set_rate(&mut self, rate: Rate) -> Result<(), String> {
        self.apply(rate);
        self.change()
    }

    fn coarsen(&mut self, finest: u32) -> Result<(), String> {
        let control = &mut self.config.rate;
        if control.finest == [finest; 3] {
            return Ok(());
        }
        control.flags |= nv::HAS_FINEST;
        control.finest = [finest; 3];
        self.change()
    }
}

impl Drop for Nvenc {
    fn drop(&mut self) {
        if self.encoder.is_null() {
            return;
        }
        let functions = &self.functions;
        // SAFETY: nothing of it is locked or being encoded, and the context goes after it.
        unsafe {
            if let Some(destroy) = functions.destroy_input.filter(|_| !self.input.is_null()) {
                destroy(self.encoder, self.input);
            }
            if let Some(destroy) = functions.destroy_bitstream.filter(|_| !self.output.is_null()) {
                destroy(self.encoder, self.output);
            }
            if let Some(destroy) = functions.destroy {
                destroy(self.encoder);
            }
        }
    }
}
