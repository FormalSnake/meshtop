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
    /// Locked by the one who has the say.
    turn: File,
    has_turn: bool,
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
        let (mut state, turn) = (open(&folder.join(&name))?, open(&folder.join(name + ".turn"))?);
        // Alone with it means that whoever wrote it is gone without a word. That still counts, unless
        // someone has changed the mode since.
        if lock(&state, libc::LOCK_EX | libc::LOCK_NB)
            && read(&mut state).is_some_and(|(_, set)| wayland.mode(connector) != Some(set))
        {
            state.set_len(0).ok()?;
        }
        lock(&state, libc::LOCK_SH);
        let mut held = Self { connector: connector.to_owned(), desktop, state, turn, has_turn: false };
        if !held.take_turn(wayland) {
            held.release(wayland);
            return None;
        }
        Some(held)
    }

    /// Sets the mode if nobody else has the say. False when the display refuses it.
    pub fn take_turn(&mut self, wayland: &Wayland) -> bool {
        if self.has_turn || !lock(&self.turn, libc::LOCK_EX | libc::LOCK_NB) {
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
