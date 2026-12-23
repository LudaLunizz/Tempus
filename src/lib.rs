// Copyright © 2026 LudaLunizz
// SPDX-License-Identifier: GPL-3.0-or-later

//! Tempus: a dashboard planner for the Linux desktop.
//!
//! The library holds everything; `main.rs` is a thin binary around [`run_cli`]. A plugin
//! (see [`plugin::Plugin`]) can add one card and one page to the dashboard.

pub mod import;
pub mod exchanges;
pub mod boot;
pub mod calendar;
pub mod cardlock;
pub mod chat;
pub mod crypt;
pub mod dashboard;
pub mod eds;
pub mod feeds;
pub mod gpu;
pub mod icons;
pub mod layout;
pub mod notes;
pub mod photos;
pub mod plugin;
pub mod quit;
pub mod schedule;
pub mod sealed;
pub mod secure;
pub mod sky;
pub mod store;
pub mod stream;
pub mod theme;
pub mod timer;
pub mod trades;
pub mod traces;
pub mod videoplay;
pub mod wipe;
pub mod x11;

/// The binaries install [`wipe::WipeAlloc`] as their global allocator; the tests do too.
#[cfg(test)]
#[global_allocator]
static ALLOC: wipe::WipeAlloc = wipe::WipeAlloc;

use std::fs::{File, TryLockError};
use std::os::unix::fs::OpenOptionsExt;

const HELP: &str = "\
tempus - dashboard planner (calendar, follow-ups, chat, sticky notes)

USAGE:
    tempus                     open the dashboard where it was last (or bring it to the front)
    tempus --windowed          open the dashboard in a window this time
    tempus --fullscreen        open the dashboard fullscreen this time
    tempus notes [--all]       open the saved sticky notes (--all: hidden ones too)
    tempus note --new [--at X,Y]   new sticky note
    tempus note <id>           open one sticky note
    tempus quit                close the dashboard and every sticky note (they save first)

OPTIONS:
    --wayland      run as a native Wayland client (window positions are then not restored)
    -h, --help     this help
    -V, --version  version

Data: $TEMPUS_DATA_DIR, else $XDG_DATA_HOME/tempus (default ~/.local/share/tempus),
encrypted with a key kept in the GNOME keyring (recovery code: Settings → Encryption).
";

/// The flags tempus knows (`--at` takes a value: `--at X,Y` or `--at=X,Y`).
const FLAGS: [&str; 10] =
    ["-h", "--help", "-V", "--version", "--wayland", "--windowed", "--fullscreen", "--all", "--new", "--at"];

/// What `main` of every binary built on this library runs. `plugin` makes the optional
/// extra card and page (only the dashboard process uses it).
pub fn run_cli(plugin: Option<plugin::Factory>) {
    // `--at=X,Y` is `--at X,Y`
    let args: Vec<String> = std::env::args()
        .skip(1)
        .flat_map(|a| match a.strip_prefix("--at=") {
            Some(v) => vec!["--at".to_owned(), v.to_owned()],
            None => vec![a],
        })
        .collect();
    // a typo such as `--fullscreeen` must not open a normal window without a word
    // (the value after --at may start with '-': a position left of the main screen)
    if let Some(bad) = args
        .iter()
        .enumerate()
        .find(|(i, a)| a.starts_with("--") && !FLAGS.contains(&a.as_str()) && (*i == 0 || args[i - 1] != "--at"))
    {
        eprintln!("tempus: unknown option {:?}\n\n{HELP}", bad.1);
        std::process::exit(2);
    }
    let has = |f: &str| args.iter().any(|a| a == f);
    if has("-h") || has("--help") {
        print!("{HELP}");
        return;
    }
    if has("-V") || has("--version") {
        println!("tempus {}", env!("CARGO_PKG_VERSION"));
        return;
    }
    if has("--wayland") {
        // SAFETY: single-threaded at this point.
        unsafe { std::env::set_var("TEMPUS_WAYLAND", "1") };
    } else if std::env::var_os("DISPLAY").is_some() {
        // Use X11/XWayland: on native Wayland an app cannot place its own windows,
        // so notes and the dashboard could not come back where you left them.
        // Only Tempus's own windows: the programs it starts get it back (store::foreign).
        if let Some(w) = std::env::var_os("WAYLAND_DISPLAY") {
            let _ = store::WAYLAND_DISPLAY.set(w);
        }
        // SAFETY: single-threaded at this point, before any library reads the environment.
        unsafe { std::env::remove_var("WAYLAND_DISPLAY") };
    }

    // the value after `--at` is not a positional argument: `note --at X,Y <id>` would
    // otherwise take "X,Y" as the id
    let positional: Vec<&str> = args
        .iter()
        .enumerate()
        .filter(|(i, a)| !a.starts_with("--") && (*i == 0 || args[i - 1] != "--at"))
        .map(|(_, a)| a.as_str())
        .collect();
    no_core_dumps();
    // owner-only data folder; a failure is only reported (the files are encrypted
    // anyway, and Tempus must still start on an odd file system)
    if let Err(e) = store::make_data_private() {
        eprintln!("tempus: cannot make {} owner-only: {e}", store::data_dir().display());
    }
    // the processes that save, and `notes` (it must see a `tempus quit` while it waits
    // for the keyring, and stop before the next launch): a stop signal from here on
    // closes them the normal way. `quit` must stay killable.
    if matches!(positional.first().copied(), None | Some("note") | Some("notes")) {
        quit::catch_early();
    }
    let result = match positional.first().copied() {
        None => run_dashboard(has("--windowed"), has("--fullscreen"), plugin),
        Some("notes") => {
            notes::wait_for_key();
            if !store::read_sticky_notes() {
                println!("tempus: sticky notes are off (Settings → Sticky notes)");
                return;
            }
            let n = notes::open_all(has("--all"));
            println!("tempus: opened {n} note(s)");
            Ok(())
        }
        Some("quit") => {
            let (closed, killed) = quit::quit_all();
            if killed > 0 {
                // their unsaved edits are lost: say so where the count is read
                println!("tempus: closed {closed} window(s), killed {killed} that did not close in time");
            } else {
                println!("tempus: closed {closed} window(s)");
            }
            Ok(())
        }
        Some("note") => {
            // a bad `--at` ("10x20", "NaN,0", nothing after it) is said, not dropped
            let at = match args.iter().position(|a| a == "--at") {
                Some(i) => match args.get(i + 1).and_then(|s| parse_xy(s)) {
                    Some(xy) => Some(xy),
                    None => {
                        eprintln!("tempus: --at needs X,Y (two numbers)\n\n{HELP}");
                        std::process::exit(2);
                    }
                },
                None => None,
            };
            if has("--new") {
                // no spot given (the menu's "New sticky note"): at the pointer, a little
                // up and left, so it opens under the hand; XWayland put it at (0,0),
                // which no monitor covers on some layouts
                let at = at.or_else(|| crate::x11::pointer_points().map(|[x, y]| [(x - 40.0).max(0.0), (y - 20.0).max(0.0)]));
                notes::run_note(None, at)
            } else {
                match positional.get(1).filter(|s| parse_xy(s).is_none()) {
                    Some(id) => notes::run_note(Some((*id).to_owned()), None),
                    None => {
                        eprintln!("tempus: `note` needs an id or --new\n\n{HELP}");
                        std::process::exit(2);
                    }
                }
            }
        }
        Some(other) => {
            eprintln!("tempus: unknown command {other:?}\n\n{HELP}");
            std::process::exit(2);
        }
    };
    if let Err(e) = result {
        eprintln!("tempus: {e}");
        std::process::exit(1);
    }
}

fn parse_xy(s: &str) -> Option<[f32; 2]> {
    let (x, y) = s.split_once(',')?;
    // "NaN" and "inf" parse as f32: a NaN spot is saved as null and the note file then
    // cannot be read back
    let n = |t: &str| t.trim().parse::<f32>().ok().filter(|v| v.is_finite());
    Some([n(x)?, n(y)?])
}

/// Another dashboard holds the lock. It comes to the front if it answers; one that is
/// closing (still saving) or still starting gets a few seconds: true = the lock is
/// ours now and this start goes on (a start right after a close must not be lost).
fn wait_for_lock(lock: &File, wish: Option<bool>) -> bool {
    let until = std::time::Instant::now() + std::time::Duration::from_secs(15);
    let mut said = dashboard::Raised::NoAnswer;
    let mut next_ask = std::time::Instant::now();
    while std::time::Instant::now() < until {
        // Ctrl+C or a stop signal while waiting (`catch_early` took the default action
        // away, so it only set the flag): leave, rather than raise the other one later
        if quit::requested() {
            return false;
        }
        if std::time::Instant::now() >= next_ask {
            said = dashboard::raise_running(wish);
            if said == dashboard::Raised::Shown {
                eprintln!("tempus: already running, brought it to the front");
                return false;
            }
            next_ask = std::time::Instant::now() + std::time::Duration::from_millis(500);
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
        match lock.try_lock() {
            Ok(()) => return true,
            Err(TryLockError::WouldBlock) => {}
            Err(TryLockError::Error(e)) => {
                eprintln!("tempus: lock failed ({e})");
                return false;
            }
        }
    }
    if said == dashboard::Raised::Closing {
        eprintln!("tempus: the running dashboard is still closing; start it again in a moment");
    } else {
        eprintln!("tempus: the dashboard is already running (it does not answer)");
    }
    false
}

fn run_dashboard(windowed: bool, fullscreen: bool, plugin: Option<plugin::Factory>) -> eframe::Result {
    let dir = store::data_dir();
    if let Err(e) = std::fs::create_dir_all(&dir) {
        eprintln!("tempus: cannot create {}: {e}", dir.display());
        std::process::exit(1);
    }
    let lock = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .mode(0o600)
        .open(dir.join("dashboard.lock"));
    let lock = match lock {
        Ok(f) => f,
        Err(e) => {
            eprintln!("tempus: cannot open {}: {e}", dir.join("dashboard.lock").display());
            std::process::exit(1);
        }
    };
    // `--fullscreen` / `--windowed` also reach a dashboard that already runs
    let wish = if fullscreen { Some(true) } else if windowed { Some(false) } else { None };
    match lock.try_lock() {
        Ok(()) => {}
        Err(TryLockError::WouldBlock) => {
            if !wait_for_lock(&lock, wish) {
                return Ok(());
            }
        }
        Err(TryLockError::Error(e)) => {
            // no file locks here (some network/FUSE mounts): a running dashboard still
            // answers on its socket (a second one would overwrite its saves); one that is
            // closing is waited for, as there is no lock to wait on
            let until = std::time::Instant::now() + std::time::Duration::from_secs(15);
            loop {
                if quit::requested() {
                    return Ok(());
                }
                match dashboard::raise_running(wish) {
                    dashboard::Raised::Shown => {
                        eprintln!("tempus: lock failed ({e}), but a dashboard answered: brought it to the front");
                        return Ok(());
                    }
                    dashboard::Raised::Closing if std::time::Instant::now() < until => {
                        std::thread::sleep(std::time::Duration::from_millis(300));
                    }
                    dashboard::Raised::Closing => {
                        eprintln!("tempus: the running dashboard is still closing; start it again in a moment");
                        return Ok(());
                    }
                    dashboard::Raised::NoAnswer => break,
                }
            }
            eprintln!("tempus: lock failed ({e}); starting anyway");
        }
    }
    if quit::requested() {
        return Ok(()); // asked to quit before anything was opened: nothing to save
    }
    if !crypt::init_interactive() {
        eprintln!("tempus: no data key, nothing was opened or written");
        std::process::exit(1);
    }
    let n = crypt::encrypt_plain_files();
    if n > 0 {
        eprintln!("tempus: encrypted {n} file(s) that were still plain text");
    }
    let n = crypt::upgrade_files();
    if n > 0 {
        eprintln!("tempus: converted {n} file(s) to the name-bound format");
    }
    let n = store::sweep_stale_tmp();
    if n > 0 {
        eprintln!("tempus: removed {n} temp file(s) of saves that were cut off");
    }
    dashboard::run(windowed, fullscreen, lock, plugin)
}

/// No core dumps: a crash would otherwise leave a copy of memory, with the unlocked data
/// key and sealed documents, in systemd-coredump's store on disk.
/// systemd-coredump honours the crashing process' RLIMIT_CORE (the `%c` in core_pattern).
/// Programs Tempus starts (chat CLIs, zenity) inherit the limit; that is fine.
fn no_core_dumps() {
    let zero = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
    // SAFETY: setrlimit only reads the struct we pass.
    if unsafe { libc::setrlimit(libc::RLIMIT_CORE, &zero) } != 0 {
        eprintln!("tempus: cannot turn core dumps off: {}", std::io::Error::last_os_error());
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn xy() {
        assert_eq!(super::parse_xy("10,20.5"), Some([10.0, 20.5]));
        assert_eq!(super::parse_xy("abc"), None);
        // a NaN spot would be saved as null and the note could not be read back
        assert_eq!(super::parse_xy("NaN,0"), None);
        assert_eq!(super::parse_xy("0,inf"), None);
    }
}
