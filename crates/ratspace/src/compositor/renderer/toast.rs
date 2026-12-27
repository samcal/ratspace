//! Borderless notification text. Rasterize only when a group changes, then
//! composite the cached rows and a tiny Braille sprite independently.
mod contrast;
mod preview;
use super::{RatatuiBuffer, RatatuiSmithay, TerminalRenderer};
use crate::{
    multiplexer::PaneId,
    notifications::{
        Inbox, Notification,
        appearance::{FRAMES, Kind},
    },
    ui::UiPalette,
};
pub(crate) use preview::NotificationPreview;
use ratatui::{
    prelude::*,
    widgets::{Paragraph, Wrap},
};
use rustc_hash::FxHashMap;
use smithay::backend::renderer::element::memory::MemoryRenderBuffer;
use std::time::Instant;

pub(in crate::compositor) use crate::notifications::appearance::{
    COLS as PULSE_WIDTH, ROWS as PULSE_HEIGHT,
};
const MIN_SPRITE_COLS: u16 = 22;

pub(in crate::compositor) struct Toasts {
    renderer: RatatuiSmithay,
    font_size: u16,
    pulse: FxHashMap<Kind, Vec<MemoryRenderBuffer>>,
    pub groups: Vec<Group>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::compositor) struct HitRect {
    pub revision: u64,
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

pub(in crate::compositor) struct Group {
    pub pane: Option<PaneId>,
    pub start: Instant,
    kind: Option<Kind>,
    pub pulse_frame: usize,
    pub pixels: MemoryRenderBuffer,
    pub size: (i32, i32),
    available: (u16, usize),
    ink: Vec<std::ops::Range<i32>>,
    // Each end is exclusive and includes any wrapped lines of the message.
    targets: Vec<(i32, u64)>,
}

impl Group {
    pub fn hit(&self, x: i32, y: i32) -> Option<u64> {
        hit_point(&self.hit_rects(), x, y)
    }

    pub(in crate::compositor) fn hit_rects(&self) -> Vec<HitRect> {
        hit_rects(self.size, &self.ink, &self.targets)
    }
}

fn hit_rects(
    size: (i32, i32),
    ink: &[std::ops::Range<i32>],
    targets: &[(i32, u64)],
) -> Vec<HitRect> {
    let rows = ink.len() as i32;
    if rows == 0 || size.1 <= 0 {
        return Vec::new();
    }
    let row_height = size.1 / rows;
    if row_height <= 0 {
        return Vec::new();
    }
    let mut rects = Vec::new();
    for (row, range) in ink.iter().enumerate() {
        if range.is_empty() {
            continue;
        }
        let y = row as i32 * row_height;
        let Some((_, revision)) = targets.iter().find(|(end, _)| y < *end) else {
            continue;
        };
        rects.push(HitRect {
            revision: *revision,
            x: range.start,
            y,
            width: range.end - range.start,
            height: row_height,
        });
    }
    rects
}

fn hit_point(rects: &[HitRect], x: i32, y: i32) -> Option<u64> {
    rects
        .iter()
        .find(|rect| {
            x >= rect.x && x < rect.x + rect.width && y >= rect.y && y < rect.y + rect.height
        })
        .map(|rect| rect.revision)
}

impl TerminalRenderer {
    pub(in crate::compositor) fn draw_toasts(
        &mut self,
        inbox: &Inbox,
        output: (i32, i32),
    ) -> anyhow::Result<()> {
        if inbox.banners().next().is_none() {
            if let Some(toasts) = &mut self.toasts {
                toasts.groups.clear();
            }
            return Ok(());
        }
        let font_size = inbox.settings.font_size;
        if self
            .toasts
            .as_ref()
            .is_none_or(|t| t.font_size != font_size)
        {
            let mut renderer = RatatuiSmithay::new(
                1,
                1,
                f32::from(font_size),
                &self.font_family,
                self.palette.foreground_rgb(),
                self.palette.background_rgb(),
            )?;
            renderer.set_background_alpha(0);
            self.toasts = Some(Toasts {
                renderer,
                font_size,
                pulse: FxHashMap::default(),
                groups: vec![],
            });
        }
        let bar_height = self.tab_cell_height() as i32;
        let toasts = self.toasts.as_mut().unwrap();
        let (w, h) = toasts.renderer.cell_pixel_size();
        let inset = i32::from(inbox.settings.margin) * 2;
        let width = output.0 - inset;
        let max_rows = (output.1 - inset - bar_height).max(0) as usize / h;
        let cols = (width.max(0) as usize / w).min(usize::from(inbox.settings.width)) as u16;
        let mut cached = std::mem::take(&mut toasts.groups);
        if cols < 8 || max_rows < 3 {
            return Ok(());
        }
        for messages in grouped(inbox) {
            let (first, start) = messages[0];
            if let Some(i) = cached.iter().position(|g| {
                g.available == (cols, max_rows)
                    && g.targets
                        .iter()
                        .map(|t| t.1)
                        .eq(messages.iter().map(|(m, _)| m.revision))
            }) {
                toasts.groups.push(cached.swap_remove(i));
                continue;
            }
            let Banner {
                buffer,
                targets,
                kind,
            } = lines(&messages, cols, max_rows, &self.ui);
            if let Some(kind) = kind {
                toasts.cache_sprite(kind)?;
            }
            let size = (
                i32::from(buffer.area.width) * w as i32,
                i32::from(buffer.area.height) * h as i32,
            );
            let mut pixels = raster(&mut toasts.renderer, &buffer)?;
            contrast::backdrop(
                &mut pixels,
                size,
                (w, h),
                kind.is_some(),
                self.palette.background_rgb(),
            );
            toasts.groups.push(Group {
                pane: first
                    .pane
                    .as_deref()
                    .and_then(|s| s.strip_prefix("pane-"))
                    .and_then(|s| s.parse().ok())
                    .and_then(PaneId::from_external),
                start,
                kind,
                pulse_frame: 0,
                pixels,
                size,
                available: (cols, max_rows),
                ink: ink_ranges(&buffer, w as i32),
                targets: targets
                    .into_iter()
                    .map(|(row, id)| (i32::from(row) * h as i32, id))
                    .collect(),
            });
        }
        Ok(())
    }
}

impl Toasts {
    pub fn cell_size(&self) -> (i32, i32) {
        let (w, h) = self.renderer.cell_pixel_size();
        (w as i32, h as i32)
    }

    fn cache_sprite(&mut self, kind: Kind) -> anyhow::Result<()> {
        if let std::collections::hash_map::Entry::Vacant(slot) = self.pulse.entry(kind) {
            let mut frames = Vec::with_capacity(FRAMES);
            let mut buf = RatatuiBuffer::empty(Rect::new(0, 0, PULSE_WIDTH, PULSE_HEIGHT));
            for frame in &kind.sprite().frames {
                for (row, line) in buf.area.rows().zip(frame) {
                    Line::from(line.as_str())
                        .fg(kind.color())
                        .render(row, &mut buf);
                }
                frames.push(raster(&mut self.renderer, &buf)?);
            }
            slot.insert(frames);
        }
        Ok(())
    }

    pub fn pulse(&self, group: &Group) -> Option<&MemoryRenderBuffer> {
        Some(&self.pulse[&group.kind?][group.pulse_frame])
    }
}

// Give the sprite three times the text fade to complete a loop.
// A second sweep halfway through a long banner leaves the text untouched.
pub(in crate::compositor) fn pulse_frame(
    age: std::time::Duration,
    lifetime: std::time::Duration,
    animations: crate::config::Animations,
) -> usize {
    use std::time::Duration;
    let enter = (animations.bar_in * 3).min(lifetime / 2);
    let exit = (animations.bar_out * 3).min(lifetime / 2);
    let remaining = lifetime.saturating_sub(age);
    let progress = if age < enter {
        age.div_duration_f32(enter)
    } else if remaining < exit {
        remaining.div_duration_f32(exit)
    } else if !enter.is_zero()
        && lifetime >= Duration::from_secs(3)
        && enter.max(exit) <= lifetime / 3
    {
        let start = (lifetime - enter) / 2;
        age.saturating_sub(start).div_duration_f32(enter).min(1.0)
    } else {
        1.0
    };
    (progress * (FRAMES - 1) as f32).round() as usize
}

type Message<'a> = (&'a Notification, Instant);

fn grouped(inbox: &Inbox) -> Vec<Vec<Message<'_>>> {
    let mut groups: Vec<Vec<Message<'_>>> = vec![];
    for pair in inbox.banners() {
        let msg = pair.0;
        if let Some(group) = groups.iter_mut().find(|g| {
            let source = g[0].0;
            source.app == msg.app && source.pane == msg.pane && source.window == msg.window
        }) {
            group.push(pair);
        } else {
            groups.push(vec![pair]);
        }
    }
    groups
}

struct Banner {
    buffer: RatatuiBuffer,
    targets: Vec<(u16, u64)>,
    kind: Option<Kind>,
}

fn wrapped(buf: &mut Buffer, x: u16, y: u16, text: &str, style: Style, limit: u16) -> u16 {
    let width = buf.area.width - x - 1;
    let paragraph = Paragraph::new(text).style(style).wrap(Wrap { trim: true });
    let count = paragraph.line_count(width);
    let rows = count.clamp(1, usize::from(limit)) as u16;
    paragraph.render(Rect::new(x, y, width, rows), buf);
    if count > usize::from(limit) {
        ellipsis(buf, x, y + rows - 1);
    }
    rows
}

// Keep the ellipsis beside the last word, including when a wide glyph ends the row.
fn ellipsis(buf: &mut Buffer, start: u16, y: u16) {
    let last = buf.area.width - 2;
    let mut at = start;
    for x in (start..=last).rev() {
        let symbol = buf[(x, y)].symbol();
        if symbol != " " {
            let end = x + Span::raw(symbol).width() as u16;
            at = if end > last { x } else { end };
            break;
        }
    }
    let style = buf[(start, y)].style();
    buf[(at, y)].set_symbol("…").set_style(style);
}

fn lines(messages: &[Message<'_>], cols: u16, max_rows: usize, ui: &UiPalette) -> Banner {
    let indent = if cols >= MIN_SPRITE_COLS {
        PULSE_WIDTH + 2
    } else {
        1
    };
    // Width is a ceiling. Keep short messages close to their screen edge.
    let first = messages[0].0;
    let header =
        Line::from(first.app.as_str()).width() + 2 + Line::from(first.summary.as_str()).width();
    let longest = messages
        .iter()
        .flat_map(|(msg, _)| [&msg.summary, &msg.body])
        .map(|s| Line::from(s.as_str()).width())
        .fold(header, usize::max);
    let width = (cols - indent - 1).min(longest.max(12).min(u16::MAX as usize) as u16);
    let cols = indent + width + 1;
    let mut buf = RatatuiBuffer::empty(Rect::new(0, 0, cols, 3 + messages.len() as u16 * 6));
    let mut targets = Vec::new();
    let mut y = 1;
    let mut previous = None;
    for &(msg, _) in messages {
        let mut summary = !msg.summary.is_empty();
        if previous.is_none() {
            let app = Span::styled(&msg.app, Style::default().bold());
            let mut header = Line::from(app);
            if summary
                && header.width() + 2 + Line::from(msg.summary.as_str()).width()
                    <= usize::from(width)
            {
                header.push_span(Span::raw("  "));
                header.push_span(msg.summary.as_str().fg(ui.text).bold());
                summary = false;
            }
            let clipped = header.width() > usize::from(width);
            header.render(Rect::new(indent, y, width, 1), &mut buf);
            if clipped {
                ellipsis(&mut buf, indent, y);
            }
            y += 1;
        } else if previous == Some(msg.summary.as_str()) && !msg.body.is_empty() {
            summary = false;
        }
        if summary || (previous.is_some() && msg.body.is_empty()) {
            let text = if summary { &msg.summary } else { &msg.app };
            let color = if msg.kind >= Kind::Warning {
                msg.kind.color()
            } else {
                ui.text
            };
            y += wrapped(
                &mut buf,
                indent,
                y,
                text,
                Style::default().fg(color).bold(),
                if msg.body.is_empty() { 4 } else { 2 },
            );
        }
        if !msg.body.is_empty() {
            y += wrapped(
                &mut buf,
                indent,
                y,
                &msg.body,
                Style::default().fg(ui.text),
                4,
            );
        }
        targets.push((y, msg.revision));
        previous = Some(msg.summary.as_str());
    }
    // Keep complete messages where possible. A burst in a small viewport
    // must not make the entire group disappear.
    while targets.len() > 1 && usize::from(y) + 1 > max_rows {
        targets.pop();
        y = targets.last().unwrap().0;
    }
    let rows = (usize::from(y) + 1).min(max_rows) as u16;
    if y >= rows {
        ellipsis(&mut buf, indent, rows - 2);
    }
    buf.resize(Rect::new(0, 0, cols, rows));
    // The bottom fade must not contain text from the first clipped message.
    for cell in &mut buf.content[usize::from(rows - 1) * usize::from(cols)..] {
        cell.reset();
    }
    let app_width = Line::from(messages[0].0.app.as_str())
        .width()
        .min(usize::from(width));
    let kind = messages[..targets.len()]
        .iter()
        .map(|(msg, _)| msg.kind)
        .max()
        .unwrap_or_default();
    buf.set_style(
        Rect::new(indent, 1, app_width as u16, 1),
        Style::default().fg(kind.color()),
    );
    targets.last_mut().unwrap().0 = rows;
    Banner {
        buffer: buf,
        targets,
        kind: (cols >= MIN_SPRITE_COLS).then_some(kind),
    }
}

// Do not consume pointer events in the transparent margins. Include the
// Braille marker on the first row and space for wide glyphs at the end.
fn ink_ranges(buf: &RatatuiBuffer, cell_width: i32) -> Vec<std::ops::Range<i32>> {
    buf.content
        .chunks_exact(usize::from(buf.area.width))
        .enumerate()
        .map(|(y, row)| {
            let mut ink = row
                .iter()
                .enumerate()
                .filter(|(_, c)| c.symbol() != " ")
                .map(|(i, _)| i as i32);
            let Some(first) = ink.next() else { return 0..0 };
            let left = if y == 1 { 1 } else { first };
            let right = ink.next_back().unwrap_or(first) + 2;
            left * cell_width..right * cell_width
        })
        .collect()
}

fn raster(
    renderer: &mut RatatuiSmithay,
    buf: &RatatuiBuffer,
) -> anyhow::Result<MemoryRenderBuffer> {
    let (w, h) = renderer.cell_pixel_size();
    renderer.resize(
        i32::from(buf.area.width) * w as i32,
        i32::from(buf.area.height) * h as i32,
    );
    renderer.draw(buf, &(0..buf.area.height).collect::<Vec<_>>(), None)?;
    Ok(renderer.snapshot())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{config::Config, notifications::Incoming};

    #[test]
    fn hit_rects_skip_blank_rows_and_match_hit_testing() {
        let size = (100, 40);
        let ink = vec![0..0, 10..50, 0..0, 40..90];
        let targets = vec![(20, 11), (40, 22)];
        let rects = hit_rects(size, &ink, &targets);
        assert_eq!(
            rects,
            vec![
                HitRect {
                    revision: 11,
                    x: 10,
                    y: 10,
                    width: 40,
                    height: 10,
                },
                HitRect {
                    revision: 22,
                    x: 40,
                    y: 30,
                    width: 50,
                    height: 10,
                },
            ]
        );
        assert_eq!(hit_point(&rects, 15, 12), Some(11));
        assert_eq!(hit_point(&rects, 45, 35), Some(22));
        assert_eq!(hit_point(&rects, 5, 12), None);
        assert_eq!(hit_point(&rects, 15, 5), None);
        assert_eq!(hit_point(&rects, 15, 25), None);
        assert_eq!(hit_point(&rects, 89, 35), Some(22));
        assert_eq!(hit_point(&rects, 90, 35), None);
        assert!(hit_rects(size, &[], &targets).is_empty());
        assert!(hit_rects((100, 0), &ink, &targets).is_empty());
    }

    #[test]
    fn wraps_titles_and_marks_incomplete_bodies() {
        let msg = Notification {
            app: "Chat".into(),
            summary: "Review the latest changes".into(),
            body: "One two three four five six seven eight nine ten eleven twelve thirteen fourteen fifteen sixteen".into(),
            ..Default::default()
        };
        let ui = UiPalette::new(&Config::builtin().unwrap().theme).unwrap();
        let render = |rows| lines(&[(&msg, Instant::now())], 26, rows, &ui).buffer;
        let text = |b: &Buffer, y| {
            b.area
                .columns()
                .map(|r| b[(r.x, y)].symbol())
                .collect::<String>()
                .trim()
                .to_owned()
        };
        let full = render(20);
        assert_eq!(text(&full, 2), "Review the");
        assert_eq!(text(&full, 3), "latest changes");
        assert!(text(&full, 7).ends_with('…'));
        let small = render(5);
        assert_eq!(text(&small, 3), "latest changes…");
        assert_eq!(text(&small, 4), "");
    }

    #[test]
    fn pulse_sweeps_in_repeats_and_reverses_without_motion_when_disabled() {
        use std::time::Duration;
        let config = Config::builtin().unwrap();
        let animations = config.compositor.animations;
        let lifetime = Duration::from_secs(5);
        let frame = |ms| pulse_frame(Duration::from_millis(ms), lifetime, animations);
        let pulse = &Kind::Message.sprite().frames;
        assert_eq!(frame(270), frame(2500));
        assert_eq!(frame(270), frame(4700));
        assert_ne!(pulse[frame(270)], pulse[frame(3500)]);
        assert_eq!(pulse[frame(1000)], pulse[frame(3500)]);
        assert_eq!(
            pulse_frame(lifetime / 2, lifetime, Default::default()),
            FRAMES - 1
        );
    }

    #[test]
    fn only_visible_messages_affect_the_sprite() {
        let now = Instant::now();
        let latest = Notification {
            app: "Build".into(),
            body: "Done".into(),
            kind: Kind::Success,
            ..Default::default()
        };
        let older = Notification {
            kind: Kind::Alert,
            ..latest.clone()
        };
        let messages = [(&latest, now), (&older, now)];
        let ui = UiPalette::new(&Config::builtin().unwrap().theme).unwrap();
        let full = lines(&messages, 46, 10, &ui);
        assert_eq!(full.kind, Some(Kind::Alert));
        assert_eq!(full.buffer[(PULSE_WIDTH + 2, 1)].fg, Kind::Alert.color());
        assert_eq!(lines(&messages, 46, 4, &ui).kind, Some(Kind::Success));
        assert_eq!(lines(&messages, 16, 10, &ui).kind, None);
    }

    #[test]
    fn groups_only_the_same_source_and_preserves_individual_targets() {
        let mut inbox = Inbox::default();
        for pane in ["pane-1", "pane-2", "pane-1"] {
            let content = Notification {
                app: "Chat".into(),
                pane: Some(pane.into()),
                summary: "Ada".into(),
                body: "Hello".into(),
                ..Default::default()
            };
            inbox.notify(
                Incoming {
                    content,
                    ..Default::default()
                },
                Instant::now(),
            );
        }
        let groups = grouped(&inbox);
        assert_eq!(groups.len(), 2);
        let ui = UiPalette::new(&Config::builtin().unwrap().theme).unwrap();
        let Banner {
            buffer: buf,
            targets,
            ..
        } = lines(&groups[0], 46, 10, &ui);
        assert_eq!(targets, [(3, 3), (5, 1)]);
        assert_eq!(buf.area.height, 5);
        let Banner {
            buffer: buf,
            targets,
            ..
        } = lines(&groups[0], 46, 4, &ui);
        assert_eq!(targets, [(4, 3)]);
        assert_eq!(buf.area.height, 4);
        let ink = ink_ranges(&buf, 10);
        assert!(ink[0].is_empty() && ink[3].is_empty());
        assert!(ink[1].contains(&15));
        assert!(ink[2].contains(&95));
        assert!(!ink[2].contains(&420));
        let size = (
            i32::from(buf.area.width) * 10,
            i32::from(buf.area.height) * 10,
        );
        let targets = targets
            .iter()
            .map(|&(row, id)| (i32::from(row) * 10, id))
            .collect::<Vec<_>>();
        let rects = hit_rects(size, &ink, &targets);
        assert_eq!(rects[0].revision, 3);
        for rect in rects {
            let center = (rect.x + rect.width / 2, rect.y + rect.height / 2);
            assert_eq!(hit_point(&[rect], center.0, center.1), Some(rect.revision));
        }
    }
}
