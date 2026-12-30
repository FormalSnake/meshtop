//! What the machine is told, and what it says, about the session: which one is on the screen, and that the
//! screen has to stay on while somebody watches.

use zbus::{Connection, OwnedObjectPath, Proxy, block_on};

/// Keeps the screen on for as long as it lives.
pub struct Awake {
    /// The desktop forgets the request when this connection ends.
    _connection: Connection,
}

impl Awake {
    pub fn new() -> Option<Self> {
        let connection = block_on(async {
            let connection = Connection::session().await?;
            let name = "org.freedesktop.ScreenSaver";
            let screen = Proxy::new(&connection, name, "/org/freedesktop/ScreenSaver", name).await?;
            let _: u32 = screen.call("Inhibit", &("Meshtop Desktop", "Somebody is watching this desktop")).await?;
            zbus::Result::Ok(connection)
        });
        Some(Self { _connection: connection.ok()? })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Seat {
    Shown,
    /// Another session is on the screen.
    Hidden,
    /// Nobody can say, as on a machine without logind.
    Unknown,
}

/// Asks logind which session is on the screen.
pub struct Seats(Option<Connection>);

impl Seats {
    pub fn new() -> Self {
        Self(block_on(Connection::system()).ok())
    }

    /// Whether the session of this account is the one on the screen.
    pub fn own(&self) -> Seat {
        let Some(bus) = &self.0 else { return Seat::Unknown };
        block_on(ask(bus)).unwrap_or(Seat::Unknown)
    }
}

async fn ask(bus: &Connection) -> zbus::Result<Seat> {
    const LOGIN: &str = "org.freedesktop.login1";
    type Session = (String, u32, String, String, OwnedObjectPath);
    let manager = Proxy::new(bus, LOGIN, "/org/freedesktop/login1", "org.freedesktop.login1.Manager").await?;
    let sessions: Vec<Session> = manager.call("ListSessions", &()).await?;
    // SAFETY: it takes nothing and cannot fail.
    let user = unsafe { libc::getuid() };
    let mut found = Seat::Unknown;
    for (_, _, _, _, path) in sessions.into_iter().filter(|(_, uid, _, seat, _)| *uid == user && !seat.is_empty()) {
        let session = Proxy::new(bus, LOGIN, path, "org.freedesktop.login1.Session").await?;
        if session.get_property::<bool>("Active").await? {
            return Ok(Seat::Shown);
        }
        found = Seat::Hidden;
    }
    Ok(found)
}
