// Copyright © 2026 LudaLunizz
// SPDX-License-Identifier: GPL-3.0-or-later

//! Chat box that talks to a local AI CLI: opencode (`opencode run`) or Claude Code (`claude -p`).
//!
//! Each message runs the CLI once in a dedicated working directory; follow-up messages
//! continue the same session (opencode `--continue`, Claude `--resume <uuid>`).
//! Nothing leaves the machine except what those CLIs themselves send.

use crate::store::{self, Backend, Settings};
use crate::theme;
use eframe::egui::{self, Key, RichText};
use serde::{Deserialize, Serialize};
use std::io::{BufRead, Read};
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::time::Duration;

const MAX_HISTORY: usize = 400;
/// The history's text in all, in bytes: the oldest messages go first past this (400 long
/// replies of up to 1 MB each made a chat.json of hundreds of MB, encrypted and written
/// again at every save). The newest two (the exchange running now) always stay.
const MAX_HISTORY_BYTES: usize = 8 * 1024 * 1024;
/// One reply is cut (and its CLI stopped) past this many bytes: a CLI stuck in a loop
/// would otherwise fill the memory and chat.json (stderr already keeps only a tail).
const MAX_REPLY: usize = 1024 * 1024;
const CUT_NOTE: &str = "\n\n[reply cut off: longer than 1 MB]";
/// The longest JSON event line read from opencode; a longer one is skipped.
const MAX_LINE: u64 = 4 * 1024 * 1024;

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
pub enum Role {
    User,
    Assistant,
    Info,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Msg {
    pub role: Role,
    pub backend: Backend,
    pub text: String,
    pub time: String,
}

#[derive(Serialize, Deserialize, Default)]
#[serde(default)]
struct ChatFile {
    // read message by message: one this build cannot read (a backend or role a newer
    // build added) set the whole chat.json aside as damaged, and the history started empty
    #[serde(deserialize_with = "store::lenient_list")]
    messages: Vec<Msg>,
    /// opencode: session id for `--session` (taken from its JSON events).
    /// `--continue` is not used: it would pick up whatever session was used last.
    opencode_session: Option<String>,
    /// Claude Code: session uuid for `--resume`.
    claude_session: Option<String>,
    /// The Notes tab: free text, kept apart from the chats ("New chat" leaves it alone).
    notes: String,
    /// The Notes tab was open last time.
    notes_tab: bool,
}

enum Event {
    Chunk(String),
    Session(String),
    Done { ok: bool, err: String },
}

struct Running {
    rx: mpsc::Receiver<Event>,
    stop: Arc<AtomicBool>,
    backend: Backend,
    /// Process group of the CLI (it is the group leader), so Stop also ends what it started.
    pgid: i32,
    /// Set once the CLI has exited: after that its group id may belong to someone else.
    exited: Arc<AtomicBool>,
    /// SIGTERM was sent (by Stop's worker or by Drop): only once, a second one makes
    /// many CLIs skip the clean-up the first one asks for.
    termed: Arc<AtomicBool>,
    /// This send made up a new Claude session id (`--session-id`, not `--resume`).
    new_claude_session: bool,
}

impl Drop for Running {
    /// Tempus closes (or the chat is dropped) during a reply: do not leave the CLI
    /// running on its own, still spending tokens.
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if self.exited.load(Ordering::Relaxed) {
            return;
        }
        // SIGTERM first: the CLI then ends what it started outside its group (claude's
        // helpers run with setsid, out of reach of the group kill); SIGKILL after the
        // grace time. The worker sets `exited` before it reaps the CLI, so no signal
        // goes to a group id that was handed on.
        term_once(&self.termed, self.pgid);
        let t = std::time::Instant::now();
        while t.elapsed() < TERM_GRACE {
            if self.exited.load(Ordering::Relaxed) {
                return;
            }
            match exited_unreaped(self.pgid) {
                Ok(false) => std::thread::sleep(Duration::from_millis(50)),
                Ok(true) | Err(_) => break,
            }
        }
        if !self.exited.load(Ordering::Relaxed) {
            kill_group(self.pgid);
        }
    }
}

/// How much of `bytes` can be sent now: everything except a character cut in half at
/// the end. Bad bytes inside are passed (they become U+FFFD), else all text after one
/// would wait until the CLI ends.
fn utf8_cut(bytes: &[u8]) -> usize {
    let mut at = 0;
    loop {
        match std::str::from_utf8(&bytes[at..]) {
            Ok(_) => return bytes.len(),
            Err(e) => match e.error_len() {
                Some(bad) => at += e.valid_up_to() + bad,
                None => return at + e.valid_up_to(),
            },
        }
    }
}

/// Where an escape sequence that is not finished yet starts in `bytes` (cut there and
/// keep the rest for the next read), else `bytes.len()`. Same rules as `strip_ansi`: a
/// colour code split over two reads would otherwise leave its tail (`1;32m`) as text.
/// A sequence longer than 4 KiB is let through (it would never end otherwise).
fn ansi_cut(bytes: &[u8]) -> usize {
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] != 0x1b {
            i += 1;
            continue;
        }
        let start = i;
        let open = match bytes.get(i + 1) {
            None => true,
            Some(b'[') => {
                // CSI: parameters then one final byte in @..~
                match bytes[i + 2..].iter().position(|b| (0x40..=0x7e).contains(b)) {
                    Some(p) => {
                        i += 2 + p + 1;
                        false
                    }
                    None => true,
                }
            }
            Some(b']') => {
                // OSC: until BEL or ESC \
                let body = &bytes[i + 2..];
                let end = body.iter().enumerate().find_map(|(k, &b)| match b {
                    0x07 => Some(k + 1),
                    0x1b if body.get(k + 1) == Some(&b'\\') => Some(k + 2),
                    _ => None,
                });
                match end {
                    Some(e) => {
                        i += 2 + e;
                        false
                    }
                    // ESC as the very last byte may still become ESC \
                    None => true,
                }
            }
            // ESC, intermediate bytes (0x20-0x2F), one final byte: "ESC ( B" (from
            // `tput sgr0`) is three bytes, not two, else its "B" shows as text
            Some(b) if (0x20..=0x2f).contains(b) => {
                match bytes[i + 1..].iter().position(|b| !(0x20..=0x2f).contains(b)) {
                    Some(p) => {
                        i += 1 + p + 1;
                        false
                    }
                    None => true,
                }
            }
            Some(_) => {
                i += 2;
                false
            }
        };
        if open {
            return if bytes.len() - start > 4096 { bytes.len() } else { start };
        }
    }
    bytes.len()
}

/// How long Stop and close give the CLI after SIGTERM before the SIGKILL.
const TERM_GRACE: Duration = Duration::from_secs(2);

/// Send `sig` to a whole process group (the CLI and every process it started).
fn signal_group(pgid: i32, sig: libc::c_int) {
    if pgid > 1 {
        // SAFETY: plain syscall; a negative pid addresses the process group.
        unsafe {
            libc::kill(-pgid, sig);
        }
    }
}

/// SIGTERM to the group, unless it was sent already.
fn term_once(termed: &AtomicBool, pgid: i32) {
    if !termed.swap(true, Ordering::SeqCst) {
        signal_group(pgid, libc::SIGTERM);
    }
}

/// SIGKILL a whole process group.
fn kill_group(pgid: i32) {
    signal_group(pgid, libc::SIGKILL);
}

/// Whether the child `pid` has exited, without reaping it (`WNOWAIT`): until it is
/// reaped, its pid (and so its process group id) cannot be given to another process.
fn exited_unreaped(pid: i32) -> std::io::Result<bool> {
    // SAFETY: siginfo_t is plain old data; all zero bytes is a valid value.
    let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
    // SAFETY: waitid only writes into the siginfo_t we own.
    let r = unsafe {
        libc::waitid(libc::P_PID, pid as libc::id_t, &mut info, libc::WEXITED | libc::WNOHANG | libc::WNOWAIT)
    };
    if r != 0 {
        let e = std::io::Error::last_os_error();
        return if e.kind() == std::io::ErrorKind::Interrupted { Ok(false) } else { Err(e) };
    }
    // with WNOHANG and no change yet, si_pid stays 0
    // SAFETY: waitid succeeded, so the struct holds a SIGCHLD-style record (or zeros).
    Ok(unsafe { info.si_pid() } != 0)
}

/// Longest message sent as a command-line argument (the kernel's limit is 128 KiB for
/// one argument; the rest is left for the other arguments and the environment).
const MAX_PROMPT_BYTES: usize = 100 * 1024;

pub struct Chat {
    file: ChatFile,
    input: String,
    running: Option<Running>,
    dirty: bool,
    /// "New chat" was pressed once: the second press clears the history.
    confirm_new: bool,
    /// chat.json lost a message at load and no copy of it could be made yet.
    copy_owed: bool,
    /// Notes were typed since the last save: those are saved at once, also mid-reply.
    notes_dirty: bool,
    /// Last save: while a reply streams in, the whole (encrypted) history is written at
    /// most every `STREAM_SAVE_EVERY`, not at every autosave (~0.8 s).
    saved_at: Option<std::time::Instant>,
}

const STREAM_SAVE_EVERY: Duration = Duration::from_secs(10);

impl Chat {
    pub fn load() -> Self {
        let path = store::chat_file();
        store::take_dropped();
        let mut file: ChatFile = store::load_json(&path);
        // a message was left out: the file as it was is kept before a save leaves it out
        // for good (no save until that copy could be made)
        let copy_owed = store::take_dropped() && path.exists() && !store::try_keep_copy(&path);
        // a reply bubble saved while it was still empty (a crash or kill mid-reply)
        let mut dirty = false;
        while file.messages.last().is_some_and(|m| m.role == Role::Assistant && m.text.trim().is_empty()) {
            file.messages.pop();
            dirty = true;
        }
        let mut chat = Self { file, input: String::new(), running: None, dirty, confirm_new: false, saved_at: None, copy_owed, notes_dirty: false };
        // a history saved by a build without the byte cap
        chat.dirty |= chat.trim();
        chat
    }

    /// False when the save failed (the chat stays dirty, so it is tried again).
    pub fn save_if_dirty(&mut self) -> bool {
        // mid-reply: the next save comes within `STREAM_SAVE_EVERY`, or when it ends (a
        // close ends it first, see `finish_interrupted`)
        // (not for typed notes: a crash mid-reply lost up to 10 s of them)
        if self.running.is_some() && !self.notes_dirty && self.saved_at.is_some_and(|t| t.elapsed() < STREAM_SAVE_EVERY) {
            return true;
        }
        if self.dirty {
            if self.copy_owed {
                if !store::try_keep_copy(&store::chat_file()) {
                    eprintln!("tempus: no copy of chat.json could be kept; not saving over it yet");
                    return false;
                }
                self.copy_owed = false;
            }
            if let Err(e) = store::save_json(&store::chat_file(), &self.file) {
                eprintln!("tempus: saving chat failed: {e}");
                return false;
            }
            self.dirty = false;
            self.notes_dirty = false;
            self.saved_at = Some(std::time::Instant::now());
        }
        true
    }

    pub fn dirty(&self) -> bool {
        self.dirty
    }

    pub fn is_running(&self) -> bool {
        self.running.is_some()
    }

    fn push(&mut self, role: Role, backend: Backend, text: String) {
        self.file.messages.push(Msg {
            role,
            backend,
            text,
            time: chrono::Local::now().format("%H:%M").to_string(),
        });
        self.trim();
        self.dirty = true;
    }

    /// Keep the history within `MAX_HISTORY` messages and `MAX_HISTORY_BYTES`.
    /// True when something was dropped.
    fn trim(&mut self) -> bool {
        let msgs = &mut self.file.messages;
        let mut drop = msgs.len().saturating_sub(MAX_HISTORY);
        let mut bytes: usize = msgs[drop..].iter().map(|m| m.text.len()).sum();
        while bytes > MAX_HISTORY_BYTES && msgs.len() - drop > 2 {
            bytes -= msgs[drop].text.len();
            drop += 1;
        }
        msgs.drain(..drop);
        drop > 0
    }

    fn new_session(&mut self) {
        self.file.opencode_session = None;
        self.file.claude_session = None;
        self.file.messages.clear();
        self.dirty = true;
    }

    /// Take what the running reply sent so far. Also called when the Chat card is not
    /// drawn (minimised, another page, card locked) and before closing, so a reply that
    /// finished meanwhile is saved. True while a reply is still running.
    pub fn drain(&mut self) -> bool {
        let Some(run) = &self.running else { return false };
        let mut finished = None;
        let mut chunks = String::new();
        let mut session = None;
        loop {
            match run.rx.try_recv() {
                Ok(Event::Chunk(s)) => chunks.push_str(&s),
                Ok(Event::Session(id)) => session = Some(id),
                Ok(Event::Done { ok, err }) => finished = Some((ok, err)),
                Err(mpsc::TryRecvError::Empty) => break,
                // the worker thread died without a Done (a panic): else the chat would
                // show "running" for ever, with Send and New chat off
                Err(mpsc::TryRecvError::Disconnected) => {
                    if finished.is_none() {
                        finished = Some((false, "the reply worker stopped unexpectedly".into()));
                    }
                    break;
                }
            }
        }
        if let Some(id) = session {
            self.file.opencode_session = Some(id);
            self.dirty = true;
        }
        if !chunks.is_empty() {
            if let Some(last) = self
                .file
                .messages
                .last_mut()
                .filter(|m| m.role == Role::Assistant)
            {
                // already cut: what still comes while the program stops is left out (a
                // second cut at 1 MB kept bytes of the first notice and added another)
                if !last.text.ends_with(CUT_NOTE) {
                    last.text.push_str(&chunks);
                }
                if last.text.len() > MAX_REPLY && !last.text.ends_with(CUT_NOTE) {
                    let mut cut = MAX_REPLY;
                    while !last.text.is_char_boundary(cut) {
                        cut -= 1;
                    }
                    last.text.truncate(cut);
                    last.text.push_str(CUT_NOTE);
                    run.stop.store(true, Ordering::Relaxed);
                }
            }
            self.dirty = true;
        }
        if let Some((ok, err)) = finished {
            let backend = run.backend;
            let new_claude_session = run.new_claude_session;
            self.running = None;
            self.finish(backend, new_claude_session, ok, err);
            false
        } else {
            true
        }
    }

    /// Tempus closes while a reply still runs (on_exit, after a last `drain`): end
    /// it like a failed send, so chat.json gets no empty reply bubble and no made-up
    /// Claude session id that never got an answer (the next `--resume` would fail).
    pub fn finish_interrupted(&mut self) {
        if let Some(run) = self.running.take() {
            let (backend, new_claude_session) = (run.backend, run.new_claude_session);
            drop(run); // stops the CLI and its process group
            self.finish(backend, new_claude_session, false, "reply cut off: Tempus closed".into());
        }
    }

    /// The end of a send: trim or drop the reply, reset sessions that failed, show why.
    fn finish(&mut self, backend: Backend, new_claude_session: bool, ok: bool, err: String) {
        {
            let mut got_text = false;
            let mut said_missing = false;
            if let Some(last) = self
                .file
                .messages
                .last_mut()
                .filter(|m| m.role == Role::Assistant)
            {
                last.text = last.text.trim().to_owned();
                got_text = !last.text.is_empty();
                // opencode with --format json says it as an error event on stdout, and may
                // still exit 0: the reply text then holds it, not stderr
                said_missing = last.text.starts_with('⚠') && last.text.contains("Session not found");
                if last.text.is_empty() {
                    self.file.messages.pop();
                }
            }
            // an empty reply after a normal exit: said, with what the CLI printed to
            // stderr, not an answer that silently never came
            if ok && !got_text {
                let why = if err.trim().is_empty() { "no reply came back".to_owned() } else { err.trim().to_owned() };
                self.push(Role::Info, backend, why);
            }
            if backend == Backend::OpenCode && said_missing {
                self.file.opencode_session = None;
            }
            if !ok {
                // opencode says "Error: Session not found" when its saved session is gone
                // (storage reset, session deleted): start a new one next time instead of
                // failing on every message until "New chat"
                if backend == Backend::OpenCode && err.contains("Session not found") {
                    self.file.opencode_session = None;
                }
                if backend == Backend::Claude {
                    // Claude Code removes old sessions (after ~30 days): --resume then
                    // fails for every message; start a new session next time.
                    if err.contains("No conversation found") {
                        self.file.claude_session = None;
                    }
                    // a failed send with a made-up id (the first message, or the first after
                    // a reset) never created that session: start fresh next time. Only a
                    // Stop after real text leaves one (`claude -p` prints "Invalid API key"
                    // to stdout and exits 1, so text alone proves nothing)
                    if new_claude_session && (!got_text || err != STOPPED) {
                        self.file.claude_session = None;
                    }
                }
                let msg = if err.trim().is_empty() {
                    "failed (no error text)".to_owned()
                } else {
                    err
                };
                self.push(Role::Info, backend, msg.trim().to_owned());
            }
            // the reply grew after its bubble was pushed
            self.trim();
            self.dirty = true;
        }
    }

    fn poll(&mut self, ctx: &egui::Context) {
        if self.drain() {
            ctx.request_repaint_after(Duration::from_millis(100));
        }
    }

    fn send(&mut self, ctx: &egui::Context, settings: &Settings) {
        // a NUL cannot be in a command-line argument: spawn would fail on it
        let text = self.input.replace('\0', "").trim().to_owned();
        if text.is_empty() || self.running.is_some() {
            return;
        }
        // sending means the clear was not wanted: one later click on "Yes, clear" would
        // otherwise wipe this new exchange too
        self.confirm_new = false;
        let backend = settings.chat_backend;
        // the prompt travels as one argument, which Linux caps at 128 KiB: a longer one
        // would fail to start with a misleading "set the command" hint and the typed
        // text gone. Refuse it first and keep the text in the box.
        if text.len() > MAX_PROMPT_BYTES {
            let notice = format!(
                "That message is {} KiB; the limit is {} KiB. Shorten it or send it in parts.",
                // rounded up: a message just over the limit said it was the limit's size
                text.len().div_ceil(1024),
                MAX_PROMPT_BYTES / 1024
            );
            // once: Enter held down would add a saved bubble per press
            if !self.file.messages.last().is_some_and(|m| m.role == Role::Info && m.text == notice) {
                self.push(Role::Info, backend, notice);
            }
            return;
        }
        // before the box is cleared: a folder that cannot be made must not eat the text
        let workdir = store::chat_workdir();
        if let Err(e) = std::fs::create_dir_all(&workdir) {
            self.push(Role::Info, backend, format!("cannot create {}: {e}", workdir.display()));
            return;
        }
        self.input.clear();
        self.push(Role::User, backend, text.clone());

        // this send made up a new Claude session id (not a --resume of a real one)
        let mut new_claude_session = false;
        let mut cmd = match backend {
            Backend::OpenCode => {
                let mut c = Command::new(resolve_cmd(&settings.opencode_cmd));
                crate::store::foreign(&mut c);
                c.args(["run", "--format", "json"]);
                if let Some(id) = &self.file.opencode_session {
                    c.args(["--session", id]);
                }
                if !settings.opencode_model.trim().is_empty() {
                    c.args(["--model", settings.opencode_model.trim()]);
                }
                c.arg("--").arg(&text);
                c
            }
            Backend::Claude => {
                let mut c = Command::new(resolve_cmd(&settings.claude_cmd));
                crate::store::foreign(&mut c);
                c.args(["-p", "--output-format", "text"]);
                match &self.file.claude_session {
                    Some(id) => {
                        c.args(["--resume", id]);
                    }
                    None => {
                        let id = uuid::Uuid::new_v4().to_string();
                        c.args(["--session-id", &id]);
                        self.file.claude_session = Some(id);
                        new_claude_session = true;
                    }
                }
                if !settings.claude_model.trim().is_empty() {
                    c.args(["--model", settings.claude_model.trim()]);
                }
                c.arg("--").arg(&text);
                c
            }
        };
        // the CLI is in its own process group (Stop kills the group), so it would
        // outlive a dashboard that is killed (no Drop runs then) and go on spending
        // tokens: the kernel kills it when Tempus dies
        crate::quit::dies_with_us(&mut cmd);
        cmd.current_dir(&workdir)
            .process_group(0)
            .env("NO_COLOR", "1")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => {
                // never sent: the bubble goes, the text comes back to the box below
                if self.file.messages.last().is_some_and(|m| m.role == Role::User && m.text == text) {
                    self.file.messages.pop();
                }
                let name = match backend {
                    Backend::OpenCode => &settings.opencode_cmd,
                    Backend::Claude => &settings.claude_cmd,
                };
                self.push(
                    Role::Info,
                    backend,
                    if e.raw_os_error() == Some(libc::E2BIG) {
                        format!("could not start `{name}`: the message is too long for one command line.")
                    } else {
                        format!("could not start `{name}`: {e}. Set the command in Settings.")
                    },
                );
                // the id made up for this send was never used; a resumed conversation
                // still exists (the command could not even start) and is kept
                if new_claude_session {
                    self.file.claude_session = None;
                }
                // the typed text comes back: it was never sent
                if self.input.is_empty() {
                    self.input = text;
                }
                return;
            }
        };
        self.push(Role::Assistant, backend, String::new());

        let (tx, rx) = mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));
        let stop2 = stop.clone();
        let exited = Arc::new(AtomicBool::new(false));
        let exited2 = exited.clone();
        let termed = Arc::new(AtomicBool::new(false));
        let termed2 = termed.clone();
        let pgid = child.id() as i32;
        let ctx2 = ctx.clone();
        let json_events = backend == Backend::OpenCode;
        let mut stdout = child.stdout.take().expect("piped");
        let mut stderr = child.stderr.take().expect("piped");
        std::thread::spawn(move || {
            let tx_out = tx.clone();
            let ctx_out = ctx2.clone();
            let reader = std::thread::spawn(move || {
                if json_events {
                    let mut sent_session = false;
                    let mut rd = std::io::BufReader::new(stdout);
                    let mut raw = Vec::new();
                    loop {
                        raw.clear();
                        // bytes, not `lines()`: one line that is not UTF-8 would end the
                        // reading (and cut the reply)
                        // one line without end must not fill the memory either
                        match (&mut rd).take(MAX_LINE).read_until(b'\n', &mut raw) {
                            Ok(0) | Err(_) => break,
                            Ok(_) => {}
                        }
                        if raw.last() != Some(&b'\n') && raw.len() as u64 >= MAX_LINE {
                            // skip the rest of that line
                            let mut skip = Vec::new();
                            loop {
                                skip.clear();
                                match (&mut rd).take(MAX_LINE).read_until(b'\n', &mut skip) {
                                    Ok(0) | Err(_) => break,
                                    Ok(_) if skip.last() == Some(&b'\n') => break,
                                    Ok(_) => {}
                                }
                            }
                            continue;
                        }
                        let line = String::from_utf8_lossy(&raw);
                        let line = line.trim_end_matches(['\n', '\r']);
                        let (session, text) = opencode_event(line);
                        if let Some(id) = session.filter(|_| !sent_session) {
                            sent_session = true;
                            let _ = tx_out.send(Event::Session(id));
                        }
                        if let Some(t) = text {
                            let _ = tx_out.send(Event::Chunk(t));
                            ctx_out.request_repaint();
                        }
                    }
                    return;
                }
                let mut buf = [0u8; 4096];
                let mut pending: Vec<u8> = Vec::new();
                loop {
                    match stdout.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            pending.extend_from_slice(&buf[..n]);
                            // only send complete UTF-8; a truly bad byte goes out as U+FFFD
                            // (else everything after it waits until the CLI ends)
                            let valid = utf8_cut(&pending);
                            let valid = ansi_cut(&pending[..valid]);
                            if valid > 0 {
                                let s = String::from_utf8_lossy(&pending[..valid]).into_owned();
                                pending.drain(..valid);
                                let _ = tx_out.send(Event::Chunk(strip_ansi(&s)));
                                ctx_out.request_repaint();
                            }
                        }
                    }
                }
                if !pending.is_empty() {
                    let _ =
                        tx_out.send(Event::Chunk(strip_ansi(&String::from_utf8_lossy(&pending))));
                }
            });
            let err_reader = std::thread::spawn(move || {
                // bytes: `read_to_string` gives nothing at all when one byte is not UTF-8.
                // Only the last part is kept (it is shown as a tail anyway), so a CLI that
                // writes without end cannot fill the memory.
                const KEEP: usize = 64 * 1024;
                let mut kept: Vec<u8> = Vec::new();
                let mut buf = [0u8; 8192];
                loop {
                    match stderr.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            kept.extend_from_slice(&buf[..n]);
                            if kept.len() > 2 * KEEP {
                                kept.drain(..kept.len() - KEEP);
                            }
                        }
                    }
                }
                String::from_utf8_lossy(&kept).into_owned()
            });
            // The CLI is not reaped until the end: while it is a zombie its pid, which is
            // the group id, cannot be handed to another process, so every kill of the
            // group below reaches only what the CLI started (never a stranger that got
            // the id again).
            let mut termed: Option<std::time::Instant> = None;
            let held = loop {
                if stop2.load(Ordering::Relaxed) {
                    // SIGTERM first, so the CLI can end what it started itself (also
                    // helpers outside its group); then the whole group is killed
                    match termed {
                        None => {
                            term_once(&termed2, pgid);
                            termed = Some(std::time::Instant::now());
                        }
                        Some(t) if t.elapsed() >= TERM_GRACE => kill_group(pgid),
                        Some(_) => {}
                    }
                }
                match exited_unreaped(pgid) {
                    Ok(true) => break true,
                    Ok(false) => std::thread::sleep(Duration::from_millis(100)),
                    Err(_) => break false,
                }
            };
            if held && stop2.load(Ordering::Relaxed) {
                // the group may outlive its leader by a moment: once more before waiting
                kill_group(pgid);
            }
            // A helper left in the group can keep the pipes open after the CLI exits;
            // joining then would hang the reply and Stop would do nothing: after 3 s the
            // group is killed. A process that left the group (setsid, a daemon) is out
            // of reach of the kill and can hold the pipes for good: after 6 s stop
            // waiting and let the reader threads go (they end on their own when the pipe
            // finally closes).
            let left = std::time::Instant::now();
            while held && !(reader.is_finished() && err_reader.is_finished()) {
                if left.elapsed() >= Duration::from_secs(6) {
                    break;
                }
                if stop2.load(Ordering::Relaxed) || left.elapsed() >= Duration::from_secs(3) {
                    kill_group(pgid);
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            // a normal reply too: whatever the CLI left running in its group (a background
            // job that writes elsewhere) would live on for good. The leader is still an
            // unreaped zombie, so the group id is still ours.
            if held {
                kill_group(pgid);
            }
            // from here on the group id may belong to someone else: no more kills
            exited2.store(true, Ordering::Relaxed);
            let status = if held { child.wait().ok() } else { child.try_wait().ok().flatten() };
            if reader.is_finished() {
                let _ = reader.join();
            }
            let err = if err_reader.is_finished() { err_reader.join().unwrap_or_default() } else { String::new() };
            let ok = status.map(|s| s.success()).unwrap_or(false) && !stop2.load(Ordering::Relaxed);
            let err = if stop2.load(Ordering::Relaxed) {
                // Stop (or the 1 MB cut-off): no error to show, not "failed"
                STOPPED.to_owned()
            } else {
                // also after a normal exit: a CLI that prints only to stderr (login, model
                // or config trouble) and exits 0 left an empty reply and no word why
                let text = error_excerpt(&strip_ansi(&err), 1500);
                if ok || !text.is_empty() {
                    text
                } else {
                    match status {
                        Some(s) => format!("the command ended with an error ({s}) and printed no error text"),
                        None => "the command did not finish".to_owned(),
                    }
                }
            };
            let _ = tx.send(Event::Done { ok, err });
            ctx2.request_repaint();
        });
        self.running = Some(Running {
            rx,
            stop,
            backend,
            pgid,
            exited,
            termed,
            new_claude_session,
        });
    }

    pub fn ui(&mut self, ui: &mut egui::Ui, settings: &mut Settings) -> bool {
        let mut settings_changed = false;
        self.poll(ui.ctx());
        ui.horizontal(|ui| {
            ui.add_space(8.0);
            let notes = self.file.notes_tab;
            for b in [Backend::OpenCode, Backend::Claude] {
                let current = settings.chat_backend == b;
                let sel = current && !notes;
                let txt =
                    RichText::new(b.label()).color(if sel { theme::ACCENT } else { theme::MUTED });
                // while a reply runs, only its own chat can be shown again
                if ui
                    .add_enabled(!self.is_running() || current, egui::Button::selectable(sel, txt))
                    .on_hover_text(format!("Send messages to {}", b.label()))
                    .clicked()
                {
                    if notes {
                        self.file.notes_tab = false;
                        self.dirty = true;
                    }
                    if !current {
                        settings.chat_backend = b;
                        settings_changed = true;
                        // a "Yes, clear" left standing is not about this backend's talk
                        self.confirm_new = false;
                    }
                }
            }
            let txt = RichText::new("Notes").color(if notes { theme::ACCENT } else { theme::MUTED });
            if ui
                .add(egui::Button::selectable(notes, txt))
                .on_hover_text("Your own notes, saved with the chat")
                .clicked()
                && !notes
            {
                self.file.notes_tab = true;
                self.confirm_new = false;
                self.dirty = true;
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                // two presses: one stray click must not wipe the whole history
                if notes {
                    // no "New chat" on the Notes tab
                } else if self.confirm_new {
                    if ui.button("Keep").clicked() {
                        self.confirm_new = false;
                    }
                    if ui
                        .add_enabled(!self.is_running(), egui::Button::new(RichText::new("Yes, clear").color(theme::OVERDUE)))
                        .on_hover_text("Clear the history and start new sessions")
                        .clicked()
                    {
                        self.new_session();
                        self.confirm_new = false;
                    }
                } else if ui
                    .add_enabled(!self.is_running() && !self.file.messages.is_empty(), egui::Button::new("New chat"))
                    .on_hover_text("Clear the history and start new sessions")
                    .clicked()
                {
                    self.confirm_new = true;
                }
                if let Some(r) = &self.running {
                    if ui.button("Stop").clicked() {
                        r.stop.store(true, Ordering::Relaxed);
                    }
                    ui.add(egui::Spinner::new());
                }
            });
        });
        ui.separator();

        if self.file.notes_tab {
            self.notes_ui(ui);
            return settings_changed;
        }

        // a wide, short card (landscape): messages left, the input beside them, so
        // neither is squeezed off the bottom
        let (w, h) = (ui.available_width(), ui.available_height());
        let send_now = if w > 2.2 * h && w > 600.0 {
            let input_w = (w * 0.38).clamp(260.0, 520.0);
            ui.horizontal_top(|ui| {
                // top-down: inside horizontal_top the bubbles would go side by side
                ui.allocate_ui_with_layout(egui::vec2(w - input_w - 8.0, h), egui::Layout::top_down(egui::Align::Min), |ui| {
                    self.messages_ui(ui, settings, h)
                });
                ui.allocate_ui(egui::vec2(input_w, h), |ui| {
                    ui.vertical(|ui| {
                        let row = ui.text_style_height(&egui::TextStyle::Body);
                        let rows = ((h - 40.0) / (row + 2.0)).floor().max(1.0) as usize;
                        self.input_ui(ui, settings, rows, input_w, egui::vec2(input_w, 28.0), true)
                    })
                    .inner
                })
                .inner
            })
            .inner
        } else {
            let input_h = 92.0;
            self.messages_ui(ui, settings, (h - input_h).max(60.0));
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                let w = ui.available_width() - 80.0;
                self.input_ui(ui, settings, 3, w, egui::vec2(64.0, 56.0), false)
            })
            .inner
        };
        if send_now {
            self.send(ui.ctx(), settings);
        }
        settings_changed
    }
}

impl Chat {
    fn messages_ui(&self, ui: &mut egui::Ui, settings: &Settings, list_h: f32) {
        egui::ScrollArea::vertical()
            .id_salt("chat-scroll")
            .max_height(list_h)
            .min_scrolled_height(list_h)
            .stick_to_bottom(true)
            .auto_shrink([false, false])
            .show(ui, |ui| {
                if self.file.messages.is_empty() {
                    ui.add_space(12.0);
                    ui.label(
                        RichText::new(format!(
                            "Ask {} something. Enter sends, Shift+Enter is a new line.",
                            settings.chat_backend.label()
                        ))
                        .color(theme::MUTED),
                    );
                }
                let running = self.is_running();
                let last = self.file.messages.len().saturating_sub(1);
                for (i, m) in self.file.messages.iter().enumerate() {
                    bubble(ui, m, running && i == last);
                }
            });
    }

    /// The message box and Send (`send` = its size; `full` = Send as wide as the box,
    /// under it). True when the message should go now.
    fn input_ui(&mut self, ui: &mut egui::Ui, settings: &Settings, rows: usize, width: f32, send: egui::Vec2, full: bool) -> bool {
        let mut send_now = false;
        let te = egui::TextEdit::multiline(&mut self.input)
            .id_salt("chat-input")
            .desired_rows(rows)
            .desired_width(if full { f32::INFINITY } else { width })
            .hint_text(format!("Message {}…", settings.chat_backend.label()))
            .return_key(Some(egui::KeyboardShortcut::new(egui::Modifiers::SHIFT, Key::Enter)));
        let resp = ui.add(te);
        if resp.has_focus() && ui.input(|i| i.key_pressed(Key::Enter) && !i.modifiers.shift) {
            send_now = true;
        }
        let can_send = !self.is_running() && !self.input.trim().is_empty();
        if ui
            .add_enabled(can_send, egui::Button::new(RichText::new("Send").strong()).min_size(send))
            .clicked()
        {
            send_now = true;
        }
        if send_now {
            resp.request_focus();
        }
        send_now
    }

    fn notes_ui(&mut self, ui: &mut egui::Ui) {
        egui::ScrollArea::vertical()
            .id_salt("chat-notes-scroll")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                let resp = ui.add_sized(
                    ui.available_size(),
                    egui::TextEdit::multiline(&mut self.file.notes)
                        .id_salt("chat-notes")
                        .hint_text("Write your notes here. They are saved on their own.")
                        .desired_width(f32::INFINITY),
                );
                if resp.changed() {
                    self.dirty = true;
                    self.notes_dirty = true;
                }
            });
    }
}

/// One line of `opencode run --format json`: (session id, text to show).
fn opencode_event(line: &str) -> (Option<String>, Option<String>) {
    let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else {
        let t = line.trim();
        return (
            None,
            (!t.is_empty()).then(|| format!("{}\n", strip_ansi(t))),
        );
    };
    let session = v["sessionID"].as_str().map(str::to_owned);
    let part = &v["part"];
    let text = match v["type"].as_str().unwrap_or("") {
        "text" => part["text"]
            .as_str()
            .map(|t| format!("{}\n\n", t.trim_end())),
        "tool_use" => part["tool"].as_str().map(|t| format!("[{t}]\n")),
        "error" => {
            let e = &v["error"];
            let msg = e["data"]["message"]
                .as_str()
                .or_else(|| e["message"].as_str())
                .map(str::to_owned);
            Some(format!("⚠ {}\n", msg.unwrap_or_else(|| e.to_string())))
        }
        _ => None,
    };
    (session, text)
}

fn bubble(ui: &mut egui::Ui, m: &Msg, streaming: bool) {
    let (fill, align, who) = match m.role {
        Role::User => (theme::USER_BUBBLE, egui::Align::Max, "you".to_owned()),
        Role::Assistant => (
            theme::BOT_BUBBLE,
            egui::Align::Min,
            m.backend.label().to_owned(),
        ),
        Role::Info => (
            egui::Color32::from_rgb(60, 32, 32),
            egui::Align::Min,
            format!("{} error", m.backend.label()),
        ),
    };
    let max_w = ui.available_width() * 0.88;
    ui.with_layout(egui::Layout::top_down(align), |ui| {
        egui::Frame::new()
            .fill(fill)
            .corner_radius(10)
            .inner_margin(egui::Margin::symmetric(10, 7))
            .show(ui, |ui| {
                ui.set_max_width(max_w);
                ui.label(
                    RichText::new(format!("{who} · {}", m.time))
                        .small()
                        .color(theme::MUTED),
                );
                if m.text.is_empty() && streaming {
                    ui.horizontal(|ui| {
                        ui.add(egui::Spinner::new().size(14.0));
                        ui.label(RichText::new("thinking…").color(theme::MUTED));
                    });
                } else {
                    ui.add(egui::Label::new(&m.text).selectable(true).wrap());
                }
            });
    });
    ui.add_space(4.0);
}

/// Find a command: absolute path as given, otherwise PATH, then the usual user bin folders
/// (autostarted sessions do not always have ~/.local/bin on PATH).
pub fn resolve_cmd(cmd: &str) -> PathBuf {
    let cmd = cmd.trim();
    // "~/.local/bin/claude" as typed in Settings: no shell expands the ~ here
    if let Some(rest) = cmd.strip_prefix("~/")
        && let Some(home) = dirs::home_dir()
    {
        return home.join(rest);
    }
    if cmd.contains('/') {
        let p = PathBuf::from(cmd);
        // "bin/claude" or "./claude": the chat program runs in its own work folder, where
        // a relative path points at nothing the user meant; from the home folder it is
        // where someone typing it in Settings thinks they are
        if p.is_relative()
            && let Some(home) = dirs::home_dir()
        {
            return home.join(p);
        }
        return p;
    }
    let mut dirs: Vec<PathBuf> = std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).collect())
        .unwrap_or_default();
    if let Some(home) = dirs::home_dir() {
        for extra in [
            ".local/bin",
            ".opencode/bin",
            ".cargo/bin",
            ".npm-global/bin",
        ] {
            dirs.push(home.join(extra));
        }
    }
    dirs.iter()
        .map(|d| d.join(cmd))
        .find(|p| is_executable(p))
        .unwrap_or_else(|| PathBuf::from(cmd))
}

fn is_executable(p: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    p.metadata()
        .map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

/// Remove ANSI escape sequences (colours, cursor moves) from CLI output.
pub fn strip_ansi(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' {
            match chars.peek() {
                Some('[') => {
                    chars.next();
                    // CSI: parameters then one final byte in @..~
                    for c2 in chars.by_ref() {
                        if ('@'..='~').contains(&c2) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    chars.next();
                    // OSC: until BEL or ESC \
                    while let Some(c2) = chars.next() {
                        if c2 == '\u{7}' {
                            break;
                        }
                        if c2 == '\u{1b}' && chars.peek() == Some(&'\\') {
                            chars.next();
                            break;
                        }
                    }
                }
                // ESC, intermediate bytes, one final byte ("ESC ( B")
                Some(c2) if (' '..='/').contains(c2) => {
                    while chars.next_if(|c3| (' '..='/').contains(c3)).is_some() {}
                    chars.next();
                }
                _ => {
                    chars.next();
                }
            }
        } else if c != '\r' {
            out.push(c);
        }
    }
    out
}

/// What a Stop leaves as the failure text (see the reader thread in `send`).
const STOPPED: &str = "Stopped.";

/// A long error text cut in the middle: Node and Bun print the message first and a long
/// stack after it, so the last part alone was only stack frames and lost the message.
fn error_excerpt(s: &str, max: usize) -> String {
    let s = s.trim();
    if s.len() <= max {
        return s.to_owned();
    }
    let mut head = max / 5;
    while !s.is_char_boundary(head) {
        head -= 1;
    }
    format!("{}\n…\n{}", &s[..head], tail(s, max - max / 5).trim_start_matches('…'))
}

fn tail(s: &str, max: usize) -> String {
    let s = s.trim();
    if s.len() <= max {
        return s.to_owned();
    }
    let mut start = s.len() - max;
    while !s.is_char_boundary(start) {
        start += 1;
    }
    format!("…{}", &s[start..])
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_relative_command_path_is_from_the_home_folder() {
        let home = dirs::home_dir().unwrap();
        assert_eq!(resolve_cmd("bin/claude"), home.join("bin/claude"));
        assert_eq!(resolve_cmd("/opt/x/claude"), PathBuf::from("/opt/x/claude"));
        assert_eq!(resolve_cmd("~/.local/bin/claude"), home.join(".local/bin/claude"));
    }

    #[test]
    fn a_message_this_build_cannot_read_costs_that_message_only() {
        let f: ChatFile = serde_json::from_str(
            r#"{"messages":[{"role":"User","backend":"OpenCode","text":"hi","time":"10:00"},
                {"role":"Tool","backend":"OpenCode","text":"?","time":"10:01"}],"notes":"keep"}"#,
        )
        .unwrap();
        assert_eq!(f.messages.len(), 1);
        assert_eq!(f.notes, "keep");
        crate::store::take_dropped();
    }

    fn blank_chat() -> super::Chat {
        use super::*;
        Chat { file: ChatFile::default(), input: String::new(), running: None, dirty: false, confirm_new: false, saved_at: None, copy_owed: false, notes_dirty: false }
    }

    #[test]
    fn a_normal_exit_without_a_reply_says_why() {
        use super::*;
        let mut chat = blank_chat();
        chat.push(Role::User, Backend::Claude, "hi".into());
        chat.push(Role::Assistant, Backend::Claude, String::new());
        chat.finish(Backend::Claude, false, true, "Please run /login".into());
        let last = chat.file.messages.last().unwrap();
        assert_eq!((last.role, last.text.as_str()), (Role::Info, "Please run /login"));
        // no stderr either: still said
        chat.push(Role::Assistant, Backend::Claude, String::new());
        chat.finish(Backend::Claude, false, true, String::new());
        assert_eq!(chat.file.messages.last().unwrap().text, "no reply came back");
    }

    #[test]
    fn a_failed_first_claude_message_drops_its_made_up_session() {
        use super::*;
        let mut chat = blank_chat();
        chat.file.claude_session = Some("made-up".into());
        chat.push(Role::User, Backend::Claude, "hi".into());
        // the error text came on stdout and counted as a reply; the exit was not clean
        chat.push(Role::Assistant, Backend::Claude, "Invalid API key · Please run /login".into());
        chat.finish(Backend::Claude, true, false, "the command ended with an error".into());
        assert_eq!(chat.file.claude_session, None);
        // a Stop after real text leaves the session
        chat.file.claude_session = Some("real".into());
        chat.push(Role::Assistant, Backend::Claude, "half an answer".into());
        chat.finish(Backend::Claude, true, false, STOPPED.into());
        assert_eq!(chat.file.claude_session.as_deref(), Some("real"));
    }

    #[test]
    fn a_long_error_keeps_its_first_line_and_its_end() {
        let stack = format!("Error: ENOENT no such model\n{}", "    at frame\n".repeat(400));
        let out = super::error_excerpt(&stack, 1500);
        assert!(out.starts_with("Error: ENOENT"), "{out}");
        assert!(out.len() < 1700 && out.contains("…"));
        assert_eq!(super::error_excerpt("short", 1500), "short");
    }

    #[test]
    fn history_stays_under_its_byte_cap_but_keeps_the_running_exchange() {
        use super::*;
        let mut chat = Chat { file: ChatFile::default(), input: String::new(), running: None, dirty: false, confirm_new: false, saved_at: None, copy_owed: false, notes_dirty: false };
        let big = "x".repeat(MAX_REPLY);
        for _ in 0..20 {
            chat.push(Role::User, Backend::Claude, "q".into());
            chat.push(Role::Assistant, Backend::Claude, big.clone());
        }
        let total: usize = chat.file.messages.iter().map(|m| m.text.len()).sum();
        assert!(total <= MAX_HISTORY_BYTES, "{total}");
        assert_eq!(chat.file.messages.last().unwrap().text.len(), MAX_REPLY, "the newest reply stays");
        // one exchange over the cap on its own is still kept whole
        chat.file.messages.clear();
        chat.push(Role::User, Backend::Claude, "y".repeat(MAX_HISTORY_BYTES));
        chat.push(Role::Assistant, Backend::Claude, big.clone());
        assert_eq!(chat.file.messages.len(), 2);
    }

    #[test]
    fn ansi_cut_holds_half_escape_sequences() {
        assert_eq!(super::ansi_cut(b"abc"), 3);
        assert_eq!(super::ansi_cut(b"ab\x1b"), 2);
        assert_eq!(super::ansi_cut(b"ab\x1b[1;3"), 2);
        assert_eq!(super::ansi_cut(b"ab\x1b[1;32mcd"), 11);
        assert_eq!(super::ansi_cut(b"a\x1b]0;title"), 1);
        assert_eq!(super::ansi_cut(b"a\x1b]0;t\x07b"), 8);
        assert_eq!(super::ansi_cut(b"a\x1b]0;t\x1b"), 1);
        assert_eq!(super::ansi_cut(b"a\x1b]0;t\x1b\\b"), 9);
        assert_eq!(super::ansi_cut(b"a\x1b(B"), 4);
        assert_eq!(super::ansi_cut(b"a\x1b("), 1, "the final byte may still come");
        assert_eq!(super::strip_ansi("a\x1b(Bb\x1b#8c"), "abc");
        // a split sequence is whole again after the next read
        let s = b"x\x1b[1;32my";
        let cut = super::ansi_cut(&s[..4]);
        assert_eq!(super::strip_ansi(std::str::from_utf8(&s[..cut]).unwrap()), "x");
        assert_eq!(super::strip_ansi(std::str::from_utf8(&s[cut..]).unwrap()), "y");
    }

    #[test]
    fn utf8_cut_passes_bad_bytes_holds_half_chars() {
        assert_eq!(super::utf8_cut(b"abc"), 3);
        assert_eq!(super::utf8_cut(b"a\xffbc"), 4); // bad byte inside: all of it
        assert_eq!(super::utf8_cut("ab\u{e9}".as_bytes()), 4);
        assert_eq!(super::utf8_cut(&"ab\u{e9}".as_bytes()[..3]), 2); // half of é waits
        assert_eq!(super::utf8_cut(b"\xff\xfe"), 2);
    }

    use super::*;

    #[test]
    fn dropping_a_reply_lets_the_cli_clean_up_first() {
        let dir = std::env::temp_dir().join(format!("tempus-term-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mark = dir.join("termed");
        let script = format!("trap 'touch {}; exit 0' TERM; while :; do sleep 0.05; done", mark.display());
        let mut child = Command::new("sh").args(["-c", &script]).process_group(0).spawn().unwrap();
        std::thread::sleep(Duration::from_millis(200));
        let (_tx, rx) = mpsc::channel();
        let run = Running {
            rx,
            stop: Arc::new(AtomicBool::new(false)),
            backend: Backend::Claude,
            pgid: child.id() as i32,
            exited: Arc::new(AtomicBool::new(false)),
            termed: Arc::new(AtomicBool::new(false)),
            new_claude_session: false,
        };
        drop(run);
        let status = child.wait().unwrap();
        assert!(mark.exists(), "the CLI got SIGTERM first");
        assert!(status.success(), "it ended by itself, not by SIGKILL: {status:?}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn kill_group_ends_grandchildren() {
        // a "CLI" that starts a helper which keeps the stdout pipe open
        let mut child = Command::new("sh")
            .args(["-c", "sleep 300 & echo $!; wait"])
            .process_group(0)
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut line = String::new();
        std::io::BufReader::new(child.stdout.take().unwrap()).read_line(&mut line).unwrap();
        let helper: i32 = line.trim().parse().unwrap();
        kill_group(child.id() as i32);
        child.wait().unwrap();
        // the helper is gone too (it was a child of sh, reaped by init once killed)
        // SAFETY: signal 0 only checks that the pid exists.
        let alive = |pid: i32| unsafe { libc::kill(pid, 0) } == 0;
        for _ in 0..50 {
            if !alive(helper) {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        panic!("helper {helper} survived the group kill");
    }

    #[test]
    fn exit_is_seen_without_reaping() {
        let mut child = Command::new("sh").args(["-c", "exit 3"]).process_group(0).spawn().unwrap();
        let pid = child.id() as i32;
        let mut seen = false;
        for _ in 0..250 {
            if exited_unreaped(pid).unwrap() {
                seen = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(seen, "exit not seen");
        // still a zombie: the pid (and group id) is not free yet, asking again says so
        assert!(exited_unreaped(pid).unwrap());
        // SAFETY: signal 0 only checks that the pid exists.
        assert_eq!(unsafe { libc::kill(pid, 0) }, 0);
        // the exit status is still there for the real wait
        assert_eq!(child.wait().unwrap().code(), Some(3));
        assert!(exited_unreaped(pid).is_err());
    }

    #[test]
    fn strips_colours_and_osc() {
        assert_eq!(
            strip_ansi("\u{1b}[1;32mhi\u{1b}[0m there\r\n"),
            "hi there\n"
        );
        assert_eq!(strip_ansi("\u{1b}]0;title\u{7}ok"), "ok");
    }

    #[test]
    fn tail_keeps_char_boundaries() {
        let s = "é".repeat(100);
        let t = tail(&s, 11);
        assert!(t.starts_with('…'));
    }

    #[test]
    fn opencode_json_events() {
        let l = r#"{"type":"text","sessionID":"ses_1","part":{"type":"text","text":"pong"}}"#;
        assert_eq!(
            opencode_event(l),
            (Some("ses_1".into()), Some("pong\n\n".into()))
        );
        let l = r#"{"type":"step_finish","sessionID":"ses_1","part":{}}"#;
        assert_eq!(opencode_event(l), (Some("ses_1".into()), None));
        let l = r#"{"type":"error","error":{"name":"X","data":{"message":"no key"}}}"#;
        assert_eq!(opencode_event(l).1.as_deref(), Some("⚠ no key\n"));
    }

    #[test]
    fn resolve_absolute() {
        assert_eq!(resolve_cmd("/usr/bin/env"), PathBuf::from("/usr/bin/env"));
        // a ~ as typed in Settings is the home folder
        if let Some(home) = dirs::home_dir() {
            assert_eq!(resolve_cmd(" ~/.local/bin/claude "), home.join(".local/bin/claude"));
        }
    }
}
