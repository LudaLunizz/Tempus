// Copyright © 2026 LudaLunizz
// SPDX-License-Identifier: GPL-3.0-or-later

//! Sealed files read in pieces: the photo safe's videos (gigabytes, played while they
//! stay encrypted on disk), pictures and thumbnails.
//!
//! Format: a 36-byte header, `PLNSTRM1` + 16 random bytes + chunk size (u32 LE) + stream
//! length (u64 LE), then the stream in chunks, each sealed with XChaCha20-Poly1305
//! (16-byte tag). Nonce = the 16 random bytes + the chunk number (u64 BE). The associated
//! data holds the file's label (its name: one file cannot stand in for another), the
//! whole header, the chunk number and a last-chunk flag, so chunks cannot be swapped,
//! dropped, repeated or cut off, and the header cannot be changed.
//!
//! The stream is the real length (u64 LE), the content, then zeros up to a Padmé size
//! (at most ~12 % more): the file size on disk does not give the exact size of the
//! original, so a known picture or video cannot be recognised in the safe by its size.

#![forbid(unsafe_code)]

use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{Key, XChaCha20Poly1305, XNonce};
use sha2::{Digest, Sha256};
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::Path;
use zeroize::Zeroizing;

pub const MAGIC: &[u8; 8] = b"PLNSTRM1";
const HEAD: usize = 36;
const TAG: u64 = 16;
/// Plain bytes per chunk.
pub const CHUNK: usize = 1 << 20;
/// The real length at the start of the stream.
const LEN: u64 = 8;
/// Far above any video, far below where the offsets overflow.
const MAX_STREAM: u64 = 1 << 42;

pub fn is_stream(bytes: &[u8]) -> bool {
    bytes.starts_with(MAGIC)
}

/// Padmé: `n` rounded up so that only O(log log n) bits of it are left to see.
pub fn padme(n: u64) -> u64 {
    if n < 2 {
        return n;
    }
    let e = 63 - u64::from(n.leading_zeros()); // floor(log2 n)
    let s = 64 - u64::from(e.leading_zeros()); // floor(log2 e) + 1
    let mask = (1u64 << (e - s.min(e))) - 1;
    // saturating: a damaged header that passed its checks can give a length near u64::MAX
    n.saturating_add(mask) & !mask
}

fn invalid(msg: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg.to_owned())
}

fn aad(label: &str, head: &[u8; HEAD], i: u64, last: bool) -> Vec<u8> {
    let mut a = Vec::with_capacity(32 + label.len() + HEAD);
    a.extend_from_slice(b"planner-stream-v1\n");
    a.extend_from_slice(label.as_bytes());
    a.push(b'\n');
    a.extend_from_slice(head);
    a.extend_from_slice(&i.to_be_bytes());
    a.push(u8::from(last));
    a
}

fn nonce(head: &[u8; HEAD], i: u64) -> [u8; 24] {
    let mut n = [0u8; 24];
    n[..16].copy_from_slice(&head[8..24]);
    n[16..].copy_from_slice(&i.to_be_bytes());
    n
}

fn chunks(total: u64, chunk: u64) -> u64 {
    total.div_ceil(chunk)
}

/// Seal `len` bytes from `src` into `out` (a fresh file). The SHA-256 of what was read
/// comes back, to check the stored copy against. Fails when `src` gives more or fewer
/// than `len` bytes (a file that changed while it was read).
pub fn seal_into(out: &mut impl Write, key: &[u8; 32], label: &str, src: &mut impl Read, len: u64) -> io::Result<[u8; 32]> {
    let total = padme(LEN + len);
    if total > MAX_STREAM {
        return Err(io::Error::other("too big for the safe"));
    }
    let mut head = [0u8; HEAD];
    head[..8].copy_from_slice(MAGIC);
    head[8..24].copy_from_slice(&crate::secure::random::<16>()?);
    head[24..28].copy_from_slice(&(CHUNK as u32).to_le_bytes());
    head[28..36].copy_from_slice(&total.to_le_bytes());
    out.write_all(&head)?;
    let cipher = XChaCha20Poly1305::new(Key::from_slice(key));
    let n = chunks(total, CHUNK as u64);
    let mut hash = Sha256::new();
    let mut left = len; // content still to read
    let mut buf = Zeroizing::new(vec![0u8; CHUNK]);
    for i in 0..n {
        let size = (total - i * CHUNK as u64).min(CHUNK as u64) as usize;
        let mut at = 0;
        if i == 0 {
            buf[..8].copy_from_slice(&len.to_le_bytes());
            at = 8;
        }
        let take = ((size - at) as u64).min(left) as usize;
        src.read_exact(&mut buf[at..at + take]).map_err(|e| {
            if e.kind() == io::ErrorKind::UnexpectedEof { io::Error::other("the file got shorter while it was read") } else { e }
        })?;
        hash.update(&buf[at..at + take]);
        left -= take as u64;
        buf[at + take..size].fill(0);
        let ct = cipher
            .encrypt(XNonce::from_slice(&nonce(&head, i)), Payload { msg: &buf[..size], aad: &aad(label, &head, i, i + 1 == n) })
            .map_err(|_| io::Error::other("encryption failed"))?;
        out.write_all(&ct)?;
    }
    let mut probe = [0u8; 1];
    if src.read(&mut probe)? != 0 {
        return Err(io::Error::other("the file got longer while it was read"));
    }
    Ok(hash.finalize().into())
}

/// Seal bytes already in memory (a picture, a thumbnail).
pub fn seal_bytes(key: &[u8; 32], label: &str, plain: &[u8]) -> io::Result<Vec<u8>> {
    let mut out = Vec::with_capacity(HEAD + padme(LEN + plain.len() as u64) as usize + 64);
    seal_into(&mut out, key, label, &mut io::Cursor::new(plain), plain.len() as u64)?;
    Ok(out)
}

/// A sealed stream on disk, opened for reading anywhere in it.
pub struct Reader {
    file: File,
    key: Zeroizing<[u8; 32]>,
    label: String,
    head: [u8; HEAD],
    chunk: u64,
    total: u64,
    n: u64,
    /// The real length of the content.
    pub len: u64,
    cached: Option<(u64, Zeroizing<Vec<u8>>)>,
}

impl Reader {
    pub fn open(path: &Path, key: &[u8; 32], label: &str) -> io::Result<Self> {
        let mut file = File::open(path)?;
        let mut head = [0u8; HEAD];
        // too short is no sealed stream; a read error (a failing disk) is said as such
        file.read_exact(&mut head)
            .map_err(|e| if e.kind() == io::ErrorKind::UnexpectedEof { invalid("not a sealed stream") } else { e })?;
        if !is_stream(&head) {
            return Err(invalid("not a sealed stream"));
        }
        let chunk = u64::from(u32::from_le_bytes(head[24..28].try_into().unwrap_or_default()));
        let total = u64::from_le_bytes(head[28..36].try_into().unwrap_or_default());
        if !(4096..=1 << 24).contains(&chunk) || !(LEN..=MAX_STREAM).contains(&total) {
            return Err(invalid("damaged header"));
        }
        let n = chunks(total, chunk);
        // a cut-off or grown file is damaged before any chunk is read
        if file.metadata()?.len() != HEAD as u64 + total + n * TAG {
            return Err(invalid("wrong length (damaged or cut off)"));
        }
        let mut r = Self { file, key: Zeroizing::new(*key), label: label.to_owned(), head, chunk, total, n, len: 0, cached: None };
        let first = r.chunk_at(0)?;
        let len = u64::from_le_bytes(first[..8].try_into().map_err(|_| invalid("damaged"))?);
        if padme(LEN + len) != total {
            return Err(invalid("damaged length"));
        }
        r.len = len;
        Ok(r)
    }

    fn chunk_at(&mut self, i: u64) -> io::Result<&[u8]> {
        if self.cached.as_ref().is_none_or(|(c, _)| *c != i) {
            self.cached = None;
            let size = (self.total - i * self.chunk).min(self.chunk);
            let mut ct = vec![0u8; (size + TAG) as usize];
            self.file.seek(SeekFrom::Start(HEAD as u64 + i * (self.chunk + TAG)))?;
            self.file.read_exact(&mut ct)?;
            let plain = XChaCha20Poly1305::new(Key::from_slice(&*self.key))
                .decrypt(
                    XNonce::from_slice(&nonce(&self.head, i)),
                    Payload { msg: &ct, aad: &aad(&self.label, &self.head, i, i + 1 == self.n) },
                )
                .map_err(|_| invalid("cannot be decrypted (damaged, another key, or another file's)"))?;
            self.cached = Some((i, Zeroizing::new(plain)));
        }
        Ok(self.cached.as_ref().map(|(_, p)| p.as_slice()).unwrap_or_default())
    }

    /// Content from `off` into `buf`; 0 at the end.
    pub fn read_at(&mut self, off: u64, buf: &mut [u8]) -> io::Result<usize> {
        if off >= self.len || buf.is_empty() {
            return Ok(0);
        }
        let pos = off + LEN;
        let i = pos / self.chunk;
        let at = (pos % self.chunk) as usize;
        let room = (self.len - off).min(buf.len() as u64) as usize;
        let c = self.chunk_at(i)?;
        let take = room.min(c.len() - at);
        buf[..take].copy_from_slice(&c[at..at + take]);
        Ok(take)
    }

    /// The whole content (pictures and thumbnails: kept below `max`).
    pub fn read_all(&mut self, max: u64) -> io::Result<Zeroizing<Vec<u8>>> {
        if self.len > max {
            return Err(invalid("too big to open here"));
        }
        let mut out = Zeroizing::new(vec![0u8; self.len as usize]);
        let mut off = 0;
        while off < self.len {
            let n = self.read_at(off, &mut out[off as usize..])?;
            if n == 0 {
                return Err(invalid("cut off"));
            }
            off += n as u64;
        }
        Ok(out)
    }

    /// Every chunk read and checked once: the SHA-256 of the content.
    pub fn hash(&mut self) -> io::Result<[u8; 32]> {
        // one pass, each chunk decrypted once; the padding chunks after the content are
        // checked too
        let mut h = Sha256::new();
        let (chunk, end) = (self.chunk, LEN + self.len);
        for i in 0..self.n {
            let c = self.chunk_at(i)?;
            let from = i * chunk;
            let a = LEN.saturating_sub(from).min(c.len() as u64) as usize;
            let b = end.saturating_sub(from).min(c.len() as u64) as usize;
            if a < b {
                h.update(&c[a..b]);
            }
        }
        Ok(h.finalize().into())
    }

    /// The content written to `out`.
    pub fn copy_to(&mut self, out: &mut impl Write) -> io::Result<()> {
        let mut buf = Zeroizing::new(vec![0u8; CHUNK]);
        let mut off = 0;
        while off < self.len {
            let n = self.read_at(off, &mut buf)?;
            out.write_all(&buf[..n])?;
            off += n as u64;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: [u8; 32] = [7; 32];

    fn tmp() -> std::path::PathBuf {
        std::env::temp_dir().join(format!("tempus-stream-{}", uuid::Uuid::new_v4()))
    }

    #[test]
    fn a_read_error_is_not_called_a_foreign_file() {
        let short = tmp();
        std::fs::write(&short, b"too short").unwrap();
        let e = Reader::open(&short, &KEY, "x").err().unwrap();
        assert_eq!((e.kind(), e.to_string()), (io::ErrorKind::InvalidData, "not a sealed stream".into()));
        std::fs::remove_file(&short).unwrap();
        // a folder cannot be read as a file: said as that, not as "not a sealed stream"
        let e = Reader::open(&std::env::temp_dir(), &KEY, "x").err().unwrap();
        assert_ne!(e.to_string(), "not a sealed stream");
    }

    #[test]
    fn padme_rounds_up_a_little() {
        assert_eq!((padme(0), padme(1), padme(9)), (0, 1, 10));
        for n in [8u64, 100, 4097, 1 << 20, 3_000_000_123, 5 << 30] {
            let p = padme(n);
            assert!(p >= n && p - n <= n / 8 + 1, "{n} -> {p}");
        }
        // no overflow at the top of the range
        assert!(padme(u64::MAX) >= u64::MAX - (u64::MAX >> 4));
        // sizes close together end up the same
        assert_eq!(padme(3_000_000_000), padme(3_000_000_100));
    }

    #[test]
    fn round_trip_in_pieces_and_whole() {
        let p = tmp();
        let data: Vec<u8> = (0..(CHUNK * 2 + 12345)).map(|i| (i % 251) as u8).collect();
        let sealed = seal_bytes(&KEY, "photos/1.img", &data).unwrap();
        std::fs::write(&p, &sealed).unwrap();
        assert!(!sealed.windows(64).any(|w| w == &data[1000..1064]), "no plain text in the file");
        let mut r = Reader::open(&p, &KEY, "photos/1.img").unwrap();
        assert_eq!(r.len, data.len() as u64);
        assert_eq!(r.read_all(u64::MAX).unwrap().as_slice(), data.as_slice());
        let mut buf = [0u8; 100];
        let off = CHUNK as u64 - 30; // across a chunk edge
        let mut got = Vec::new();
        while got.len() < 100 {
            let n = r.read_at(off + got.len() as u64, &mut buf[got.len()..]).unwrap();
            got.extend_from_slice(&buf[got.len()..got.len() + n]);
        }
        assert_eq!(got, &data[off as usize..off as usize + 100]);
        assert_eq!(r.read_at(data.len() as u64, &mut buf).unwrap(), 0);
        assert_eq!(r.hash().unwrap(), <[u8; 32]>::from(Sha256::digest(&data)));
        std::fs::remove_file(&p).unwrap();
    }

    #[test]
    fn hash_at_chunk_edges() {
        let p = tmp();
        for n in [0usize, 1, CHUNK - 9, CHUNK - 8, CHUNK - 7, CHUNK, CHUNK + 1, 3 * CHUNK - 8] {
            let data: Vec<u8> = (0..n).map(|i| (i % 253) as u8).collect();
            std::fs::write(&p, seal_bytes(&KEY, "photos/2.img", &data).unwrap()).unwrap();
            let mut r = Reader::open(&p, &KEY, "photos/2.img").unwrap();
            assert_eq!(r.hash().unwrap(), <[u8; 32]>::from(Sha256::digest(&data)), "{n}");
        }
        std::fs::remove_file(&p).unwrap();
    }

    #[test]
    fn tampering_is_refused() {
        let p = tmp();
        let data = vec![1u8; CHUNK + 10];
        let sealed = seal_bytes(&KEY, "photos/1.img", &data).unwrap();
        std::fs::write(&p, &sealed).unwrap();
        assert!(Reader::open(&p, &KEY, "photos/2.img").is_err(), "another file's name");
        assert!(Reader::open(&p, &[8; 32], "photos/1.img").is_err(), "another key");
        // cut off after the first chunk, with the header saying it is shorter
        let mut cut = sealed[..HEAD + CHUNK + 16].to_vec();
        let small = padme(LEN + CHUNK as u64 - 8);
        cut[28..36].copy_from_slice(&small.to_le_bytes());
        std::fs::write(&p, &cut).unwrap();
        assert!(Reader::open(&p, &KEY, "photos/1.img").is_err());
        // one flipped byte in the second chunk
        let mut bad = sealed.clone();
        let at = HEAD + CHUNK + 16 + 3;
        bad[at] ^= 1;
        std::fs::write(&p, &bad).unwrap();
        let mut r = Reader::open(&p, &KEY, "photos/1.img").unwrap();
        assert!(r.read_all(u64::MAX).is_err());
        // a file with a byte more
        let mut long = sealed.clone();
        long.push(0);
        std::fs::write(&p, &long).unwrap();
        assert!(Reader::open(&p, &KEY, "photos/1.img").is_err());
        std::fs::remove_file(&p).unwrap();
    }

    #[test]
    fn a_source_of_the_wrong_length_is_refused() {
        let mut out = Vec::new();
        assert!(seal_into(&mut out, &KEY, "x", &mut io::Cursor::new(vec![0u8; 10]), 11).is_err());
        out.clear();
        assert!(seal_into(&mut out, &KEY, "x", &mut io::Cursor::new(vec![0u8; 12]), 11).is_err());
    }

    #[test]
    fn empty_and_tiny_contents() {
        let p = tmp();
        for data in [&b""[..], b"x"] {
            std::fs::write(&p, seal_bytes(&KEY, "t", data).unwrap()).unwrap();
            assert_eq!(Reader::open(&p, &KEY, "t").unwrap().read_all(10).unwrap().as_slice(), data);
        }
        std::fs::remove_file(&p).unwrap();
    }
}
