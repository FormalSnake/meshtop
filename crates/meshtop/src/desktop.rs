//! `meshtop desktop stream`: the caller's end of the screen stream. On macOS it
//! only joins stdin and stdout to the helper app's unix socket; see
//! docs/desktop-stream.md for why the helper is a separate app. On Linux the
//! stream itself is in `meshtop-desktop`.

use std::io::Write;

use anyhow::Result;
use clap::Subcommand;

#[derive(Subcommand)]
pub enum DesktopCmd {
    /// Stream this account's screen on stdout and take input on stdin, in the
    /// framing of docs/desktop-stream.md. Meant to run over `ssh -T`.
    Stream,
    /// Ask macOS for the two privacy switches the stream needs and say where
    /// to turn them on. Run once per Mac, by the account whose screen it is.
    /// On Linux: say what the desktop does not allow yet.
    Setup,
}

pub fn run(cmd: DesktopCmd) -> Result<i32> {
    match cmd {
        DesktopCmd::Stream => {
            if let Err(reason) = stream() {
                refuse(reason);
            }
            Ok(0)
        }
        DesktopCmd::Setup => setup(),
    }
}

#[cfg(target_os = "linux")]
fn setup() -> Result<i32> {
    let can_show = meshtop_desktop::available();
    if !can_show {
        println!("No desktop of this account lets {} capture its displays.", std::env::current_exe()?.display());
        println!("It has to be logged in and offer ext-image-copy-capture-v1 to this program. In Dwerg that is");
        println!("Settings > Privacy > Allowed Programs, or privacy.allowed-programs in its settings file.");
    }
    let can_control = std::fs::OpenOptions::new().write(true).open("/dev/uinput").is_ok();
    if !can_control {
        println!("This account may not write to /dev/uinput, so a viewer can watch but not control.");
        println!("A udev rule with TAG+=\"uaccess\" for it gives it to whoever is logged in at the machine.");
    }
    if can_show && can_control {
        println!("This desktop can be watched and controlled. Nothing to do.");
    }
    Ok(i32::from(!(can_show && can_control)))
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn setup() -> Result<i32> {
    println!("Screen streaming needs macOS or Linux; this host is reached over VNC.");
    Ok(1)
}

/// The directory of the helper's socket and launchd job. Only this account may enter it.
#[cfg(target_os = "macos")]
fn private_dir() -> Option<std::path::PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    let dir = meshtop_core::paths::home().join("Library/Application Support/meshtop/desktop");
    std::fs::create_dir_all(&dir).ok()?;
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).ok()?;
    Some(dir)
}

#[cfg(target_os = "macos")]
fn setup() -> Result<i32> {
    use std::process::{Command, Stdio};

    use meshtop_core::desktop_stream::{APP, LABEL, helper};

    let Some(app) = helper() else {
        println!("{APP} is not installed on this Mac.");
        return Ok(1);
    };
    // Through LaunchServices, so macOS answers for the app and files its requests under it. Started
    // from this shell it would be filed under the shell's own program.
    let open = |args: &[&str]| {
        Command::new("/usr/bin/open")
            .args(["-n", "-g"])
            .arg(&app)
            .arg("--args")
            .args(args)
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    };
    let report = private_dir().map(|dir| dir.join("access.json"));
    let state = report.as_ref().and_then(|report| {
        let _ = std::fs::remove_file(report);
        open(&["--report-access", &report.to_string_lossy()]);
        // `open` returns before the app has run, so the answer is waited for here.
        (0..50).find_map(|_| {
            std::thread::sleep(std::time::Duration::from_millis(100));
            serde_json::from_str::<serde_json::Value>(&std::fs::read_to_string(report).ok()?).ok()
        })
    });
    let Some(state) = state else {
        println!("Could not open {}. Is this account logged in to the desktop?", app.display());
        return Ok(1);
    };
    let name = APP.trim_end_matches(".app");
    let off: Vec<&str> = [("screen", "ScreenCapture"), ("input", "PostEvent")]
        .into_iter()
        .filter(|(key, _)| state[*key].as_bool() != Some(true))
        .map(|(_, service)| service)
        .collect();
    if off.is_empty() {
        println!("Both switches are on for {name}. Nothing to do.");
        return Ok(0);
    }
    // macOS prompts once per entry, and an entry left by a copy of the app that has since moved
    // keeps the app out of the list in System Settings. Clearing the entry of a switch that is
    // off loses nothing and brings the prompt back.
    for service in &off {
        let _ = Command::new("/usr/bin/tccutil")
            .args(["reset", service, LABEL])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    if !open(&["--request-access"]) {
        println!("Could not open {}. Is this account logged in to the desktop?", app.display());
        return Ok(1);
    }
    println!("macOS now shows a prompt on this Mac's screen for each switch that is off.");
    println!("  1. Press \"Open System Settings\" on the prompt. {name} is only listed after that.");
    if off.contains(&"ScreenCapture") {
        println!("  2. Privacy & Security > Screen & System Audio Recording: turn on {name}.");
    }
    if off.contains(&"PostEvent") {
        println!("  3. Privacy & Security > Accessibility (macOS 27: Device Control and Data Access): turn on {name}.");
        println!("     Only needed to control the Mac, not to watch it.");
    }
    println!("If {name} is missing from a list, quit System Settings and run this again.");
    println!("The first stream then asks to \"bypass the system private window picker\": press Allow.");
    println!("macOS asks that again about every 30 days. The switches stay on across updates.");
    Ok(0)
}

/// Tells the viewer why there is no stream, as the protocol's `unavailable`
/// message, so it can fall back to VNC and say what to fix.
fn refuse(reason: &str) {
    let payload = serde_json::json!({ "reason": reason }).to_string();
    let mut out = std::io::stdout().lock();
    let _ = out.write_all(&(payload.len() as u32 + 1).to_be_bytes());
    let _ = out.write_all(&[5]);
    let _ = out.write_all(payload.as_bytes());
    let _ = out.flush();
}

#[cfg(target_os = "linux")]
fn stream() -> Result<(), &'static str> {
    meshtop_desktop::stream();
    Ok(())
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn stream() -> Result<(), &'static str> {
    Err("unsupported_os")
}

#[cfg(target_os = "macos")]
fn stream() -> Result<(), &'static str> {
    use std::os::unix::net::UnixStream;
    use std::process::{Command, Stdio};

    use meshtop_core::desktop_stream::{LABEL, executable, helper};

    let app = helper().ok_or("helper_missing")?;
    let dir = private_dir().ok_or("helper_failed")?;
    let socket = dir.join("stream.sock");
    let plist = dir.join("agent.plist");
    let wanted = agent_plist(&executable(&app), &socket);

    let launchctl = |args: &[&str]| {
        Command::new("/bin/launchctl")
            .args(args)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    };
    let domain = format!("gui/{}", unsafe { libc::getuid() });
    let service = format!("{domain}/{LABEL}");
    let loaded = launchctl(&["print", &service]);
    // A job loaded for an older helper is replaced; viewers of it reconnect.
    if !loaded || std::fs::read_to_string(&plist).ok().as_deref() != Some(wanted.as_str()) {
        if loaded {
            launchctl(&["bootout", &service]);
        }
        std::fs::write(&plist, &wanted).map_err(|_| "helper_failed")?;
        // launchd starts the helper inside the desktop session, which is what
        // lets macOS attribute screen recording to it. An account with no
        // desktop session (the login window) has no such domain.
        let mut bootstrapped = false;
        for _ in 0..10 {
            bootstrapped = launchctl(&["bootstrap", &domain, &plist.to_string_lossy()]);
            if bootstrapped || !loaded {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        if !bootstrapped {
            return Err("no_desktop_session");
        }
    }

    let mut link = None;
    for _ in 0..40 {
        if let Ok(stream) = UnixStream::connect(&socket) {
            link = Some(stream);
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    let link = link.ok_or("helper_failed")?;

    let mut to_helper = link.try_clone().map_err(|_| "helper_failed")?;
    std::thread::spawn(move || {
        let _ = std::io::copy(&mut std::io::stdin().lock(), &mut to_helper);
        // The viewer left: closing the socket ends the helper's session.
        let _ = to_helper.shutdown(std::net::Shutdown::Both);
    });
    let mut from_helper = link;
    let mut out = std::io::stdout().lock();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        match std::io::Read::read(&mut from_helper, &mut buffer) {
            Ok(0) | Err(_) => break,
            // Flushed per read: a frame held back in a buffer is a frame shown late.
            Ok(n) => {
                if out.write_all(&buffer[..n]).and_then(|_| out.flush()).is_err() {
                    break;
                }
            }
        }
    }
    Ok(())
}

/// A launchd job that starts the helper when something connects to `socket`.
/// The socket is created by launchd with mode 0600.
#[cfg(any(target_os = "macos", test))]
fn agent_plist(executable: &std::path::Path, socket: &std::path::Path) -> String {
    let escape = |text: &str| text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;");
    let environment = std::env::var("MESHTOP_DESKTOP_SOURCE")
        .map(|source| {
            format!(
                "\t<key>EnvironmentVariables</key>\n\t<dict>\n\t\t<key>MESHTOP_DESKTOP_SOURCE</key>\n\t\t<string>{}</string>\n\t</dict>\n",
                escape(&source)
            )
        })
        .unwrap_or_default();
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>Label</key>
	<string>{label}</string>
	<key>ProgramArguments</key>
	<array>
		<string>{executable}</string>
	</array>
	<key>AssociatedBundleIdentifiers</key>
	<string>{label}</string>
	<key>LimitLoadToSessionType</key>
	<string>Aqua</string>
	<key>ProcessType</key>
	<string>Interactive</string>
{environment}	<key>Sockets</key>
	<dict>
		<key>Listener</key>
		<dict>
			<key>SockPathName</key>
			<string>{socket}</string>
			<key>SockPathMode</key>
			<integer>384</integer>
		</dict>
	</dict>
</dict>
</plist>
"#,
        label = meshtop_core::desktop_stream::LABEL,
        executable = escape(&executable.to_string_lossy()),
        socket = escape(&socket.to_string_lossy()),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_agent_listens_on_a_socket_only_its_owner_can_open() {
        let plist = agent_plist(
            std::path::Path::new("/Applications/Meshtop Desktop.app/Contents/MacOS/MeshtopDesktop"),
            std::path::Path::new("/Users/a&b/Library/Application Support/meshtop/desktop/stream.sock"),
        );
        assert!(plist.contains("<key>SockPathMode</key>\n\t\t\t<integer>384</integer>"));
        assert!(
            plist.contains("<string>/Users/a&amp;b/Library/Application Support/meshtop/desktop/stream.sock</string>")
        );
        assert!(plist.contains("<string>Aqua</string>"));
        assert!(!plist.contains("EnvironmentVariables") || std::env::var("MESHTOP_DESKTOP_SOURCE").is_ok());
    }
}
