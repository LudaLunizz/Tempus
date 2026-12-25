// Copyright © 2026 LudaLunizz
// SPDX-License-Identifier: GPL-3.0-or-later

//! Closing every Tempus window at once (`tempus quit`, the "Quit Tempus" menu entry).
//!
//! Each process (dashboard and every sticky note) catches SIGTERM, SIGINT and SIGHUP and
//! then closes its window the normal way, so it saves first. `tempus quit` sends SIGTERM
//! to the other Tempus processes that use the same data folder and waits for them.

use eframe::egui;
use std::io::Read as _;
use std::os::fd::FromRawFd as _;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::time::{Duration, Instant};

static QUIT: AtomicBool = AtomicBool::new(false);
static PIPE_W: AtomicI32 = AtomicI32::new(-1);
static CTX: OnceLock<egui::Context> = OnceLock::new();

/// How long `tempus quit` waits for the windows to save and close before it kills them.
const GRACE: Duration = Duration::from_secs(8);

extern "C" fn on_signal(_: libc::c_int) {
    // only async-signal-safe work here: a flag and one byte into the pipe
    QUIT.store(true, Ordering::SeqCst);
    let fd = PIPE_W.load(Ordering::SeqCst);
    if fd >= 0 {
        // SAFETY: write(2) is async-signal-safe; the fd stays open for the process' life.
        unsafe {
            libc::write(fd, b"q".as_ptr().cast(), 1);
        }
    }
}

/// Catch the stop signals and wake the window when one comes. Call once per process,
/// with the window's context.
pub fn install(ctx: &egui::Context) {
    if CTX.set(ctx.clone()).is_err() {
        return;
    }
    let mut fds = [0; 2];
    // SAFETY: pipe2 fills the two fds; the read end is owned by the thread below.
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
        eprintln!("tempus: no quit signal handling (pipe failed)");
        return;
    }
    PIPE_W.store(fds[1], Ordering::SeqCst);
    // SAFETY: fds[0] is a fresh fd nobody else owns.
    let mut rd = unsafe { std::fs::File::from_raw_fd(fds[0]) };
    std::thread::spawn(move || {
        let mut b = [0u8; 1];
        while rd.read(&mut b).is_ok_and(|n| n > 0) {
            if let Some(ctx) = CTX.get() {
                ctx.request_repaint();
            }
        }
    });
    catch_early();
    // a signal that came before the window (key prompt, file upgrade): close at once
    if requested() {
        ctx.request_repaint();
    }
}

/// Catch the stop signals from the very start of a dashboard or note process, before
/// its window exists: a `tempus quit` or logout during the key prompt or the file
/// upgrade then only sets the flag (the window closes, saving, on its first frame),
/// instead of ending the process halfway. [`install`] adds the wake-up pipe later.
/// Programs started later get the default actions back (handlers do not survive exec).
pub fn catch_early() {
    let handler = on_signal as extern "C" fn(libc::c_int) as libc::sighandler_t;
    for sig in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
        // SAFETY: the handler only touches atomics and calls write(2) on a valid or -1
        // (skipped) descriptor.
        unsafe {
            libc::signal(sig, handler);
        }
    }
}

/// Repaint the moment file `name` in `dir` is written (inotify), e.g. the "Hide notes"
/// marker, so every note fades out together instead of at its next 1-2 s wake-up.
/// Without it (inotify failed) the regular wake-ups still find the file, only later.
pub fn watch_file(ctx: &egui::Context, dir: &Path, name: &str) {
    // lint-allow(swallowed-error): a path with a NUL byte cannot be watched; the regular wake-ups still find the file
    let Ok(dir) = std::ffi::CString::new(dir.as_os_str().as_encoded_bytes()) else { return };
    // SAFETY: a plain syscall with no pointers.
    let fd = unsafe { libc::inotify_init1(libc::IN_CLOEXEC) };
    if fd < 0 {
        eprintln!("tempus: no instant hide (inotify failed)");
        return;
    }
    // SAFETY: fd is a fresh inotify fd nobody else owns (the File closes it).
    let mut f = unsafe { std::fs::File::from_raw_fd(fd) };
    // SAFETY: fd is open (owned by `f`), `dir` is a valid NUL-terminated path.
    if unsafe { libc::inotify_add_watch(fd, dir.as_ptr(), libc::IN_CLOSE_WRITE | libc::IN_MOVED_TO) } < 0 {
        eprintln!("tempus: no instant hide (inotify failed)");
        return;
    }
    let ctx = ctx.clone();
    let name = name.to_owned();
    std::thread::spawn(move || {
        let mut buf = [0u8; 4096];
        while let Ok(n) = f.read(&mut buf) {
            if n == 0 {
                break;
            }
            // events: wd i32, mask u32, cookie u32, len u32, then a NUL-padded name
            let mut i = 0;
            while i + 16 <= n {
                let len = u32::from_ne_bytes(buf[i + 12..i + 16].try_into().unwrap_or_default()) as usize;
                let got = &buf[i + 16..(i + 16 + len).min(n)];
                if got.split(|b| *b == 0).next() == Some(name.as_bytes()) {
                    ctx.request_repaint();
                }
                i += 16 + len;
            }
        }
    });
}

/// A stop signal came in: the window should close (and save) now.
pub fn requested() -> bool {
    QUIT.load(Ordering::SeqCst)
}

/// The running binary as `/proc/<pid>/exe` shows it, without the " (deleted)" mark that
/// appears once the file was replaced by a new install.
pub fn exe_of(pid: &str) -> Option<PathBuf> {
    // lint-allow(swallowed-error): the process has gone or is not ours to read: nothing to match
    let p = std::fs::read_link(format!("/proc/{pid}/exe")).ok()?;
    let s = p.to_string_lossy();
    Some(PathBuf::from(s.strip_suffix(" (deleted)").unwrap_or(&s)))
}

/// The data folder of process `pid`, resolved the way that process resolves it
/// (`TEMPUS_DATA_DIR`, else `XDG_DATA_HOME`, else `HOME`; relative to its own working
/// folder), with symlinks and a trailing `/` gone. `XDG_DATA_HOME=/tmp/t tempus` is
/// another Tempus than the user's; `TEMPUS_DATA_DIR=~/.local/share/tempus` the same.
fn data_dir_of(pid: &str) -> Option<PathBuf> {
    // lint-allow(swallowed-error): the process has gone or is not ours to read: nothing to match
    let env = std::fs::read(format!("/proc/{pid}/environ")).ok()?;
    let get = |name: &str| {
        let key = format!("{name}=");
        env.split(|&b| b == 0)
            .find_map(|kv| kv.strip_prefix(key.as_bytes()))
            .map(|v| std::ffi::OsString::from(String::from_utf8_lossy(v).into_owned()))
    };
    let dir = crate::store::data_dir_in(get);
    let dir = if dir.is_absolute() {
        dir
    } else {
        // lint-allow(swallowed-error): the process has gone or is not ours to read: nothing to match
        std::fs::read_link(format!("/proc/{pid}/cwd")).ok()?.join(dir)
    };
    Some(resolved(dir))
}

fn resolved(dir: PathBuf) -> PathBuf {
    // lint-allow(swallowed-error): a folder that is gone is compared by its plain path
    std::fs::canonicalize(&dir).unwrap_or(dir)
}

/// This process' own data folder, resolved like [`data_dir_of`].
fn my_data_dir() -> PathBuf {
    let dir = crate::store::data_dir();
    resolved(if dir.is_absolute() { dir } else { std::env::current_dir().unwrap_or_default().join(dir) })
}

/// Whether a process saves and closes on a stop signal (the dashboard, a note) or stops
/// cleanly on one (`tempus notes`, between two launches), judged by its command line.
/// A second `tempus quit` has no handler: a TERM from here would kill it outright, and
/// a quit clicked twice stopped the other one before it escalated.
fn handles_stop(pid: &str) -> bool {
    let Ok(raw) = std::fs::read(format!("/proc/{pid}/cmdline")) else { return false };
    let args: Vec<&[u8]> = raw.split(|b| *b == 0).skip(1).filter(|a| !a.is_empty()).collect();
    matches!(command_word(&args), None | Some(b"note") | Some(b"notes"))
}

/// The first word that is not a flag, as `run_cli` reads it: the value after `--at` is
/// no command (`tempus --at 10,20 note --new` is a note, not "10,20").
fn command_word<'a>(args: &[&'a [u8]]) -> Option<&'a [u8]> {
    args.iter()
        .enumerate()
        .find(|(i, a)| !a.starts_with(b"-") && (*i == 0 || args[i - 1] != b"--at"))
        .map(|(_, a)| *a)
}

/// Other Tempus processes of this user, with the same binary and the same data folder.
fn others(exe: &Path) -> Vec<i32> {
    let me = std::process::id().to_string();
    let my_data = my_data_dir();
    let Ok(rd) = std::fs::read_dir("/proc") else {
        return Vec::new();
    };
    rd.flatten()
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|pid| pid.bytes().all(|b| b.is_ascii_digit()) && *pid != me)
        .filter(|pid| exe_of(pid).as_deref() == Some(exe))
        .filter(|pid| data_dir_of(pid).as_deref() == Some(my_data.as_path()))
        .filter(|pid| handles_stop(pid))
        .filter_map(|pid| pid.parse().ok())
        .collect()
}

/// A pidfd for `pid`; Err(true) when the process is already gone (ESRCH), Err(false)
/// when pidfds do not work here (old kernel, seccomp).
fn pidfd_open(pid: i32) -> Result<i32, bool> {
    // SAFETY: plain syscall; returns a new descriptor or -1.
    let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) };
    if fd >= 0 {
        Ok(fd as i32)
    } else {
        Err(std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH))
    }
}

fn alive(pid: i32) -> bool {
    // zombies (and dead ones, state X) count as gone: they have already closed and saved
    std::fs::read_to_string(format!("/proc/{pid}/stat"))
        .ok()
        .and_then(|s| s.rsplit_once(") ").map(|(_, r)| !r.starts_with(['Z', 'X'])))
        // lint-allow(result-to-default): no stat file means the process has gone, so it is not running
        .unwrap_or(false)
}

/// Whether the process is still running. With a pidfd: it turns readable once that very
/// process has exited (zombie or reaped), so a reused pid cannot look alive; `/proc`
/// would wait out the whole grace period and then report a "kill".
fn alive_fd(pid: i32, fd: Option<i32>) -> bool {
    match fd {
        Some(fd) => {
            let mut p = libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
            // SAFETY: one pollfd on a descriptor we own, no wait.
            let n = unsafe { libc::poll(&mut p, 1, 0) };
            if n < 0 {
                alive(pid)
            } else {
                p.revents & libc::POLLIN == 0
            }
        }
        None => alive(pid),
    }
}

/// `tempus quit`: ask the dashboard and every note to save and close; kill whatever is
/// still there after the grace period. Returns how many closed by themselves (their
/// edits saved) and how many had to be killed (unsaved edits lost).
pub fn quit_all() -> (usize, usize) {
    let exe = exe_of("self").unwrap_or_default();
    let pids = others(&exe);
    // A pidfd names this very process: if it exits during the grace period and the pid
    // is handed out again, a signal through it cannot hit the newcomer.
    // Checked again after opening it: the pid may have been reused between the scan
    // and the open; then the pidfd names a stranger and is dropped.
    let my_data = my_data_dir();
    let still_ours = |p: i32| {
        let pid = p.to_string();
        exe_of(&pid).as_deref() == Some(exe.as_path()) && data_dir_of(&pid).as_deref() == Some(my_data.as_path())
    };
    let fds: Vec<(i32, Option<i32>)> = pids
        .iter()
        .filter_map(|&p| match pidfd_open(p) {
            Ok(fd) if still_ours(p) => Some((p, Some(fd))),
            Ok(fd) => {
                // SAFETY: closing a descriptor we just opened.
                unsafe {
                    libc::close(fd);
                }
                None
            }
            // exited between the scan and the open: its pid may already be someone else's
            Err(true) => None,
            Err(false) => still_ours(p).then_some((p, None)),
        })
        .collect();
    let count = fds.len();
    let signal = |p: i32, fd: Option<i32>, sig: i32| match fd {
        // SAFETY: plain syscall on a pidfd we own.
        Some(fd) => unsafe {
            libc::syscall(libc::SYS_pidfd_send_signal, fd, sig, std::ptr::null::<libc::siginfo_t>(), 0);
        },
        // no pidfd (old kernel): check it is still ours (binary AND data folder) right
        // before the signal; a reused pid of a test tempus on other data must be spared
        None => {
            if still_ours(p) {
                // SAFETY: plain syscall on a pid we just checked.
                unsafe {
                    libc::kill(p, sig);
                }
            }
        }
    };
    for &(p, fd) in &fds {
        signal(p, fd, libc::SIGTERM);
    }
    let start = Instant::now();
    while start.elapsed() < GRACE && fds.iter().any(|&(p, fd)| alive_fd(p, fd)) {
        std::thread::sleep(Duration::from_millis(100));
    }
    let mut killed = 0;
    for &(p, fd) in fds.iter().filter(|&&(p, fd)| alive_fd(p, fd)) {
        eprintln!("tempus: process {p} did not close in time; killing it");
        signal(p, fd, libc::SIGKILL);
        killed += 1;
    }
    for (_, fd) in fds {
        if let Some(fd) = fd {
            // SAFETY: closing a descriptor we opened.
            unsafe {
                libc::close(fd);
            }
        }
    }
    (count - killed, killed)
}

/// The child is killed when the thread that starts it ends (a file dialog or player
/// must not outlive Tempus). Start it from the thread that waits for it.
pub fn dies_with_us(cmd: &mut std::process::Command) -> &mut std::process::Command {
    use std::os::unix::process::CommandExt;
    let parent = std::process::id() as libc::pid_t;
    // SAFETY: the closure runs in the child between fork and exec and only makes
    // async-signal-safe calls (prctl, getppid), no allocation
    unsafe {
        cmd.pre_exec(move || {
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) == -1 {
                return Err(std::io::Error::last_os_error());
            }
            // Tempus died before the prctl: the signal will never come
            if libc::getppid() != parent {
                return Err(std::io::Error::from_raw_os_error(libc::ESRCH));
            }
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsString;

    #[test]
    fn the_value_after_at_is_no_command() {
        let w = |a: &[&str]| command_word(&a.iter().map(|s| s.as_bytes()).collect::<Vec<_>>()).map(|b| String::from_utf8_lossy(b).into_owned());
        assert_eq!(w(&["--at", "10,20", "note", "--new"]).as_deref(), Some("note"));
        assert_eq!(w(&["--at", "10,20"]), None);
        assert_eq!(w(&["notes"]).as_deref(), Some("notes"));
        assert_eq!(w(&["--windowed"]), None);
    }

    fn env<'a>(vars: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<OsString> + 'a {
        move |k| vars.iter().find(|(n, _)| *n == k).map(|(_, v)| OsString::from(*v))
    }

    #[test]
    fn data_dir_follows_the_same_rules() {
        let d = crate::store::data_dir_in;
        assert_eq!(d(env(&[("HOME", "/home/u")])), PathBuf::from("/home/u/.local/share/tempus"));
        assert_eq!(d(env(&[("HOME", "/home/u"), ("XDG_DATA_HOME", "/tmp/t")])), PathBuf::from("/tmp/t/tempus"));
        // a relative XDG_DATA_HOME is ignored, as the dirs crate does
        assert_eq!(d(env(&[("HOME", "/home/u"), ("XDG_DATA_HOME", "rel")])), PathBuf::from("/home/u/.local/share/tempus"));
        assert_eq!(d(env(&[("HOME", "/home/u"), ("TEMPUS_DATA_DIR", "/d/")])), PathBuf::from("/d/"));
        // a trailing / is the same folder
        assert_eq!(PathBuf::from("/d/"), PathBuf::from("/d"));
    }

    #[test]
    fn old_planner_folder_is_used_until_moved() {
        let home = std::env::temp_dir().join(format!("tempus-oldname-{}", uuid::Uuid::new_v4()));
        let share = home.join(".local/share");
        let h = home.clone().into_os_string();
        let d = || crate::store::data_dir_in(|k| (k == "HOME").then(|| h.clone()));
        // another program's `planner` folder (no keycheck.bin) is not taken
        std::fs::create_dir_all(share.join("planner")).unwrap();
        assert_eq!(d(), share.join("tempus"));
        std::fs::write(share.join("planner/keycheck.bin"), b"x").unwrap();
        assert_eq!(d(), share.join("planner"));
        std::fs::create_dir_all(share.join("tempus")).unwrap();
        assert_eq!(d(), share.join("tempus"));
        std::fs::remove_dir_all(&home).unwrap();
    }

    #[test]
    fn own_process_matches_itself() {
        let me = std::process::id().to_string();
        assert_eq!(data_dir_of(&me), Some(my_data_dir()));
    }
}
