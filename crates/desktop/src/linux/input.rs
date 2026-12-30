//! A keyboard and a pointer that the kernel makes for this program (uinput). To the desktop they are real
//! ones, so shortcuts, dialogs and the lock screen take them too.

use std::{
    collections::{BTreeSet, VecDeque},
    fs::{File, OpenOptions},
    io::{self, Write},
    mem::size_of,
    os::fd::AsRawFd,
};

use super::keys::{self, LEFT_SHIFT, RIGHT_ALT, Stroke};

const EV_KEY: u16 = 1;
const EV_REL: u16 = 2;
const EV_ABS: u16 = 3;
const REL_HWHEEL: u16 = 6;
const REL_WHEEL: u16 = 8;
const REL_WHEEL_FINE: u16 = 11;
const REL_HWHEEL_FINE: u16 = 12;
/// By the bit that each has in the viewer's messages: left, right and middle.
const BUTTONS: [u16; 3] = [0x110, 0x111, 0x112];
const FURTHEST: i32 = 65_535;
/// What the desktop needs to find a new device. Events before that are lost.
const SETTLES: f64 = 0.5;
/// How many events go out at once. The kernel keeps 64 for a desktop that is slow to read them, and throws all
/// of them away when there are more.
const LOT: usize = 24;
/// The pixels that browsers scroll for a notch, and what the kernel counts for one.
const NOTCH: (f64, f64) = (100., 120.);

pub struct Input {
    keyboard: File,
    pointer: File,
    held: BTreeSet<u16>,
    buttons: u32,
    /// What is left of a notch, in each direction.
    turned: [f64; 2],
    ready_at: f64,
    waiting: VecDeque<Step>,
    /// The keys and buttons that the desktop has down, by whether they are the keyboard's.
    down: BTreeSet<(bool, u16)>,
}

type Entry = (u16, u16, i32);

enum Step {
    Events(bool, Vec<Entry>),
    /// Text for the virtual keyboard, which waits for the keys before it.
    Text(String),
}

#[repr(C)]
struct Setup {
    bus: u16,
    vendor: u16,
    product: u16,
    version: u16,
    name: [u8; 80],
    effects: u32,
}

#[repr(C)]
struct Axis {
    code: u16,
    value: i32,
    least: i32,
    most: i32,
    fuzz: i32,
    flat: i32,
    resolution: i32,
}

fn tell<T>(file: &File, number: u64, value: *const T) -> io::Result<()> {
    const WRITES: u64 = 1;
    let number = WRITES << 30 | (size_of::<T>() as u64) << 16 | (b'U' as u64) << 8 | number;
    // SAFETY: the number has the size of what it points to in it.
    let status = unsafe { libc::ioctl(file.as_raw_fd(), number as _, value) };
    if status < 0 { Err(io::Error::last_os_error()) } else { Ok(()) }
}

/// Makes a device with these kinds of events and their codes.
fn device(name: &str, kinds: &[(u16, &[u16])]) -> io::Result<File> {
    const CREATE: u64 = (b'U' as u64) << 8 | 1;
    let file = OpenOptions::new().write(true).open("/dev/uinput")?;
    // These take a number where others take an address.
    let allow = |list: u64, code: u16| tell(&file, list, usize::from(code) as *const i32);
    for (kind, codes) in kinds {
        allow(100, *kind)?;
        for code in *codes {
            allow(100 + u64::from(*kind), *code)?;
            if *kind == EV_ABS {
                let axis = Axis { code: *code, value: 0, least: 0, most: FURTHEST, fuzz: 0, flat: 0, resolution: 0 };
                tell(&file, 4, &axis)?;
            }
        }
    }
    const VIRTUAL: u16 = 6;
    let mut setup = Setup { bus: VIRTUAL, vendor: 0, product: 0, version: 1, name: [0; 80], effects: 0 };
    setup.name[..name.len()].copy_from_slice(name.as_bytes());
    tell(&file, 3, &setup)?;
    // SAFETY: it takes no argument.
    if unsafe { libc::ioctl(file.as_raw_fd(), CREATE as _) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(file)
}

impl Input {
    pub fn new(now: f64) -> io::Result<Self> {
        let keys: Vec<_> = keys::all().collect();
        let wheels = [REL_HWHEEL, REL_WHEEL, REL_WHEEL_FINE, REL_HWHEEL_FINE];
        Ok(Self {
            keyboard: device("Meshtop Desktop Keyboard", &[(EV_KEY, &keys)])?,
            pointer: device("Meshtop Desktop Pointer", &[(EV_KEY, &BUTTONS), (EV_REL, &wheels), (EV_ABS, &[0, 1])])?,
            held: BTreeSet::new(),
            buttons: 0,
            turned: [0.; 2],
            ready_at: now + SETTLES,
            waiting: VecDeque::new(),
            down: BTreeSet::new(),
        })
    }

    fn send(&mut self, by_keyboard: bool, entries: Vec<Entry>) {
        if self.ready_at > 0. || !self.waiting.is_empty() {
            self.waiting.push_back(Step::Events(by_keyboard, entries));
        } else {
            self.emit(by_keyboard, &entries);
        }
    }

    fn emit(&mut self, by_keyboard: bool, entries: &[Entry]) {
        let mut bytes = Vec::with_capacity((entries.len() + 1) * 24);
        for (kind, code, value) in entries.iter().chain(&[(0, 0, 0)]) {
            // The kernel fills in the time.
            bytes.extend_from_slice(&[0; size_of::<libc::timeval>()]);
            bytes.extend_from_slice(&kind.to_ne_bytes());
            bytes.extend_from_slice(&code.to_ne_bytes());
            bytes.extend_from_slice(&value.to_ne_bytes());
            match (*kind, *value) {
                (EV_KEY, 0) => _ = self.down.remove(&(by_keyboard, *code)),
                (EV_KEY, _) => _ = self.down.insert((by_keyboard, *code)),
                _ => {}
            }
        }
        let device = if by_keyboard { &mut self.keyboard } else { &mut self.pointer };
        // It fails only when the device is gone, and then there is nobody to tell.
        let _ = device.write_all(&bytes);
    }

    /// Sends the next of what waits, once the desktop knows the devices. Text goes to `write`.
    pub fn settle(&mut self, now: f64, write: impl Fn(&str)) {
        if now < self.ready_at {
            return;
        }
        self.ready_at = 0.;
        let mut sent = 0;
        while sent < LOT {
            match self.waiting.pop_front() {
                Some(Step::Events(by_keyboard, entries)) => {
                    self.emit(by_keyboard, &entries);
                    sent += entries.len() + 1;
                }
                Some(Step::Text(text)) => write(&text),
                None => return,
            }
        }
    }

    /// Moves the pointer to a place on the desktop, both from 0 to 1, with these buttons down.
    pub fn pointer(&mut self, (x, y): (f64, f64), buttons: u32) {
        let place = |share: f64| (share.clamp(0., 1.) * f64::from(FURTHEST)).round() as i32;
        let changed = buttons ^ std::mem::replace(&mut self.buttons, buttons);
        self.send(false, vec![(EV_ABS, 0, place(x)), (EV_ABS, 1, place(y))]);
        let of = |bit: usize| (EV_KEY, BUTTONS[bit], i32::from(buttons & 1 << bit != 0));
        let presses: Vec<_> = (0..BUTTONS.len()).filter(|bit| changed & 1 << bit != 0).map(of).collect();
        if !presses.is_empty() {
            self.send(false, presses);
        }
    }

    /// Scrolls by pixels, as a browser counts them: down and to the right is more.
    pub fn wheel(&mut self, dx: f64, dy: f64) {
        let mut entries = Vec::new();
        let ways = [(dx, REL_HWHEEL, REL_HWHEEL_FINE), (-dy, REL_WHEEL, REL_WHEEL_FINE)];
        for ((pixels, whole, fine), turned) in ways.into_iter().zip(&mut self.turned) {
            let step = pixels / NOTCH.0 * NOTCH.1;
            let before = *turned;
            *turned += step;
            let (fine_steps, notches) = (turned.trunc() - before.trunc(), (*turned / NOTCH.1).trunc());
            if fine_steps != 0. {
                entries.push((EV_REL, fine, fine_steps as i32));
            }
            if notches != 0. {
                entries.push((EV_REL, whole, notches as i32));
            }
            *turned -= notches * NOTCH.1;
        }
        if !entries.is_empty() {
            self.send(false, entries);
        }
    }

    pub fn key(&mut self, code: &str, down: bool) {
        let Some(key) = keys::key(code) else { return };
        let changed = if down { self.held.insert(key) } else { self.held.remove(&key) };
        // The desktop repeats a key that stays down by itself.
        if changed {
            self.send(true, vec![(EV_KEY, key, i32::from(down))]);
        }
    }

    /// A key that does nothing by itself, which turns the displays on.
    pub fn wake(&mut self) {
        self.send(true, vec![(EV_KEY, LEFT_SHIFT, 1)]);
        self.send(true, vec![(EV_KEY, LEFT_SHIFT, 0)]);
    }

    /// Whether Control or Super is down, on either side.
    pub fn is_command_down(&self) -> bool {
        ["ControlLeft", "ControlRight", "MetaLeft", "MetaRight"]
            .into_iter()
            .filter_map(keys::key)
            .any(|key| self.held.contains(&key))
    }

    /// Types with the keys of the layout, from the next `settle` on.
    pub fn write(&mut self, strokes: &[Stroke]) {
        for stroke in strokes {
            let holds = [(stroke.shift, LEFT_SHIFT), (stroke.alt_graph, RIGHT_ALT)];
            let holds = holds.into_iter().filter(|(needed, _)| *needed).map(|(_, key)| key);
            let keys: Vec<_> = holds.chain([stroke.key]).collect();
            let presses = keys.iter().map(|key| (*key, 1)).chain(keys.iter().rev().map(|key| (*key, 0)));
            self.waiting.extend(presses.map(|(key, value)| Step::Events(true, vec![(EV_KEY, key, value)])));
        }
    }

    /// The same with the virtual keyboard.
    pub fn write_text(&mut self, text: String) {
        self.waiting.push_back(Step::Text(text));
    }

    /// Lets go of everything still held, so a session that ends mid-drag leaves nothing stuck. What the
    /// desktop has not heard of yet never happens.
    pub fn release_all(&mut self) {
        self.waiting.clear();
        self.held.clear();
        self.buttons = 0;
        for (by_keyboard, code) in std::mem::take(&mut self.down) {
            self.emit(by_keyboard, &[(EV_KEY, code, 0)]);
        }
    }
}

const _: () = assert!(size_of::<Setup>() == 92 && size_of::<Axis>() == 28);

#[cfg(test)]
mod tests {
    use std::{io::Read, os::fd::OwnedFd};

    use super::*;

    #[test]
    fn a_text_goes_out_in_parts_and_leaves_no_key_down() {
        let (mut events, keyboard) = io::pipe().unwrap();
        let (_moves, pointer) = io::pipe().unwrap();
        let mut input = Input {
            keyboard: OwnedFd::from(keyboard).into(),
            pointer: OwnedFd::from(pointer).into(),
            held: BTreeSet::new(),
            buttons: 0,
            turned: [0.; 2],
            ready_at: 1.,
            waiting: VecDeque::new(),
            down: BTreeSet::new(),
        };
        input.write(&[const { Stroke { key: 30, shift: true, alt_graph: false } }; 40]);
        input.write_text("ł".into());
        input.settle(0.5, |_| panic!("the desktop does not know the devices yet"));
        let written = std::cell::RefCell::new(Vec::new());
        input.settle(1., |text| written.borrow_mut().push(text.to_owned()));
        let mut buffer = [0; 1 << 16];
        let count = events.read(&mut buffer).unwrap() / size_of::<libc::input_event>();
        assert!((LOT..LOT + 4).contains(&count) && written.borrow().is_empty());

        input.release_all();
        assert!(input.down.is_empty() && input.waiting.is_empty());
        input.write_text("ł".into());
        input.settle(2., |text| written.borrow_mut().push(text.to_owned()));
        assert_eq!(*written.borrow(), ["ł"]);
    }
}
