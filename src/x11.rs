// Copyright © 2026 LudaLunizz
// SPDX-License-Identifier: GPL-3.0-or-later

//! Small X11 (EWMH) helpers for windows running under X11 or XWayland.

#![forbid(unsafe_code)]

use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{AtomEnum, ConnectionExt, PropMode};
use x11rb::wrapper::ConnectionExt as _;

/// The X11 window id behind an eframe window, if it is an X11 window.
pub fn window_id(frame: &eframe::Frame) -> Option<u32> {
    let h = frame.window_handle();
    match h.ok()?.as_raw() {
        RawWindowHandle::Xlib(h) => Some(h.window as u32),
        RawWindowHandle::Xcb(h) => Some(h.window.get()),
        _ => None,
    }
}

/// Set the window type and states as properties on a window that is not shown yet.
/// The window manager reads them when the window is mapped; messages sent before that
/// are ignored (GNOME/Mutter does).
pub fn prepare_unmapped(
    win: u32,
    above: bool,
    all_workspaces: bool,
    workspace: Option<u32>,
) -> Result<(), Box<dyn std::error::Error>> {
    let (conn, _) = x11rb::connect(None)?;
    let atom = |name: &[u8]| -> Result<u32, Box<dyn std::error::Error>> {
        Ok(conn.intern_atom(false, name)?.reply()?.atom)
    };
    let wtype = atom(b"_NET_WM_WINDOW_TYPE")?;
    let utility = atom(b"_NET_WM_WINDOW_TYPE_UTILITY")?;
    conn.change_property32(PropMode::REPLACE, win, wtype, AtomEnum::ATOM, &[utility])?;
    let mut states = vec![
        atom(b"_NET_WM_STATE_SKIP_TASKBAR")?,
        atom(b"_NET_WM_STATE_SKIP_PAGER")?,
    ];
    if above {
        states.push(atom(b"_NET_WM_STATE_ABOVE")?);
    }
    if all_workspaces {
        states.push(atom(b"_NET_WM_STATE_STICKY")?);
    }
    // all workspaces, or the one the note was on (else the window manager picks the
    // current one)
    let on = if all_workspaces { Some(ALL_DESKTOPS) } else { workspace };
    if let Some(n) = on {
        let desktop = atom(b"_NET_WM_DESKTOP")?;
        conn.change_property32(PropMode::REPLACE, win, desktop, AtomEnum::CARDINAL, &[n])?;
    }
    let state = atom(b"_NET_WM_STATE")?;
    // checked (one round trip): the server has taken every property before winit maps
    // the window on its own connection, which the server need not order after ours
    conn.change_property32(PropMode::REPLACE, win, state, AtomEnum::ATOM, &states)?.check()?;
    Ok(())
}

/// `_NET_WM_DESKTOP` of a window on every workspace.
const ALL_DESKTOPS: u32 = 0xFFFF_FFFF;

/// The workspace a window is on, or None (on all of them, or not known).
pub fn desktop_of(win: u32) -> Option<u32> {
    let (conn, _) = x11rb::connect(None).ok()?;
    let atom = conn.intern_atom(false, b"_NET_WM_DESKTOP").ok()?.reply().ok()?.atom;
    let r = conn.get_property(false, win, atom, AtomEnum::CARDINAL, 0, 1).ok()?.reply().ok()?;
    r.value32().and_then(|mut v| v.next()).filter(|&n| n != ALL_DESKTOPS)
}

/// Marks a note window that is in the note group (Ctrl+click), read by the note that
/// is Ctrl+dragged.
const GROUP_ATOM: &[u8] = b"_TEMPUS_NOTE_GROUP";

/// Set or clear the group mark on a note window.
pub fn set_grouped(win: u32, grouped: bool) -> Result<(), Box<dyn std::error::Error>> {
    let (conn, _) = x11rb::connect(None)?;
    let atom = conn.intern_atom(false, GROUP_ATOM)?.reply()?.atom;
    if grouped {
        conn.change_property32(PropMode::REPLACE, win, atom, AtomEnum::CARDINAL, &[1])?.check()?;
    } else {
        conn.delete_property(win, atom)?.check()?;
    }
    conn.flush()?;
    Ok(())
}

/// A group move: Tempus moves every grouped note window itself, following the
/// pointer. Not through the window manager, whose Ctrl+drag belongs to Tiling Shell
/// (it would tile the dragged note).
pub struct GroupMove {
    conn: x11rb::rust_connection::RustConnection,
    root: u32,
    pointer: (i32, i32),
    last: (i32, i32),
    /// The dragged window and the other grouped ones, with where they were at the start.
    wins: Vec<(u32, i32, i32)>,
}

impl GroupMove {
    /// Start from the dragged window `win` and every other window marked as grouped.
    /// `press`: where the button went down, in pixels inside `win` (the pointer has
    /// moved on a bit by the time a press counts as a drag).
    pub fn start(win: u32, press: (i32, i32)) -> Result<Self, Box<dyn std::error::Error>> {
        let (conn, screen) = x11rb::connect(None)?;
        let root = conn.setup().roots[screen].root;
        let atom = |name: &[u8]| -> Result<u32, Box<dyn std::error::Error>> {
            Ok(conn.intern_atom(false, name)?.reply()?.atom)
        };
        let group = atom(GROUP_ATOM)?;
        let list = atom(b"_NET_CLIENT_LIST")?;
        let clients: Vec<u32> = conn
            .get_property(false, root, list, AtomEnum::WINDOW, 0, 4096)?
            .reply()?
            .value32()
            .map(|v| v.collect())
            .unwrap_or_default();
        // only notes the user can see: on this workspace or on all of them (a grouped
        // note on another workspace would otherwise move unseen)
        let desktop_atom = atom(b"_NET_WM_DESKTOP")?;
        let desktop_of = |w: u32| -> Option<u32> {
            conn.get_property(false, w, desktop_atom, AtomEnum::CARDINAL, 0, 1)
                .ok()?
                .reply()
                .ok()?
                .value32()?
                .next()
        };
        let current = atom(b"_NET_CURRENT_DESKTOP").ok().and_then(|a| {
            conn.get_property(false, root, a, AtomEnum::CARDINAL, 0, 1).ok()?.reply().ok()?.value32()?.next()
        });
        let visible = |w: u32| match (current, desktop_of(w)) {
            (Some(cur), Some(d)) => d == cur || d == ALL_DESKTOPS,
            // no workspace info: move it anyway
            _ => true,
        };
        let (x, y) = root_pos(&conn, root, win)?;
        let mut wins = vec![(win, x, y)];
        for w in clients.into_iter().filter(|&w| w != win) {
            // a window closed meanwhile: skipped
            // lint-allow(swallowed-error): a window closed meanwhile is skipped
            let Ok(r) = conn.get_property(false, w, group, AtomEnum::CARDINAL, 0, 1)?.reply() else {
                continue;
            };
            if r.value32().and_then(|mut v| v.next()) != Some(1) || !visible(w) {
                continue;
            }
            if let Ok((x, y)) = root_pos(&conn, root, w) {
                wins.push((w, x, y));
            }
        }
        let pointer = (x + press.0, y + press.1);
        Ok(Self { conn, root, pointer, last: pointer, wins })
    }

    /// Move every window by however far the pointer has moved since the start.
    pub fn follow(&mut self) -> Result<(), Box<dyn std::error::Error>> {
        use x11rb::protocol::xproto::ConfigureWindowAux;
        let now = pointer_pos(&self.conn, self.root)?;
        if now == self.last {
            return Ok(());
        }
        self.last = now;
        let (dx, dy) = (now.0 - self.pointer.0, now.1 - self.pointer.1);
        for &(w, x, y) in &self.wins {
            // a note closed meanwhile only gives an error event, which is not read
            self.conn.configure_window(w, &ConfigureWindowAux::new().x(x + dx).y(y + dy))?;
        }
        self.conn.flush()?;
        // throw away the error events of closed notes, else the queue grows per call
        while let Ok(Some(_)) = self.conn.poll_for_event() {}
        Ok(())
    }
}

/// The size of the whole desktop (all monitors together), in pixels.
pub fn desktop_size() -> Option<(i32, i32)> {
    let (conn, screen) = x11rb::connect(None).ok()?;
    let s = &conn.setup().roots[screen];
    Some((s.width_in_pixels.into(), s.height_in_pixels.into()))
}

/// The desktop in the logical units saved window positions are in (pixels divided by
/// the scale winit uses on X11: WINIT_X11_SCALE_FACTOR, else Xft.dpi / 96). Raw pixels
/// let a note saved on an unplugged monitor of a 200 % desktop still pass as on screen.
pub fn desktop_points() -> Option<(i32, i32)> {
    let (w, h) = desktop_size()?;
    let k = scale_factor();
    Some(((w as f64 / k).round() as i32, (h as f64 / k).round() as i32))
}

/// The monitors (x, y, width, height), in the same logical units as
/// [`desktop_points`], the primary one first. None when RandR cannot tell.
pub fn monitors_points() -> Option<Vec<[f32; 4]>> {
    use x11rb::protocol::randr::ConnectionExt as _;
    let (conn, screen) = x11rb::connect(None).ok()?;
    let root = conn.setup().roots[screen].root;
    let r = conn.randr_get_monitors(root, true).ok()?.reply().ok()?;
    let k = scale_factor() as f32;
    let mut mons: Vec<(bool, [f32; 4])> = r
        .monitors
        .iter()
        .filter(|m| m.width > 0 && m.height > 0)
        .map(|m| (m.primary, [m.x as f32 / k, m.y as f32 / k, m.width as f32 / k, m.height as f32 / k]))
        .collect();
    mons.sort_by_key(|(primary, _)| !primary);
    (!mons.is_empty()).then(|| mons.into_iter().map(|(_, m)| m).collect())
}

/// The mouse pointer, in the same logical units as [`desktop_points`]: where a note
/// opened from the menu goes (the pointer is on a monitor; (0,0) is not on every layout).
pub fn pointer_points() -> Option<[f32; 2]> {
    let (conn, screen) = x11rb::connect(None).ok()?;
    let root = conn.setup().roots[screen].root;
    // lint-allow(swallowed-error): no pointer to read means no position to give
    let (x, y) = pointer_pos(&conn, root).ok()?;
    let k = scale_factor();
    Some([(x as f64 / k) as f32, (y as f64 / k) as f32])
}

/// The scale winit uses on X11, so saved positions and the desktop are in the same
/// units: WINIT_X11_SCALE_FACTOR (a number, or "randr"), else Xft.dpi / 96, else what
/// RandR's monitor size gives (winit's own rule). winit works it out per monitor; the
/// primary one is used here.
fn scale_factor() -> f64 {
    let ok = |k: f64| (k.is_finite() && (0.5..=8.0).contains(&k)).then_some(k);
    let env = std::env::var("WINIT_X11_SCALE_FACTOR").unwrap_or_default();
    if let Some(k) = env.trim().parse().ok().and_then(ok) {
        return k;
    }
    if !env.trim().eq_ignore_ascii_case("randr")
        && let Some(k) = xft_dpi().map(|d| d / 96.0).and_then(ok)
    {
        return k;
    }
    randr_primary_factor().unwrap_or(1.0)
}

/// winit's `calc_dpi_factor` (winit 0.30, x11/util/randr.rs) for the primary monitor.
fn randr_primary_factor() -> Option<f64> {
    use x11rb::protocol::randr::ConnectionExt as _;
    let (conn, screen) = x11rb::connect(None).ok()?;
    let root = conn.setup().roots[screen].root;
    let r = conn.randr_get_monitors(root, true).ok()?.reply().ok()?;
    let m = r.monitors.iter().find(|m| m.primary).or(r.monitors.first())?;
    Some(dpi_factor((m.width.into(), m.height.into()), (m.width_in_millimeters, m.height_in_millimeters)))
}

fn dpi_factor((w_px, h_px): (u32, u32), (w_mm, h_mm): (u32, u32)) -> f64 {
    if w_mm == 0 || h_mm == 0 {
        return 1.0;
    }
    let ppmm = ((w_px as f64 * h_px as f64) / (w_mm as f64 * h_mm as f64)).sqrt();
    // steps of 1/12, never below 1, as winit does
    let k = ((ppmm * (12.0 * 25.4 / 96.0)).round() / 12.0).max(1.0);
    if k <= 20.0 { k } else { 1.0 }
}

/// Xft.dpi from the root window's RESOURCE_MANAGER, as winit reads it.
fn xft_dpi() -> Option<f64> {
    let (conn, screen) = x11rb::connect(None).ok()?;
    let root = conn.setup().roots[screen].root;
    let r = conn.get_property(false, root, AtomEnum::RESOURCE_MANAGER, AtomEnum::STRING, 0, 1 << 16).ok()?.reply().ok()?;
    parse_xft_dpi(&String::from_utf8_lossy(&r.value))
}

fn parse_xft_dpi(res: &str) -> Option<f64> {
    res.lines().find_map(|l| l.strip_prefix("Xft.dpi:")).and_then(|v| v.trim().parse().ok())
}


/// Whether a window of process `pid` is managed (listed by the window manager, so it
/// is on screen): `_NET_WM_PID` of every window in `_NET_CLIENT_LIST`.
pub fn pid_has_window(pid: u32) -> Result<bool, Box<dyn std::error::Error>> {
    let (conn, screen) = x11rb::connect(None)?;
    let root = conn.setup().roots[screen].root;
    let atom = |name: &[u8]| -> Result<u32, Box<dyn std::error::Error>> {
        Ok(conn.intern_atom(false, name)?.reply()?.atom)
    };
    let list = atom(b"_NET_CLIENT_LIST")?;
    let wm_pid = atom(b"_NET_WM_PID")?;
    let clients: Vec<u32> = conn
        .get_property(false, root, list, AtomEnum::WINDOW, 0, 4096)?
        .reply()?
        .value32()
        .map(|v| v.collect())
        .unwrap_or_default();
    for w in clients {
        // a window closed meanwhile: skipped
        // lint-allow(swallowed-error): a window closed meanwhile is skipped
        let Ok(r) = conn.get_property(false, w, wm_pid, AtomEnum::CARDINAL, 0, 1)?.reply() else { continue };
        if r.value32().and_then(|mut v| v.next()) == Some(pid) {
            return Ok(true);
        }
    }
    Ok(false)
}

fn pointer_pos(
    conn: &x11rb::rust_connection::RustConnection,
    root: u32,
) -> Result<(i32, i32), Box<dyn std::error::Error>> {
    let r = conn.query_pointer(root)?.reply()?;
    Ok((r.root_x.into(), r.root_y.into()))
}
/// Where a window's top-left corner is on the screen.
fn root_pos(
    conn: &x11rb::rust_connection::RustConnection,
    root: u32,
    win: u32,
) -> Result<(i32, i32), Box<dyn std::error::Error>> {
    let r = conn.translate_coordinates(win, root, 0, 0)?.reply()?;
    Ok((r.dst_x.into(), r.dst_y.into()))
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_randr_scale_is_winits() {
        // a 27" 1440p monitor (597 x 336 mm): 7/6, as winit gives it
        assert!((super::dpi_factor((2560, 1440), (597, 336)) - 14.0 / 12.0).abs() < 1e-9);
        // a 24" 1080p one: 1; no size known: 1
        assert_eq!(super::dpi_factor((1920, 1080), (527, 296)), 1.0);
        assert_eq!(super::dpi_factor((1920, 1080), (0, 0)), 1.0);
    }

    #[test]
    fn xft_dpi_is_read_from_the_resources() {
        assert_eq!(super::parse_xft_dpi("Xcursor.size:\t24\nXft.dpi:\t192\n"), Some(192.0));
        assert_eq!(super::parse_xft_dpi("Xcursor.size:\t24\n"), None);
    }
}
