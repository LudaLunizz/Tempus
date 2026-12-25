// Copyright © 2026 LudaLunizz
// SPDX-License-Identifier: GPL-3.0-or-later

//! What the desktop keeps about a file: wiped when the photo safe removes an original.
//!
//! GNOME (Files, the file picker, image viewers) keeps a small copy of every picture
//! and video it has shown, in `~/.cache/thumbnails/<size>/<md5 of the URI>.png`, and
//! the names of files opened in `~/.local/share/recently-used.xbel`. Removing the
//! original leaves both behind: a readable preview of a private picture, and its name.

#![forbid(unsafe_code)]

use md5::{Digest, Md5};
use std::path::{Path, PathBuf};

/// The `file://` URI GLib gives a path (`g_filename_to_uri`): the thumbnail's name is the
/// MD5 of exactly that text.
pub fn file_uri(path: &Path) -> String {
    use std::os::unix::ffi::OsStrExt;
    let mut s = String::from("file://");
    for &b in path.as_os_str().as_bytes() {
        if b.is_ascii_alphanumeric() || b"-_.!~*'()/&=+$,:@".contains(&b) {
            s.push(b as char);
        } else {
            s.push_str(&format!("%{b:02X}"));
        }
    }
    s
}

fn thumbnail_dirs() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    if let Some(c) = dirs::cache_dir() {
        roots.push(c.join("thumbnails"));
    }
    if let Some(h) = dirs::home_dir() {
        roots.push(h.join(".thumbnails")); // the old place
    }
    let mut out = Vec::new();
    for r in roots {
        for size in ["normal", "large", "x-large", "xx-large"] {
            out.push(r.join(size));
        }
        // fail/<program>/ holds markers of files a thumbnailer could not read
        if let Ok(list) = std::fs::read_dir(r.join("fail")) {
            out.extend(list.flatten().map(|e| e.path()).filter(|p| p.is_dir()));
        }
    }
    out
}

/// Remove the desktop's thumbnails of `path` (call before the file itself goes: the
/// path is made absolute from it). The number removed.
pub fn remove_thumbnails(path: &Path) -> usize {
    let dirs = thumbnail_dirs();
    let mut n = 0;
    for abs in spellings(path) {
        let name = format!("{:x}.png", Md5::digest(file_uri(&abs).as_bytes()));
        n += dirs.iter().filter(|d| std::fs::remove_file(d.join(&name)).is_ok()).count();
    }
    n
}

/// The absolute ways the desktop may have named `path`: as it was opened (through a
/// linked folder such as ~/Pictures on another drive) and with the links resolved.
fn spellings(path: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Ok(a) = std::path::absolute(path) {
        out.push(a);
    }
    if let Ok(c) = std::fs::canonicalize(path)
        && !out.contains(&c)
    {
        out.push(c);
    }
    if out.is_empty() {
        out.push(path.to_path_buf());
    }
    out
}

/// `text` with the bookmark of `uri` taken out, or None when it has none.
fn without_bookmark(text: &str, uri: &str) -> Option<String> {
    // GLib writes the href escaped like g_markup_escape_text
    let esc = uri.replace('&', "&amp;").replace('\'', "&apos;").replace('"', "&quot;").replace('<', "&lt;").replace('>', "&gt;");
    let open = format!("<bookmark href=\"{esc}\"");
    let start = text.find(&open)?;
    let close = "</bookmark>";
    let end = start + text[start..].find(close)? + close.len();
    // the whole lines: the indent before, the line end after
    let line_start = text[..start].rfind('\n').map_or(0, |i| i + 1);
    let end = if text[end..].starts_with('\n') { end + 1 } else { end };
    if !text[line_start..start].trim().is_empty() {
        return None; // not laid out as GLib writes it: left alone
    }
    Some(format!("{}{}", &text[..line_start], &text[end..]))
}

/// Take `path` out of the recently-used list. True when it was in it.
pub fn forget_recent(path: &Path) -> bool {
    let Some(file) = dirs::data_dir().map(|d| d.join("recently-used.xbel")) else { return false };
    // a linked list (dotfiles kept elsewhere): the file it points at is edited, not the
    // link replaced by a plain file
    // lint-allow(swallowed-error): a missing file is written at its plain path
    let file = std::fs::canonicalize(&file).unwrap_or(file);
    // GTK apps write the list too, without a lock we could take: if it changed while we
    // edited it, start again from the new text, else their entry is lost
    for _ in 0..3 {
        let Ok(text) = std::fs::read_to_string(&file) else { return false };
        let mut out = text.clone();
        let mut found = false;
        for abs in spellings(path) {
            let uri = file_uri(&abs);
            while let Some(next) = without_bookmark(&out, &uri) {
                out = next;
                found = true;
            }
        }
        if !found {
            return false;
        }
        // lint-allow(swallowed-error): unreadable counts as changed, so nothing is written over it
        if std::fs::read_to_string(&file).ok().as_deref() == Some(text.as_str()) {
            return crate::secure::write_private(&file, out.as_bytes()).is_ok();
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uris_as_glib_writes_them() {
        // checked against GLib.filename_to_uri
        assert_eq!(
            file_uri(Path::new("/home/a b/é!$&'()*+,;=:@~-_.x#?%[].png")),
            "file:///home/a%20b/%C3%A9!$&'()*+,%3B=:@~-_.x%23%3F%25%5B%5D.png"
        );
        // the freedesktop spec's own example
        assert_eq!(format!("{:x}", Md5::digest(b"file:///home/jens/photos/me.png")), "c6ee772d9e49320e97ec29a7eb5b1697");
    }

    #[test]
    fn a_linked_folder_gives_both_spellings() {
        let base = std::env::temp_dir().join(format!("tempus-traces-{}", uuid::Uuid::new_v4()));
        let real = base.join("real");
        std::fs::create_dir_all(&real).unwrap();
        std::fs::write(real.join("a.png"), b"x").unwrap();
        std::os::unix::fs::symlink(&real, base.join("link")).unwrap();
        let got = spellings(&base.join("link/a.png"));
        assert_eq!(got.len(), 2);
        assert_eq!(got[0], base.join("link/a.png"));
        assert_eq!(got[1], std::fs::canonicalize(real.join("a.png")).unwrap());
        // no link: one spelling
        assert_eq!(spellings(&real.join("a.png")).len(), 1);
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn a_bookmark_is_cut_out_whole() {
        let x = "<xbel>\n  <bookmark href=\"file:///a/b.jpg\" added=\"x\">\n    <info/>\n  </bookmark>\n  <bookmark href=\"file:///a/c.jpg\">\n  </bookmark>\n</xbel>\n";
        let out = without_bookmark(x, "file:///a/b.jpg").unwrap();
        assert_eq!(out, "<xbel>\n  <bookmark href=\"file:///a/c.jpg\">\n  </bookmark>\n</xbel>\n");
        assert!(without_bookmark(&out, "file:///a/b.jpg").is_none());
        let amp = "<x>\n  <bookmark href=\"file:///a&amp;b.jpg\">\n  </bookmark>\n</x>\n";
        assert_eq!(without_bookmark(amp, "file:///a&b.jpg").unwrap(), "<x>\n</x>\n");
        // GLib writes an apostrophe as &apos;
        let apos = "<x>\n  <bookmark href=\"file:///Dad&apos;s.jpg\">\n  </bookmark>\n</x>\n";
        assert_eq!(without_bookmark(apos, "file:///Dad's.jpg").unwrap(), "<x>\n</x>\n");
    }
}
