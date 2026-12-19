//! Drawing: `&App` in, cells out; nothing here changes state. [`draw`] hands
//! back the list's height so paging knows what a page is.
//!
//! The layout follows the web page top to bottom: a header with the brand
//! mark, the player, then the library under a row of tabs, and a footer for
//! key hints that errors replace. Horizontal rules stand in for the web's
//! header and footer borders; the help overlay is the only box.

use ratatui::Frame;
use ratatui::layout::{Position, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Clear, Paragraph};

use crate::model::{BrowseEntry, Connection, PlayerState, ServerOrigin, Source};

use super::app::{App, Load, Mode, Place, Tab, artist_of};
use super::text::{self, fit, pad, pad_left, spans_width, spread, width};
use super::theme::Theme;

/// Below this many rows the rules around the header and footer go.
const ROOMY: u16 = 20;
/// Below this many rows the player shrinks to two lines.
const TALL_PLAYER: u16 = 12;
/// Lines 2-4 of the player start under the title.
const INDENT: &str = "   ";
/// "loading…", the longest transport word.
const WORD_W: usize = 8;
const METER_CELLS: usize = 20;
/// Narrower than this, a list has no room for a separate artist column.
const COLUMNS_FROM: usize = 60;

struct Regions {
    header: Rect,
    top_rule: Option<Rect>,
    player: Rect,
    mid_rule: Rect,
    tabs: Rect,
    head: Rect,
    list: Rect,
    bottom_rule: Option<Rect>,
    footer: Rect,
}

impl Regions {
    /// Top-down, with the footer pinned to the bottom; on a tiny screen
    /// whatever doesn't fit is simply cut.
    fn of(area: Rect) -> Self {
        let roomy = area.height >= ROOMY;
        let player_h = if area.height >= TALL_PLAYER { 4 } else { 2 };
        let footer_h = area.height.min(1);
        let footer = Rect {
            y: area.bottom() - footer_h,
            height: footer_h,
            ..area
        };
        let bottom_rule = roomy.then(|| Rect {
            y: footer.y - 1,
            height: 1,
            ..area
        });
        let floor = bottom_rule.map_or(footer.y, |r| r.y);
        let mut y = area.y;
        let mut take = |h: u16| {
            let h = h.min(floor.saturating_sub(y));
            let r = Rect {
                y,
                height: h,
                ..area
            };
            y += h;
            r
        };
        Self {
            header: take(1),
            top_rule: roomy.then(|| take(1)),
            player: take(player_h),
            mid_rule: take(1),
            tabs: take(1),
            head: take(1),
            list: take(u16::MAX),
            bottom_rule,
            footer,
        }
    }
}

/// The content area of a full-width row: one column of margin each side.
fn inset(r: Rect) -> Rect {
    if r.width > 2 {
        Rect {
            x: r.x + 1,
            width: r.width - 2,
            ..r
        }
    } else {
        r
    }
}

fn row(r: Rect, i: u16) -> Rect {
    Rect {
        y: r.y + i,
        height: 1,
        ..r
    }
}

pub fn draw(frame: &mut Frame, app: &App) -> u16 {
    let area = frame.area();
    let r = Regions::of(area);
    let t = app.theme;
    let w = |r: Rect| usize::from(inset(r).width);

    frame.render_widget(header(app, w(r.header)), inset(r.header));
    if let Some(rule) = r.top_rule {
        frame.render_widget(plain_rule(t, rule.width), rule);
    }
    for (i, line) in player(app, w(r.player), r.player.height)
        .into_iter()
        .enumerate()
    {
        let i = u16::try_from(i).unwrap_or(u16::MAX);
        if i < r.player.height {
            frame.render_widget(line, row(inset(r.player), i));
        }
    }
    frame.render_widget(plain_rule(t, r.mid_rule.width), r.mid_rule);
    frame.render_widget(tabs(app, w(r.tabs)), inset(r.tabs));

    let (head, cursor) = list_head(app, usize::from(r.head.width));
    frame.render_widget(head, r.head);
    if let Some(x) = cursor
        && r.head.height > 0
        && r.head.width > 0
    {
        let x = r.head.x
            + u16::try_from(x)
                .unwrap_or(u16::MAX)
                .min(r.head.width.saturating_sub(1));
        frame.set_cursor_position(Position { x, y: r.head.y });
    }

    for (i, line) in list(app, usize::from(r.list.width), usize::from(r.list.height))
        .into_iter()
        .enumerate()
    {
        let i = u16::try_from(i).unwrap_or(u16::MAX);
        frame.render_widget(line, row(r.list, i));
    }

    if let Some(rule) = r.bottom_rule {
        frame.render_widget(plain_rule(t, rule.width), rule);
    }
    frame.render_widget(footer(app, w(r.footer)), inset(r.footer));

    match app.mode {
        Mode::Help => help(frame, area, t),
        Mode::Normal | Mode::Filter => {}
    }
    r.list.height
}

fn plain_rule(t: Theme, w: u16) -> Line<'static> {
    Line::styled("─".repeat(usize::from(w)), t.muted())
}

// ── Header ───────────────────────────────────────────────────────────────────

fn header(app: &App, w: usize) -> Line<'static> {
    let t = app.theme;
    let mut left = vec![
        Span::styled(
            format!(" {} ", crate::NAME),
            t.mark().add_modifier(Modifier::BOLD),
        ),
        Span::raw("  "),
    ];
    match &app.snap.connection {
        Connection::Searching => left.push(Span::styled("searching…", t.muted())),
        Connection::Connected { device } => {
            left.push(Span::raw(device.name.clone()));
            if let Some(m) = &device.model {
                left.push(Span::styled(format!(" · {m}"), t.muted()));
            }
        }
        Connection::Lost { device, .. } => {
            left.push(Span::styled(device.name.clone(), t.muted()));
            left.push(Span::styled(" · lost", t.error()));
        }
    }
    let right = match &app.snap.web_url {
        Some(url) => vec![Span::styled(format!("web {url}"), t.muted())],
        None => Vec::new(),
    };
    spread(left, right, w)
}

// ── Player ───────────────────────────────────────────────────────────────────

/// What the top line leads with. Inputs (optical, line in) and some apps
/// send no track at all; then the source is the news.
enum Headline<'a> {
    Title(&'a str),
    Source(&'a str),
    Nothing,
}

fn headline(p: &PlayerState) -> Headline<'_> {
    match &p.title {
        Some(t) => Headline::Title(t),
        None if p.source != Source::Idle && !text::is_idle(p.transport) => {
            Headline::Source(text::source_label(&p.source))
        }
        None => Headline::Nothing,
    }
}

/// Four lines (two on a short screen): title, byline, clock, volume.
fn player(app: &App, w: usize, height: u16) -> Vec<Line<'static>> {
    let t = app.theme;
    let (p, lost) = match &app.snap.connection {
        Connection::Searching => {
            return vec![Line::from(vec![
                Span::raw(INDENT),
                Span::styled("searching for a wiim…", t.strong()),
            ])];
        }
        Connection::Connected { .. } => (&app.snap.player, None),
        Connection::Lost { device, error } => (&app.snap.player, Some((device, error))),
    };
    let mut lines = [
        title_line(app, p, w),
        byline(app, p, w),
        clock_line(app, p, w),
        match lost {
            None => volume_line(app, w),
            // Not dimmed: this line is the news.
            Some((device, error)) => Line::from(fit(
                vec![
                    Span::raw(INDENT),
                    Span::styled(format!("lost contact with {}", device.name), t.error()),
                    Span::styled(format!(" — {error}"), t.muted()),
                ],
                w,
            )),
        },
    ];
    if lost.is_some() {
        for line in &mut lines[..3] {
            *line = std::mem::take(line).patch_style(t.muted());
        }
    }
    let [title, by, clock, last] = lines;
    if height >= 4 {
        vec![title, by, clock, last]
    } else if lost.is_some() {
        vec![title, last]
    } else {
        vec![title, clock]
    }
}

fn title_line(app: &App, p: &PlayerState, w: usize) -> Line<'static> {
    let t = app.theme;
    let glyph = format!("{} ", pad(text::transport_glyph(p.transport), 2));
    let head = headline(p);
    let lead = match &head {
        Headline::Title(s) | Headline::Source(s) => Span::styled(s.to_string(), t.strong()),
        Headline::Nothing => Span::styled("nothing playing", t.muted()),
    };
    let mut badges = Vec::new();
    let source_is_headline = match head {
        Headline::Source(_) => true,
        Headline::Title(_) | Headline::Nothing => false,
    };
    if p.source != Source::Idle && !source_is_headline {
        badges.push(text::source_label(&p.source).to_string());
    }
    if let Some(q) = &p.quality {
        badges.extend(text::quality_parts(q));
    }
    let left = vec![Span::styled(glyph, t.strong()), lead];
    let room = w.saturating_sub(spans_width(&left) + 2);
    while badges.len() > 1 && width(&badges.join(" · ")) > room {
        badges.pop();
    }
    let right = if badges.is_empty() {
        Vec::new()
    } else {
        vec![Span::styled(badges.join(" · "), t.muted())]
    };
    spread(left, right, w)
}

fn byline(app: &App, p: &PlayerState, w: usize) -> Line<'static> {
    let t = app.theme;
    let by: Vec<&str> = [&p.artist, &p.album]
        .into_iter()
        .filter_map(|s| s.as_deref().filter(|s| !s.is_empty()))
        .collect();
    let by = match headline(p) {
        Headline::Source(_) if by.is_empty() => "no track info from this source".to_string(),
        Headline::Source(_) | Headline::Title(_) | Headline::Nothing => by.join(" — "),
    };
    let right = match &app.snap.queue {
        Some(q) => {
            let mut s = format!("{}/{}", q.index + 1, q.len);
            if let Some(title) = &q.title {
                s.push_str(&format!(" · {title}"));
            }
            vec![Span::styled(s, t.muted())]
        }
        None => Vec::new(),
    };
    spread(
        vec![Span::raw(INDENT), Span::styled(by, t.muted())],
        right,
        w,
    )
}

/// `part / whole` as `━━━━────`, rounded to the nearest cell.
fn meter(part: u64, whole: u64, cells: usize, fill: Style, rest: Style) -> Vec<Span<'static>> {
    let filled = match whole {
        0 => 0,
        whole => {
            let cells64 = u64::try_from(cells).unwrap_or(u64::MAX);
            let f = part
                .min(whole)
                .saturating_mul(cells64)
                .saturating_add(whole / 2)
                / whole;
            usize::try_from(f).unwrap_or(cells).min(cells)
        }
    };
    vec![
        Span::styled("━".repeat(filled), fill),
        Span::styled("─".repeat(cells - filled), rest),
    ]
}

/// `01:40 ━━━━━━━━──────────── 06:55  playing`. An input (optical, line
/// in) has no position worth a clock, a live stream no length worth a bar.
fn clock_line(app: &App, p: &PlayerState, w: usize) -> Line<'static> {
    let t = app.theme;
    let word = text::transport_label(p.transport);
    let pos = app.position_ms();
    let dur = p.duration_ms;
    let avail = w.saturating_sub(INDENT.len());
    let mut spans = vec![Span::raw(INDENT)];
    if dur > 0 {
        let (at, end) = (text::duration(pos.min(dur)), text::duration(dur));
        let tw = width(&at).max(width(&end));
        let mut bar = avail.saturating_sub(tw * 2 + 2);
        let word_cols = WORD_W + 2;
        let show_word = bar >= word_cols + 8;
        if show_word {
            bar -= word_cols;
        }
        spans.push(Span::raw(pad_left(&at, tw)));
        if bar >= 4 {
            spans.push(Span::raw(" "));
            spans.extend(meter(pos, dur, bar, t.accent(), t.muted()));
            spans.push(Span::raw(" "));
        } else {
            spans.push(Span::styled(" / ", t.muted()));
        }
        spans.push(Span::raw(end));
        if show_word {
            spans.push(Span::styled(format!("  {}", pad(word, WORD_W)), t.muted()));
        }
    } else if p.title.is_some() {
        spans.push(Span::raw(text::duration(pos)));
        spans.push(Span::styled(" / ", t.muted()));
        spans.push(Span::raw("live"));
        spans.push(Span::styled(format!("  {word}"), t.muted()));
    } else {
        spans.push(Span::styled(word, t.muted()));
    }
    Line::from(fit(spans, w))
}

/// `vol 30  ━━━━━━──────────────` and, when muted, a `muted` mark.
fn volume_line(app: &App, w: usize) -> Line<'static> {
    let t = app.theme;
    let muted = app.snap.player.muted;
    let vol = app.volume();
    let mut spans = vec![
        Span::raw(INDENT),
        Span::styled("vol ", t.muted()),
        Span::raw(pad(&vol.to_string(), 3)),
        Span::raw(" "),
    ];
    let used = spans_width(&spans) + if muted { 8 } else { 0 };
    let cells = w.saturating_sub(used + 1).min(METER_CELLS);
    if cells >= 5 {
        let fill = if muted { t.muted() } else { t.accent() };
        spans.extend(meter(u64::from(vol.get()), 100, cells, fill, t.muted()));
    }
    if muted {
        spans.push(Span::raw(" "));
        spans.push(Span::styled(" muted ", t.mark()));
    }
    Line::from(fit(spans, w))
}

// ── Tabs and breadcrumb ──────────────────────────────────────────────────────

fn tabs(app: &App, w: usize) -> Line<'static> {
    let t = app.theme;
    let mut left = Vec::new();
    for tab in Tab::ALL {
        let label = format!(" {} ", tab.label());
        left.push(if tab == app.tab {
            Span::styled(label, t.mark().add_modifier(Modifier::BOLD))
        } else {
            Span::raw(label)
        });
    }
    let room = w.saturating_sub(spans_width(&left) + 2);
    let right = match app.tab {
        Tab::Library => crumbs(app, room),
        Tab::Presets => match app.snap.device() {
            Some(d) => vec![Span::styled(d.name.clone(), t.muted())],
            None => Vec::new(),
        },
        Tab::Devices => Vec::new(),
    };
    spread(left, right, w)
}

/// `study:USB Disk › Music › Album`, losing its head first when narrow:
/// `… › Album › Burning Song`.
fn crumbs(app: &App, room: usize) -> Vec<Span<'static>> {
    const SEP: &str = " › ";
    let t = app.theme;
    let b = match &app.library.place {
        Place::Waiting => return Vec::new(),
        Place::Servers(_) => return vec![Span::styled("media servers", t.strong())],
        Place::Browse(b) => b,
    };
    let titles: Vec<&str> = b.trail().map(|l| l.title.as_str()).collect();
    let span_w = |from: usize| {
        let lead = if from > 0 {
            width("…") + width(SEP)
        } else {
            0
        };
        lead + titles[from..].iter().map(|s| width(s)).sum::<usize>()
            + (titles.len() - from - 1) * width(SEP)
    };
    let mut from = 0;
    while from + 1 < titles.len() && span_w(from) > room {
        from += 1;
    }
    let mut spans = Vec::new();
    if from > 0 && span_w(from) <= room {
        spans.push(Span::styled(format!("…{SEP}"), t.muted()));
    }
    let last = titles.len() - 1;
    for (i, title) in titles.iter().enumerate().skip(from) {
        if i == last {
            spans.push(Span::styled(title.to_string(), t.strong()));
        } else {
            spans.push(Span::styled(format!("{title}{SEP}"), t.muted()));
        }
    }
    fit(spans, room)
}

/// A rule that says what's below it: `─ 20 albums ────`, or the filter
/// being typed, `─ /burn  1 of 20 ────`. Also where the cursor goes.
fn list_head(app: &App, w: usize) -> (Line<'static>, Option<usize>) {
    let t = app.theme;
    let mut spans = vec![Span::styled("─ ", t.muted())];
    let mut cursor = None;
    let said = |s: String| Span::styled(s, t.muted());
    match app.tab {
        Tab::Library => match &app.library.place {
            Place::Waiting => {}
            Place::Servers(_) => {
                if let Some(list) = app.library.servers.ready() {
                    spans.push(said(text::count_of(list.len(), "servers")));
                }
            }
            Place::Browse(b) => match &b.here.load {
                Load::Ready(l) => {
                    let filtering = match app.mode {
                        Mode::Filter => true,
                        Mode::Normal | Mode::Help => !b.here.filter.is_empty(),
                    };
                    if filtering {
                        spans.push(Span::styled("/", t.strong()));
                        spans.push(Span::raw(
                            text::truncate(&b.here.filter, w / 2).into_owned(),
                        ));
                        if app.mode == Mode::Filter {
                            cursor = Some(spans_width(&spans));
                        }
                        spans.push(said(format!("  {} of {}", l.shown.len(), l.entries.len())));
                    } else if !l.summary.is_empty() {
                        spans.push(said(l.summary.clone()));
                    }
                }
                Load::Loading => spans.push(said("loading…".into())),
                Load::Unasked | Load::Failed(_) => {}
            },
        },
        Tab::Presets => {
            if let Some(list) = app.presets.load.ready() {
                spans.push(said(text::count_of(list.len(), "presets")));
            }
        }
        Tab::Devices => {
            if let Some(list) = app.devices.load.ready() {
                spans.push(said(text::count_of(list.len(), "devices")));
            }
        }
    }
    if spans.len() > 1 {
        spans.push(Span::raw(" "));
    }
    let mut spans = fit(spans, w);
    let used = spans_width(&spans);
    spans.push(Span::styled("─".repeat(w.saturating_sub(used)), t.muted()));
    (Line::from(spans), cursor)
}

// ── Lists ────────────────────────────────────────────────────────────────────

#[derive(Clone, Copy, PartialEq, Eq)]
enum Tone {
    Plain,
    Selected,
    /// Listed so the folder reads true, but not something the WiiM plays.
    Inert,
}

/// One list row before layout: ` L  title…   sub   meta `.
struct Row {
    lead: Span<'static>,
    title: Vec<Span<'static>>,
    sub: Option<String>,
    meta: Option<String>,
    tone: Tone,
}

struct Columns {
    /// 0: no column; the sub text follows the title instead.
    sub: usize,
    meta: usize,
}

impl Columns {
    fn for_rows(rows: &[Row], w: usize, has_sub: bool) -> Self {
        let meta = if w < 24 {
            0
        } else {
            rows.iter()
                .filter_map(|r| r.meta.as_deref())
                .map(width)
                .max()
                .unwrap_or(0)
                .min(w / 3)
        };
        let sub = if has_sub && w >= COLUMNS_FROM {
            (w * 3 / 10).clamp(12, 28)
        } else {
            0
        };
        Self { sub, meta }
    }
}

fn row_line(row: Row, cols: &Columns, w: usize, t: Theme) -> Line<'static> {
    let gap = |n: usize| if n > 0 { n + 2 } else { 0 };
    let title_w = w.saturating_sub(4 + 1 + gap(cols.sub) + gap(cols.meta));
    let mut title = row.title;
    if cols.sub == 0
        && let Some(sub) = &row.sub
    {
        title.push(Span::styled(format!("  {sub}"), t.muted()));
    }
    let title = fit(title, title_w);
    let fill = title_w.saturating_sub(spans_width(&title));

    let mut spans = vec![Span::raw(" "), row.lead, Span::raw(" ")];
    spans.extend(title);
    spans.push(Span::raw(" ".repeat(fill)));
    if cols.sub > 0 {
        let sub = row.sub.as_deref().unwrap_or_default();
        spans.push(Span::styled(format!("  {}", pad(sub, cols.sub)), t.muted()));
    }
    if cols.meta > 0 {
        let meta = row.meta.as_deref().unwrap_or_default();
        spans.push(Span::styled(
            format!("  {}", pad_left(meta, cols.meta)),
            t.muted(),
        ));
    }
    spans.push(Span::raw(" "));
    match row.tone {
        Tone::Plain => Line::from(spans),
        // The selected row is one mark, edge to edge.
        Tone::Selected => Line::from(
            spans
                .into_iter()
                .map(|s| Span::styled(s.content, t.mark()))
                .collect::<Vec<_>>(),
        ),
        Tone::Inert => Line::from(spans).patch_style(t.muted()),
    }
}

/// A row's lead glyph, two cells wide.
fn lead(glyph: &str, style: Style) -> Span<'static> {
    Span::styled(pad(glyph, 2), style)
}

fn note(s: impl Into<String>, style: Style) -> Vec<Line<'static>> {
    vec![Line::from(vec![
        Span::raw(format!(" {INDENT}")),
        Span::styled(s.into(), style),
    ])]
}

fn failed(t: Theme, what: &str, e: &str) -> Vec<Line<'static>> {
    vec![Line::from(vec![
        Span::raw(format!(" {INDENT}")),
        Span::styled(format!("{what}{e}"), t.error()),
        Span::styled("  r retry", t.muted()),
    ])]
}

fn list(app: &App, w: usize, rows: usize) -> Vec<Line<'static>> {
    let t = app.theme;
    if rows == 0 {
        return Vec::new();
    }
    match app.tab {
        Tab::Library => library_rows(app, w, rows),
        Tab::Presets => {
            if app.snap.device().is_none() {
                return note("no device", t.muted());
            }
            match &app.presets.load {
                Load::Unasked | Load::Loading => note("loading…", t.muted()),
                Load::Failed(e) => failed(t, "presets unavailable: ", e),
                Load::Ready(list) if list.is_empty() => {
                    note("no presets on this device", t.muted())
                }
                Load::Ready(list) => {
                    let now = app.snap.player.title.as_deref();
                    let range = app.presets.cursor.window(list.len(), rows);
                    let selected = app.presets.cursor.selected;
                    let rows: Vec<Row> = list[range.clone()]
                        .iter()
                        .zip(range)
                        .map(|(p, i)| {
                            let tone = if i == selected {
                                Tone::Selected
                            } else {
                                Tone::Plain
                            };
                            let title = if p.name.is_empty() {
                                Span::styled("empty", t.muted())
                            } else if Some(p.name.as_str()) == now && tone == Tone::Plain {
                                Span::styled(p.name.clone(), t.mark())
                            } else {
                                Span::raw(p.name.clone())
                            };
                            let meta = if app.presets.starting == Some(p.number) {
                                Some("starting…".into())
                            } else {
                                p.source.clone()
                            };
                            Row {
                                lead: Span::styled(pad_left(&p.number.to_string(), 2), t.muted()),
                                title: vec![title],
                                sub: None,
                                meta,
                                tone,
                            }
                        })
                        .collect();
                    lay_out(rows, w, false, t)
                }
            }
        }
        Tab::Devices => match &app.devices.load {
            Load::Unasked | Load::Loading => note("looking for wiims…", t.muted()),
            Load::Failed(e) => failed(t, "", e),
            Load::Ready(list) if list.is_empty() => note("no wiims found yet", t.muted()),
            Load::Ready(list) => {
                let here = app.device_host();
                let range = app.devices.cursor.window(list.len(), rows);
                let selected = app.devices.cursor.selected;
                let rows: Vec<Row> = list[range.clone()]
                    .iter()
                    .zip(range)
                    .map(|(d, i)| {
                        let tone = if i == selected {
                            Tone::Selected
                        } else {
                            Tone::Plain
                        };
                        let current = Some(&d.host) == here;
                        let title = if current && tone == Tone::Plain {
                            Span::styled(d.name.clone(), t.mark())
                        } else {
                            Span::raw(d.name.clone())
                        };
                        let meta = if app.devices.switching.as_ref() == Some(&d.host) {
                            "switching…".to_string()
                        } else {
                            d.host.to_string()
                        };
                        Row {
                            lead: if current {
                                lead("●", t.accent())
                            } else {
                                lead("", t.muted())
                            },
                            title: vec![title],
                            sub: d.model.clone(),
                            meta: Some(meta),
                            tone,
                        }
                    })
                    .collect();
                lay_out(rows, w, true, t)
            }
        },
    }
}

fn lay_out(rows: Vec<Row>, w: usize, has_sub: bool, t: Theme) -> Vec<Line<'static>> {
    let cols = Columns::for_rows(&rows, w, has_sub);
    rows.into_iter().map(|r| row_line(r, &cols, w, t)).collect()
}

fn library_rows(app: &App, w: usize, rows: usize) -> Vec<Line<'static>> {
    let t = app.theme;
    let lib = &app.library;
    match &lib.place {
        Place::Waiting => match &lib.servers {
            Load::Ready(list) if list.is_empty() => {
                note("no media servers found yet — searching the LAN…", t.muted())
            }
            Load::Unasked | Load::Loading | Load::Ready(_) => {
                note("looking for media servers…", t.muted())
            }
            Load::Failed(e) => failed(t, "media servers unavailable: ", e),
        },
        Place::Servers(cursor) => {
            let list = lib.servers.ready().map_or(&[][..], Vec::as_slice);
            let range = cursor.window(list.len(), rows);
            let rows: Vec<Row> = list[range.clone()]
                .iter()
                .zip(range)
                .map(|(s, i)| Row {
                    lead: lead("□", t.muted()),
                    title: vec![Span::raw(s.name.clone())],
                    sub: None,
                    meta: Some(match s.origin {
                        ServerOrigin::Local => "this nems".to_string(),
                        ServerOrigin::Lan => s.host.to_string(),
                    }),
                    tone: if i == cursor.selected {
                        Tone::Selected
                    } else {
                        Tone::Plain
                    },
                })
                .collect();
            lay_out(rows, w, false, t)
        }
        Place::Browse(b) => match &b.here.load {
            Load::Unasked | Load::Loading => note("loading…", t.muted()),
            Load::Failed(e) => failed(t, "", e),
            Load::Ready(l) if l.entries.is_empty() => note("empty", t.muted()),
            Load::Ready(l) if l.shown.is_empty() => note(
                format!("nothing matches “{}”", b.here.filter.trim()),
                t.muted(),
            ),
            Load::Ready(l) => {
                let range = b.here.cursor.window(l.shown.len(), rows);
                let selected = b.here.cursor.selected;
                let rows: Vec<Row> = range
                    .filter_map(|i| l.row(i).map(|e| (i, e)))
                    .map(|(i, e)| entry_row(app, e, i == selected))
                    .collect();
                lay_out(rows, w, l.has_artist, t)
            }
        },
    }
}

fn entry_row(app: &App, e: &BrowseEntry, selected: bool) -> Row {
    let t = app.theme;
    let starting = app.library.starting.as_ref() == Some(e.id());
    let tone = if selected {
        Tone::Selected
    } else {
        Tone::Plain
    };
    let sub = artist_of(e).map(str::to_string);
    match e {
        BrowseEntry::Container {
            title, child_count, ..
        } => Row {
            // Filled when the playing track is somewhere inside.
            lead: if app.holds_now(e) {
                lead("■", t.accent())
            } else {
                lead("□", t.muted())
            },
            title: vec![Span::raw(title.clone()), Span::styled("/", t.muted())],
            sub,
            meta: if starting {
                Some("starting…".into())
            } else {
                child_count.map(|n| n.to_string())
            },
            tone,
        },
        BrowseEntry::Item {
            title,
            duration_ms,
            playable: true,
            ..
        } => {
            let now = app.is_now(e);
            Row {
                lead: if now {
                    lead("▶", t.strong())
                } else {
                    lead("·", t.muted())
                },
                title: vec![if now && !selected {
                    Span::styled(title.clone(), t.mark())
                } else {
                    Span::raw(title.clone())
                }],
                sub,
                meta: if starting {
                    Some("starting…".into())
                } else {
                    duration_ms.map(text::duration)
                },
                tone,
            }
        }
        BrowseEntry::Item {
            title,
            class,
            playable: false,
            ..
        } => {
            let plural = text::class_plural(class).unwrap_or("items");
            Row {
                lead: lead("·", t.muted()),
                title: vec![Span::raw(title.clone())],
                sub,
                meta: Some(plural.strip_suffix('s').unwrap_or(plural).to_string()),
                tone: if selected {
                    Tone::Selected
                } else {
                    Tone::Inert
                },
            }
        }
    }
}

// ── Footer ───────────────────────────────────────────────────────────────────

fn footer(app: &App, w: usize) -> Line<'static> {
    let t = app.theme;
    if let Some(notice) = app.notice() {
        return Line::from(fit(vec![Span::styled(notice.to_string(), t.error())], w));
    }
    let (hints, tail) = hints(app);
    let render = |list: &[(&str, &str)]| -> Vec<Span<'static>> {
        let mut spans = Vec::new();
        for (key, label) in list {
            if !spans.is_empty() {
                spans.push(Span::raw("  "));
            }
            spans.push(Span::raw(key.to_string()));
            spans.push(Span::styled(format!(" {label}"), t.muted()));
        }
        spans
    };
    let tail_w = spans_width(&render(&tail)) + if tail.is_empty() { 0 } else { 2 };
    let mut fitted = Vec::new();
    for h in &hints {
        fitted.push(*h);
        if spans_width(&render(&fitted)) + tail_w > w {
            fitted.pop();
            break;
        }
    }
    fitted.extend(tail);
    Line::from(fit(render(&fitted), w))
}

type Hint = (&'static str, &'static str);

/// What the keys do here, most useful first; the tail always shows.
fn hints(app: &App) -> (Vec<Hint>, Vec<Hint>) {
    match app.mode {
        Mode::Help => (vec![("esc", "close")], Vec::new()),
        Mode::Filter => (
            vec![("enter", "keep"), ("esc", "clear"), ("↑↓", "move")],
            Vec::new(),
        ),
        Mode::Normal => {
            let mut h = Vec::new();
            match app.tab {
                Tab::Library => match &app.library.place {
                    Place::Waiting => {}
                    Place::Servers(_) => h.push(("enter", "open")),
                    Place::Browse(b) => {
                        match b.here.selected() {
                            Some(BrowseEntry::Container { .. }) => {
                                h.extend([("enter", "open"), ("a", "play")]);
                            }
                            Some(BrowseEntry::Item { playable: true, .. }) => {
                                h.extend([("enter", "play"), ("a", "play all")]);
                            }
                            Some(BrowseEntry::Item {
                                playable: false, ..
                            })
                            | None => {}
                        }
                        h.extend([("h", "back"), ("/", "filter")]);
                    }
                },
                Tab::Presets => h.push(("enter", "play")),
                Tab::Devices => h.push(("enter", "switch")),
            }
            let space = if text::is_active(app.snap.player.transport) {
                "pause"
            } else {
                "play"
            };
            h.extend([("space", space), ("n p", "next prev"), ("+ -", "volume")]);
            (h, vec![("?", "help"), ("q", "quit")])
        }
    }
}

// ── Help ─────────────────────────────────────────────────────────────────────

type Section = (&'static str, &'static [(&'static str, &'static str)]);

const HELP: [Section; 3] = [
    (
        "player",
        &[
            ("space", "play / pause"),
            ("s", "stop"),
            ("n p", "next / previous"),
            ("+ -", "volume ±2"),
            ("m", "mute"),
            (", .  [ ]", "seek ∓10 s"),
        ],
    ),
    (
        "library",
        &[
            ("enter", "open, or play"),
            ("l →", "open"),
            ("h ← ⌫", "back"),
            ("a", "play album / all"),
            ("/", "filter · esc clears"),
            ("r", "reload"),
        ],
    ),
    (
        "move",
        &[
            ("j k ↑ ↓", "down / up"),
            ("g G", "top / bottom"),
            ("pgup pgdn", "page"),
            ("^b ^f", "page up / down"),
            ("^u ^d", "half page"),
            ("1 2 3 tab", "switch tab"),
            ("⇧tab", "previous tab"),
            ("w", "open web remote"),
            ("?", "this help"),
            ("q  ^c", "quit"),
        ],
    ),
];
const KEY_W: usize = 10;

fn section_lines(t: Theme, sections: &[Section]) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    for (i, (title, keys)) in sections.iter().enumerate() {
        if i > 0 {
            lines.push(Line::raw(""));
        }
        lines.push(Line::styled(*title, t.strong()));
        for (key, what) in *keys {
            lines.push(Line::from(vec![
                Span::raw(format!("  {} ", pad(key, KEY_W))),
                Span::styled(*what, t.muted()),
            ]));
        }
    }
    lines
}

/// Centred over everything, in the one box the UI has.
fn help(frame: &mut Frame, area: Rect, t: Theme) {
    let one = section_lines(t, &HELP);
    let col_w = one.iter().map(Line::width).max().unwrap_or(0);
    let left = section_lines(t, &HELP[..2]);
    let right = section_lines(t, &HELP[2..]);
    let fits_tall = one.len() + 2 <= usize::from(area.height);
    let fits_wide = 2 * col_w + 3 + 4 <= usize::from(area.width);
    let (lines, inner_w): (Vec<Line>, usize) = if !fits_tall && fits_wide {
        let rows = left.len().max(right.len());
        let mut out = Vec::with_capacity(rows);
        for i in 0..rows {
            let mut spans: Vec<Span> = left.get(i).map(|l| l.spans.clone()).unwrap_or_default();
            let used = spans_width(&spans);
            spans.push(Span::raw(" ".repeat(col_w + 3 - used)));
            if let Some(r) = right.get(i) {
                spans.extend(r.spans.iter().cloned().map(|s| s.patch_style(r.style)));
            }
            let style = left.get(i).map(|l| l.style).unwrap_or_default();
            out.push(Line::from(spans).patch_style(style));
        }
        (out, 2 * col_w + 3)
    } else {
        (one, col_w)
    };
    let w = u16::try_from(inner_w + 4)
        .unwrap_or(u16::MAX)
        .min(area.width);
    let h = u16::try_from(lines.len() + 2)
        .unwrap_or(u16::MAX)
        .min(area.height);
    let r = Rect {
        x: area.x + (area.width - w) / 2,
        y: area.y + (area.height - h) / 2,
        width: w,
        height: h,
    };
    let block = Block::bordered()
        .border_type(BorderType::Plain)
        .border_style(t.muted())
        .title(Span::styled(" keys ", t.strong()));
    let inner = block.inner(r);
    frame.render_widget(Clear, r);
    frame.render_widget(block, r);
    let inner = Rect {
        x: inner.x.saturating_add(1).min(inner.right()),
        width: inner.width.saturating_sub(2),
        ..inner
    };
    let text: Vec<Line> = lines
        .into_iter()
        .map(|l| {
            let spans = fit(l.spans, usize::from(inner.width));
            Line::from(spans).style(l.style)
        })
        .collect();
    frame.render_widget(Paragraph::new(text), inner);
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use ratatui::buffer::Buffer;
    use ratatui::style::Color;

    use super::super::app::{Msg, update};
    use super::super::fixtures::*;
    use super::*;
    use crate::model::Snapshot;

    fn render(app: &App, w: u16, h: u16) -> (Buffer, u16) {
        let mut term = Terminal::new(TestBackend::new(w, h)).unwrap();
        let mut rows = 0;
        term.draw(|f| rows = draw(f, app)).unwrap();
        (term.backend().buffer().clone(), rows)
    }

    fn screen(buf: &Buffer) -> Vec<String> {
        let a = buf.area;
        (a.top()..a.bottom())
            .map(|y| {
                (a.left()..a.right())
                    .map(|x| buf[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect()
    }

    fn text(app: &App, w: u16, h: u16) -> String {
        screen(&render(app, w, h).0).join("\n")
    }

    fn press(app: &mut App, code: KeyCode) {
        let now = app.now;
        update(app, Msg::Key(KeyEvent::new(code, KeyModifiers::NONE)), now);
    }

    /// The last line with `needle`: list rows are below the player's.
    fn row_of(buf: &Buffer, needle: &str) -> u16 {
        screen(buf)
            .iter()
            .rposition(|l| l.contains(needle))
            .map(|y| u16::try_from(y).unwrap())
            .unwrap_or_else(|| panic!("{needle:?} not on screen"))
    }

    #[test]
    fn full_screen_at_80x24() {
        let app = browsing_album_folder();
        let (buf, rows) = render(&app, 80, 24);
        let s = screen(&buf).join("\n");
        for want in [
            " nems ",
            "study · WiiM Amp Pro",
            "web http://10.0.0.150:7373",
            "▶  My Eve My Dawn",
            "usb · 44.1 kHz · 16 bit",
            "KALI MALONE — Burning Song",
            "7/7 · Burning Song",
            "01:40 ━",
            "─ 06:55  playing",
            "vol 30",
            " library ",
            "study:USB Disk › Music › Album",
            "─ 20 albums ─",
            "Burning Song/",
            "? help",
        ] {
            assert!(s.contains(want), "{want:?} missing from\n{s}");
        }
        assert_eq!(rows, 13);
        // The brand and the active tab are marks; the first row is selected.
        let mark = |x, y| buf[(x, y)].bg == Color::Rgb(252, 194, 27);
        assert!(mark(1, 0), "brand");
        let tabs = row_of(&buf, " library ");
        assert!(mark(2, tabs), "active tab");
        let first = row_of(&buf, "Harlem");
        assert!(
            (0..80).all(|x| mark(x, first)),
            "selected row, edge to edge"
        );
        // The album holding the playing track has a filled marker.
        let burning = row_of(&buf, "Burning Song/");
        assert_eq!(buf[(1, burning)].symbol(), "■");
        assert_eq!(buf[(1, first)].symbol(), "□");
    }

    #[test]
    fn compact_at_40x15() {
        let app = browsing_album_folder();
        let (buf, rows) = render(&app, 40, 15);
        let s = screen(&buf).join("\n");
        for want in [
            "nems",
            "My Eve My Dawn",
            "library",
            "› Album",
            "? help",
            "q quit",
        ] {
            assert!(s.contains(want), "{want:?} missing from\n{s}");
        }
        assert_eq!(rows, 6);
        // Long titles end in an ellipsis rather than wrapping.
        assert!(s.contains("\"Harlem to Havana\": Afro-Cuban…"), "{s}");
    }

    #[test]
    fn the_playing_track_is_marked() {
        let mut app = browsing_album_folder();
        press(&mut app, KeyCode::Down);
        press(&mut app, KeyCode::Down);
        press(&mut app, KeyCode::Down);
        press(&mut app, KeyCode::Down);
        press(&mut app, KeyCode::Down);
        press(&mut app, KeyCode::Enter);
        send(&mut app, browsed("1$7$1B", album_tracks()));
        let (buf, _) = render(&app, 80, 24);
        let s = screen(&buf).join("\n");
        assert!(s.contains("─ 7 tracks ─"), "{s}");
        assert!(
            s.contains("study:USB Disk › Music › Album › Burning Song"),
            "{s}"
        );
        assert!(s.contains("06:55"));
        let y = row_of(&buf, "My Eve My Dawn");
        assert_eq!(buf[(1, y)].symbol(), "▶");
        assert_eq!(buf[(4, y)].bg, Color::Rgb(252, 194, 27), "title marked");
        assert_eq!(buf[(40, y)].bg, Color::Reset, "but not the whole row");
    }

    #[test]
    fn searching_and_nothing_loaded() {
        let (app, _) = App::new(
            Snapshot::default(),
            Theme::detect(false, None),
            Instant::now(),
        );
        for (w, h) in [(80, 24), (40, 15)] {
            let s = text(&app, w, h);
            assert!(s.contains("searching for a wiim…"), "{s}");
            assert!(s.contains("searching…"), "{s}");
            assert!(s.contains("looking for media servers…"), "{s}");
            assert!(
                !s.contains("vol 0") && !s.contains("00:00"),
                "no stale guesses: {s}"
            );
        }
    }

    #[test]
    fn lost_shows_the_last_state_and_why() {
        let mut app = browsing_album_folder();
        send(&mut app, Msg::Snapshot(Box::new(lost_snapshot())));
        let (buf, _) = render(&app, 80, 24);
        let s = screen(&buf).join("\n");
        assert!(s.contains("lost contact with study — timed out"), "{s}");
        assert!(s.contains("study · lost"), "{s}");
        let y = row_of(&buf, "My Eve My Dawn");
        assert!(buf[(4, y)].modifier.contains(Modifier::DIM), "dimmed");
    }

    #[test]
    fn long_data_is_cut_not_wrapped() {
        let mut app = browsing_album_folder();
        let long = "x".repeat(300);
        let mut snap = playing_snapshot();
        snap.player.title = Some(format!("Title {long}"));
        snap.player.artist = Some(format!("Artist {long}"));
        snap.player.album = Some(format!("Album {long}"));
        snap.queue.as_mut().unwrap().title = Some(long.clone());
        snap.web_url = Some(format!("http://{long}"));
        send(&mut app, Msg::Snapshot(Box::new(snap)));
        send(
            &mut app,
            browsed(
                "1$7",
                vec![
                    container("1$7$1", &format!("Album {long}"), Some(&long), 7),
                    track("1$7$2", &format!("東京{long}"), "東京事変", &long, 99_000),
                    photo("1$7$3", "photo\twith\ncontrol chars"),
                ],
            ),
        );
        for (w, h) in [(80, 24), (40, 15), (120, 40), (24, 8)] {
            let s = text(&app, w, h);
            assert!(s.contains('…'), "{w}x{h}\n{s}");
            assert!(s.contains("Title x"), "{w}x{h}\n{s}");
        }
        let s = text(&app, 80, 24);
        assert!(s.contains("photo with control chars"), "{s}");
        // Emoji whose presentation selector makes them wider than their
        // characters, in a right-hand field and a breadcrumb.
        let mut snap = playing_snapshot();
        snap.queue.as_mut().unwrap().title = Some("❤\u{fe0f}".repeat(30));
        send(&mut app, Msg::Snapshot(Box::new(snap)));
        let suns = "☀\u{fe0f}".repeat(30);
        send(
            &mut app,
            browsed("1$7", vec![container("1$7$9", &suns, None, 1)]),
        );
        send(
            &mut app,
            Msg::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
        );
        for w in 20..=100 {
            for h in [8, 15, 24] {
                render(&app, w, h);
            }
        }
    }

    #[test]
    fn tiny_and_empty_screens_do_not_panic() {
        let app = browsing_album_folder();
        let (searching, _) = App::new(
            Snapshot::default(),
            Theme::detect(true, None),
            Instant::now(),
        );
        let mut help = browsing_album_folder();
        press(&mut help, KeyCode::Char('?'));
        for a in [&app, &searching, &help] {
            for (w, h) in [
                (0, 0),
                (1, 1),
                (2, 2),
                (5, 3),
                (10, 4),
                (20, 7),
                (39, 11),
                (200, 3),
            ] {
                render(a, w, h);
            }
        }
    }

    #[test]
    fn help_fits_80x24_in_two_columns() {
        let mut app = browsing_album_folder();
        press(&mut app, KeyCode::Char('?'));
        let s = text(&app, 80, 24);
        for want in [
            " keys ",
            "play / pause",
            "seek ∓10 s",
            "filter · esc clears",
            "half page",
            "previous tab",
            "this help",
        ] {
            assert!(s.contains(want), "{want:?} missing from\n{s}");
        }
        assert!(s.contains("esc close"), "{s}");
        let s = text(&app, 40, 15);
        assert!(s.contains("play / pause"), "{s}");
    }

    #[test]
    fn filter_head_and_no_matches() {
        let mut app = browsing_album_folder();
        press(&mut app, KeyCode::Char('/'));
        for c in "burn".chars() {
            press(&mut app, KeyCode::Char(c));
        }
        let mut term = Terminal::new(TestBackend::new(80, 24)).unwrap();
        term.draw(|f| {
            draw(f, &app);
        })
        .unwrap();
        let s = screen(term.backend().buffer()).join("\n");
        assert!(s.contains("─ /burn  1 of 20 ─"), "{s}");
        assert!(s.contains("enter keep"), "{s}");
        // The terminal's own cursor sits after the text.
        let pos = term.get_cursor_position().unwrap();
        assert_eq!(pos.x, 7);
        press(&mut app, KeyCode::Char('z'));
        let s = text(&app, 80, 24);
        assert!(s.contains("nothing matches “burnz”"), "{s}");
    }

    #[test]
    fn errors_replace_the_hints() {
        let mut app = browsing_album_folder();
        send(
            &mut app,
            Msg::Played {
                id: "1$7$1B".into(),
                result: Err("nothing playable in \"Album\"".into()),
            },
        );
        let (buf, _) = render(&app, 80, 24);
        let y = row_of(&buf, "nothing playable in");
        assert_eq!(y, 23);
        assert_eq!(buf[(1, y)].fg, Color::Red);
        assert!(!screen(&buf).join("\n").contains("? help"));
    }

    #[test]
    fn no_color_marks_with_reverse_video() {
        let mut app = browsing_album_folder();
        app.theme = Theme::detect(true, Some("truecolor"));
        let (buf, _) = render(&app, 80, 24);
        let y = row_of(&buf, "Harlem");
        assert!(buf[(10, y)].modifier.contains(Modifier::REVERSED));
        assert_eq!(buf[(10, y)].bg, Color::Reset);
        assert!(buf[(1, 0)].modifier.contains(Modifier::REVERSED), "brand");
    }

    #[test]
    fn presets_and_devices_tabs() {
        let mut app = browsing_album_folder();
        press(&mut app, KeyCode::Char('2'));
        assert!(text(&app, 80, 24).contains("loading…"));
        send(
            &mut app,
            Msg::Presets {
                host: "10.0.0.41".parse().unwrap(),
                result: Ok(presets()),
            },
        );
        let s = text(&app, 80, 24);
        for want in [
            "─ 3 presets ─",
            "Part I",
            "UPnPServer",
            "KEXP",
            "empty",
            "enter play",
        ] {
            assert!(s.contains(want), "{want:?} missing from\n{s}");
        }
        press(&mut app, KeyCode::Char('3'));
        send(&mut app, Msg::Devices(devices()));
        let (buf, _) = render(&app, 80, 24);
        let s = screen(&buf).join("\n");
        for want in [
            "─ 3 devices ─",
            "bedroom",
            "someone's room",
            "10.0.0.203",
            "WiiM Amp Pro",
        ] {
            assert!(s.contains(want), "{want:?} missing from\n{s}");
        }
        let y = row_of(&buf, "10.0.0.41");
        assert_eq!(buf[(1, y)].symbol(), "●", "the current one");
    }
}
