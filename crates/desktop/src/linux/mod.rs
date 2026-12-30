//! One viewer: its captures, encoder and rate controller, which end when its connection does. The same
//! session as `desktop-helper/Sources/MeshtopDesktop/Session.swift`, for a Wayland desktop.
//!
//! A display is only captured when a picture of it can be sent. The session asks for the next one once the
//! viewer has room for it, and the compositor answers when something has changed.

mod encode;
mod gpu;
mod hold;
mod input;
mod keys;
mod modes;
mod wl;
mod work;

use std::{
    collections::VecDeque,
    io::{Read, Write},
    sync::{
        Arc,
        mpsc::{Receiver, RecvTimeoutError, Sender, SyncSender, channel, sync_channel},
    },
    thread,
    time::Duration,
};

use wayland_client::protocol::wl_buffer::WlBuffer;
use wayland_protocols::ext::{
    data_control::v1::client::ext_data_control_offer_v1::ExtDataControlOfferV1,
    image_copy_capture::v1::client::ext_image_copy_capture_session_v1::ExtImageCopyCaptureSessionV1,
};

use crate::{
    choice::{CodecChoice, Failure},
    protocol::{
        ALL_DISPLAYS, Ack, Configure, DisplayInfo, DisplaysChanged, Frame, FrameParser, Hello, InputEvent,
        ModeRequests, Stats, StreamConfig, Unavailable, VERSION, VideoHeader, encode as message, encode_json, kind,
        wheel_delta,
    },
    rate::{FINEST_QP, FLOOR, Plan, RateController, Refiner},
};
use encode::Rate;
use gpu::Place;
use hold::{Awake, Seat, Seats};
use input::Input;
use modes::Held;
use wl::{Constraints, Display, FrameEnd, Refusal, Wayland};
use work::{About, Drawn, Encoded, Job, Order, PICTURES, Trouble};

const TICK: f64 = 0.02;
/// The keys go out a few per tick, so a longer text is left to the virtual keyboard.
const MOST_STROKES: usize = 100;
/// How long nothing has to change before the picture is made sharper.
const STILL: f64 = 0.1;
/// How long a picture of several displays waits for the last of them.
const COMPLETES: f64 = 0.5;
/// A display that shows nothing for this long after a stream begins is off.
const WAKES: f64 = 1.;
/// After this long without a first picture there will be none.
const GIVES_UP: f64 = 8.;
/// So many pictures in a row that failed are no accident. They are a tenth of a second apart.
const FAILURES: u32 = 30;
/// How long the last messages may take to reach a viewer that hardly reads.
const FAREWELL: Duration = Duration::from_secs(2);
/// The reads from the viewer that wait to be heard. With more than that its pipe fills up.
const READS: usize = 8;

enum Event {
    Viewer(Vec<Frame>),
    ViewerGone,
    CompositorGone,
    Displays,
    Constraints(u32, Constraints),
    CaptureStopped(u32),
    Frame(u32, FrameEnd),
    Selection(ExtDataControlOfferV1, String),
    Copied(u32, String),
    Built(u32, Result<(), String>),
    Attached(u32, Result<Vec<WlBuffer>, String>),
    Encoded(Encoded),
}

/// A copy that a viewer asked for the text of.
#[derive(Clone, Copy)]
struct Copying {
    number: u32,
    until: f64,
}

/// The clock of the capture times, in microseconds.
fn micros() -> u64 {
    let mut now = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    // SAFETY: it writes to `now` and nothing else.
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut now) };
    now.tv_sec as u64 * 1_000_000 + now.tv_nsec as u64 / 1000
}

fn now() -> f64 {
    micros() as f64 / 1e6
}

pub fn available() -> bool {
    wl::captures()
}

/// What a viewer looks at: one display, or all of them as one picture. The bounds are in points.
struct Target {
    id: String,
    x: f64,
    y: f64,
    width: f64,
    height: f64,
    pixel_width: f64,
    pixel_height: f64,
    displays: Vec<(String, DisplayInfo)>,
}

impl Target {
    fn new(id: &str, displays: Vec<(String, DisplayInfo)>) -> Self {
        let edge = |of: fn(&DisplayInfo) -> i32| displays.iter().map(move |(_, info)| f64::from(of(info)));
        let x = edge(|info| info.x).fold(f64::INFINITY, f64::min);
        let y = edge(|info| info.y).fold(f64::INFINITY, f64::min);
        let width = edge(|info| info.x + info.width).fold(0., f64::max) - x;
        let height = edge(|info| info.y + info.height).fold(0., f64::max) - y;
        // As sharp as the sharpest display, so none of them is shown below its own pixels.
        let sharpness = |(_, info): &(_, DisplayInfo)| f64::from(info.pixel_width) / f64::from(info.width.max(1));
        let density = displays.iter().map(sharpness).fold(0., f64::max);
        let (pixel_width, pixel_height) = match &displays[..] {
            [(_, only)] => (f64::from(only.pixel_width), f64::from(only.pixel_height)),
            _ => (width * density, height * density),
        };
        Self { id: id.to_owned(), x, y, width, height, pixel_width, pixel_height, displays }
    }

    /// Changes when the captures have to begin again.
    fn layout(&self) -> Vec<(&str, i32, i32, i32, i32, i32)> {
        self.displays
            .iter()
            .map(|(name, info)| (name.as_str(), info.x, info.y, info.width, info.height, info.pixel_width))
            .collect()
    }

    fn place(&self, info: &DisplayInfo, (width, height): (u32, u32)) -> Place {
        if self.displays.len() == 1 {
            return Place { x: 0, y: 0, width, height };
        }
        let across = |points: i32| (f64::from(points) - self.x) / self.width * f64::from(width);
        let down = |points: i32| (f64::from(points) - self.y) / self.height * f64::from(height);
        Place::snapped(across(info.x), down(info.y), across(info.x + info.width), down(info.y + info.height))
    }
}

/// One display of the stream.
struct Part {
    number: u32,
    connector: String,
    place: Place,
    capture: ExtImageCopyCaptureSessionV1,
    constraints: Option<Constraints>,
    buffers: Vec<WlBuffer>,
    free: [bool; PICTURES],
    /// The time between two pictures on the display, in seconds.
    refresh: f64,
    asked: Option<usize>,
    /// The newest picture that is not encoded yet: which one, and how it is turned.
    drawn: Option<(usize, u32)>,
    has_shown: bool,
    failures: u32,
    stopped_at: Option<f64>,
}

struct Session {
    wayland: Arc<Wayland>,
    events: Sender<Event>,
    out: Sender<Vec<u8>>,
    jobs: Sender<Job>,
    is_over: bool,

    request: Option<Configure>,
    displays: Vec<Display>,
    target: Option<Target>,
    fell_back: bool,
    modes: ModeRequests,
    mode: Option<Held>,
    last_turn_at: f64,
    base: (u32, u32),
    controller: RateController,
    plan: Plan,

    build: u32,
    /// When the first picture of it was asked for.
    asked_at: Option<f64>,
    is_built: bool,
    has_woken: bool,
    size: (u32, u32),
    next_part: u32,
    parts: Vec<Part>,
    retry_at: f64,
    choice: CodecChoice,
    codec: Option<String>,
    announced: Option<StreamConfig>,

    force_key: bool,
    /// When the newest picture that waits was taken.
    pending: Option<u64>,
    has_last: bool,
    last_capture_at: f64,
    last_encode_at: f64,
    encoding: u32,
    /// How much of the picture is new since the last frame.
    changed_pixels: u32,
    refiner: Refiner,
    is_refining: bool,
    sequence: u32,

    input: Option<Input>,
    copying: Option<Copying>,
    copies: u32,
    inputs: VecDeque<(u32, u64)>,
    last_stats: Option<Stats>,
    last_stats_at: f64,
    seats: Seats,
    last_seat_at: f64,
}

pub fn stream() {
    let (events, heard) = channel();
    let (out, writes) = channel::<Vec<u8>>();
    let (written, all_written) = channel::<()>();
    let viewer = events.clone();
    thread::spawn(move || {
        let _written = written;
        let mut stdout = std::io::stdout().lock();
        for bytes in writes {
            // Flushed for each message: a frame held back in a buffer is a frame shown late.
            if stdout.write_all(&bytes).and_then(|()| stdout.flush()).is_err() {
                let _ = viewer.send(Event::ViewerGone);
                return;
            }
        }
    });
    let refuse = |reason, displays: Vec<Display>| {
        let displays: Vec<_> = displays.into_iter().map(|display| display.info).collect();
        let displays = Some(&displays[..]).filter(|displays| !displays.is_empty());
        let _ = out.send(encode_json(kind::UNAVAILABLE, &Unavailable { reason, detail: None, displays }));
    };
    let mut has_let_go = true;
    match Wayland::open(events.clone()) {
        Err(Refusal { reason, displays }) => refuse(reason, displays),
        // A session behind another one is not drawn at all.
        Ok(_) if Seats::new().own() == Seat::Hidden => refuse("not_on_screen", Vec::new()),
        Ok(wayland) => has_let_go = serve(Arc::new(wayland), events, &heard, &out),
    }
    drop(out);
    let _ = all_written.recv_timeout(FAREWELL);
    if !has_let_go {
        // The driver's own end would take away what the other thread still uses.
        // SAFETY: nothing of this process runs after it.
        unsafe { libc::_exit(0) };
    }
}

/// Whether the GPU and the encoder have been let go of at the end of it.
fn serve(wayland: Arc<Wayland>, events: Sender<Event>, heard: &Receiver<Event>, out: &Sender<Vec<u8>>) -> bool {
    let (jobs, orders) = channel();
    let (working, worked) = channel::<()>();
    {
        let (wayland, events) = (wayland.clone(), events.clone());
        thread::spawn(move || {
            let _working = working;
            work::run(wayland, orders, events);
        });
    }
    // The orders end with the session, and the thread with the orders.
    attend(Session::new(wayland, events.clone(), out.clone(), jobs), events, heard);
    worked.recv_timeout(FAREWELL) == Err(RecvTimeoutError::Disconnected)
}

fn attend(mut session: Session, events: Sender<Event>, heard: &Receiver<Event>) {
    let _awake = Awake::new();
    if session.displays.is_empty() {
        return session.refuse("no_display", None);
    }
    let displays = session.infos();
    session.send(encode_json(kind::HELLO, &Hello { version: VERSION, displays: &displays, loss_reports: true }));
    let (room, taken) = sync_channel(READS);
    thread::spawn(move || read(&events, &room));
    let mut ticks_at = now();
    while !session.is_over {
        let wait = session.next_ask().map_or(ticks_at, |ask| ask.min(ticks_at)) - now();
        match heard.recv_timeout(Duration::from_secs_f64(wait.max(0.))) {
            Ok(event) => {
                let is_read = matches!(event, Event::Viewer(_));
                session.hear(event);
                if is_read {
                    let _ = taken.try_recv();
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
        if !session.is_over && now() >= ticks_at {
            session.tick();
            ticks_at = now() + TICK;
        }
        if session.is_over {
            break;
        }
        session.ask();
    }
    session.close();
}

fn read(events: &Sender<Event>, room: &SyncSender<()>) {
    let mut stdin = std::io::stdin().lock();
    let mut parser = FrameParser::default();
    let mut buffer = vec![0; 64 * 1024];
    while let Ok(count @ 1..) = stdin.read(&mut buffer) {
        let Ok(frames) = parser.push(&buffer[..count]) else { break };
        if room.send(()).is_err() || events.send(Event::Viewer(frames)).is_err() {
            return;
        }
    }
    let _ = events.send(Event::ViewerGone);
}

fn even(value: f64) -> u32 {
    ((value / 2.) as u32 * 2).max(2)
}

impl Session {
    fn new(wayland: Arc<Wayland>, events: Sender<Event>, out: Sender<Vec<u8>>, jobs: Sender<Job>) -> Self {
        Self {
            displays: wayland.displays(),
            wayland,
            events,
            out,
            jobs,
            is_over: false,
            request: None,
            target: None,
            fell_back: false,
            modes: ModeRequests::default(),
            mode: None,
            last_turn_at: 0.,
            base: (0, 0),
            controller: RateController::new(1, 60),
            plan: Plan { bitrate: FLOOR, fps: 30, scale: 1. },
            build: 0,
            asked_at: None,
            is_built: false,
            has_woken: false,
            size: (0, 0),
            next_part: 0,
            parts: Vec::new(),
            retry_at: 0.,
            choice: CodecChoice::new(),
            codec: None,
            announced: None,
            force_key: true,
            pending: None,
            has_last: false,
            last_capture_at: 0.,
            last_encode_at: 0.,
            encoding: 0,
            changed_pixels: 0,
            refiner: Refiner::new(1),
            is_refining: false,
            sequence: 0,
            input: None,
            copying: None,
            copies: 0,
            inputs: VecDeque::new(),
            last_stats: None,
            last_stats_at: 0.,
            seats: Seats::new(),
            last_seat_at: now(),
        }
    }

    fn infos(&self) -> Vec<DisplayInfo> {
        self.displays.iter().map(|display| display.info.clone()).collect()
    }

    /// Nothing follows what ended the stream.
    fn send(&self, bytes: Vec<u8>) {
        if !self.is_over {
            let _ = self.out.send(bytes);
        }
    }

    fn refuse(&mut self, reason: &str, detail: Option<&str>) {
        self.send(encode_json(kind::UNAVAILABLE, &Unavailable { reason, detail, displays: None }));
        self.is_over = true;
    }

    fn close(&mut self) {
        if let Some(input) = &mut self.input {
            input.release_all();
        }
        self.drop_parts();
        if let Some(held) = self.mode.take() {
            held.release(&self.wayland);
        }
        self.wayland.flush();
    }

    fn drop_parts(&mut self) {
        self.parts.drain(..).for_each(|part| part.capture.destroy());
    }

    fn part(&mut self, number: u32) -> Option<&mut Part> {
        self.parts.iter_mut().find(|part| part.number == number)
    }

    fn hear(&mut self, event: Event) {
        match event {
            Event::Viewer(frames) => frames.into_iter().for_each(|frame| self.receive(&frame)),
            Event::ViewerGone => self.is_over = true,
            Event::CompositorGone => self.refuse("capture_stopped", None),
            Event::Displays => self.look_at_displays(),
            Event::Constraints(number, constraints) => {
                let Some(part) = self.part(number) else { return };
                if part.constraints.is_some() {
                    // What it is drawn into no longer fits it.
                    return self.build();
                }
                part.constraints = Some(constraints.clone());
                let _ = self.jobs.send(Job::Attach { part: number, constraints });
            }
            Event::CaptureStopped(number) => {
                if let Some(part) = self.part(number) {
                    part.stopped_at = Some(now());
                }
            }
            Event::Frame(number, end) => self.captured(number, end),
            Event::Selection(offer, kind) => {
                // Only what the viewer asked to copy ever leaves this machine.
                if let Some(copying) = self.copying {
                    self.wayland.read(&offer, kind, copying, self.events.clone());
                }
                offer.destroy();
            }
            Event::Copied(number, text) => {
                // The tick that forgets a request comes some time after its end.
                if self.copying.take_if(|copying| copying.number == number).is_some_and(|copying| now() < copying.until)
                {
                    self.send(message(kind::CLIPBOARD, text.as_bytes()));
                }
            }
            Event::Built(build, outcome) if build == self.build => match outcome {
                Ok(()) => self.is_built = true,
                Err(reason) => {
                    let outcome = self.choice.encoder_failed();
                    self.settle(outcome, &reason);
                }
            },
            Event::Built(..) => {}
            Event::Attached(number, outcome) => {
                let Some(part) = self.part(number) else { return };
                match outcome {
                    Ok(buffers) => part.buffers = buffers,
                    Err(failure) => self.refuse("capture", Some(&failure)),
                }
            }
            Event::Encoded(encoded) => self.encoded(encoded),
        }
    }

    fn receive(&mut self, frame: &Frame) {
        if self.is_over {
            return;
        }
        match frame.kind {
            kind::CONFIGURE => {
                if let Ok(next) = serde_json::from_slice(&frame.payload) {
                    self.apply(next);
                }
            }
            kind::ACK => {
                if let Some(ack) = Ack::parse(&frame.payload) {
                    self.controller.acknowledged(ack.sequence, ack.decode_queue, ack.loss, now());
                    self.try_encode();
                }
            }
            kind::INPUT => {
                if let Ok(event) = serde_json::from_slice(&frame.payload) {
                    self.handle(&event);
                }
            }
            kind::KEYFRAME => self.renew(),
            _ => {}
        }
    }

    /// Sends the picture again, as one that needs none before it.
    fn renew(&mut self) {
        self.force_key = true;
        if self.pending.is_none() && self.has_last {
            self.pending = Some(micros());
        }
        self.try_encode();
    }

    fn apply(&mut self, next: Configure) {
        if next.view_only {
            self.copying = None;
            if let Some(input) = &mut self.input {
                input.release_all();
            }
        } else if self.input.is_none() {
            // Made only once the viewer wants control: watching needs no devices.
            self.input = Input::new(now()).ok();
        }
        let before = self.choice.codec;
        self.choice.request(next.codecs());
        let is_first = self.request.replace(next).is_none();
        self.reconcile(is_first || before != self.choice.codec);
    }

    fn settle(&mut self, outcome: Failure, reason: &str) {
        match outcome {
            Failure::Retry => {}
            Failure::Switched => self.reconcile(true),
            Failure::Exhausted => self.refuse("encoder", Some(reason)),
        }
    }

    fn look_at_displays(&mut self) {
        let fresh = self.wayland.displays();
        let is_same = fresh.iter().map(|one| &one.info).eq(self.displays.iter().map(|one| &one.info));
        let has_stopped = self.parts.is_empty() || self.parts.iter().any(|part| part.stopped_at.is_some());
        if fresh.is_empty() {
            return;
        }
        if is_same {
            // A display that was gone for a moment is another one to the compositor.
            return if has_stopped {
                self.reconcile(true)
            };
        }
        self.displays = fresh;
        self.send(encode_json(kind::DISPLAYS, &DisplaysChanged { displays: &self.infos() }));
        self.reconcile(has_stopped);
    }

    /// Brings the display, its mode, the captures and the encoder in line with what was asked.
    fn reconcile(&mut self, anew: bool) {
        let Some(request) = self.request.clone() else { return };
        let all = request.display.as_deref() == Some(ALL_DISPLAYS);
        let asked = self.displays.iter().find(|one| request.display.as_ref().is_some_and(|id| one.is(id)));
        self.fell_back = request.display.is_some() && !all && asked.is_none();
        let Some(chosen) = asked.or(self.displays.first()) else { return };
        let (id, connector) = (chosen.info.id.clone(), chosen.connector.clone());
        let (wayland, held) = (&self.wayland, &mut self.mode);
        // A display is gone while someone else changes its mode. Whoever is in line for it stays there.
        let is_in_line = self.fell_back && request.mode.is_some() && !request.view_only;
        let is_in_line = is_in_line && held.as_ref().is_some_and(Held::waits);
        // The compositor says when it has changed the mode, which comes back here.
        let set = |mode| {
            let before = held.take();
            let is_same_display = before.as_ref().is_some_and(|before| before.is_on(&connector));
            if let Some(mode) = mode {
                let next = if is_same_display {
                    before.and_then(|held| held.switch(wayland, mode))
                } else {
                    if let Some(before) = before {
                        before.release(wayland);
                    }
                    Held::new(wayland, &connector, mode)
                };
                *held = next;
            } else if let Some(before) = before {
                before.release(wayland);
            }
            true
        };
        if !is_in_line {
            self.modes.update(&request, &id, self.fell_back, now(), set);
        }
        let of = |display: &Display| (display.connector.clone(), display.info.clone());
        let target = if all && self.displays.len() > 1 {
            Target::new(ALL_DISPLAYS, self.displays.iter().map(of).collect())
        } else {
            let chosen = self.displays.iter().filter(|one| one.info.id == id).take(1);
            Target::new(&id, chosen.map(of).collect())
        };
        let factor = match request.scale.as_str() {
            "native" => 1.,
            "fit" => {
                let width = f64::from(request.viewport.width.max(1)) / target.pixel_width;
                (f64::from(request.viewport.height.max(1)) / target.pixel_height).min(width).min(1.)
            }
            _ => request.scale_factor(),
        };
        let largest = encode::largest(self.choice.codec);
        let factor = factor.min(largest.0 / target.pixel_width).min(largest.1 / target.pixel_height);
        let size = (even(target.pixel_width * factor), even(target.pixel_height * factor));
        if size != self.base {
            self.base = size;
            self.controller.resize(size.0 * size.1);
            self.plan = self.controller.plan(now(), false);
        }
        let moved = self.target.as_ref().is_none_or(|before| before.layout() != target.layout());
        self.target = Some(target);
        if anew || moved || self.scaled() != self.size {
            self.build();
        }
        if self.announce() {
            // The viewer may begin again with it.
            self.renew();
        }
    }

    fn scaled(&self) -> (u32, u32) {
        let scaled = |pixels: u32| even(f64::from(pixels) * self.plan.scale);
        (scaled(self.base.0), scaled(self.base.1))
    }

    /// Begins the captures and the encoder again, at the size that is wanted now.
    fn build(&mut self) {
        let Some(target) = &self.target else { return };
        let size = self.scaled();
        let wanted: Vec<_> =
            target.displays.iter().map(|(connector, info)| (connector.clone(), target.place(info, size))).collect();
        self.drop_parts();
        self.build += 1;
        self.size = size;
        (self.asked_at, self.is_built, self.has_woken, self.encoding) = (None, false, false, 0);
        (self.codec, self.is_refining, self.force_key) = (None, false, true);
        (self.pending, self.has_last, self.changed_pixels) = (None, false, 0);
        self.refiner = Refiner::new(size.0 * size.1);
        let rate = Rate { bitrate: self.plan.bitrate, fps: self.plan.fps };
        let _ = self.jobs.send(Job::Build { build: self.build, size, codec: self.choice.codec, rate });
        for (connector, place) in wanted {
            let number = self.next_part;
            self.next_part += 1;
            let Some(capture) = self.wayland.capture(&connector, number) else {
                // The news of that is on its way, and begins it again with the displays there are.
                return self.drop_parts();
            };
            let rate = self.wayland.mode(&connector).map(|(_, rate)| rate.max(1_000));
            let refresh = rate.map_or(0., |rate| 1_000. / f64::from(rate));
            self.parts.push(Part {
                number,
                connector,
                place,
                capture,
                constraints: None,
                buffers: Vec::new(),
                free: [true; PICTURES],
                refresh,
                asked: None,
                drawn: None,
                has_shown: false,
                failures: 0,
                stopped_at: None,
            });
        }
    }

    /// The stream's description, sent again whenever any of it changes. Whether it was.
    fn announce(&mut self) -> bool {
        let (Some(target), Some(codec), Some(request)) = (&self.target, &self.codec, &self.request) else {
            return false;
        };
        let next = StreamConfig {
            display: target.id.clone(),
            width: self.size.0,
            height: self.size.1,
            codec: codec.clone(),
            input: request.view_only || self.input.is_some(),
            fell_back: self.fell_back,
        };
        if self.announced.as_ref() == Some(&next) {
            return false;
        }
        self.send(encode_json(kind::CONFIG, &next));
        self.announced = Some(next);
        true
    }

    /// When the next picture may be asked for. None while something else has to happen first.
    fn next_ask(&self) -> Option<f64> {
        let could = self.is_built && self.encoding < 2 && self.controller.can_send(now());
        let wanted = self.parts.iter().filter(|part| could && self.wants(part));
        wanted.map(|part| self.ask_at(part)).reduce(f64::min)
    }

    /// The compositor has to know before it draws. Asked for when a frame is due, every second refresh is missed.
    fn ask_at(&self, part: &Part) -> f64 {
        (self.next_encode() - part.refresh / 2.).max(self.retry_at)
    }

    /// A display that is not in the picture yet does not wait for the others to be encoded.
    fn wants(&self, part: &Part) -> bool {
        let is_ready = !part.buffers.is_empty() && part.asked.is_none() && part.free.contains(&true);
        is_ready && part.stopped_at.is_none() && (self.pending.is_none() || !part.has_shown)
    }

    fn next_encode(&self) -> f64 {
        self.last_encode_at + 1. / f64::from(self.plan.fps) - 0.004
    }

    fn ask(&mut self) {
        let now = now();
        if self.next_ask().is_none_or(|at| at > now) {
            return;
        }
        let wanted: Vec<_> = self.parts.iter().map(|part| self.wants(part) && self.ask_at(part) <= now).collect();
        for (part, _) in self.parts.iter_mut().zip(wanted).filter(|(_, is_wanted)| *is_wanted) {
            let Some(constraints) = &part.constraints else { continue };
            let Some(slot) = part.free.iter().position(|is_free| *is_free) else { continue };
            let Some(buffer) = part.buffers.get(slot) else { continue };
            part.free[slot] = false;
            part.asked = Some(slot);
            self.asked_at.get_or_insert(now);
            self.wayland.ask(&part.capture, buffer, constraints.size, part.number);
        }
    }

    fn captured(&mut self, number: u32, end: FrameEnd) {
        let Some(part) = self.part(number) else { return };
        let Some(slot) = part.asked.take() else { return };
        match end {
            FrameEnd::Ready { micros, transform, changed } => {
                let whole = part.constraints.as_ref().map_or(1, |known| known.size.0 * known.size.1).max(1);
                let area = f64::from(part.place.width) * f64::from(part.place.height);
                let changed = (f64::from(changed) / f64::from(whole)).min(1.) * area;
                if let Some((older, _)) = part.drawn.replace((slot, transform)) {
                    part.free[older] = true;
                }
                part.has_shown = true;
                part.failures = 0;
                // The oldest of what waits is what a frame is late by.
                self.pending.get_or_insert(micros);
                self.last_capture_at = now();
                self.changed_pixels = self.changed_pixels.saturating_add(changed as u32);
                self.try_encode();
            }
            FrameEnd::Constraints => part.free[slot] = true,
            FrameEnd::Failed => {
                part.free[slot] = true;
                part.failures += 1;
                if part.failures >= FAILURES {
                    let detail = format!("no picture of {} can be taken", part.connector);
                    return self.refuse("capture_stopped", Some(&detail));
                }
                self.retry_at = now() + 0.1;
            }
        }
    }

    fn set_rate(&self, bitrate: u32, fps: u32) {
        let _ = self.jobs.send(Job::Rate(Rate { bitrate, fps }));
    }

    fn try_encode(&mut self) {
        let Some(micros) = self.pending else { return };
        let now = now();
        // One display that shows nothing must not keep the others from the viewer.
        let is_whole =
            self.has_last || self.parts.iter().all(|part| part.has_shown) || now - self.last_capture_at > COMPLETES;
        if !self.is_built || !is_whole || self.encoding >= 2 || !self.controller.can_send(now) {
            return;
        }
        if now < self.next_encode() {
            return;
        }
        self.pending = None;
        if self.is_refining {
            self.is_refining = false;
            self.set_rate(self.plan.bitrate, self.plan.fps);
        }
        self.submit(micros, false, now);
    }

    fn submit(&mut self, micros: u64, refine: bool, now: f64) {
        let key = std::mem::take(&mut self.force_key);
        let (finest, changed) = if refine {
            (FINEST_QP, 0)
        } else {
            self.refiner.picture_changed();
            let whole = self.size.0 * self.size.1;
            let changed = std::mem::take(&mut self.changed_pixels).min(whole);
            let changed = if key { whole } else { changed };
            (self.controller.finest_qp(changed, now), changed)
        };
        if key {
            // The quantizer holds its size. Held to the link's rate as well, the encoder pays for it with a run of
            // almost empty repeats.
            self.is_refining = true;
            self.set_rate(Refiner::BITRATE, self.refine_fps());
        }
        let applied = self.inputs.iter().rev().find(|(_, at)| *at <= micros);
        let about = About {
            sequence: self.sequence,
            key,
            refine,
            micros,
            input_sequence: applied.map_or(0, |(number, _)| *number),
            finest,
            changed,
        };
        self.sequence = self.sequence.wrapping_add(1);
        let take = |part: &mut Part| {
            let (slot, transform) = part.drawn.take()?;
            Some(Drawn { part: part.number, slot, transform, place: part.place })
        };
        let drawn = self.parts.iter_mut().filter_map(take).collect();
        self.has_last = true;
        self.last_encode_at = now;
        self.encoding += 1;
        let _ = self.jobs.send(Job::Encode(Order { build: self.build, about, drawn }));
    }

    fn encoded(&mut self, Encoded { build, about, drawn, frame }: Encoded) {
        // Nothing of an older one is left here.
        if build != self.build {
            return;
        }
        self.encoding -= 1;
        for one in drawn {
            if let Some(part) = self.part(one.part) {
                part.free[one.slot] = true;
            }
        }
        let frame = match frame {
            Ok(frame) if frame.bytes.is_empty() => {
                self.lost(about);
                let outcome = self.choice.picture_dropped();
                return self.settle(outcome, "the encoder gives no video");
            }
            Ok(frame) if frame.is_shown(self.codec.is_some()) => Ok(frame),
            Ok(_) => {
                self.force_key = true;
                Err("the video has no parameter sets".to_owned())
            }
            Err(Trouble::Gpu(reason)) => return self.refuse("capture", Some(&reason)),
            Err(Trouble::Encoder(reason)) => Err(reason),
        };
        let frame = match frame {
            Ok(frame) => frame,
            Err(reason) => {
                self.lost(about);
                let outcome = self.choice.picture_failed();
                return self.settle(outcome, &reason);
            }
        };
        self.choice.encoded();
        if frame.codec.is_some() {
            self.codec = frame.codec;
            self.announce();
        }
        let header = VideoHeader {
            key: frame.is_key,
            refine: about.refine,
            sequence: about.sequence,
            capture_micros: about.micros,
            input_sequence: about.input_sequence,
        };
        let bytes = [&header.encoded()[..], &frame.bytes].concat();
        self.controller.frame_sent(about.sequence, bytes.len(), now());
        self.send(message(kind::VIDEO, &bytes));
        if about.refine {
            self.refiner.repeated(frame.bytes.len());
        } else if !frame.is_key {
            self.controller.picture_encoded(bytes.len(), about.changed, about.finest, now());
        }
        self.try_encode();
    }

    /// A picture that did not become video is tried again, but never after a newer one that went to the encoder
    /// meanwhile. A key frame that got lost is owed for whatever picture is the newest.
    fn lost(&mut self, about: About) {
        self.force_key |= about.key;
        self.changed_pixels = self.changed_pixels.saturating_add(about.changed);
        let is_newest = about.sequence.wrapping_add(1) == self.sequence;
        if self.pending.is_none() && (self.force_key || !about.refine && is_newest) {
            self.pending = Some(if is_newest { about.micros } else { micros() });
        }
    }

    fn tick(&mut self) {
        let now = now();
        self.copying.take_if(|copying| now >= copying.until);
        if let Some(input) = &mut self.input {
            input.settle(now, |text| self.wayland.write(text));
        }
        if self.request.is_none() {
            return;
        }
        self.controller.tick(now);
        let next = self.controller.plan(now, now - self.last_capture_at > 0.5);
        if next != self.plan {
            let is_rescaled = next.scale != self.plan.scale;
            self.plan = next;
            if is_rescaled {
                self.build();
            } else if !self.is_refining {
                self.set_rate(next.bitrate, next.fps);
            }
        }
        let stats = Stats { bitrate: self.plan.bitrate, fps: self.plan.fps, scale: self.plan.scale };
        if self.last_stats != Some(stats) && now - self.last_stats_at >= 0.5 {
            (self.last_stats, self.last_stats_at) = (Some(stats), now);
            self.send(encode_json(kind::STATS, &stats));
        }
        self.try_encode();
        self.refine(now);
        self.watch(now);
        if now - self.last_turn_at >= 0.5 {
            self.last_turn_at = now;
            if let Some(refused) = self.mode.take_if(|held| !held.take_turn(&self.wayland)) {
                refused.release(&self.wayland);
            }
        }
        if self.modes.deferred {
            self.reconcile(false);
        }
    }

    /// Fewer, larger frames: the whole rate goes into detail instead of into motion.
    fn refine_fps(&self) -> u32 {
        (self.plan.fps / 2).clamp(10, 30)
    }

    /// A picture that stopped moving is encoded again a few times: with nothing new to describe, the encoder
    /// spends those frames on detail, so text ends up sharp at any bitrate.
    fn refine(&mut self, now: f64) {
        let fps = self.refine_fps();
        let is_still = self.pending.is_none() && now - self.last_capture_at > STILL;
        let is_due = now - self.last_encode_at >= 1. / f64::from(fps) - 0.004;
        let is_free = self.encoding == 0 && self.controller.can_send(now);
        if !is_still || !is_due || !is_free || !self.has_last || !self.refiner.wants_repeat {
            return;
        }
        if !self.is_refining {
            self.is_refining = true;
            self.set_rate(Refiner::BITRATE, fps);
        }
        self.submit(micros(), true, now);
    }

    /// Notices what leaves a viewer without a picture.
    fn watch(&mut self, now: f64) {
        if self.parts.iter().any(|part| part.stopped_at.is_some_and(|at| now - at > 1.)) {
            return self.refuse("capture_stopped", None);
        }
        if now - self.last_seat_at >= 2. {
            self.last_seat_at = now;
            if self.seats.own() == Seat::Hidden {
                return self.refuse("not_on_screen", None);
            }
        }
        if self.parts.iter().all(|part| part.has_shown) {
            return;
        }
        let Some(asked_at) = self.asked_at else { return };
        let waited = now - asked_at;
        if waited > WAKES && !self.has_woken {
            self.has_woken = true;
            // Not for one who only watches: that never presses a key here.
            if let Some(input) = self.input.as_mut().filter(|_| self.request.as_ref().is_some_and(|r| !r.view_only)) {
                input.wake();
            }
        }
        if waited > GIVES_UP && !self.has_last {
            let missing = self.parts.iter().find(|part| !part.has_shown).map(|part| part.connector.clone());
            self.refuse("not_on_screen", missing.map(|name| format!("{name} shows nothing, or is locked")).as_deref());
        }
    }

    fn handle(&mut self, event: &InputEvent) {
        if let Some(number) = event.n {
            self.inputs.push_back((number, micros()));
            if self.inputs.len() > 64 {
                self.inputs.pop_front();
            }
        }
        // Enforced here, on the host: a viewer that is view only cannot inject whatever it sends.
        if self.request.as_ref().is_none_or(|request| request.view_only) {
            return;
        }
        let (Some(input), Some(target)) = (&mut self.input, &self.target) else { return };
        match event.t.as_str() {
            "p" => {
                let share = |value: Option<f64>| value.filter(|value| value.is_finite()).unwrap_or(0.).clamp(0., 1.);
                let x = target.x + share(event.x) * (target.width - 1.);
                let y = target.y + share(event.y) * (target.height - 1.);
                input.pointer(across_desktop(&self.displays, x, y), event.b.unwrap_or(0));
            }
            "w" => input.wheel(wheel_delta(event.dx), wheel_delta(event.dy)),
            "k" => {
                let (Some(code), down) = (&event.code, event.down == Some(true)) else { return };
                if event.copy_selection == Some(true) && code == "KeyC" && down && input.is_command_down() {
                    self.copies = self.copies.wrapping_add(1);
                    self.copying = Some(Copying { number: self.copies, until: now() + 1. });
                }
                input.key(code, down);
            }
            "t" => {
                let Some(text) = event.typed_text() else { return };
                match self.wayland.keys_for(&text) {
                    // Real keys also reach what takes no other text, such as the lock screen.
                    Some(strokes) if strokes.len() <= MOST_STROKES || !self.wayland.writes() => input.write(&strokes),
                    _ => input.write_text(text),
                }
                input.settle(now(), |text| self.wayland.write(text));
            }
            "c" => {
                self.copying = None;
                if let Some(text) = event.bounded_text() {
                    self.wayland.set_clipboard(text);
                }
            }
            _ => {}
        }
    }
}

/// A place as a share of the whole desktop, which is what an absolute pointer moves over.
fn across_desktop(displays: &[Display], x: f64, y: f64) -> (f64, f64) {
    let infos = || displays.iter().map(|display| &display.info);
    let left = infos().map(|info| info.x).min().unwrap_or(0);
    let top = infos().map(|info| info.y).min().unwrap_or(0);
    let right = infos().map(|info| info.x + info.width).max().unwrap_or(1);
    let bottom = infos().map(|info| info.y + info.height).max().unwrap_or(1);
    let share = |at: f64, from: i32, to: i32| (at - f64::from(from)) / f64::from((to - from).max(1));
    (share(x, left, right), share(y, top, bottom))
}
