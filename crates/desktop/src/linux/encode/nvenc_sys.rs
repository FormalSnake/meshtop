//! The part of NVENC's interface that `nvenc` uses, version 13.1. Fields it has no use for are in
//! `rest`. The sizes and the version of each struct are those of `nvEncodeAPI.h`.

use std::ffi::{c_char, c_void};

pub const API: u32 = 13 | 1 << 24;

const fn version(of: u32) -> u32 {
    API | of << 16 | 7 << 28
}

const LATEST: u32 = 1 << 31;
pub const FUNCTIONS_VERSION: u32 = version(2);
pub const SESSION_VERSION: u32 = version(1);
pub const PRESET_VERSION: u32 = version(5) | LATEST;
pub const CONFIG_VERSION: u32 = version(9) | LATEST;
pub const INITIALIZE_VERSION: u32 = version(7) | LATEST;
pub const RECONFIGURE_VERSION: u32 = version(2) | LATEST;
pub const INPUT_VERSION: u32 = version(2);
pub const BITSTREAM_VERSION: u32 = version(1);
pub const LOCK_INPUT_VERSION: u32 = version(1);
pub const LOCK_BITSTREAM_VERSION: u32 = version(2) | LATEST;
pub const PICTURE_VERSION: u32 = version(7) | LATEST;

pub const DEVICE_CUDA: u32 = 1;
pub const NV12: u32 = 1;
pub const WHOLE_FRAME: u32 = 1;
pub const CONSTANT_BITRATE: u32 = 2;
pub const TWO_PASS_QUARTER: u32 = 1;
pub const ULTRA_LOW_LATENCY: u32 = 3;
pub const FORCE_IDR: u32 = 2;
pub const OUTPUT_SETS: u32 = 4;
pub const TYPE_IDR: u32 = 3;
pub const ENDLESS: u32 = u32::MAX;

pub const HAS_FINEST: u32 = 1;
pub const H264_REPEAT_SETS: u32 = 1 << 12;
pub const HEVC_REPEAT_SETS: u32 = 1 << 7;

#[repr(C)]
#[derive(Clone, Copy)]
pub struct Guid(u32, u16, u16, [u8; 8]);

pub const H264: Guid = Guid(0x6bc82762, 0x4e63, 0x4ca4, [0xaa, 0x85, 0x1e, 0x50, 0xf3, 0x21, 0xf6, 0xbf]);
pub const HEVC: Guid = Guid(0x790cdc88, 0x4522, 0x4d7b, [0x94, 0x25, 0xbd, 0xa9, 0x97, 0x5f, 0x76, 0x03]);
pub const H264_HIGH: Guid = Guid(0xe7cbc309, 0x4f7a, 0x4b89, [0xaf, 0x2a, 0xd5, 0x37, 0xc9, 0x2b, 0xe3, 0x10]);
pub const HEVC_MAIN: Guid = Guid(0xb514c39a, 0xb55b, 0x40fa, [0x87, 0x8f, 0xf1, 0x25, 0x3b, 0x4d, 0xfd, 0xec]);
pub const PRESET_P4: Guid = Guid(0x90a7b826, 0xdf06, 0x4862, [0xb9, 0xd2, 0xcd, 0x6d, 0x73, 0xa0, 0x86, 0x81]);

#[repr(C)]
#[derive(Clone, Copy)]
pub struct Vui {
    pub overscan: [u32; 2],
    pub has_signal_type: u32,
    pub video_format: u32,
    pub full_range: u32,
    pub has_colours: u32,
    pub primaries: u32,
    pub transfer: u32,
    pub matrix: u32,
    pub chroma_place: [u32; 3],
    pub has_restrictions: u32,
    pub rest: [u32; 15],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct H264Config {
    pub flags: u32,
    pub level: u32,
    pub idr_period: u32,
    pub unused: [u32; 12],
    pub references: u32,
    pub slices: [u32; 2],
    pub vui: Vui,
    pub rest: [u64; 201],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct HevcConfig {
    pub level: u32,
    pub tier: u32,
    pub units: [u32; 2],
    pub flags: u32,
    pub idr_period: u32,
    pub refresh: [u32; 2],
    pub references: u32,
    pub unused: [u32; 7],
    pub vui: Vui,
    pub rest: [u64; 173],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub union CodecConfig {
    pub h264: H264Config,
    pub hevc: HevcConfig,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct RateControl {
    pub version: u32,
    pub mode: u32,
    pub constant_qp: [u32; 3],
    pub average: u32,
    pub most: u32,
    pub buffer: u32,
    pub buffer_begins: u32,
    pub flags: u32,
    /// For frames of kind P, B and I.
    pub finest: [u32; 3],
    pub other_qps: [u32; 6],
    pub unused: [u32; 6],
    pub passes: u32,
    pub rest: [u32; 6],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct Config {
    pub version: u32,
    pub profile: Guid,
    pub group: u32,
    pub interval: i32,
    pub monochrome: u32,
    pub fields: u32,
    pub precision: u32,
    pub rate: RateControl,
    pub codec: CodecConfig,
    pub rest: [u64; 203],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct Initialize {
    pub version: u32,
    pub codec: Guid,
    pub preset: Guid,
    pub width: u32,
    pub height: u32,
    pub shape: [u32; 2],
    pub fps: u32,
    pub per_seconds: u32,
    pub is_async: u32,
    pub decides_types: u32,
    pub flags: u32,
    pub private: [u32; 2],
    pub private_data: *mut c_void,
    pub config: *mut Config,
    pub most_width: u32,
    pub most_height: u32,
    pub hints: [u32; 8],
    pub tuning: u32,
    pub rest: [u32; 415],
}

#[repr(C)]
pub struct Reconfigure {
    pub version: u32,
    pub reserved: u32,
    pub initialize: Initialize,
    pub flags: u32,
    pub rest: u32,
}

#[repr(C)]
pub struct Preset {
    pub version: u32,
    pub reserved: u32,
    pub config: Config,
    pub rest: [u64; 192],
}

#[repr(C)]
pub struct Session {
    pub version: u32,
    pub kind: u32,
    pub device: *mut c_void,
    pub reserved: *mut c_void,
    pub api: u32,
    pub rest: [u32; 381],
}

#[repr(C)]
pub struct Input {
    pub version: u32,
    pub width: u32,
    pub height: u32,
    pub heap: u32,
    pub format: u32,
    pub reserved: u32,
    pub buffer: *mut c_void,
    pub rest: [u64; 93],
}

#[repr(C)]
pub struct Bitstream {
    pub version: u32,
    pub unused: [u32; 3],
    pub buffer: *mut c_void,
    pub rest: [u64; 94],
}

#[repr(C)]
pub struct LockInput {
    pub version: u32,
    pub flags: u32,
    pub buffer: *mut c_void,
    pub at: *mut c_void,
    pub pitch: u32,
    pub rest: [u32; 379],
}

#[repr(C)]
pub struct LockBitstream {
    pub version: u32,
    pub flags: u32,
    pub buffer: *mut c_void,
    pub slices: *mut u32,
    pub unused: [u32; 3],
    pub size: u32,
    pub times: [u64; 2],
    pub at: *mut c_void,
    pub kind: u32,
    pub rest: [u32; 369],
}

#[repr(C)]
pub struct Picture {
    pub version: u32,
    pub width: u32,
    pub height: u32,
    pub pitch: u32,
    pub flags: u32,
    pub index: u32,
    pub time: u64,
    pub duration: u64,
    pub input: *mut c_void,
    pub output: *mut c_void,
    pub done: *mut c_void,
    pub format: u32,
    pub fields: u32,
    pub kind: u32,
    pub rest: [u32; 821],
}

type Call<T> = Option<unsafe extern "C" fn(*mut c_void, *mut T) -> i32>;
type CallOn = Option<unsafe extern "C" fn(*mut c_void, *mut c_void) -> i32>;

#[repr(C)]
pub struct Functions {
    pub version: u32,
    pub reserved: u32,
    unused_1: [usize; 11],
    pub initialize: Call<Initialize>,
    pub create_input: Call<Input>,
    pub destroy_input: CallOn,
    pub create_bitstream: Call<Bitstream>,
    pub destroy_bitstream: CallOn,
    pub encode: Call<Picture>,
    pub lock_bitstream: Call<LockBitstream>,
    pub unlock_bitstream: CallOn,
    pub lock_input: Call<LockInput>,
    pub unlock_input: CallOn,
    unused_4: [usize; 6],
    pub destroy: Option<unsafe extern "C" fn(*mut c_void) -> i32>,
    unused_5: usize,
    pub open: Option<unsafe extern "C" fn(*mut Session, *mut *mut c_void) -> i32>,
    unused_6: [usize; 2],
    pub reconfigure: Call<Reconfigure>,
    unused_7: [usize; 4],
    pub last_error: Option<unsafe extern "C" fn(*mut c_void) -> *const c_char>,
    unused_8: usize,
    pub preset: Option<unsafe extern "C" fn(*mut c_void, Guid, Guid, u32, *mut Preset) -> i32>,
    unused_9: [usize; 278],
}

const _: () = {
    assert!(size_of::<Vui>() == 112);
    assert!(size_of::<H264Config>() == 1792 && std::mem::offset_of!(H264Config, vui) == 72);
    assert!(size_of::<HevcConfig>() == 1560 && std::mem::offset_of!(HevcConfig, vui) == 64);
    assert!(size_of::<RateControl>() == 128 && std::mem::offset_of!(RateControl, passes) == 100);
    assert!(size_of::<Config>() == 3584 && std::mem::offset_of!(Config, codec) == 168);
    assert!(size_of::<Initialize>() == 1800 && std::mem::offset_of!(Initialize, tuning) == 136);
    assert!(size_of::<Reconfigure>() == 1816);
    assert!(size_of::<Preset>() == 5128);
    assert!(size_of::<Session>() == 1552);
    assert!(size_of::<Input>() == 776 && size_of::<Bitstream>() == 776);
    assert!(size_of::<LockInput>() == 1544);
    assert!(size_of::<LockBitstream>() == 1544 && std::mem::offset_of!(LockBitstream, at) == 56);
    assert!(size_of::<Picture>() == 3360 && std::mem::offset_of!(Picture, fields) == 68);
    assert!(size_of::<Functions>() == 2552 && std::mem::offset_of!(Functions, preset) == 320);
    assert!(std::mem::offset_of!(Functions, open) == 240 && std::mem::offset_of!(Functions, destroy) == 224);
};
