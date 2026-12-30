//! Display modes that viewers ask for. Several can watch one display, each in a process of its own: the
//! first to ask has the say until it lets go, then the next one, and the last puts the display back.

use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read, Seek, Write},
    os::fd::AsRawFd,
    path::{Path, PathBuf},
};

use super::wl::Wayland;
use crate::protocol::Size;

type Mode = (Size, i32);

/// A display that this session wants in another mode, until it lets go.
pub struct Held {
    connector: String,
    desktop: Size,
    /// Everyone who wants a mode shares a lock on it. In it is what the display was before, and is now.
    state: File,
    turn: Turn,
    has_turn: bool,
}

/// A place in the line of those who want a mode. It is given up when the process ends, however it does.
struct Turn {
    /// As long as the number of those who ever stood in the line. Each has a lock on the byte of its own number.
    line: File,
    number: i64,
}

impl Turn {
    fn new(line: File) -> Option<Self> {
        // Whoever comes at the same time waits until this one has its place.
        lock(&line, libc::LOCK_EX);
        let number = i64::try_from(line.metadata().ok()?.len()).ok()? + 1;
        line.set_len(number as u64).ok()?;
        let turn = Self { line, number };
        let has_place = turn.place(libc::F_OFD_SETLK, number, 1).is_some();
        lock(&turn.line, libc::LOCK_UN);
        has_place.then_some(turn)
    }

    /// Locks bytes of the line, or asks who has. The answer is the kind of lock that is in the way.
    fn place(&self, how: i32, from: i64, count: i64) -> Option<i32> {
        // SAFETY: zeros are a valid value of it.
        let mut place: libc::flock = unsafe { std::mem::zeroed() };
        place.l_type = libc::F_WRLCK as _;
        place.l_whence = libc::SEEK_SET as _;
        (place.l_start, place.l_len) = (from, count);
        // SAFETY: it is an open file, and `place` lives until the call returns.
        let status = unsafe { libc::fcntl(self.line.as_raw_fd(), how, &mut place) };
        (status == 0).then_some(place.l_type.into())
    }

    /// Whether all who came before have let go.
    fn is_next(&self) -> bool {
        self.place(libc::F_OFD_GETLK, 0, self.number) == Some(libc::F_UNLCK)
    }
}

fn folder() -> Option<PathBuf> {
    let folder = PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR")?).join("meshtop-desktop");
    fs::create_dir_all(&folder).ok()?;
    Some(folder)
}

fn open(path: &Path) -> Option<File> {
    OpenOptions::new().read(true).write(true).create(true).truncate(false).open(path).ok()
}

fn lock(file: &File, how: i32) -> bool {
    // SAFETY: it is an open file.
    unsafe { libc::flock(file.as_raw_fd(), how) == 0 }
}

impl Held {
    /// Puts a display into the mode in which its desktop has this size, now or when it is this one's turn.
    pub fn new(wayland: &Wayland, connector: &str, desktop: Size) -> Option<Self> {
        wayland.mode_for(connector, desktop)?;
        let folder = folder()?;
        let name = connector.replace('/', "_");
        let (mut state, line) = (open(&folder.join(&name))?, open(&folder.join(name + ".line"))?);
        // Alone with it means that whoever wrote it is gone without a word. That still counts, unless
        // someone has changed the mode since.
        if lock(&state, libc::LOCK_EX | libc::LOCK_NB)
            && read(&mut state).is_some_and(|(_, set)| wayland.mode(connector) != Some(set))
        {
            state.set_len(0).ok()?;
        }
        lock(&state, libc::LOCK_SH);
        let turn = Turn::new(line)?;
        let mut held = Self { connector: connector.to_owned(), desktop, state, turn, has_turn: false };
        if !held.take_turn(wayland) {
            held.release(wayland);
            return None;
        }
        Some(held)
    }

    /// Sets the mode if nobody else has the say and the display is there. False when it refuses it.
    pub fn take_turn(&mut self, wayland: &Wayland) -> bool {
        if self.has_turn || !self.turn.is_next() || wayland.mode(&self.connector).is_none() {
            return true;
        }
        self.has_turn = true;
        self.set(wayland)
    }

    fn set(&mut self, wayland: &Wayland) -> bool {
        let (Some(next), Some(now)) = (wayland.mode_for(&self.connector, self.desktop), wayland.mode(&self.connector))
        else {
            return false;
        };
        let before = read(&mut self.state).map_or(now, |(before, _)| before);
        // Written first: a process that ends in between leaves too much behind rather than too little.
        write(&mut self.state, before, next).is_ok() && wayland.set_mode(&self.connector, next)
    }

    /// Whether someone who asked before still has the say.
    pub fn waits(&self) -> bool {
        !self.has_turn
    }

    pub fn is_on(&self, connector: &str) -> bool {
        self.connector == connector
    }

    /// Asks for another mode of the same display. What it was before the first one stays known.
    pub fn switch(mut self, wayland: &Wayland, desktop: Size) -> Option<Self> {
        self.desktop = desktop;
        if self.has_turn && !self.set(wayland) {
            self.release(wayland);
            return None;
        }
        Some(self)
    }

    /// The last one to let go puts the display back.
    pub fn release(mut self, wayland: &Wayland) {
        if lock(&self.state, libc::LOCK_EX | libc::LOCK_NB)
            && let Some((before, _)) = read(&mut self.state)
            && (wayland.mode(&self.connector) == Some(before) || wayland.set_mode(&self.connector, before))
        {
            let _ = self.state.set_len(0);
        }
    }
}

fn read(file: &mut File) -> Option<(Mode, Mode)> {
    let mut text = String::new();
    file.rewind().ok()?;
    file.read_to_string(&mut text).ok()?;
    let mut numbers = text.split(' ').map(|number| number.parse().ok());
    let mut mode = || {
        let mut next = || numbers.next()?;
        Some((Size { width: next()?, height: next()? }, next()?))
    };
    Some((mode()?, mode()?))
}

fn write(file: &mut File, before: Mode, set: Mode) -> io::Result<()> {
    let numbers = [before, set].map(|(size, refresh)| format!("{} {} {refresh}", size.width, size.height));
    file.set_len(0)?;
    file.rewind()?;
    file.write_all(numbers.join(" ").as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn turns_come_in_the_order_of_asking() {
        let path = std::env::temp_dir().join(format!("meshtop-line-{}", std::process::id()));
        let turn = || Turn::new(open(&path).unwrap()).unwrap();
        let (first, second, third, fourth) = (turn(), turn(), turn(), turn());
        let are_next = |turns: &[&Turn]| turns.iter().map(|turn| turn.is_next()).collect::<Vec<_>>();
        assert_eq!(are_next(&[&first, &second, &third, &fourth]), [true, false, false, false]);
        // One that leaves the line moves up those behind it, and nobody passes another.
        drop(second);
        assert_eq!(are_next(&[&first, &third, &fourth]), [true, false, false]);
        drop(first);
        let last = turn();
        assert_eq!(are_next(&[&third, &fourth, &last]), [true, false, false]);
        drop((third, fourth));
        assert!(last.is_next());
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn what_a_display_was_survives_in_its_file() {
        let path = std::env::temp_dir().join(format!("meshtop-modes-{}", std::process::id()));
        let mut file = open(&path).unwrap();
        assert_eq!(read(&mut file), None);
        let mode = |width, refresh| (Size { width, height: 900 }, refresh);
        write(&mut file, mode(1600, 59_940), mode(1440, 60_000)).unwrap();
        write(&mut file, mode(800, 1), mode(900, 2)).unwrap();
        assert_eq!(read(&mut file), Some((mode(800, 1), mode(900, 2))));
        let other = open(&path).unwrap();
        assert!(lock(&file, libc::LOCK_EX | libc::LOCK_NB) && !lock(&other, libc::LOCK_EX | libc::LOCK_NB));
        drop(file);
        assert!(lock(&other, libc::LOCK_EX | libc::LOCK_NB));
        fs::remove_file(path).unwrap();
    }
}
