//! Audio and zips made in memory, so tests need no ffmpeg and no files
//! checked in. Every track is silence: STREAMINFO says how long it is, and
//! the one frame there is is a constant-zero subframe.

use std::io::Write;

/// A FLAC file of `secs` seconds of 16-bit/44.1 kHz stereo silence, with
/// Vorbis comments `tags` (`("TITLE", "Hush")`) and, given one, an embedded
/// front-cover JPEG.
pub fn flac(tags: &[(&str, &str)], secs: u64, picture: Option<&[u8]>) -> Vec<u8> {
    let rate: u64 = 44_100;
    let mut out = b"fLaC".to_vec();
    let block = |out: &mut Vec<u8>, kind: u8, last: bool, body: &[u8]| {
        out.push(if last { 0x80 | kind } else { kind });
        let len = body.len() as u32;
        out.extend_from_slice(&len.to_be_bytes()[1..]);
        out.extend_from_slice(body);
    };

    // STREAMINFO: block sizes, frame sizes unknown, then rate(20) |
    // channels-1(3) | bps-1(5) | total samples(36), then the MD5.
    let mut si = Vec::new();
    si.extend_from_slice(&4096u16.to_be_bytes());
    si.extend_from_slice(&4096u16.to_be_bytes());
    si.extend_from_slice(&[0, 0, 0, 0, 0, 0]);
    let packed: u64 = (rate << 44) | (1 << 41) | (15 << 36) | (rate * secs);
    si.extend_from_slice(&packed.to_be_bytes());
    si.extend_from_slice(&[0u8; 16]);
    block(&mut out, 0, false, &si);

    let mut vc = Vec::new();
    let vendor = b"nems tests";
    vc.extend_from_slice(&(vendor.len() as u32).to_le_bytes());
    vc.extend_from_slice(vendor);
    vc.extend_from_slice(&(tags.len() as u32).to_le_bytes());
    for (k, v) in tags {
        let c = format!("{k}={v}");
        vc.extend_from_slice(&(c.len() as u32).to_le_bytes());
        vc.extend_from_slice(c.as_bytes());
    }
    block(&mut out, 4, picture.is_none(), &vc);

    if let Some(jpeg) = picture {
        let mut p = Vec::new();
        p.extend_from_slice(&3u32.to_be_bytes()); // front cover
        let mime = b"image/jpeg";
        p.extend_from_slice(&(mime.len() as u32).to_be_bytes());
        p.extend_from_slice(mime);
        p.extend_from_slice(&0u32.to_be_bytes()); // no description
        for v in [1u32, 1, 24, 0] {
            p.extend_from_slice(&v.to_be_bytes());
        }
        p.extend_from_slice(&(jpeg.len() as u32).to_be_bytes());
        p.extend_from_slice(jpeg);
        block(&mut out, 6, true, &p);
    }

    // One frame: fixed blocksize 4096 (code 12), 44.1 kHz (9), left/right
    // stereo (1), 16-bit (4), frame 0, CRC-8; two CONSTANT subframes of 0;
    // CRC-16.
    let mut frame = vec![0xFF, 0xF8, 0xC9, 0x18, 0x00];
    frame.push(crc8(&frame));
    for _ in 0..2 {
        frame.extend_from_slice(&[0x00, 0x00, 0x00]);
    }
    let crc = crc16(&frame);
    frame.extend_from_slice(&crc.to_be_bytes());
    out.extend_from_slice(&frame);
    out
}

fn crc8(data: &[u8]) -> u8 {
    let mut crc = 0u8;
    for &b in data {
        crc ^= b;
        for _ in 0..8 {
            crc = if crc & 0x80 != 0 {
                (crc << 1) ^ 0x07
            } else {
                crc << 1
            };
        }
    }
    crc
}

fn crc16(data: &[u8]) -> u16 {
    let mut crc = 0u16;
    for &b in data {
        crc ^= u16::from(b) << 8;
        for _ in 0..8 {
            crc = if crc & 0x8000 != 0 {
                (crc << 1) ^ 0x8005
            } else {
                crc << 1
            };
        }
    }
    crc
}

/// A WAV file of `secs` seconds of 16-bit/44.1 kHz stereo silence.
pub fn wav(secs: u32) -> Vec<u8> {
    let data_len = secs * 44_100 * 4;
    let mut out = b"RIFF".to_vec();
    out.extend_from_slice(&(36 + data_len).to_le_bytes());
    out.extend_from_slice(b"WAVEfmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes()); // PCM
    out.extend_from_slice(&2u16.to_le_bytes()); // stereo
    out.extend_from_slice(&44_100u32.to_le_bytes());
    out.extend_from_slice(&(44_100u32 * 4).to_le_bytes()); // bytes a second
    out.extend_from_slice(&4u16.to_le_bytes()); // block align
    out.extend_from_slice(&16u16.to_le_bytes()); // bits
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_len.to_le_bytes());
    out.resize(out.len() + data_len as usize, 0);
    out
}

/// A tiny but real JPEG header (enough for the magic-byte sniffers).
pub fn jpeg() -> Vec<u8> {
    let mut j = vec![0xFF, 0xD8, 0xFF, 0xE0, 0, 0x10, b'J', b'F', b'I', b'F', 0];
    j.extend_from_slice(&[0u8; 64]);
    j.extend_from_slice(&[0xFF, 0xD9]);
    j
}

/// One entry of a zip being made.
pub enum Entry<'a> {
    /// Deflated.
    File(&'a str, Vec<u8>),
    /// Stored as is.
    Stored(&'a str, Vec<u8>),
    Symlink(&'a str, &'a str),
}

pub fn zip(entries: Vec<Entry<'_>>) -> Vec<u8> {
    use zip::write::SimpleFileOptions;
    let mut w = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    let deflated =
        SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
    let stored = SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
    for e in entries {
        match e {
            Entry::File(name, data) => {
                w.start_file(name, deflated).unwrap();
                w.write_all(&data).unwrap();
            }
            Entry::Stored(name, data) => {
                w.start_file(name, stored).unwrap();
                w.write_all(&data).unwrap();
            }
            Entry::Symlink(name, target) => w.add_symlink(name, target, stored).unwrap(),
        }
    }
    w.finish().unwrap().into_inner()
}

/// A Bandcamp album: `Artist - Album - NN Title.flac` × titles, and
/// `cover.jpg`, all at the root.
pub fn bandcamp(artist: &str, album: &str, titles: &[&str]) -> Vec<u8> {
    let mut entries = vec![Entry::File("cover.jpg", jpeg())];
    let names: Vec<String> = titles
        .iter()
        .enumerate()
        .map(|(i, t)| format!("{artist} - {album} - {:02} {t}.flac", i + 1))
        .collect();
    for (i, (t, name)) in titles.iter().zip(&names).enumerate() {
        let n = (i + 1).to_string();
        let total = titles.len().to_string();
        let data = flac(
            &[
                ("TITLE", t),
                ("ARTIST", artist),
                ("ALBUMARTIST", artist),
                ("ALBUM", album),
                ("TRACKNUMBER", &n),
                ("TRACKTOTAL", &total),
                ("DATE", "2024"),
            ],
            20,
            None,
        );
        entries.push(Entry::File(name, data));
    }
    zip(entries)
}
