//! The Wayland side: which displays there are, pictures of them (`ext-image-copy-capture-v1`), the
//! clipboard (`ext-data-control-v1`), text that no key writes (`virtual-keyboard-v1`) and display modes
//! (`wlr-output-management-v1`). A thread reads the connection and turns what it says into `Event`s; the
//! session sends its requests itself.

use std::{
    collections::HashMap,
    fmt::Write as _,
    fs::File,
    io::{self, PipeReader, Read, Seek, Write as _},
    os::{
        fd::{AsFd, AsRawFd, FromRawFd, OwnedFd},
        unix::net::UnixStream,
    },
    path::PathBuf,
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicBool, Ordering},
        mpsc::{Receiver, Sender, channel},
    },
    thread,
    time::{Duration, Instant},
};

use wayland_client::{
    Connection, Dispatch, EventQueue, Proxy, QueueHandle, WEnum,
    backend::ObjectId,
    delegate_noop, event_created_child,
    globals::{GlobalList, GlobalListContents, registry_queue_init},
    protocol::{
        wl_buffer::{self, WlBuffer},
        wl_keyboard::{self, WlKeyboard},
        wl_output::{self, Transform, WlOutput},
        wl_registry::{self, WlRegistry},
        wl_seat::WlSeat,
    },
};
use wayland_protocols::{
    ext::{
        data_control::v1::client::{
            ext_data_control_device_v1::{self, ExtDataControlDeviceV1},
            ext_data_control_manager_v1::ExtDataControlManagerV1,
            ext_data_control_offer_v1::{self, ExtDataControlOfferV1},
            ext_data_control_source_v1::{self, ExtDataControlSourceV1},
        },
        image_capture_source::v1::client::{
            ext_image_capture_source_v1::ExtImageCaptureSourceV1,
            ext_output_image_capture_source_manager_v1::ExtOutputImageCaptureSourceManagerV1,
        },
        image_copy_capture::v1::client::{
            ext_image_copy_capture_frame_v1::{self, ExtImageCopyCaptureFrameV1},
            ext_image_copy_capture_manager_v1::{ExtImageCopyCaptureManagerV1, Options},
            ext_image_copy_capture_session_v1::{self, ExtImageCopyCaptureSessionV1},
        },
    },
    wp::linux_dmabuf::zv1::client::{
        zwp_linux_buffer_params_v1::{Flags, ZwpLinuxBufferParamsV1},
        zwp_linux_dmabuf_v1::ZwpLinuxDmabufV1,
    },
};
use wayland_protocols_misc::zwp_virtual_keyboard_v1::client::{
    zwp_virtual_keyboard_manager_v1::ZwpVirtualKeyboardManagerV1, zwp_virtual_keyboard_v1::ZwpVirtualKeyboardV1,
};
use wayland_protocols_wlr::output_management::v1::client::{
    zwlr_output_configuration_head_v1::ZwlrOutputConfigurationHeadV1,
    zwlr_output_configuration_v1::{self, ZwlrOutputConfigurationV1},
    zwlr_output_head_v1::{self, ZwlrOutputHeadV1},
    zwlr_output_manager_v1::{self, ZwlrOutputManagerV1},
    zwlr_output_mode_v1::{self, ZwlrOutputModeV1},
};

use super::{Copying, Event, keys::Layout, micros, now};
use crate::protocol::{DisplayInfo, DisplayMode, MAX_TEXT, Size};

/// What text is called on a clipboard, by how often it is there and how exact it is.
const TEXT_TYPES: [&str; 5] = ["text/plain;charset=utf-8", "UTF8_STRING", "text/plain", "STRING", "TEXT"];

/// `KEY_ESC` and all behind it, which every program takes for keys that may have any symbol.
const FIRST_TEXT_KEY: u32 = 1;
const TEXT_KEYS: usize = 200;

/// A compositor that is well answers far within this.
const ANSWERS: Duration = Duration::from_secs(3);

/// For a viewer that waits: the compositor of a machine out of memory reads itself back from the disk first.
const OPENS: Duration = Duration::from_secs(10);
/// A display that changes its mode can be dark for a while first.
const SWITCHES: Duration = Duration::from_secs(5);

/// What a display's pictures can be put into.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Constraints {
    pub size: (u32, u32),
    /// The number of the GPU that draws the display.
    pub device: u64,
    /// The kinds of pixels, by their DRM code, with the layouts of each.
    pub formats: Vec<(u32, Vec<u64>)>,
}

pub struct Display {
    pub info: DisplayInfo,
    pub connector: String,
    /// The id it has beside another monitor with the same serial number, also when it has a shorter one now.
    long_id: String,
}

impl Display {
    /// Whether a viewer that remembers this id means this display.
    pub fn is(&self, id: &str) -> bool {
        self.info.id == id || self.long_id == id
    }
}

/// One plane of a picture in the memory of a GPU.
pub struct Plane {
    pub offset: u32,
    pub stride: u32,
}

pub enum FrameEnd {
    /// It is there.
    Ready {
        /// When it was shown, in microseconds.
        micros: u64,
        /// The `wl_output.transform` that its content has.
        transform: u32,
        /// How many pixels of it are different from the last one.
        changed: u32,
    },
    /// The buffer no longer fits the display.
    Constraints,
    Failed,
}

/// Those that can be captured, by connector, with the number that the registry has for each.
type Outputs = Arc<Mutex<HashMap<String, (u32, WlOutput)>>>;

/// Why there is no stream, in a word of the protocol, and the displays that there are all the same.
pub struct Refusal {
    pub reason: &'static str,
    pub displays: Vec<Display>,
}

impl From<&'static str> for Refusal {
    fn from(reason: &'static str) -> Self {
        Self { reason, displays: Vec::new() }
    }
}

/// What came of a change of modes.
enum Switched {
    Done,
    Refused,
    /// The displays had changed meanwhile.
    Outdated,
}

pub struct Wayland {
    connection: Connection,
    queue: QueueHandle<Heard>,
    outputs: Outputs,
    heads: Arc<Mutex<Heads>>,
    layout: Arc<Mutex<Option<Layout>>>,
    sources: ExtOutputImageCaptureSourceManagerV1,
    copies: ExtImageCopyCaptureManagerV1,
    dmabufs: ZwpLinuxDmabufV1,
    clipboard: Option<(ExtDataControlManagerV1, ExtDataControlDeviceV1)>,
    keyboard: Option<ZwpVirtualKeyboardV1>,
    began: Instant,
}

/// The displays as they were last told.
#[derive(Default)]
struct Heads {
    serial: u32,
    manager: Option<ZwlrOutputManagerV1>,
    all: Vec<Head>,
    modes: HashMap<ObjectId, Mode>,
    named: Vec<Named>,
}

/// What a viewer remembers a display by, for as long as it is there.
struct Named {
    connector: String,
    /// Its make, model and serial number.
    identity: [String; 3],
    id: String,
}

#[derive(Default, Clone, Copy)]
struct Mode {
    size: (i32, i32),
    refresh: i32,
}

struct Head {
    object: ZwlrOutputHeadV1,
    name: String,
    make: String,
    model: String,
    serial: String,
    enabled: bool,
    modes: Vec<ZwlrOutputModeV1>,
    current: Option<ObjectId>,
    position: (i32, i32),
    turned: bool,
    scale: f64,
}

/// What was said of the frame that a capture is waiting for.
#[derive(Default)]
struct Said {
    micros: Option<u64>,
    transform: u32,
    changed: u32,
}

struct Heard {
    events: Sender<Event>,
    outputs: Outputs,
    heads: Arc<Mutex<Heads>>,
    layout: Arc<Mutex<Option<Layout>>>,
    constraints: HashMap<u32, Constraints>,
    frames: HashMap<u32, Said>,
    offers: HashMap<ObjectId, Vec<String>>,
}

fn lock<T>(of: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    of.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The socket of this account's compositor. An ssh login has none in its environment, so the one that the
/// session gave to the user's systemd counts, and then any that answers.
pub fn socket() -> Option<PathBuf> {
    let runtime = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from).unwrap_or_else(|| {
        // SAFETY: it takes nothing and cannot fail.
        PathBuf::from(format!("/run/user/{}", unsafe { libc::getuid() }))
    });
    let named = std::env::var("WAYLAND_DISPLAY").ok().into_iter().chain(session_display());
    let mut found: Vec<PathBuf> = std::fs::read_dir(&runtime)
        .ok()?
        .flatten()
        .filter(|entry| entry.file_name().to_string_lossy().starts_with("wayland-"))
        .filter(|entry| !entry.file_name().to_string_lossy().ends_with(".lock"))
        .map(|entry| entry.path())
        .collect();
    found.sort();
    named.map(|name| runtime.join(name)).chain(found).find(|path| UnixStream::connect(path).is_ok())
}

fn session_display() -> Option<String> {
    let shown = std::process::Command::new("systemctl").args(["--user", "show-environment"]).output().ok()?;
    let shown = String::from_utf8_lossy(&shown.stdout).into_owned();
    shown.lines().find_map(|line| line.strip_prefix("WAYLAND_DISPLAY=")).map(str::to_owned)
}

fn connect(path: PathBuf) -> Option<Connection> {
    Connection::from_socket(UnixStream::connect(path).ok()?).ok()
}

/// Does something that asks another program, which may never answer.
fn within<T: Send + 'static>(limit: Duration, work: impl FnOnce() -> T + Send + 'static) -> Option<T> {
    let (done, answer) = channel();
    thread::spawn(move || done.send(work()));
    answer.recv_timeout(limit).ok()
}

/// Whether the compositor lets this program take pictures of the displays.
pub fn captures() -> bool {
    /// One that hangs is not asked again before it has answered.
    static IS_ASKING: AtomicBool = AtomicBool::new(false);
    if IS_ASKING.swap(true, Ordering::AcqRel) {
        return false;
    }
    let ask = || {
        let has_all = can_capture();
        IS_ASKING.store(false, Ordering::Release);
        has_all
    };
    within(ANSWERS, ask).unwrap_or(false)
}

fn can_capture() -> bool {
    let (events, _unheard) = channel();
    let Ok(mut begun) = Begun::new(events) else { return false };
    begun.hear().is_ok() && begun.capture().is_ok() && !begun.displays().is_empty()
}

/// What a compositor needs to have for pictures of its displays.
type Capture = (ExtOutputImageCaptureSourceManagerV1, ExtImageCopyCaptureManagerV1, ZwpLinuxDmabufV1);

/// A connection that knows the displays, and asks for nothing else yet.
struct Begun {
    connection: Connection,
    globals: GlobalList,
    queue: EventQueue<Heard>,
    heard: Heard,
}

impl Begun {
    fn new(events: Sender<Event>) -> Result<Self, &'static str> {
        let connection = socket().and_then(connect).ok_or("no_desktop_session")?;
        let (globals, queue) = registry_queue_init::<Heard>(&connection).map_err(|_| "no_desktop_session")?;
        let handle = queue.handle();
        let manager: ZwlrOutputManagerV1 = globals.bind(&handle, 2..=4, ()).map_err(|_| "capture")?;
        for global in globals.contents().clone_list() {
            if global.interface == WlOutput::interface().name && global.version >= 4 {
                globals.registry().bind::<WlOutput, _, _>(global.name, 4, &handle, global.name);
            }
        }
        let heard = Heard {
            events,
            outputs: Outputs::default(),
            heads: Arc::new(Mutex::new(Heads { manager: Some(manager), ..Heads::default() })),
            layout: Arc::default(),
            constraints: HashMap::new(),
            frames: HashMap::new(),
            offers: HashMap::new(),
        };
        Ok(Self { connection, globals, queue, heard })
    }

    /// Once for what was bound before, and once for the names and modes that came with it.
    fn hear(&mut self) -> Result<(), &'static str> {
        for _ in 0..2 {
            self.queue.roundtrip(&mut self.heard).map_err(|_| "no_desktop_session")?;
        }
        Ok(())
    }

    fn capture(&self) -> Result<Capture, &'static str> {
        let handle = self.queue.handle();
        // A compositor that has these only for programs the user allowed does not name them to others.
        let sources = self.globals.bind(&handle, 1..=1, ()).map_err(|_| "screen_recording")?;
        let copies = self.globals.bind(&handle, 1..=1, ()).map_err(|_| "screen_recording")?;
        let dmabufs = self.globals.bind(&handle, 3..=4, ()).map_err(|_| "capture")?;
        Ok((sources, copies, dmabufs))
    }

    fn displays(&self) -> Vec<Display> {
        lock(&self.heard.heads).displays(&lock(&self.heard.outputs))
    }
}

impl Wayland {
    /// Connects and hears of the displays. The reason is one of the protocol's when that cannot be.
    pub fn open(events: Sender<Event>) -> Result<Self, Refusal> {
        within(OPENS, || Self::connect(events)).unwrap_or(Err("no_desktop_session".into()))
    }

    fn connect(events: Sender<Event>) -> Result<Self, Refusal> {
        let mut begun = Begun::new(events)?;
        let (globals, handle) = (&begun.globals, begun.queue.handle());
        let seat: Option<WlSeat> = globals.bind(&handle, 1..=7, ()).ok();
        if let Some(seat) = &seat {
            seat.get_keyboard(&handle, ());
        }
        let clipboard = globals.bind(&handle, 1..=1, ()).ok().zip(seat.as_ref());
        let clipboard = clipboard.map(|(manager, seat): (ExtDataControlManagerV1, _)| {
            let device = manager.get_data_device(seat, &handle, ());
            (manager, device)
        });
        let keyboards: Option<ZwpVirtualKeyboardManagerV1> = globals.bind(&handle, 1..=1, ()).ok();
        let keyboard =
            keyboards.zip(seat.as_ref()).map(|(manager, seat)| manager.create_virtual_keyboard(seat, &handle, ()));
        begun.hear()?;
        let (sources, copies, dmabufs) =
            begun.capture().map_err(|reason| Refusal { reason, displays: begun.displays() })?;
        let Begun { connection, mut queue, mut heard, .. } = begun;
        let (outputs, heads, layout) = (heard.outputs.clone(), heard.heads.clone(), heard.layout.clone());
        thread::spawn(move || {
            while queue.blocking_dispatch(&mut heard).is_ok() {}
            let _ = heard.events.send(Event::CompositorGone);
        });
        Ok(Self {
            connection,
            queue: handle,
            outputs,
            heads,
            layout,
            sources,
            copies,
            dmabufs,
            clipboard,
            keyboard,
            began: Instant::now(),
        })
    }

    pub fn flush(&self) {
        // An error here is the end of the connection, which the reading thread says.
        let _ = self.connection.flush();
    }

    pub fn displays(&self) -> Vec<Display> {
        lock(&self.heads).displays(&lock(&self.outputs))
    }

    /// Begins to follow a display. Its `Constraints` come first.
    pub fn capture(&self, connector: &str, number: u32) -> Option<ExtImageCopyCaptureSessionV1> {
        let output = lock(&self.outputs).get(connector)?.1.clone();
        let source = self.sources.create_source(&output, &self.queue, ());
        let session = self.copies.create_session(&source, Options::PaintCursors, &self.queue, number);
        source.destroy();
        self.flush();
        Some(session)
    }

    pub fn buffer(&self, memory: &OwnedFd, planes: &[Plane], size: (u32, u32), format: u32, modifier: u64) -> WlBuffer {
        let params = self.dmabufs.create_params(&self.queue, ());
        for (index, plane) in (0..).zip(planes) {
            let (high, low) = ((modifier >> 32) as u32, modifier as u32);
            params.add(memory.as_fd(), index, plane.offset, plane.stride, high, low);
        }
        let buffer = params.create_immed(size.0 as i32, size.1 as i32, format, Flags::empty(), &self.queue, ());
        params.destroy();
        buffer
    }

    /// Asks for the next picture, which comes when something is different from the last one.
    pub fn ask(&self, session: &ExtImageCopyCaptureSessionV1, buffer: &WlBuffer, size: (u32, u32), number: u32) {
        let frame = session.create_frame(&self.queue, number);
        frame.attach_buffer(buffer);
        frame.damage_buffer(0, 0, size.0 as i32, size.1 as i32);
        frame.capture();
        self.flush();
    }

    /// The mode a display is in, with its rate.
    pub fn mode(&self, connector: &str) -> Option<(Size, i32)> {
        let heads = lock(&self.heads);
        let head = heads.all.iter().find(|head| head.name == connector)?;
        let mode = heads.modes.get(head.current.as_ref()?)?;
        Some((Size { width: mode.size.0, height: mode.size.1 }, mode.refresh))
    }

    /// The mode in which the desktop has this size on a display, the fastest one if there are several.
    pub fn mode_for(&self, connector: &str, desktop: Size) -> Option<(Size, i32)> {
        let heads = lock(&self.heads);
        let head = heads.all.iter().find(|head| head.name == connector)?;
        let modes = head.modes.iter().filter_map(|mode| heads.modes.get(&mode.id()));
        let fits = modes.filter(|mode| head.logical(mode.size) == (desktop.width, desktop.height));
        let best = fits.max_by_key(|mode| mode.refresh)?;
        Some((Size { width: best.size.0, height: best.size.1 }, best.refresh))
    }

    /// Switches a display and waits until it has. All others keep what they have.
    pub fn set_mode(&self, connector: &str, mode: (Size, i32)) -> bool {
        let until = Instant::now() + SWITCHES;
        loop {
            let Some((serial, answer)) = self.ask_for_mode(connector, mode) else { return false };
            match answer.recv_timeout(until.saturating_duration_since(Instant::now())) {
                Ok(Switched::Done) => {
                    // A display can be gone while it changes, and come back after the answer.
                    while !lock(&self.outputs).contains_key(connector) && Instant::now() < until {
                        thread::sleep(Duration::from_millis(10));
                    }
                    return true;
                }
                Ok(Switched::Refused) | Err(_) => return false,
                Ok(Switched::Outdated) => {}
            }
            // What it is now can still be on its way.
            while lock(&self.heads).serial == serial {
                if Instant::now() >= until {
                    return false;
                }
                thread::sleep(Duration::from_millis(10));
            }
        }
    }

    fn ask_for_mode(&self, connector: &str, (size, refresh): (Size, i32)) -> Option<(u32, Receiver<Switched>)> {
        let heads = lock(&self.heads);
        let is = |mode: &&ZwlrOutputModeV1| {
            heads.modes.get(&mode.id()).is_some_and(|m| m.size == (size.width, size.height) && m.refresh == refresh)
        };
        let mode = heads.all.iter().find(|head| head.name == connector)?.modes.iter().find(is)?;
        let (told, answer) = channel();
        let configuration = heads.manager.as_ref()?.create_configuration(heads.serial, &self.queue, told);
        for head in &heads.all {
            if !head.enabled {
                configuration.disable_head(&head.object);
                continue;
            }
            let next = configuration.enable_head(&head.object, &self.queue, ());
            if head.name == connector {
                next.set_mode(mode);
            }
        }
        configuration.apply();
        self.flush();
        Some((heads.serial, answer))
    }

    /// The keys that write `text` on the user's keyboard, or none when a character is on no key.
    pub fn keys_for(&self, text: &str) -> Option<Vec<super::keys::Stroke>> {
        lock(&self.layout).as_ref()?.strokes(text)
    }

    /// Whether the desktop takes text that is not from its keys.
    pub fn writes(&self) -> bool {
        self.keyboard.is_some()
    }

    /// Types text whatever the layout of the keyboard is: each character is a key of a layout made for it.
    pub fn write(&self, text: &str) {
        let Some(keyboard) = &self.keyboard else { return };
        let mut rest = text.chars().peekable();
        while rest.peek().is_some() {
            let (mut known, mut typed) = (Vec::new(), Vec::new());
            while let Some(c) = rest.next_if(|c| known.contains(c) || known.len() < TEXT_KEYS) {
                let at = known.iter().position(|other| *other == c).unwrap_or_else(|| {
                    known.push(c);
                    known.len() - 1
                });
                typed.push(FIRST_TEXT_KEY + at as u32);
            }
            let Ok((map, length)) = shared(&keymap(&known)) else { return };
            keyboard.keymap(wl_keyboard::KeymapFormat::XkbV1 as u32, map.as_fd(), length);
            keyboard.modifiers(0, 0, 0, 0);
            for key in typed {
                let at = self.began.elapsed().as_millis() as u32;
                keyboard.key(at, key, 1);
                keyboard.key(at, key, 0);
            }
        }
        self.flush();
    }

    pub fn set_clipboard(&self, text: &str) {
        let Some((manager, device)) = &self.clipboard else { return };
        let source = manager.create_data_source(&self.queue, Arc::<str>::from(text));
        TEXT_TYPES.iter().for_each(|kind| source.offer((*kind).into()));
        device.set_selection(Some(&source));
        self.flush();
    }

    /// Reads what was copied, on a thread, since the program that has it can take its time.
    pub fn read(&self, offer: &ExtDataControlOfferV1, kind: String, copy: Copying, events: Sender<Event>) {
        let Ok((read, write)) = io::pipe() else { return };
        offer.receive(kind, write.as_fd());
        self.flush();
        drop(write);
        thread::spawn(move || {
            if let Some(text) = text_from(read, copy.until) {
                let _ = events.send(Event::Copied(copy.number, text));
            }
        });
    }
}

/// All text that comes out of a pipe, if it ends in time and is not too long.
fn text_from(mut pipe: PipeReader, until: f64) -> Option<String> {
    let mut bytes = Vec::new();
    let mut part = [0; 16 * 1024];
    loop {
        let left = ((until - now()) * 1000.).ceil();
        let mut wait = libc::pollfd { fd: pipe.as_raw_fd(), events: libc::POLLIN, revents: 0 };
        // SAFETY: it is one descriptor.
        if left <= 0. || unsafe { libc::poll(&mut wait, 1, left as i32) } <= 0 {
            return None;
        }
        match pipe.read(&mut part).ok()? {
            0 => return String::from_utf8(bytes).ok(),
            count => bytes.extend_from_slice(&part[..count]),
        }
        if bytes.len() > MAX_TEXT {
            return None;
        }
    }
}

/// A layout of one symbol for each character.
fn keymap(characters: &[char]) -> String {
    let mut keys = String::new();
    let mut symbols = String::new();
    for (index, character) in characters.iter().enumerate() {
        let symbol = match character {
            '\n' => "Return".to_owned(),
            '\t' => "Tab".to_owned(),
            '\u{8}' => "BackSpace".to_owned(),
            other => format!("U{:04X}", u32::from(*other)),
        };
        // 8 is what XKB adds to the numbers of the kernel.
        let _ = writeln!(keys, "<K{index}> = {};", FIRST_TEXT_KEY as usize + index + 8);
        let _ = writeln!(symbols, "key <K{index}> {{ [ {symbol} ] }};");
    }
    format!(
        "xkb_keymap {{\nxkb_keycodes \"text\" {{\nminimum = 8;\nmaximum = 255;\n{keys}}};\n\
         xkb_types \"text\" {{ include \"complete\" }};\nxkb_compatibility \"text\" {{ include \"complete\" }};\n\
         xkb_symbols \"text\" {{\n{symbols}}};\n}};\n"
    )
}

/// Memory with this text and a zero behind it.
fn shared(text: &str) -> io::Result<(File, u32)> {
    // SAFETY: the name is a string that ends with zero.
    let fd = unsafe { libc::memfd_create(c"keymap".as_ptr(), libc::MFD_CLOEXEC) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: it was just made and nobody else has it.
    let mut file = unsafe { File::from_raw_fd(fd) };
    file.write_all(text.as_bytes())?;
    file.write_all(&[0])?;
    file.rewind()?;
    Ok((file, text.len() as u32 + 1))
}

impl Head {
    fn identity(&self) -> [String; 3] {
        [&self.make, &self.model, &self.serial].map(|part| part.trim().to_owned())
    }

    fn logical(&self, size: (i32, i32)) -> (i32, i32) {
        let (width, height) = self.turn(size);
        let points = |pixels: i32| (f64::from(pixels) / self.scale.max(0.1)).round() as i32;
        (points(width), points(height))
    }

    fn turn(&self, (width, height): (i32, i32)) -> (i32, i32) {
        if self.turned { (height, width) } else { (width, height) }
    }
}

fn long_id([make, model, serial]: &[String; 3], connector: &str) -> String {
    [make, model, serial, connector].into_iter().filter(|part| !part.is_empty()).collect::<Vec<_>>().join(" ")
}

/// Names the displays that are there, by connector and identity. One keeps its name until it is gone. A new
/// monitor without a serial number is told from others of its kind by its connector, also while there is no
/// other: its name must not change when one is plugged in. Of two with the same number only the first has a
/// name without a connector.
fn named(before: &[Named], present: Vec<(String, [String; 3])>) -> Vec<Named> {
    let kept = |(connector, identity): &(String, [String; 3])| {
        let same = before.iter().find(|one| one.connector == *connector && one.identity == *identity)?;
        Some(same.id.clone())
    };
    let mut taken: Vec<_> = present.iter().filter_map(kept).collect();
    let name = |one: (String, [String; 3])| {
        let id = kept(&one).unwrap_or_else(|| {
            let has_number = !one.1[2].trim_matches('0').is_empty();
            let short = long_id(&one.1, "");
            let id = if has_number && !taken.contains(&short) { short } else { long_id(&one.1, &one.0) };
            taken.push(id.clone());
            id
        });
        Named { connector: one.0, identity: one.1, id }
    };
    present.into_iter().map(name).collect()
}

impl Heads {
    /// Those that are on and can be captured, the main one first.
    fn displays(&mut self, outputs: &HashMap<String, (u32, WlOutput)>) -> Vec<Display> {
        let on: Vec<_> = self.all.iter().filter(|head| head.enabled && outputs.contains_key(&head.name)).collect();
        self.named = named(&self.named, on.iter().map(|head| (head.name.clone(), head.identity())).collect());
        // No protocol says which display is the main one. By convention it is where the desktop begins.
        let main = on.iter().min_by_key(|head| head.position.0.abs() + head.position.1.abs()).map(|head| &head.name);
        let mut displays: Vec<_> = on
            .iter()
            .zip(&self.named)
            .filter_map(|(head, named)| {
                let now = self.modes.get(head.current.as_ref()?)?.size;
                let (width, height) = head.logical(now);
                let (pixel_width, pixel_height) = head.turn(now);
                let mut modes: Vec<DisplayMode> = Vec::new();
                for size in head.modes.iter().filter_map(|mode| Some(self.modes.get(&mode.id())?.size)) {
                    let (width, height) = head.logical(size);
                    let (pixel_width, pixel_height) = head.turn(size);
                    if modes.iter().all(|mode| (mode.pixel_width, mode.pixel_height) != (pixel_width, pixel_height)) {
                        modes.push(DisplayMode { width, height, pixel_width, pixel_height, current: size == now });
                    }
                }
                modes.sort_by_key(|mode| std::cmp::Reverse((mode.width, mode.height)));
                let builtin = ["eDP", "LVDS", "DSI"].iter().any(|kind| head.name.starts_with(kind));
                let name = match head.model.trim() {
                    _ if builtin => "Built-in Display",
                    "" => &head.name,
                    model => model,
                };
                let info = DisplayInfo {
                    id: named.id.clone(),
                    name: name.to_owned(),
                    main: Some(&head.name) == main,
                    x: head.position.0,
                    y: head.position.1,
                    width,
                    height,
                    pixel_width,
                    pixel_height,
                    modes,
                };
                let long_id = long_id(&named.identity, &named.connector);
                Some(Display { info, connector: head.name.clone(), long_id })
            })
            .collect();
        displays.sort_by_key(|display| !display.info.main);
        displays
    }
}

impl Dispatch<WlRegistry, GlobalListContents> for Heard {
    fn event(
        heard: &mut Self,
        registry: &WlRegistry,
        event: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        queue: &QueueHandle<Self>,
    ) {
        match event {
            wl_registry::Event::Global { name, interface, version }
                if interface == WlOutput::interface().name && version >= 4 =>
            {
                registry.bind::<WlOutput, _, _>(name, 4, queue, name);
            }
            wl_registry::Event::GlobalRemove { name } => {
                let gone: Vec<_> = lock(&heard.outputs).extract_if(|_, (number, _)| *number == name).collect();
                for (_, (_, output)) in gone {
                    output.release();
                    let _ = heard.events.send(Event::Displays);
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<WlOutput, u32> for Heard {
    fn event(
        heard: &mut Self,
        output: &WlOutput,
        event: wl_output::Event,
        number: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        // A connector that comes back has a new object, which takes the old one's place.
        if let wl_output::Event::Name { name } = event {
            lock(&heard.outputs).insert(name, (*number, output.clone()));
            // The output manager can have told of it before.
            let _ = heard.events.send(Event::Displays);
        }
    }
}

impl Dispatch<WlKeyboard, ()> for Heard {
    fn event(
        heard: &mut Self,
        _: &WlKeyboard,
        event: wl_keyboard::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_keyboard::Event::Keymap { format: WEnum::Value(wl_keyboard::KeymapFormat::XkbV1), fd, size } = event {
            let mut text = Vec::new();
            // The offset of the file is shared with whoever else has it, so it is read by its place.
            let mut at = 0u64;
            let mut part = [0; 16 * 1024];
            let file = File::from(fd);
            while at < u64::from(size)
                && let Ok(count @ 1..) = std::os::unix::fs::FileExt::read_at(&file, &mut part, at)
            {
                text.extend_from_slice(&part[..count]);
                at += count as u64;
            }
            *lock(&heard.layout) = Layout::parse(&text);
        }
    }
}

impl Dispatch<ExtImageCopyCaptureSessionV1, u32> for Heard {
    fn event(
        heard: &mut Self,
        _: &ExtImageCopyCaptureSessionV1,
        event: ext_image_copy_capture_session_v1::Event,
        number: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use ext_image_copy_capture_session_v1::Event as E;
        let constraints = heard.constraints.entry(*number).or_default();
        match event {
            E::BufferSize { width, height } => constraints.size = (width, height),
            E::DmabufDevice { device } => {
                constraints.device = device.first_chunk().map_or(0, |bytes| u64::from_ne_bytes(*bytes));
            }
            E::DmabufFormat { format, modifiers } => {
                let modifiers = modifiers.as_chunks().0.iter().map(|bytes| u64::from_ne_bytes(*bytes)).collect();
                constraints.formats.push((format, modifiers));
            }
            E::Done => {
                let constraints = heard.constraints.remove(number).unwrap_or_default();
                let _ = heard.events.send(Event::Constraints(*number, constraints));
            }
            E::Stopped => {
                let _ = heard.events.send(Event::CaptureStopped(*number));
            }
            _ => {}
        }
    }
}

impl Dispatch<ExtImageCopyCaptureFrameV1, u32> for Heard {
    fn event(
        heard: &mut Self,
        frame: &ExtImageCopyCaptureFrameV1,
        event: ext_image_copy_capture_frame_v1::Event,
        number: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use ext_image_copy_capture_frame_v1::{Event as E, FailureReason};
        let end = match event {
            E::PresentationTime { tv_sec_hi, tv_sec_lo, tv_nsec } => {
                let seconds = u64::from(tv_sec_hi) << 32 | u64::from(tv_sec_lo);
                heard.frames.entry(*number).or_default().micros = Some(seconds * 1_000_000 + u64::from(tv_nsec) / 1000);
                return;
            }
            E::Transform { transform } => {
                heard.frames.entry(*number).or_default().transform = transform.into();
                return;
            }
            E::Damage { width, height, .. } => {
                let area = width.max(0) as u32 * height.max(0) as u32;
                let said = heard.frames.entry(*number).or_default();
                said.changed = said.changed.saturating_add(area);
                return;
            }
            E::Ready => {
                // Not every compositor counts from where CLOCK_MONOTONIC does.
                let now = micros();
                let Said { micros: shown, transform, changed } = heard.frames.remove(number).unwrap_or_default();
                let shown = shown.filter(|at| *at <= now && now - *at < 1_000_000);
                FrameEnd::Ready { micros: shown.unwrap_or(now), transform, changed }
            }
            E::Failed { reason: WEnum::Value(FailureReason::BufferConstraints) } => FrameEnd::Constraints,
            E::Failed { .. } => FrameEnd::Failed,
            _ => return,
        };
        frame.destroy();
        let _ = heard.events.send(Event::Frame(*number, end));
    }
}

impl Dispatch<ZwlrOutputManagerV1, ()> for Heard {
    fn event(
        heard: &mut Self,
        _: &ZwlrOutputManagerV1,
        event: zwlr_output_manager_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let mut heads = lock(&heard.heads);
        match event {
            zwlr_output_manager_v1::Event::Head { head } => heads.all.push(Head {
                object: head,
                name: String::new(),
                make: String::new(),
                model: String::new(),
                serial: String::new(),
                enabled: false,
                modes: Vec::new(),
                current: None,
                position: (0, 0),
                turned: false,
                scale: 1.,
            }),
            zwlr_output_manager_v1::Event::Done { serial } => {
                heads.serial = serial;
                drop(heads);
                let _ = heard.events.send(Event::Displays);
            }
            _ => {}
        }
    }

    event_created_child!(Heard, ZwlrOutputManagerV1, [
        zwlr_output_manager_v1::EVT_HEAD_OPCODE => (ZwlrOutputHeadV1, ()),
    ]);
}

impl Dispatch<ZwlrOutputHeadV1, ()> for Heard {
    fn event(
        heard: &mut Self,
        object: &ZwlrOutputHeadV1,
        event: zwlr_output_head_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use zwlr_output_head_v1::Event as E;
        let mut heads = lock(&heard.heads);
        if matches!(event, E::Finished) {
            heads.all.retain(|head| head.object != *object);
            return;
        }
        let Some(head) = heads.all.iter_mut().find(|head| head.object == *object) else { return };
        match event {
            E::Name { name } => head.name = name,
            E::Make { make } => head.make = make,
            E::Model { model } => head.model = model,
            E::SerialNumber { serial_number } => head.serial = serial_number,
            E::Enabled { enabled } => head.enabled = enabled != 0,
            E::Mode { mode } => head.modes.push(mode),
            E::CurrentMode { mode } => head.current = Some(mode.id()),
            E::Position { x, y } => head.position = (x, y),
            E::Transform { transform } => {
                use Transform as T;
                let quarter = [T::_90, T::_270, T::Flipped90, T::Flipped270];
                head.turned = matches!(transform, WEnum::Value(turned) if quarter.contains(&turned));
            }
            E::Scale { scale } => head.scale = scale,
            _ => {}
        }
    }

    event_created_child!(Heard, ZwlrOutputHeadV1, [
        zwlr_output_head_v1::EVT_MODE_OPCODE => (ZwlrOutputModeV1, ()),
    ]);
}

impl Dispatch<ZwlrOutputModeV1, ()> for Heard {
    fn event(
        heard: &mut Self,
        object: &ZwlrOutputModeV1,
        event: zwlr_output_mode_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let mut heads = lock(&heard.heads);
        match event {
            zwlr_output_mode_v1::Event::Size { width, height } => {
                heads.modes.entry(object.id()).or_default().size = (width, height);
            }
            zwlr_output_mode_v1::Event::Refresh { refresh } => {
                heads.modes.entry(object.id()).or_default().refresh = refresh;
            }
            zwlr_output_mode_v1::Event::Finished => {
                heads.modes.remove(&object.id());
                heads.all.iter_mut().for_each(|head| head.modes.retain(|mode| mode != object));
            }
            _ => {}
        }
    }
}

impl Dispatch<ZwlrOutputConfigurationV1, Sender<Switched>> for Heard {
    fn event(
        _: &mut Self,
        object: &ZwlrOutputConfigurationV1,
        event: zwlr_output_configuration_v1::Event,
        told: &Sender<Switched>,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use zwlr_output_configuration_v1::Event as E;
        let _ = told.send(match event {
            E::Succeeded => Switched::Done,
            E::Cancelled => Switched::Outdated,
            _ => Switched::Refused,
        });
        object.destroy();
    }
}

impl Dispatch<ExtDataControlDeviceV1, ()> for Heard {
    fn event(
        heard: &mut Self,
        _: &ExtDataControlDeviceV1,
        event: ext_data_control_device_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use ext_data_control_device_v1::Event as E;
        match event {
            E::DataOffer { id } => {
                heard.offers.insert(id.id(), Vec::new());
            }
            E::Selection { id } => {
                let Some(offer) = id else { return };
                let kinds = heard.offers.remove(&offer.id()).unwrap_or_default();
                match TEXT_TYPES.iter().find(|kind| kinds.iter().any(|has| has.eq_ignore_ascii_case(kind))) {
                    Some(kind) => _ = heard.events.send(Event::Selection(offer, (*kind).to_owned())),
                    None => offer.destroy(),
                }
            }
            E::PrimarySelection { id: Some(offer) } => {
                heard.offers.remove(&offer.id());
                offer.destroy();
            }
            _ => {}
        }
    }

    event_created_child!(Heard, ExtDataControlDeviceV1, [
        ext_data_control_device_v1::EVT_DATA_OFFER_OPCODE => (ExtDataControlOfferV1, ()),
    ]);
}

impl Dispatch<ExtDataControlOfferV1, ()> for Heard {
    fn event(
        heard: &mut Self,
        offer: &ExtDataControlOfferV1,
        event: ext_data_control_offer_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let ext_data_control_offer_v1::Event::Offer { mime_type } = event {
            heard.offers.entry(offer.id()).or_default().push(mime_type);
        }
    }
}

impl Dispatch<ExtDataControlSourceV1, Arc<str>> for Heard {
    fn event(
        _: &mut Self,
        source: &ExtDataControlSourceV1,
        event: ext_data_control_source_v1::Event,
        text: &Arc<str>,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            ext_data_control_source_v1::Event::Send { fd, .. } => {
                let text = text.clone();
                // Whoever pastes may never read.
                thread::spawn(move || File::from(fd).write_all(text.as_bytes()));
            }
            ext_data_control_source_v1::Event::Cancelled => source.destroy(),
            _ => {}
        }
    }
}

impl Dispatch<WlBuffer, ()> for Heard {
    fn event(_: &mut Self, _: &WlBuffer, _: wl_buffer::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {}
}

delegate_noop!(Heard: ignore WlSeat);
delegate_noop!(Heard: ignore ZwpLinuxDmabufV1);
delegate_noop!(Heard: ignore ZwpLinuxBufferParamsV1);
delegate_noop!(Heard: ExtImageCaptureSourceV1);
delegate_noop!(Heard: ExtOutputImageCaptureSourceManagerV1);
delegate_noop!(Heard: ExtImageCopyCaptureManagerV1);
delegate_noop!(Heard: ExtDataControlManagerV1);
delegate_noop!(Heard: ZwpVirtualKeyboardManagerV1);
delegate_noop!(Heard: ZwpVirtualKeyboardV1);
delegate_noop!(Heard: ZwlrOutputConfigurationHeadV1);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_layout_for_text_has_a_key_for_each_character() {
        let map = keymap(&['a', '€', '\n']);
        assert!(map.contains("<K0> = 9;") && map.contains("<K2> = 11;"));
        assert!(map.contains("key <K1> { [ U20AC ] };") && map.contains("key <K2> { [ Return ] };"));
    }

    #[test]
    fn a_display_keeps_its_name_when_its_twin_goes() {
        let one = |connector: &str, serial: &str| {
            (connector.to_owned(), ["Dell".to_owned(), "U27".to_owned(), serial.to_owned()])
        };
        let ids = |all: &[Named]| all.iter().map(|one| one.id.clone()).collect::<Vec<_>>();
        let both = named(&[], vec![one("DP-1", "7"), one("DP-2", "7")]);
        assert_eq!(ids(&both), ["Dell U27 7", "Dell U27 7 DP-2"]);
        let second = named(&both, vec![one("DP-2", "7")]);
        assert_eq!(ids(&second), ["Dell U27 7 DP-2"]);
        // In whatever order they are listed when the first one is back.
        let back = named(&second, vec![one("DP-1", "7"), one("DP-2", "7")]);
        assert_eq!(ids(&back), ["Dell U27 7", "Dell U27 7 DP-2"]);
        // One that moves to another connector is still itself, and one without a number is its connector.
        assert_eq!(ids(&named(&back, vec![one("DP-3", "7")])), ["Dell U27 7"]);
        assert_eq!(ids(&named(&[], vec![one("DP-1", "0000")])), ["Dell U27 0000 DP-1"]);
    }

    #[test]
    fn copied_text_has_to_come_in_time_and_be_short() {
        let copied = |text: &'static [u8]| {
            let (read, mut write) = io::pipe().unwrap();
            thread::spawn(move || write.write_all(text));
            text_from(read, now() + 5.)
        };
        assert_eq!(copied("h\u{e9}".as_bytes()).as_deref(), Some("h\u{e9}"));
        assert_eq!(copied(&[b'a'; MAX_TEXT]).map(|text| text.len()), Some(MAX_TEXT));
        assert_eq!(copied(&[b'a'; MAX_TEXT + 1]), None);
        let (read, _write) = io::pipe().unwrap();
        assert_eq!(text_from(read, now() + 0.05), None);
    }

    #[test]
    fn shared_memory_ends_with_zero() {
        let (file, length) = shared("abc").unwrap();
        let mut bytes = [1; 8];
        assert_eq!(std::os::unix::fs::FileExt::read_at(&file, &mut bytes, 0).unwrap(), 4);
        assert_eq!((length, &bytes[..4]), (4, &b"abc\0"[..]));
    }
}
