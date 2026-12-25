// Copyright © 2026 LudaLunizz
// SPDX-License-Identifier: GPL-3.0-or-later

//! Playing a video of the photo safe without decrypting it to disk.
//!
//! A tiny HTTP server on 127.0.0.1 (a random port) serves the one video, decrypted
//! chunk by chunk as the player asks for it (Range requests, so seeking works). It only
//! answers a random 256-bit path, and only connections from processes of this user
//! (looked up in /proc/net/tcp). It stops when the player closes, when the safe locks,
//! and when Tempus quits. The player is mpv if installed, else VLC, both started so
//! they keep no history or resume position of it.

use crate::stream::Reader;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;
use zeroize::Zeroizing;

/// Connections served at once (a player opens one or two).
const MAX_CONNS: usize = 8;

pub struct Player {
    pub id: u64,
    child: Child,
    stop: Arc<AtomicBool>,
}

impl Player {
    /// How the player ended, once it has: Ok(()) for a normal close, else what is
    /// known (a codec it cannot play, a stream it could not open).
    pub fn ended(&mut self) -> Option<Result<(), String>> {
        match self.child.try_wait() {
            Ok(None) => None,
            Ok(Some(st)) if st.success() => Some(Ok(())),
            Ok(Some(st)) => Some(Err(st.to_string())),
            Err(e) => Some(Err(e.to_string())),
        }
    }

    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if matches!(self.child.try_wait(), Ok(None)) {
            let _ = self.child.kill();
        }
        let _ = self.child.wait();
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        self.stop();
    }
}

fn which(name: &str) -> Option<PathBuf> {
    which_in(&std::env::var_os("PATH")?, name)
}

/// The first absolute PATH entry that holds `name`. Not through `to_str` (a PATH that is
/// not UTF-8 read as "no player installed"), and no relative or empty entry: the player is
/// started from `/`, where such a path is another file or none.
fn which_in(path: &std::ffi::OsStr, name: &str) -> Option<PathBuf> {
    std::env::split_paths(path)
        .filter(|d| d.is_absolute())
        .map(|d| d.join(name))
        .find(|p| p.is_file())
}

/// The player that will be used, for the button's hint ("mpv", "VLC"), or None.
pub fn player_name() -> Option<&'static str> {
    if which("mpv").is_some() {
        Some("mpv")
    } else if which("vlc").is_some() {
        Some("VLC")
    } else {
        None
    }
}

fn mime(name: &str) -> &'static str {
    match name.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase()).as_deref() {
        Some("mp4" | "m4v") => "video/mp4",
        Some("mov") => "video/quicktime",
        Some("mkv") => "video/x-matroska",
        Some("webm") => "video/webm",
        Some("avi") => "video/x-msvideo",
        Some("3gp") => "video/3gpp",
        Some("mpg" | "mpeg") => "video/mpeg",
        Some("wmv") => "video/x-ms-wmv",
        Some("flv") => "video/x-flv",
        _ => "application/octet-stream",
    }
}

/// Start playing the sealed video at `path`.
pub fn play(id: u64, path: &Path, key: &[u8; 32], label: &str, name: &str) -> Result<Player, String> {
    // opened once here: a damaged file is said at once, not by a player that shows nothing
    let len = Reader::open(path, key, label).map_err(|e| e.to_string())?.len;
    let listener = TcpListener::bind("127.0.0.1:0").map_err(|e| e.to_string())?;
    listener.set_nonblocking(true).map_err(|e| e.to_string())?;
    let port = listener.local_addr().map_err(|e| e.to_string())?.port();
    let token: String = crate::secure::random::<32>().map_err(|e| e.to_string())?.iter().map(|b| format!("{b:02x}")).collect();
    let url = format!("http://127.0.0.1:{port}/{token}");
    let stop = Arc::new(AtomicBool::new(false));
    let served = Served {
        path: path.to_path_buf(),
        key: Zeroizing::new(*key),
        label: label.to_owned(),
        len,
        mime: mime(name),
        token,
    };
    {
        let stop = stop.clone();
        std::thread::spawn(move || serve(listener, Arc::new(served), stop));
    }
    // a fixed title: a process's command line is readable by every user (ps), and the
    // video's own name is as private as the video
    let title = "Photo safe video";
    let mut cmd = if let Some(mpv) = which("mpv") {
        let mut c = Command::new(mpv);
        // no config: no resume file, no watch history. The built-in scripts (osc, ytdl,
        // stats) still load without one, and the screenshot key and Shift+Q write files:
        // scripts off, screenshots and watch-later into a folder that is not there.
        // Old option names: newer mpv keeps them, an older one would refuse new ones
        c.args([
            "--no-config",
            "--force-window=yes",
            "--cache=yes",
            "--load-scripts=no",
            "--ytdl=no",
            "--screenshot-directory=/nonexistent/tempus",
            "--watch-later-directory=/nonexistent/tempus",
        ])
        .arg(format!("--title={title}"))
        .arg("--")
        .arg(&url);
        c
    } else if let Some(vlc) = which("vlc") {
        let mut c = Command::new(vlc);
        c.args([
            "--no-one-instance",
            "--no-playlist-enqueue",
            "--play-and-exit",
            "--no-qt-recentplay",
            "--qt-continue=0",
            "--no-media-library",
            "--no-metadata-network-access",
            "--no-qt-privacy-ask",
            // a snapshot (Shift+S) would be a plaintext frame in ~/Pictures
            "--snapshot-path=/nonexistent/tempus",
        ])
        .arg(format!("--meta-title={title}"))
        .arg(&url);
        c
    } else {
        stop.store(true, Ordering::SeqCst);
        return Err("no video player found: install mpv (sudo apt install mpv) or VLC".into());
    };
    cmd.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    // a frame the player would save anyway lands nowhere writable
    cmd.current_dir("/");
    // the player window goes when Tempus dies (a crash or kill skips lock())
    crate::quit::dies_with_us(crate::store::foreign(&mut cmd));
    match cmd.spawn() {
        Ok(child) => Ok(Player { id, child, stop }),
        Err(e) => {
            stop.store(true, Ordering::SeqCst);
            Err(format!("the player did not start: {e}"))
        }
    }
}

struct Served {
    path: PathBuf,
    key: Zeroizing<[u8; 32]>,
    label: String,
    len: u64,
    mime: &'static str,
    token: String,
}

fn serve(listener: TcpListener, served: Arc<Served>, stop: Arc<AtomicBool>) {
    let me = listener.local_addr().ok();
    let busy = Arc::new(AtomicUsize::new(0));
    while !stop.load(Ordering::SeqCst) {
        match listener.accept() {
            Ok((s, peer)) => {
                // another user's process: never served, whatever it sends
                if !me.is_some_and(|me| peer_is_mine(peer, me)) || busy.load(Ordering::SeqCst) >= MAX_CONNS {
                    continue;
                }
                busy.fetch_add(1, Ordering::SeqCst);
                let (served, stop, busy) = (served.clone(), stop.clone(), busy.clone());
                std::thread::spawn(move || {
                    // lint-allow(drop-call-result): the player closed the connection; each request stands alone
                    let _ = handle(s, &served, &stop);
                    busy.fetch_sub(1, Ordering::SeqCst);
                });
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => std::thread::sleep(Duration::from_millis(40)),
            Err(_) => std::thread::sleep(Duration::from_millis(200)),
        }
    }
}

fn hex_addr(a: SocketAddr) -> Option<String> {
    match a {
        // /proc/net/tcp writes the address as one u32 in host order (little endian here)
        SocketAddr::V4(v4) => Some(format!("{:08X}:{:04X}", u32::from_le_bytes(v4.ip().octets()), v4.port())),
        SocketAddr::V6(_) => None,
    }
}

/// The connection from `peer` to `me` belongs to a process of this user.
fn peer_is_mine(peer: SocketAddr, me: SocketAddr) -> bool {
    let (Some(p), Some(m)) = (hex_addr(peer), hex_addr(me)) else { return false };
    let Ok(table) = std::fs::read_to_string("/proc/net/tcp") else { return false };
    // SAFETY: getuid cannot fail and touches no memory of ours
    let uid = unsafe { libc::getuid() }.to_string();
    table.lines().skip(1).any(|l| {
        let f: Vec<&str> = l.split_whitespace().collect();
        f.len() > 7 && f[1] == p && f[2] == m && f[7] == uid
    })
}

/// What a `Range` header asks for (RFC 9110 14.2).
#[derive(Debug, PartialEq)]
enum Ask {
    /// Not a header to act on (another unit, not well formed, several ranges): ignored,
    /// the whole file is sent with 200.
    Whole,
    /// Well formed, but nothing of it is in the file: 416.
    Outside,
    /// (start, end inclusive), within the file.
    Part(u64, u64),
}

fn parse_range(h: &str, len: u64) -> Ask {
    let Some(spec) = h.trim().strip_prefix("bytes=") else { return Ask::Whole };
    // one range only (players ask for one); several are answered whole
    if spec.contains(',') {
        return Ask::Whole;
    }
    let Some((a, b)) = spec.trim().split_once('-') else { return Ask::Whole };
    // lint-allow(result-to-default): all digits, so only an overflow fails: past the end, answered as not satisfiable
    let num = |t: &str| (!t.is_empty() && t.bytes().all(|c| c.is_ascii_digit())).then(|| t.parse::<u64>().unwrap_or(u64::MAX));
    let (a, b) = (a.trim(), b.trim());
    if a.is_empty() {
        // suffix: the last n bytes
        let Some(n) = num(b) else { return Ask::Whole };
        if n == 0 || len == 0 {
            return Ask::Outside;
        }
        return Ask::Part(len.saturating_sub(n), len - 1);
    }
    let Some(s) = num(a) else { return Ask::Whole };
    let e = if b.is_empty() {
        u64::MAX
    } else {
        match num(b) {
            Some(e) if e >= s => e,
            _ => return Ask::Whole, // "5-2" is not well formed
        }
    };
    if s >= len {
        return Ask::Outside;
    }
    Ask::Part(s, e.min(len - 1))
}

fn handle(s: TcpStream, served: &Served, stop: &AtomicBool) -> io::Result<()> {
    s.set_nonblocking(false)?;
    s.set_read_timeout(Some(Duration::from_secs(20)))?;
    // short write waits, retried while the player is on: a paused player stops reading
    // once its cache is full, and a long pause must not close the connection
    s.set_write_timeout(Some(WRITE_WAIT))?;
    let mut rd = BufReader::new(s.try_clone()?);
    let mut first = String::new();
    rd.by_ref().take(4096).read_line(&mut first)?;
    let mut range = None;
    for _ in 0..64 {
        let mut l = String::new();
        if rd.by_ref().take(8192).read_line(&mut l)? == 0 || l.trim().is_empty() {
            break;
        }
        if let Some((k, v)) = l.split_once(':')
            && k.trim().eq_ignore_ascii_case("range")
        {
            range = Some(v.trim().to_owned());
        }
    }
    let mut w = s;
    let parts: Vec<&str> = first.split_whitespace().collect();
    let (method, target) = match parts.as_slice() {
        [m, t, ..] => (*m, *t),
        _ => return Ok(()),
    };
    let ok_path = target.strip_prefix('/').is_some_and(|t| crate::secure::constant_eq(t.as_bytes(), served.token.as_bytes()));
    if !ok_path || !(method == "GET" || method == "HEAD") {
        w.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")?;
        return Ok(());
    }
    let len = served.len;
    let (status, start, end) = match range.as_deref().map_or(Ask::Whole, |r| parse_range(r, len)) {
        Ask::Part(a, b) => ("206 Partial Content", a, b),
        Ask::Outside => {
            write!(w, "HTTP/1.1 416 Range Not Satisfiable\r\nContent-Range: bytes */{len}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")?;
            return Ok(());
        }
        Ask::Whole => ("200 OK", 0, len.saturating_sub(1)),
    };
    let count = if len == 0 { 0 } else { end - start + 1 };
    let mut head = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {}\r\nAccept-Ranges: bytes\r\nContent-Length: {count}\r\nCache-Control: no-store\r\nConnection: close\r\n",
        served.mime
    );
    if status.starts_with("206") {
        head.push_str(&format!("Content-Range: bytes {start}-{end}/{len}\r\n"));
    }
    head.push_str("\r\n");
    w.write_all(head.as_bytes())?;
    if method == "HEAD" || count == 0 {
        return Ok(());
    }
    let mut r = Reader::open(&served.path, &served.key, &served.label)?;
    let mut buf = Zeroizing::new(vec![0u8; 256 * 1024]);
    let mut off = start;
    while off <= end {
        if stop.load(Ordering::SeqCst) {
            break;
        }
        let want = ((end - off + 1) as usize).min(buf.len());
        let n = r.read_at(off, &mut buf[..want])?;
        if n == 0 {
            break;
        }
        write_patient(&mut w, &buf[..n], stop)?;
        off += n as u64;
    }
    Ok(())
}

const WRITE_WAIT: Duration = Duration::from_secs(1);
/// How long a paused player may keep a connection without reading.
const MAX_PAUSE: Duration = Duration::from_secs(6 * 3600);

/// `write_all` that waits out a reader that is not reading (a paused player) until
/// `stop` or MAX_PAUSE, instead of failing after one write timeout.
fn write_patient(w: &mut impl Write, mut data: &[u8], stop: &AtomicBool) -> io::Result<()> {
    let mut idle = Duration::ZERO;
    while !data.is_empty() {
        if stop.load(Ordering::SeqCst) {
            return Err(io::ErrorKind::Interrupted.into());
        }
        match w.write(data) {
            Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
            Ok(n) => {
                data = &data[n..];
                idle = Duration::ZERO;
            }
            Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => {
                idle += WRITE_WAIT;
                if idle >= MAX_PAUSE {
                    return Err(e);
                }
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}


#[cfg(test)]
mod tests {
    #[test]
    fn which_skips_relative_path_entries_and_reads_non_utf8() {
        use std::os::unix::ffi::OsStrExt;
        let dir = std::env::temp_dir().join(format!("tempus-which-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("fakeplayer"), b"").unwrap();
        // a relative entry and an empty one first: neither counts
        let mut path = b":.:".to_vec();
        path.extend_from_slice(b"/no/such\xff/dir:");
        path.extend_from_slice(dir.as_os_str().as_bytes());
        assert_eq!(super::which_in(std::ffi::OsStr::from_bytes(&path), "fakeplayer"), Some(dir.join("fakeplayer")));
        assert_eq!(super::which_in(std::ffi::OsStr::from_bytes(b":."), "fakeplayer"), None);
        std::fs::remove_dir_all(dir).unwrap();
    }

    use super::*;
    use std::io::Read;

    /// A reader that is not reading for a while (a paused player).
    struct Slow {
        stalls: usize,
        got: Vec<u8>,
    }
    impl Write for Slow {
        fn write(&mut self, b: &[u8]) -> io::Result<usize> {
            if self.stalls > 0 {
                self.stalls -= 1;
                return Err(io::ErrorKind::WouldBlock.into());
            }
            let n = b.len().min(3);
            self.got.extend_from_slice(&b[..n]);
            Ok(n)
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn a_paused_reader_is_waited_for_and_stop_ends_the_wait() {
        let stop = AtomicBool::new(false);
        let mut w = Slow { stalls: 40, got: Vec::new() };
        write_patient(&mut w, b"0123456789", &stop).unwrap();
        assert_eq!(w.got, b"0123456789");
        stop.store(true, Ordering::SeqCst);
        let mut w = Slow { stalls: 1, got: Vec::new() };
        assert!(write_patient(&mut w, b"x", &stop).is_err());
    }

    #[test]
    fn ranges() {
        use Ask::*;
        assert_eq!(parse_range("bytes=0-", 100), Part(0, 99));
        assert_eq!(parse_range("bytes=10-19", 100), Part(10, 19));
        assert_eq!(parse_range("bytes=90-500", 100), Part(90, 99));
        assert_eq!(parse_range("bytes=-10", 100), Part(90, 99));
        assert_eq!(parse_range("bytes=-500", 100), Part(0, 99));
        assert_eq!(parse_range("bytes=0-99999999999999999999999", 100), Part(0, 99));
        // nothing of it in the file: 416
        assert_eq!(parse_range("bytes=100-", 100), Outside);
        assert_eq!(parse_range("bytes=-0", 100), Outside);
        assert_eq!(parse_range("bytes=0-", 0), Outside);
        // not to act on: the whole file
        assert_eq!(parse_range("bytes=5-2", 100), Whole);
        assert_eq!(parse_range("items=0-1", 100), Whole);
        assert_eq!(parse_range("bytes=a-b", 100), Whole);
        assert_eq!(parse_range("bytes=+1-2", 100), Whole);
        assert_eq!(parse_range("bytes=0-1,5-6", 100), Whole);
    }

    #[test]
    fn serves_only_the_token_and_the_asked_range() {
        let key = [3u8; 32];
        let p = std::env::temp_dir().join(format!("tempus-vid-{}", uuid::Uuid::new_v4()));
        let data: Vec<u8> = (0..3_000_000u32).map(|i| (i % 253) as u8).collect();
        std::fs::write(&p, crate::stream::seal_bytes(&key, "photos/9.img", &data).unwrap()).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let addr = listener.local_addr().unwrap();
        let served = Served { path: p.clone(), key: Zeroizing::new(key), label: "photos/9.img".into(), len: data.len() as u64, mime: "video/mp4", token: "abc123".into() };
        let stop = Arc::new(AtomicBool::new(false));
        let s2 = stop.clone();
        let t = std::thread::spawn(move || serve(listener, Arc::new(served), s2));
        let ask = |req: &str| {
            let mut c = TcpStream::connect(addr).unwrap();
            c.write_all(req.as_bytes()).unwrap();
            let mut out = Vec::new();
            c.read_to_end(&mut out).unwrap();
            out
        };
        let body = |r: &[u8]| r.windows(4).position(|w| w == b"\r\n\r\n").map(|i| r[i + 4..].to_vec()).unwrap();
        let wrong = ask("GET /abc124 HTTP/1.1\r\nHost: x\r\n\r\n");
        assert!(wrong.starts_with(b"HTTP/1.1 404"));
        let part = ask("GET /abc123 HTTP/1.1\r\nRange: bytes=1048570-1048589\r\n\r\n");
        assert!(part.starts_with(b"HTTP/1.1 206"), "{}", String::from_utf8_lossy(&part[..40]));
        assert_eq!(body(&part), &data[1048570..1048590]);
        let all = ask("GET /abc123 HTTP/1.1\r\n\r\n");
        assert_eq!(body(&all), data);
        stop.store(true, Ordering::SeqCst);
        t.join().unwrap();
        assert!(TcpStream::connect_timeout(&addr, Duration::from_millis(300)).is_err(), "closed after stop");
        std::fs::remove_file(&p).unwrap();
    }
}

#[cfg(test)]
mod real_players {
    use super::*;

    /// ffprobe and VLC (no window, no sound) read a video with its index at the end
    /// through the server: Range requests work. `cargo test -- --ignored real_players`
    #[test]
    #[ignore]
    fn players_read_through_the_server() {
        let key = [5u8; 32];
        let dir = std::env::temp_dir().join(format!("tempus-vidreal-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let src = dir.join("a.mp4");
        // mp4 with the index (moov) at the end: the player must seek to read it
        assert!(Command::new("ffmpeg")
            .args(["-nostdin", "-v", "error", "-f", "lavfi", "-i", "testsrc=size=320x240:rate=10:duration=4", "-pix_fmt", "yuv420p", "-c:v", "mpeg4", "-y"])
            .arg(&src)
            .status()
            .unwrap()
            .success());
        let sealed = dir.join("1.img");
        std::fs::write(&sealed, crate::stream::seal_bytes(&key, "photos/1.img", &std::fs::read(&src).unwrap()).unwrap()).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let url = format!("http://{}/tok", listener.local_addr().unwrap());
        let len = crate::stream::Reader::open(&sealed, &key, "photos/1.img").unwrap().len;
        let served = Served { path: sealed, key: Zeroizing::new(key), label: "photos/1.img".into(), len, mime: "video/mp4", token: "tok".into() };
        let stop = Arc::new(AtomicBool::new(false));
        let s2 = stop.clone();
        let t = std::thread::spawn(move || serve(listener, Arc::new(served), s2));
        let out = Command::new("ffprobe").args(["-v", "error", "-show_entries", "format=duration", "-of", "csv=p=0", &url]).output().unwrap();
        let secs: f64 = String::from_utf8_lossy(&out.stdout).trim().parse().unwrap();
        assert!((secs - 4.0).abs() < 0.2, "{secs}");
        // decode every frame through the server
        let ok = Command::new("ffmpeg").args(["-nostdin", "-v", "error", "-i", &url, "-f", "null", "-"]).status().unwrap().success();
        assert!(ok, "ffmpeg decoded it");
        if which("vlc").is_some() {
            let mut c = Command::new("vlc")
                .args(["-I", "dummy", "--vout=dummy", "--aout=dummy", "--no-one-instance", "--play-and-exit", "--no-qt-recentplay", "--no-media-library", "--no-metadata-network-access", "--rate=4", "-vv"])
                .arg(&url)
                .stdout(Stdio::null())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap();
            let until = std::time::Instant::now() + Duration::from_secs(20);
            let st = loop {
                if let Some(st) = c.try_wait().unwrap() {
                    break st;
                }
                assert!(std::time::Instant::now() < until, "VLC did not finish");
                std::thread::sleep(Duration::from_millis(100));
            };
            let mut err = String::new();
            c.stderr.take().unwrap().read_to_string(&mut err).unwrap();
            assert!(st.success(), "VLC: {err}");
            // the mp4 demuxer took it and the decoder got pictures (not just an early exit)
            assert!(err.contains("using demux module \"mp4\""), "VLC did not open it as mp4");
            assert!(err.contains("using video decoder module") || err.contains("using decoder module"), "VLC decoded nothing");
            assert!(!err.contains("cannot open MRL") && !err.contains("unidentified"), "VLC could not read it");
        }
        stop.store(true, Ordering::SeqCst);
        t.join().unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
