//! The zips that went into the library, remembered by fingerprint, so the
//! same zip isn't sent (or unpacked) a second time.
//!
//! A zip's [`Fingerprint`] is cheap enough for a phone's browser to work out
//! before it uploads anything (`www/src/lib/fingerprint.ts` is the same
//! function): it asks `GET /api/library/imports/{fingerprint}` and keeps
//! the file when the answer names what it became. An upload from anything
//! that didn't ask (curl) is checked the same way once its body is in,
//! before a single entry is unpacked ([`crate::ingest::ingest`]).
//!
//! The list lives in the library's database, beside the playlists
//! ([`crate::playlists`]): one row a zip that was placed, and the albums it
//! made. A zip counts as imported only while every one of those albums is
//! still where it was put, and until another upload replaces one of them:
//! delete the album and the same zip goes in again. `replace=true` never
//! asks.

use std::fmt;
use std::io::{self, Read, Seek, SeekFrom};
use std::str::FromStr;

use rusqlite::{OptionalExtension, params};
use sha2::{Digest, Sha256};

use crate::ingest::Placed;
use crate::library::Library;
use crate::playlists::{self, PlaylistError};

/// How much of a zip's end its fingerprint reads. A zip ends with its
/// central directory: every entry's name, sizes and CRC-32, so two zips
/// that end alike hold the same files. 1 MiB is the whole directory of any
/// zip an upload may be (2000 entries), and all of a small zip.
pub const TAIL: u64 = 1 << 20;

/// What tells one zip from another without reading all of it: SHA-256 of
/// its length (8 bytes, little-endian) and its last [`TAIL`] bytes. 64
/// lowercase hex digits wherever it is written.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct Fingerprint([u8; 32]);

impl Fingerprint {
    /// Of a file `len` bytes long that ends with `tail` (its last [`TAIL`]
    /// bytes, or all of it when it is shorter).
    pub fn of(len: u64, tail: &[u8]) -> Self {
        let mut h = Sha256::new();
        h.update(len.to_le_bytes());
        h.update(tail);
        Self(h.finalize().into())
    }

    /// Of everything `file` holds.
    pub fn of_file<R: Read + Seek>(file: &mut R) -> io::Result<Self> {
        let len = file.seek(SeekFrom::End(0))?;
        let tail_len = len.min(TAIL);
        file.seek(SeekFrom::Start(len - tail_len))?;
        let mut tail = vec![0u8; tail_len as usize];
        file.read_exact(&mut tail)?;
        Ok(Self::of(len, &tail))
    }
}

impl fmt::Display for Fingerprint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.iter().try_for_each(|b| write!(f, "{b:02x}"))
    }
}

impl fmt::Debug for Fingerprint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Fingerprint({self})")
    }
}

impl FromStr for Fingerprint {
    type Err = ();

    /// Exactly what `Display` writes, so every fingerprint has one spelling.
    fn from_str(s: &str) -> Result<Self, ()> {
        let digit = |b: u8| match b {
            b'0'..=b'9' => Ok(b - b'0'),
            b'a'..=b'f' => Ok(b - b'a' + 10),
            _ => Err(()),
        };
        let hex = s.as_bytes();
        if hex.len() != 64 {
            return Err(());
        }
        let mut out = [0u8; 32];
        for (i, byte) in out.iter_mut().enumerate() {
            *byte = digit(hex[2 * i])? << 4 | digit(hex[2 * i + 1])?;
        }
        Ok(Self(out))
    }
}

/// A zip that went into the library.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Import {
    /// What the upload was called.
    pub filename: String,
    /// Unix seconds.
    pub imported_at: u64,
    /// The albums it made, in the order they were placed. Never empty.
    pub albums: Vec<ImportedAlbum>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportedAlbum {
    pub artist: String,
    pub title: String,
    /// Library-relative directory, as it was placed.
    pub rel_dir: String,
}

/// The import of the zip with this fingerprint, while the library still
/// holds every album it made. Blocking; never makes a database.
pub fn find(library: &Library, fingerprint: Fingerprint) -> Result<Option<Import>, PlaylistError> {
    let key = fingerprint.to_string();
    let found = playlists::read(library, |conn| {
        let head = conn
            .query_row(
                "SELECT filename, imported_at FROM imports WHERE fingerprint = ?1",
                [&key],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)),
            )
            .optional()?;
        let Some((filename, at)) = head else {
            return Ok(None);
        };
        let mut stmt = conn.prepare(
            "SELECT artist, title, rel_dir FROM import_albums
             WHERE fingerprint = ?1 ORDER BY position",
        )?;
        let albums = stmt
            .query_map([&key], |r| {
                Ok(ImportedAlbum {
                    artist: r.get(0)?,
                    title: r.get(1)?,
                    rel_dir: r.get(2)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(Some(Import {
            filename,
            imported_at: u64::try_from(at).unwrap_or(0),
            albums,
        }))
    })?
    .flatten();
    // The disk has the last word: an album deleted (or moved) since is
    // one this zip can bring back.
    Ok(found.filter(|import| {
        !import.albums.is_empty()
            && import
                .albums
                .iter()
                .all(|a| library.path_of(&a.rel_dir).is_dir())
    }))
}

/// Remember that the zip with this fingerprint was placed as `albums`.
/// Whatever zip made any of those albums before no longer describes what
/// the library holds, and is forgotten. Blocking; makes the database if the
/// library has none.
pub fn record(
    library: &Library,
    fingerprint: Fingerprint,
    filename: &str,
    albums: &[Placed],
) -> Result<(), PlaylistError> {
    let key = fingerprint.to_string();
    playlists::write(library, |tx| {
        tx.execute("DELETE FROM imports WHERE fingerprint = ?1", [&key])?;
        for a in albums {
            tx.execute(
                "DELETE FROM imports WHERE fingerprint IN
                 (SELECT fingerprint FROM import_albums WHERE rel_dir = ?1)",
                [&a.rel_dir],
            )?;
        }
        tx.execute(
            "INSERT INTO imports (fingerprint, filename, imported_at) VALUES (?1, ?2, ?3)",
            params![key, filename, playlists::now()],
        )?;
        let mut insert = tx.prepare(
            "INSERT INTO import_albums (fingerprint, position, rel_dir, artist, title)
             VALUES (?1, ?2, ?3, ?4, ?5)",
        )?;
        for (i, a) in albums.iter().enumerate() {
            insert.execute(params![key, i as i64, a.rel_dir, a.artist, a.title])?;
        }
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The same vectors as `www/src/lib/fingerprint.ts` is checked against:
    /// the two must never drift apart.
    #[test]
    fn fingerprints_are_sha256_of_length_and_tail() {
        // SHA-256 of eight zero bytes: an empty file.
        assert_eq!(
            Fingerprint::of(0, b"").to_string(),
            "af5570f5a1810b7af78caf4bc70a660f0df51e42baf91d4de5b2328de0e83dfc"
        );
        // Shorter than the tail: all of it.
        let small = b"PK\x05\x06 not really a zip";
        assert_eq!(
            Fingerprint::of_file(&mut io::Cursor::new(small.to_vec())).unwrap(),
            Fingerprint::of(small.len() as u64, small)
        );
        assert_eq!(
            Fingerprint::of(3, b"abc").to_string(),
            "ce91dc5eec0139adf091900d225971d6ad246a845bad791b5693a9d0d55dd391"
        );
    }

    #[test]
    fn only_the_length_and_the_end_count() {
        let len = TAIL as usize + 4096;
        let bytes: Vec<u8> = (0..len).map(|i| (i % 251) as u8).collect();
        let of = |b: &[u8]| Fingerprint::of_file(&mut io::Cursor::new(b.to_vec())).unwrap();
        let whole = of(&bytes);
        assert_eq!(whole, Fingerprint::of(len as u64, &bytes[4096..]));

        let mut front = bytes.clone();
        front[0] ^= 1;
        assert_eq!(of(&front), whole, "before the tail: not read");
        let mut end = bytes.clone();
        end[len - 1] ^= 1;
        assert_ne!(of(&end), whole);
        // The same end on a longer file is another file.
        let mut longer = vec![0u8];
        longer.extend_from_slice(&bytes);
        assert_ne!(of(&longer), whole);
    }

    #[test]
    fn a_fingerprint_has_one_spelling() {
        let fp = Fingerprint::of(3, b"abc");
        let text = fp.to_string();
        assert_eq!(text.len(), 64);
        assert_eq!(text.parse::<Fingerprint>(), Ok(fp));
        assert!(text.to_uppercase().parse::<Fingerprint>().is_err());
        assert!(text[1..].parse::<Fingerprint>().is_err());
        assert!(format!("{text}0").parse::<Fingerprint>().is_err());
        assert!("../../etc/passwd".parse::<Fingerprint>().is_err());
    }
}
