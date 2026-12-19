//! Words and widths: the TUI's copy of `www/src/lib/format.ts` (so both
//! front ends say "usb", "44.1 kHz", "92 albums" alike), plus fitting styled
//! text into a column with "…".

use std::borrow::Cow;

use ratatui::style::Style;
use ratatui::text::{Line, Span};
use unicode_width::UnicodeWidthStr;

use crate::model::{Quality, Source, Transport, UpnpClass};

pub const ELLIPSIS: char = '…';

/// Display width in terminal cells.
pub fn width(s: &str) -> usize {
    UnicodeWidthStr::width(s)
}

pub fn spans_width(spans: &[Span<'_>]) -> usize {
    spans.iter().map(|s| width(&s.content)).sum()
}

/// Device and server strings can carry tabs and newlines; ratatui drops
/// control characters, which would throw every column after them off.
fn clean(s: &str) -> Cow<'_, str> {
    if s.chars().any(char::is_control) {
        Cow::Owned(
            s.chars()
                .map(|c| if c.is_control() { ' ' } else { c })
                .collect(),
        )
    } else {
        Cow::Borrowed(s)
    }
}

/// `s` in at most `max` cells, ending in "…" when it had to be cut.
pub fn truncate(s: &str, max: usize) -> Cow<'_, str> {
    let s = clean(s);
    if width(&s) <= max {
        return s;
    }
    Cow::Owned(cut(&s, max))
}

/// The longest prefix of `s` that fits in `max` cells with "…" after it.
/// Measured as a string, not char by char: a character's own width can
/// disagree with the string's (an emoji presentation selector turns a
/// one-cell "❤" into two), and an overshoot here would push every column
/// after it off the screen.
fn cut(s: &str, max: usize) -> String {
    if max == 0 {
        return String::new();
    }
    let mut end = 0;
    for (i, c) in s.char_indices() {
        let next = i + c.len_utf8();
        if width(&s[..next]) + 1 > max {
            break;
        }
        end = next;
    }
    // "Afro-Cuban…", not "Afro-Cuban …".
    let mut kept = s[..end].trim_end().to_string();
    loop {
        let out = format!("{kept}{ELLIPSIS}");
        if width(&out) <= max || kept.pop().is_none() {
            return out;
        }
    }
}

/// Styled spans cut to `max` cells; the "…" takes the style of the span it
/// ends. Widths are of the cleaned text, which is what gets drawn.
pub fn fit<'a>(spans: Vec<Span<'a>>, max: usize) -> Vec<Span<'a>> {
    let spans: Vec<(String, Style)> = spans
        .into_iter()
        .map(|s| (clean(&s.content).into_owned(), s.style))
        .collect();
    let total: usize = spans.iter().map(|(c, _)| width(c)).sum();
    if total <= max {
        return spans.into_iter().map(|(c, s)| Span::styled(c, s)).collect();
    }
    let mut out = Vec::new();
    let mut left = max;
    for (content, style) in spans {
        let w = width(&content);
        if w < left {
            left -= w;
            out.push(Span::styled(content, style));
        } else {
            // Something after this doesn't fit, even when this span exactly
            // does: say so with "…" rather than drop it silently.
            out.push(Span::styled(cut(&content, left), style));
            break;
        }
    }
    out
}

/// `left` flush left and `right` flush right in `width` cells, at least two
/// apart. The left side wins: the right is cut, then dropped, before the left
/// loses a cell.
pub fn spread<'a>(left: Vec<Span<'a>>, right: Vec<Span<'a>>, width: usize) -> Line<'a> {
    const GAP: usize = 2;
    /// A right side cut shorter than this says nothing; drop it instead.
    const MIN_RIGHT: usize = 8;
    let lw = spans_width(&left);
    let rw = spans_width(&right);
    if rw == 0 || lw + GAP + MIN_RIGHT.min(rw) > width {
        return Line::from(fit(left, width));
    }
    let right = fit(right, width.saturating_sub(lw + GAP));
    let pad = width.saturating_sub(lw + spans_width(&right));
    let mut spans = left;
    spans.push(Span::raw(" ".repeat(pad)));
    spans.extend(right);
    Line::from(spans)
}

/// `s` padded or cut to exactly `w` cells.
pub fn pad(s: &str, w: usize) -> String {
    let t = truncate(s, w);
    let fill = w.saturating_sub(width(&t));
    format!("{t}{}", " ".repeat(fill))
}

/// `s` right-aligned in `w` cells.
pub fn pad_left(s: &str, w: usize) -> String {
    let t = truncate(s, w);
    let fill = w.saturating_sub(width(&t));
    format!("{}{t}", " ".repeat(fill))
}

/// `mm:ss`, or `h:mm:ss` from an hour up.
pub fn duration(ms: u64) -> String {
    let total = ms / 1000;
    let (h, m, s) = (total / 3600, (total % 3600) / 60, total % 60);
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m:02}:{s:02}")
    }
}

/// Lowercase like the rest of the UI; an unknown mode shows as sent.
pub fn source_label(s: &Source) -> &str {
    match s {
        Source::Usb => "usb",
        Source::Spotify => "spotify",
        Source::Airplay => "airplay",
        Source::Dlna => "dlna",
        Source::Network => "network",
        Source::Tidal => "tidal",
        Source::Qobuz => "qobuz",
        Source::LineIn => "line in",
        Source::Bluetooth => "bluetooth",
        Source::Optical => "optical",
        Source::Coaxial => "coaxial",
        Source::Hdmi => "hdmi",
        Source::UsbDac => "usb dac",
        Source::Idle => "idle",
        Source::Other(s) => s,
    }
}

/// 44100 → "44.1 kHz"; DSD rates read better in MHz.
fn rate(hz: u32) -> String {
    let trim = |n: f64| {
        let s = format!("{:.1}", n);
        s.trim_end_matches('0').trim_end_matches('.').to_string()
    };
    if hz >= 1_000_000 {
        format!("{} MHz", trim(f64::from(hz) / 1_000_000.0))
    } else {
        format!("{} kHz", trim(f64::from(hz) / 1000.0))
    }
}

/// Each known fact on its own: "44.1 kHz", "16 bit", "320 kbps".
pub fn quality_parts(q: &Quality) -> Vec<String> {
    let mut parts = Vec::new();
    if q.sample_rate_hz > 0 {
        parts.push(rate(q.sample_rate_hz));
    }
    if let Some(bits) = q.bit_depth {
        parts.push(format!("{bits} bit"));
    }
    if let Some(kbps) = q.bitrate_kbps {
        parts.push(format!("{kbps} kbps"));
    }
    parts
}

pub fn transport_label(t: Transport) -> &'static str {
    match t {
        Transport::Playing => "playing",
        Transport::Paused => "paused",
        Transport::Stopped => "stopped",
        Transport::Loading => "loading…",
        Transport::Idle => "idle",
        Transport::Unknown => "",
    }
}

/// The one-cell picture of the transport, ahead of the title.
pub fn transport_glyph(t: Transport) -> &'static str {
    match t {
        Transport::Playing => "▶",
        Transport::Paused => "❚❚",
        Transport::Stopped => "■",
        Transport::Loading => "…",
        Transport::Idle | Transport::Unknown => "",
    }
}

/// Whether play/pause should offer "pause".
pub fn is_active(t: Transport) -> bool {
    match t {
        Transport::Playing | Transport::Loading => true,
        Transport::Paused | Transport::Stopped | Transport::Idle | Transport::Unknown => false,
    }
}

/// Nothing loaded: no track, no input worth naming.
pub fn is_idle(t: Transport) -> bool {
    match t {
        Transport::Stopped | Transport::Idle | Transport::Unknown => true,
        Transport::Playing | Transport::Paused | Transport::Loading => false,
    }
}

/// What to call a few of a class: "albums", "tracks", "photos".
pub fn class_plural(c: &UpnpClass) -> Option<&'static str> {
    Some(match c {
        UpnpClass::Album => "albums",
        UpnpClass::Artist => "artists",
        UpnpClass::Genre => "genres",
        UpnpClass::Playlist => "playlists",
        UpnpClass::Folder => "folders",
        UpnpClass::Track | UpnpClass::Audio => "tracks",
        UpnpClass::Video => "videos",
        UpnpClass::Image => "photos",
        UpnpClass::Other(_) => return None,
    })
}

/// "12 albums", "1 album": singular by dropping the "s".
pub fn count_of(n: usize, plural: &str) -> String {
    if n == 1 {
        format!("1 {}", plural.strip_suffix('s').unwrap_or(plural))
    } else {
        format!("{n} {plural}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncates_by_cells() {
        assert_eq!(truncate("Burning Song", 20), "Burning Song");
        assert_eq!(truncate("Burning Song", 8), "Burning…");
        assert_eq!(truncate("Burning Song", 1), "…");
        assert_eq!(truncate("Burning Song", 9), "Burning…");
        assert_eq!(truncate("Burning Song", 0), "");
        // Two cells a character: never split one, never overshoot.
        let t = truncate("東京事変東京事変", 6);
        assert_eq!(t, "東京…");
        assert!(width(&t) <= 6);
        assert_eq!(truncate("a\tb\nc", 10), "a b c");
        // A presentation selector widens the character before it.
        for max in 0..12 {
            let hearts = "❤\u{fe0f}".repeat(8);
            assert!(width(&truncate(&hearts, max)) <= max, "{max}");
            let sun = format!("☀\u{fe0f}{}", "☀\u{fe0f}x".repeat(5));
            assert!(width(&truncate(&sun, max)) <= max, "{max}");
        }
    }

    #[test]
    fn fit_measures_what_it_draws() {
        let line = vec![
            Span::raw("\r\n".repeat(4)),
            Span::raw("❤\u{fe0f}".repeat(4)),
        ];
        for max in 0..12 {
            assert!(spans_width(&fit(line.clone(), max)) <= max, "{max}");
        }
        // A span that exactly fills the room still shows that more was cut.
        let got = fit(vec![Span::raw("abc"), Span::raw("/")], 3);
        assert_eq!(Line::from(got).to_string(), "ab…");
        for w in 0..30 {
            let l = spread(
                vec![Span::raw("left")],
                vec![Span::raw("❤\u{fe0f}".repeat(6)), Span::raw("\r\n\r\n")],
                w,
            );
            assert!(l.width() <= w.max(4), "{w}");
        }
    }

    #[test]
    fn spread_keeps_left_and_cuts_right() {
        let l = |s: &'static str| vec![Span::raw(s)];
        let line = spread(l("left"), l("right"), 20);
        assert_eq!(line.to_string(), "left           right");
        let line = spread(l("left side here"), l("a long right side"), 30);
        assert_eq!(line.width(), 30);
        assert!(line.to_string().ends_with('…'));
        // No room worth having: the right goes, the left stays whole.
        let line = spread(l("left side"), l("right"), 12);
        assert_eq!(line.to_string(), "left side");
        let line = spread(l("a very long left side"), l("r"), 10);
        assert_eq!(line.to_string(), "a very lo…");
    }

    #[test]
    fn formats_like_the_web() {
        assert_eq!(duration(415_320), "06:55");
        assert_eq!(duration(3_725_000), "1:02:05");
        assert_eq!(duration(0), "00:00");
        let q = Quality {
            sample_rate_hz: 44_100,
            bit_depth: Some(16),
            bitrate_kbps: Some(320),
        };
        assert_eq!(quality_parts(&q), ["44.1 kHz", "16 bit", "320 kbps"]);
        let dsd = Quality {
            sample_rate_hz: 2_822_400,
            bit_depth: None,
            bitrate_kbps: None,
        };
        assert_eq!(quality_parts(&dsd), ["2.8 MHz"]);
        assert_eq!(source_label(&Source::LineIn), "line in");
        assert_eq!(source_label(&Source::Other("mode 47".into())), "mode 47");
        assert_eq!(count_of(1, "albums"), "1 album");
        assert_eq!(count_of(92, "albums"), "92 albums");
    }
}
