use super::i18n::{
    HelpItem, Text, action_label, activity_label, attention_label, compact_action_label,
    compact_attention_label, compact_filter_label, evidence_label, filter_label, help_items,
    language_name, process_label, theme_name, tr,
};
use super::model::{
    Action, App, Filter, Focus, HitRegion, HitTarget, Language, ListRow, Observation, Overlay,
    Theme,
};
use crate::managed::desk_state::Density;
use ratatui::Frame;
use ratatui::layout::{Alignment, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Paragraph};
use std::sync::{OnceLock, RwLock};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

static PLUGIN_PALETTE: OnceLock<RwLock<Option<Palette>>> = OnceLock::new();

pub(super) fn set_plugin_palette(theme: Option<&crate::plugin::manifest::ResolvedTheme>) {
    let parsed = theme.and_then(|t| {
        let rgb = |hex: &str| {
            crate::plugin::manifest::parse_hex_rgb(hex).map(|(r, g, b)| Color::Rgb(r, g, b))
        };
        Some(Palette {
            host: false,
            canvas: rgb(&t.canvas)?,
            panel: rgb(&t.panel)?,
            raised: rgb(&t.raised)?,
            text: rgb(&t.text)?,
            muted: rgb(&t.muted)?,
            accent: rgb(&t.accent)?,
            accent_text: rgb(&t.accent_text)?,
            warning: rgb(&t.warning)?,
            danger: rgb(&t.danger)?,
            success: rgb(&t.success)?,
            track: rgb(&t.track)?,
        })
    });
    if let Ok(mut guard) = PLUGIN_PALETTE.get_or_init(|| RwLock::new(None)).write() {
        *guard = parsed;
    }
}

#[derive(Clone, Copy)]
pub(super) struct Palette {
    pub(super) canvas: Color,
    pub(super) panel: Color,
    pub(super) raised: Color,
    pub(super) text: Color,
    pub(super) muted: Color,
    pub(super) accent: Color,
    pub(super) accent_text: Color,
    pub(super) warning: Color,
    pub(super) danger: Color,
    pub(super) success: Color,
    pub(super) track: Color,
    /// The terminal theme: roles follow the host terminal's own colours, so
    /// `muted` and `raised` are drawn by `muted_style` and `raise` instead.
    pub(super) host: bool,
}

impl Palette {
    pub(super) fn for_theme(theme: Theme) -> Self {
        if theme != Theme::Terminal
            && let Some(lock) = PLUGIN_PALETTE.get()
            && let Ok(guard) = lock.read()
            && let Some(custom) = *guard
        {
            return custom;
        }
        match theme {
            Theme::Dark => Self {
                host: false,
                canvas: Color::Rgb(12, 16, 22),
                panel: Color::Rgb(20, 26, 34),
                raised: Color::Rgb(31, 39, 49),
                text: Color::Rgb(230, 235, 241),
                muted: Color::Rgb(155, 168, 182),
                accent: Color::Rgb(91, 181, 194),
                accent_text: Color::Rgb(5, 19, 22),
                warning: Color::Rgb(235, 184, 92),
                danger: Color::Rgb(232, 111, 117),
                success: Color::Rgb(116, 196, 138),
                track: Color::Rgb(48, 58, 69),
            },
            Theme::Light => Self {
                host: false,
                canvas: Color::Rgb(232, 237, 241),
                panel: Color::Rgb(250, 251, 252),
                raised: Color::Rgb(210, 220, 226),
                text: Color::Rgb(25, 34, 41),
                muted: Color::Rgb(84, 100, 111),
                accent: Color::Rgb(0, 112, 127),
                accent_text: Color::Rgb(255, 255, 255),
                warning: Color::Rgb(154, 98, 20),
                danger: Color::Rgb(170, 42, 52),
                success: Color::Rgb(22, 112, 54),
                track: Color::Rgb(185, 198, 204),
            },
            // `raised` and `muted` are fixed greys that a light host can
            // make unreadable. They stay for callers that need a colour.
            Theme::Terminal => Self {
                host: true,
                canvas: Color::Reset,
                panel: Color::Reset,
                raised: Color::DarkGray,
                text: Color::Reset,
                muted: Color::Gray,
                accent: Color::Cyan,
                accent_text: Color::Black,
                warning: Color::Yellow,
                danger: Color::Red,
                success: Color::Green,
                track: Color::DarkGray,
            },
        }
    }

    pub(super) fn tone(self, tone: Tone) -> Color {
        match tone {
            Tone::Normal => self.text,
            Tone::Muted => self.muted,
            Tone::Good => self.success,
            Tone::Warn => self.warning,
            Tone::Bad => self.danger,
        }
    }

    /// Muted text. The terminal theme dims the host's own foreground, which
    /// stays readable on a light and on a dark host.
    pub(super) fn muted_style(self) -> Style {
        if self.host {
            Style::default()
                .fg(Color::Reset)
                .add_modifier(Modifier::DIM)
        } else {
            Style::default().fg(self.muted)
        }
    }

    /// Text in a semantic role.
    pub(super) fn tone_style(self, tone: Tone) -> Style {
        match tone {
            Tone::Muted => self.muted_style(),
            other => Style::default().fg(self.tone(other)),
        }
    }

    /// The background to draw a raised region on, before `raise`.
    pub(super) fn raised_fill(self) -> Color {
        if self.host { Color::Reset } else { self.raised }
    }

    /// Finishes a raised region drawn on `raised_fill`. The terminal theme
    /// has no raised colour of its own. It shows the region in reverse
    /// video, which uses the host's own foreground and background. Dim is
    /// removed there, because terminals differ on dim with reverse video.
    pub(super) fn raise(self, frame: &mut Frame, rect: Rect) {
        if !self.host {
            return;
        }
        let rect = rect.intersection(frame.area());
        let buffer = frame.buffer_mut();
        for y in rect.top()..rect.bottom() {
            for x in rect.left()..rect.right() {
                if let Some(cell) = buffer.cell_mut((x, y)) {
                    cell.set_fg(Color::Reset).set_bg(Color::Reset);
                    cell.modifier.remove(Modifier::DIM);
                    cell.modifier.insert(Modifier::REVERSED);
                }
            }
        }
    }
}

/// Semantic text roles. Color only reinforces a label that is already visible.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Tone {
    Normal,
    Muted,
    Good,
    Warn,
    Bad,
}

/// Identity cells a one-line list row keeps before attention moves to a
/// second line.
const MIN_ID_COLUMN: usize = 12;

/// A labelled control. The key hint is drawn in the accent role so keyboard
/// routes stay visible next to every mouse target.
#[derive(Clone)]
struct Control {
    key: String,
    label: String,
    quiet: bool,
    key_right: bool,
}

impl Control {
    fn new(key: impl Into<String>, label: impl Into<String>) -> Self {
        Self {
            key: key.into(),
            label: label.into(),
            quiet: false,
            key_right: false,
        }
    }

    fn quiet(mut self, quiet: bool) -> Self {
        self.quiet = quiet;
        self
    }

    fn width(&self) -> u16 {
        let key = cell_width(&self.key);
        let label = cell_width(&self.label);
        let gap = usize::from(key > 0 && label > 0);
        (key + gap + label + 2) as u16
    }
}

/// Picks the most descriptive label set whose controls fit on one line.
fn fit_level(levels: &[Vec<Control>], gap: u16, width: u16) -> usize {
    levels
        .iter()
        .position(|controls| row_width(controls, gap) <= width)
        .unwrap_or(levels.len().saturating_sub(1))
}

fn row_width(controls: &[Control], gap: u16) -> u16 {
    controls
        .iter()
        .map(Control::width)
        .sum::<u16>()
        .saturating_add(gap.saturating_mul(controls.len().saturating_sub(1) as u16))
}

/// Cached wrapped lines for the evidence inspector so hovering or scrolling
/// avoids rebuilding and re-wrapping every entry on each frame.
#[derive(PartialEq, Eq)]
struct InspectorCacheKey {
    width: u16,
    height: u16,
    language: Language,
    theme: Theme,
    connected: bool,
    native_available: bool,
    managed: bool,
    rows_version: u64,
    details_version: u64,
    selected_id: Option<String>,
    selected_group: Option<(String, u64)>,
}

pub(crate) struct InspectorCache {
    key: InspectorCacheKey,
    has_scroll: bool,
    lines: Vec<Line<'static>>,
}

/// One logical inspector entry before wrapping to the current width.
#[derive(Clone, Debug, PartialEq)]
enum Entry {
    Location(crate::managed::location::DisplayContext),
    Banner(String),
    Title(String),
    Heading(String),
    Field(&'static str, String, Tone),
    Note(String),
    Placeholder(String),
    Raw(String),
    Gap,
}

impl App {
    pub fn draw(&mut self, frame: &mut Frame) {
        let area = frame.area();
        self.last_area = area;
        self.hits.clear();
        let palette = Palette::for_theme(self.theme);
        frame.render_widget(
            Block::default().style(Style::default().bg(palette.canvas)),
            area,
        );
        if area.width < 28 || area.height < 9 {
            self.draw_tiny(frame, area, palette);
            self.dirty = false;
            return;
        }

        let dense = self.density == Density::Dense || area.height < 18;
        let compact_narrow = (self.compact && area.width < 60) || area.width < 52;
        // Chrome text lines up with the text inside bordered regions.
        let gutter = u16::from(!compact_narrow || area.width >= 36);
        let header_height = if dense {
            1
        } else if compact_narrow || area.height >= 28 {
            3
        } else {
            1
        };
        let filters_height = if dense { 1 } else { 2 };
        let search_height = if dense { 1 } else { 3 };
        let actions_height = if dense {
            1
        } else if compact_narrow {
            self.visible_actions().len().div_ceil(2) as u16
        } else {
            2
        };
        let footer_height = if dense { 1 } else { 2 };
        // The inbox view replaces filters, search, list and actions: they all
        // act on agents, which this view does not select.
        if self.managed && self.inbox.open {
            let body_height = area
                .height
                .saturating_sub(header_height + footer_height)
                .max(1);
            let header = Rect::new(area.x, area.y, area.width, header_height);
            let body = Rect::new(area.x, area.y + header_height, area.width, body_height);
            let footer_y = body.bottom();
            let footer = Rect::new(
                area.x,
                footer_y,
                area.width,
                footer_height.min(area.bottom().saturating_sub(footer_y)),
            );
            self.draw_header(frame, header, palette, dense, gutter);
            self.draw_inbox(frame, body, palette);
            self.draw_footer(frame, footer, palette, gutter);
            self.draw_overlay(frame, area, palette);
            self.dirty = false;
            return;
        }
        let fixed = header_height + filters_height + search_height + actions_height + footer_height;
        let body_height = area.height.saturating_sub(fixed).max(1);
        let mut y = area.y;
        let header = Rect::new(area.x, y, area.width, header_height);
        y += header_height;
        let filters = Rect::new(area.x, y, area.width, filters_height);
        y += filters_height;
        let search = Rect::new(area.x, y, area.width, search_height);
        y += search_height;
        let body = Rect::new(area.x, y, area.width, body_height);
        y += body_height;
        let actions = Rect::new(area.x, y, area.width, actions_height);
        y += actions_height;
        let footer = Rect::new(area.x, y, area.width, footer_height.min(area.bottom() - y));

        self.draw_header(frame, header, palette, dense, gutter);
        self.draw_filters(frame, filters, palette, dense, gutter);
        self.draw_search(frame, search, palette, dense);

        let wide = area.width >= 100 && area.height >= 24;
        if wide {
            let list_width = self
                .divider_width
                .clamp(34, area.width.saturating_sub(34).max(34));
            let list = Rect::new(body.x, body.y, list_width.min(body.width), body.height);
            let divider = Rect::new(list.right(), body.y, 1.min(body.width), body.height);
            let inspector = Rect::new(
                divider.right(),
                body.y,
                body.right().saturating_sub(divider.right()),
                body.height,
            );
            self.draw_list(frame, list, palette, self.density == Density::Comfortable);
            if divider.width > 0 && inspector.width > 0 {
                self.draw_divider(frame, divider, palette);
            }
            self.draw_inspector(frame, inspector, palette);
        } else if self.details_open {
            self.draw_inspector(frame, body, palette);
        } else {
            let two_line = match self.density {
                Density::Auto => self.compact || area.width < 60,
                Density::Dense => false,
                Density::Comfortable => true,
            };
            self.draw_list(frame, body, palette, two_line);
        }

        self.draw_actions(frame, actions, palette, dense, wide, gutter);
        self.draw_footer(frame, footer, palette, gutter);
        self.draw_overlay(frame, area, palette);
        self.dirty = false;
    }

    fn draw_tiny(&mut self, frame: &mut Frame, area: Rect, palette: Palette) {
        let block = Block::default()
            .borders(Borders::ALL)
            .border_style(Style::default().fg(palette.warning))
            .style(Style::default().bg(palette.panel).fg(palette.text));
        frame.render_widget(block, area);
        let inner = inset(area, 1);
        let inner = if inner.width > 2 {
            inset_x(inner, 1)
        } else {
            inner
        };
        if inner.width == 0 || inner.height == 0 {
            return;
        }
        // Bottom-up: Close, current size, minimum size, then the message.
        let mut bottom = inner.bottom();
        let close = Control::new("q", tr(self.language, Text::Close));
        let close_width = close.width().min(inner.width);
        bottom -= 1;
        self.draw_control(
            frame,
            Rect::new(
                inner.right().saturating_sub(close_width),
                bottom,
                close_width,
                1,
            ),
            &close,
            HitTarget::Close,
            palette,
            false,
        );
        let current = format!(
            "{} {} x {}",
            tr(self.language, Text::CurrentSize),
            area.width,
            area.height
        );
        for (text, style) in [
            (tr(self.language, Text::MinimumSize), palette.muted_style()),
            (current.as_str(), Style::default().fg(palette.text)),
        ] {
            if bottom <= inner.y + 1 {
                break;
            }
            bottom -= 1;
            frame.render_widget(
                Paragraph::new(clip(text, inner.width as usize)).style(style),
                Rect::new(inner.x, bottom, inner.width, 1),
            );
        }
        let message = Rect::new(
            inner.x,
            inner.y,
            inner.width,
            bottom.saturating_sub(inner.y),
        );
        if message.height > 0 {
            let lines = wrap_rows(
                tr(self.language, Text::TerminalTooSmall),
                message.width as usize,
                message.height as usize,
            );
            frame.render_widget(
                Paragraph::new(lines.into_iter().map(Line::from).collect::<Vec<_>>()).style(
                    Style::default()
                        .fg(palette.warning)
                        .add_modifier(Modifier::BOLD),
                ),
                message,
            );
        }
    }

    fn connection_label(&self, short: bool, palette: Palette) -> (&'static str, Color) {
        if self.managed && !short {
            return (
                tr(
                    self.language,
                    if self.connected {
                        Text::NativeConnected
                    } else {
                        Text::NativeServerUnavailable
                    },
                ),
                if self.connected {
                    palette.success
                } else {
                    palette.warning
                },
            );
        }
        let key = match (self.connected, self.rows.is_empty(), short) {
            (true, _, false) => Text::Connected,
            (true, _, true) => Text::ShortConnected,
            (false, true, false) => Text::Connecting,
            (false, true, true) => Text::ShortConnecting,
            (false, false, false) => Text::Disconnected,
            (false, false, true) => Text::ShortDisconnected,
        };
        let color = if self.connected {
            palette.success
        } else {
            palette.warning
        };
        (tr(self.language, key), color)
    }

    /// Header controls in focus-index order: Close, Help, Theme, Language.
    fn header_levels(&self) -> Vec<Vec<Control>> {
        let language = language_name(self.language);
        let theme = theme_name(self.language, self.theme);
        let close = tr(self.language, Text::Close);
        let help = tr(self.language, Text::Help);
        vec![
            vec![
                Control::new("q", close),
                Control::new("?", help),
                Control::new("t", theme),
                Control::new("l", language),
            ],
            vec![
                Control::new("q", ""),
                Control::new("?", ""),
                Control::new("t", theme),
                Control::new("l", language),
            ],
            vec![
                Control::new("q", ""),
                Control::new("?", ""),
                Control::new("t", ""),
                Control::new("l", language),
            ],
            vec![
                Control::new("q", ""),
                Control::new("?", ""),
                Control::new("t", ""),
                Control::new("l", ""),
            ],
        ]
    }

    fn draw_header(
        &mut self,
        frame: &mut Frame,
        area: Rect,
        palette: Palette,
        dense: bool,
        gutter: u16,
    ) {
        frame.render_widget(
            Block::default().style(Style::default().bg(palette.panel)),
            area,
        );
        let product = Span::styled(
            tr(self.language, Text::Product),
            Style::default()
                .fg(palette.accent)
                .add_modifier(Modifier::BOLD),
        );
        let levels = self.header_levels();
        self.header_controls = 0;
        if ((self.compact && area.width < 60) || area.width < 52) && !dense {
            // Row 0: identity and connection. Row 1: controls. Row 2 separates
            // the header controls from the filter controls below.
            let bar = inset_x(area, u16::from(area.width >= 36));
            let (status, color) = self.connection_label(true, palette);
            let status_width = cell_width(status).min(bar.width as usize) as u16;
            let title_width = bar.width.saturating_sub(status_width + 1);
            let title = clip_line(
                vec![
                    product,
                    Span::styled(
                        format!(" {}", tr(self.language, Text::Agents)),
                        Style::default().fg(palette.text),
                    ),
                    self.inbox_span(palette),
                    self.columns_span(palette),
                ],
                title_width as usize,
            );
            frame.render_widget(
                Paragraph::new(title),
                Rect::new(bar.x, bar.y, title_width, 1),
            );
            frame.render_widget(
                Paragraph::new(status).style(Style::default().fg(color)),
                Rect::new(
                    bar.right().saturating_sub(status_width),
                    bar.y,
                    status_width,
                    1,
                ),
            );
            let level = fit_level(&levels, 1, bar.width);
            let controls_y = bar.y + 1.min(bar.height.saturating_sub(1));
            let mut x = bar.x;
            // Drawn left to right, so walk the focus order backwards.
            for (focus_index, control) in levels[level].iter().enumerate().rev() {
                let width = control.width();
                if x + width > bar.right() {
                    break;
                }
                let target = header_target(focus_index);
                self.draw_control(
                    frame,
                    Rect::new(x, controls_y, width, 1),
                    control,
                    target,
                    palette,
                    self.focus == Focus::Header && self.header_focus == focus_index,
                );
                self.header_controls += 1;
                x += width + 1;
            }
            return;
        }
        let line = inset_x(
            if area.height >= 3 {
                inset_y(area, 1)
            } else {
                Rect::new(area.x, area.y, area.width, 1)
            },
            gutter,
        );
        let view = if self.compact && self.last_area.width < 100 {
            tr(self.language, Text::Sidebar)
        } else {
            tr(
                self.language,
                if self.managed {
                    Text::ManagedDesk
                } else {
                    Text::Desk
                },
            )
        };
        let (connection, connection_color) = self.connection_label(false, palette);
        let (short, _) = self.connection_label(true, palette);
        let view = Span::styled(format!("  {view}"), Style::default().fg(palette.text));
        let status = |text: String| Span::styled(text, Style::default().fg(connection_color));
        let inbox = self.inbox_span(palette);
        let columns = self.columns_span(palette);
        let titles = [
            vec![
                product.clone(),
                view.clone(),
                inbox.clone(),
                columns.clone(),
                status(format!("  {connection}")),
            ],
            vec![
                product.clone(),
                view,
                inbox.clone(),
                columns.clone(),
                status(format!("  {short}")),
            ],
            vec![product, inbox, columns, status(format!("  {short}"))],
            vec![status(short.to_owned())],
        ];
        // Title and control labels shorten in turns until both fit.
        let (title, level) = [(0, 0), (0, 1), (1, 1), (1, 2), (2, 2), (2, 3), (3, 3)]
            .into_iter()
            .find(|&(title, level)| {
                spans_width(&titles[title]) + 2 + row_width(&levels[level], 1) as usize
                    <= line.width as usize
            })
            .unwrap_or((3, 3));
        let title = titles[title].clone();
        let mut right = line.right();
        for (index, control) in levels[level].iter().enumerate() {
            let needed = control.width();
            if right < line.x + needed {
                break;
            }
            right -= needed;
            let target = header_target(index);
            self.draw_control(
                frame,
                Rect::new(right, line.y, needed, 1),
                control,
                target,
                palette,
                self.focus == Focus::Header && self.header_focus == index,
            );
            self.header_controls += 1;
            right = right.saturating_sub(1);
        }
        let title_room = right.saturating_sub(line.x).saturating_sub(1) as usize;
        let title = if spans_width(&title) > title_room {
            let mut title = clip_line(title, title_room.saturating_sub(1)).spans;
            title.push(Span::styled("…", Style::default().fg(connection_color)));
            Line::from(title)
        } else {
            Line::from(title)
        };
        frame.render_widget(
            Paragraph::new(title),
            Rect::new(line.x, line.y, title_room as u16, 1),
        );
    }

    fn filter_counts(&self) -> [usize; 4] {
        [
            self.rows.len(),
            self.rows
                .iter()
                .filter(|row| row.pending && row.attention_available)
                .count(),
            self.rows
                .iter()
                .filter(|row| matches!(row.activity.as_str(), "working" | "retrying"))
                .count(),
            if self.connected {
                self.rows.iter().filter(|row| row.is_unavailable()).count()
            } else {
                self.rows.len()
            },
        ]
    }

    fn draw_filters(
        &mut self,
        frame: &mut Frame,
        area: Rect,
        palette: Palette,
        dense: bool,
        gutter: u16,
    ) {
        frame.render_widget(
            Block::default().style(Style::default().bg(palette.canvas)),
            area,
        );
        let counts = self.filter_counts();
        let labels: [fn(Language, Filter) -> &'static str; 2] =
            [filter_label, compact_filter_label];
        let levels = labels
            .into_iter()
            .map(|label| {
                Filter::ALL
                    .into_iter()
                    .enumerate()
                    .map(|(index, filter)| {
                        Control::new(
                            "",
                            format!("{} {}", label(self.language, filter), counts[index]),
                        )
                        .quiet(counts[index] == 0)
                    })
                    .collect::<Vec<_>>()
            })
            .chain(std::iter::once(
                counts
                    .iter()
                    .map(|count| Control::new("", count.to_string()).quiet(*count == 0))
                    .collect(),
            ))
            .collect::<Vec<_>>();

        if (self.compact || area.width < 52) && area.height >= 2 && !dense {
            // Two labelled columns across two rows so narrow panes never
            // collapse filter pills to bare unlabeled numbers. Inset by 1 cell
            // when >= 36 cols so edges line up with the Search and Agents frames.
            let grid = inset_x(area, u16::from(area.width >= 36));
            let left_w = grid.width.saturating_sub(1) / 2;
            let right_w = grid.width.saturating_sub(left_w + 1);
            let level = levels
                .iter()
                .position(|controls| controls.iter().all(|control| control.width() <= left_w))
                .unwrap_or(levels.len() - 1);
            for (index, filter) in Filter::ALL.into_iter().enumerate() {
                let column = (index % 2) as u16;
                let row = (index / 2) as u16;
                let (x, w) = if column == 0 {
                    (grid.x, left_w)
                } else {
                    (grid.x + left_w + 1, right_w)
                };
                let rect = Rect::new(x, grid.y + row, w, 1);
                self.draw_control(
                    frame,
                    rect,
                    &levels[level][index],
                    HitTarget::Filter(filter),
                    palette,
                    self.filter == filter,
                );
            }
            return;
        }
        // A one-row header leaves no gap above the filters, so the spare row
        // moves above them.
        let row = if area.height > 1 && self.last_area.height < 28 {
            area.y + 1
        } else {
            area.y
        };
        let line = inset_x(Rect::new(area.x, row, area.width, 1), gutter);
        let level = fit_level(&levels, 1, line.width);
        let mut x = line.x;
        for (index, filter) in Filter::ALL.into_iter().enumerate() {
            let control = &levels[level][index];
            let width = control.width();
            if x + width > line.right() {
                break;
            }
            self.draw_control(
                frame,
                Rect::new(x, line.y, width, 1),
                control,
                HitTarget::Filter(filter),
                palette,
                self.filter == filter,
            );
            x = x.saturating_add(width + 1);
        }
    }

    fn draw_search(&mut self, frame: &mut Frame, area: Rect, palette: Palette, dense: bool) {
        let focused = self.focus == Focus::Search;
        let block = if dense {
            Block::default().style(Style::default().bg(palette.panel))
        } else {
            Block::default()
                .borders(Borders::ALL)
                .border_style(Style::default().fg(if focused {
                    palette.accent
                } else {
                    palette.track
                }))
                .style(Style::default().bg(palette.panel))
        };
        let inner = if dense { area } else { inset(area, 1) };
        frame.render_widget(block, area);
        if inner.width == 0 || inner.height == 0 {
            return;
        }
        let clear =
            (!self.search.is_empty()).then(|| Control::new("", tr(self.language, Text::Clear)));
        let clear_width = clear
            .as_ref()
            .map_or(0, |control| control.width().min(inner.width));
        let field_width = inner.width.saturating_sub(clear_width);
        let field = Rect::new(inner.x, inner.y, field_width, 1);
        let cursor_x = if self.search.is_empty() {
            self.search_view_start = 0;
            let placeholder = vec![
                Span::styled(
                    "/ ",
                    if focused {
                        palette.muted_style()
                    } else {
                        Style::default().fg(palette.accent)
                    }
                    .add_modifier(Modifier::BOLD),
                ),
                Span::styled(tr(self.language, Text::Search), palette.muted_style()),
            ];
            frame.render_widget(
                Paragraph::new(clip_line(placeholder, field.width as usize)),
                field,
            );
            0
        } else {
            let (shown, cursor_x, start) = search_window(
                &self.search,
                self.search_cursor,
                field_width.saturating_sub(1) as usize,
            );
            self.search_view_start = start;
            frame.render_widget(
                Paragraph::new(clip(&shown, field.width as usize))
                    .style(Style::default().fg(palette.text)),
                field,
            );
            cursor_x
        };
        self.push_hit(field, HitTarget::Search, 1);
        if let Some(control) = clear
            && clear_width > 0
        {
            let rect = Rect::new(field.right(), inner.y, clear_width, 1);
            self.draw_control(
                frame,
                rect,
                &control,
                HitTarget::ClearSearch,
                palette,
                false,
            );
        }
        // A window above the desk places the cursor in its own field.
        if focused && self.overlay.is_none() && !self.modal_open && field.width > 0 {
            let x = field
                .x
                .saturating_add(cursor_x.min(field.width.saturating_sub(1) as usize) as u16);
            frame.set_cursor_position((x, field.y));
        }
    }

    fn region_block(&self, title: Text, focused: bool, palette: Palette) -> Block<'static> {
        Block::default()
            .borders(Borders::ALL)
            .title(format!(" {} ", tr(self.language, title)))
            .title_style(if focused {
                Style::default()
                    .fg(palette.accent)
                    .add_modifier(Modifier::BOLD)
            } else {
                palette.muted_style()
            })
            .border_style(Style::default().fg(if focused {
                palette.accent
            } else {
                palette.track
            }))
            .style(Style::default().bg(palette.panel))
    }

    /// Activity column: a disconnected observer or unavailable source never
    /// shows a current activity claim. `brief` asks for the short label of
    /// an agent that waits for input, for a row with little room.
    fn row_state(&self, row: &Observation, brief: bool) -> (&'static str, Tone) {
        if !self.connected {
            (tr(self.language, Text::LastKnown), Tone::Bad)
        } else if row.is_unavailable() {
            (tr(self.language, Text::StateUnavailable), Tone::Bad)
        } else {
            let tone = match row.activity.as_str() {
                "working" => Tone::Good,
                "retrying" | "blocked" => Tone::Warn,
                _ => Tone::Muted,
            };
            if brief && row.activity == "blocked" {
                (tr(self.language, Text::Waiting), tone)
            } else {
                (activity_label(self.language, &row.activity), tone)
            }
        }
    }

    /// Attention column: named kind, count and seen state, each in words.
    fn row_attention(&self, row: &Observation, verbose: bool) -> Vec<(String, Tone, bool)> {
        let kind = compact_attention_label(self.language, &row.attention_kind);
        if !row.pending {
            return vec![(kind.to_owned(), Tone::Muted, false)];
        }
        let current = self.connected && row.attention_available;
        let (kind_tone, seen_tone, bold) = match (current, row.acknowledged) {
            (false, _) => (Tone::Muted, Tone::Muted, false),
            (true, false) => (Tone::Warn, Tone::Warn, true),
            (true, true) => (Tone::Normal, Tone::Muted, false),
        };
        vec![
            (
                if verbose {
                    format!(
                        "{kind} {} {}",
                        row.attention_total(),
                        tr(self.language, Text::Pending)
                    )
                } else {
                    format!("{kind} {}", row.attention_total())
                },
                kind_tone,
                false,
            ),
            (
                format!(
                    "{}{}",
                    if verbose { "  " } else { " " },
                    tr(
                        self.language,
                        if row.acknowledged {
                            Text::Seen
                        } else {
                            Text::Unseen
                        }
                    )
                ),
                seen_tone,
                bold,
            ),
        ]
    }

    /// Exact rendered cell width of `row_attention(row, verbose)` without allocating.
    fn row_attention_width(&self, row: &Observation, verbose: bool) -> usize {
        let kind = compact_attention_label(self.language, &row.attention_kind);
        if !row.pending {
            return cell_width(kind);
        }
        let mut width = cell_width(kind) + 1 + decimal_digits(row.attention_total());
        if verbose {
            width += 1 + cell_width(tr(self.language, Text::Pending));
        }
        let seen = tr(
            self.language,
            if row.acknowledged {
                Text::Seen
            } else {
                Text::Unseen
            },
        );
        width + if verbose { 2 } else { 1 } + cell_width(seen)
    }

    fn draw_list(&mut self, frame: &mut Frame, area: Rect, palette: Palette, two_line: bool) {
        if area.width == 0 || area.height == 0 {
            return;
        }
        let block = self.region_block(Text::Agents, self.focus == Focus::List, palette);
        let inner = inset(area, 1);
        frame.render_widget(block, area);
        if inner.width == 0 || inner.height == 0 {
            self.list_page = 1;
            return;
        }
        let visual_rows = self.visual_rows();
        let passive_scroll = (!visual_rows.is_empty())
            .then_some(self.pending_scroll_restore)
            .flatten();
        if let Some(scroll) = passive_scroll {
            self.list_scroll = scroll.min(visual_rows.len().saturating_sub(1));
            self.selection_needs_reveal = false;
        }
        let indices = visual_rows
            .iter()
            .filter_map(|row| match row {
                ListRow::Agent(index) => Some(*index),
                ListRow::Group(_) => None,
            })
            .collect::<Vec<_>>();
        // Columns are sized from every filtered row, not just the visible
        // page, so they stay put while the list scrolls.
        let state_column = |brief: bool| {
            indices
                .iter()
                .map(|&idx| cell_width(self.row_state(&self.rows[idx], brief).0))
                .max()
                .unwrap_or(0)
        };
        let id_width = indices
            .iter()
            .map(|&idx| cell_width(&self.rows[idx].id))
            .max()
            .unwrap_or(0);
        let attention_width = |verbose: bool| {
            indices
                .iter()
                .map(|&idx| self.row_attention_width(&self.rows[idx], verbose))
                .max()
                .unwrap_or(0)
        };
        let (short_attention, long_attention) = (attention_width(false), attention_width(true));
        // One line keeps the whole attention column and at least a short
        // identity prefix; otherwise attention moves to a second line.
        let one_line_scroll = visual_rows.len() > inner.height as usize;
        let one_line_width = inner.width.saturating_sub(u16::from(one_line_scroll)) as usize;
        let fits = |state_width: usize| {
            2 + id_width.min(MIN_ID_COLUMN) + 2 + state_width + 2 + short_attention
                <= one_line_width
        };
        // The long label of an agent that waits for input is kept only
        // where a one-line row has room for it beside the identity.
        let comfortable_rows = self.density == Density::Comfortable && inner.height >= 2;
        let brief = two_line || !fits(state_column(false));
        let state_width = state_column(brief);
        let two_line = two_line || !fits(state_width);
        let row_heights: Vec<u16> = visual_rows
            .iter()
            .map(|row| match row {
                ListRow::Agent(_) if comfortable_rows => 2,
                ListRow::Agent(idx) if two_line && self.rows[*idx].pending => 2,
                _ => 1,
            })
            .collect();
        let total_visual_rows: usize = row_heights.iter().map(|&h| h as usize).sum();
        let has_scroll = total_visual_rows > inner.height as usize;
        if !has_scroll {
            self.list_scroll = 0;
        }
        let previous_page = self.list_page;
        let visible_from = |start: usize| -> usize {
            let mut used = 0u16;
            let mut count = 0usize;
            for &h in row_heights.iter().skip(start) {
                if used + h > inner.height {
                    break;
                }
                used += h;
                count += 1;
            }
            count.max(1)
        };
        self.list_page = visible_from(self.list_scroll.min(visual_rows.len().saturating_sub(1)));
        if passive_scroll.is_some() {
            self.clamp_selection_and_scroll();
            self.pending_scroll_restore = None;
        } else if self.list_page == previous_page || (self.groups.is_some() && previous_page > 0) {
            self.clamp_selection_and_scroll();
        } else {
            self.reveal_selection();
        }
        if self.selection_needs_reveal {
            if let Some(selected) = visual_rows.iter().position(|row| match row {
                ListRow::Group(index) => {
                    self.selected_group.as_deref()
                        == Some(self.groups.as_ref().unwrap()[*index].key.as_str())
                }
                ListRow::Agent(index) => {
                    self.selected_id.as_deref() == Some(self.rows[*index].id.as_str())
                }
            }) {
                self.list_scroll = self.list_scroll.min(selected);
                let mut height: usize = row_heights[self.list_scroll..=selected]
                    .iter()
                    .map(|height| *height as usize)
                    .sum();
                while height > inner.height as usize && self.list_scroll < selected {
                    height -= row_heights[self.list_scroll] as usize;
                    self.list_scroll += 1;
                }
            }
            self.selection_needs_reveal = false;
        }
        self.list_page = visible_from(self.list_scroll.min(visual_rows.len().saturating_sub(1)));
        if visual_rows.is_empty() {
            let (message, hint) = self.empty_list_text();
            let width = inner.width.saturating_sub(2) as usize;
            let height = inner.height as usize;
            let mut lines = wrap_rows(message, width, height);
            let hint = if hint.is_empty() {
                Vec::new()
            } else {
                wrap(hint, width)
            };
            // The hint is dropped before the message is cut.
            if lines.len() + hint.len() <= height {
                lines.extend(hint);
            }
            let top = (height / 3).min(height - lines.len()) as u16;
            frame.render_widget(
                Paragraph::new(lines.into_iter().map(Line::from).collect::<Vec<_>>())
                    .style(palette.muted_style())
                    .alignment(Alignment::Center),
                inset_x(
                    Rect::new(inner.x, inner.y + top, inner.width, inner.height - top),
                    1,
                ),
            );
            return;
        }
        let right_pad = if has_scroll {
            1
        } else {
            u16::from(!two_line && inner.width >= 40)
        };
        let content_width = inner.width.saturating_sub(right_pad) as usize;
        // Keep "pending" only while every row's attention fits beside the
        // identity; the kind, count and seen state always stay.
        let verbose = if two_line {
            long_attention + 2 <= content_width
        } else {
            2 + id_width + 2 + state_width + 2 + long_attention <= content_width
        };
        let attention_width = if verbose {
            long_attention
        } else {
            short_attention
        };
        let mut cursor_y = inner.y;
        for (visual_row, &wanted_h) in visual_rows
            .iter()
            .zip(row_heights.iter())
            .skip(self.list_scroll)
            .take(self.list_page)
        {
            let height = wanted_h.min(inner.bottom().saturating_sub(cursor_y));
            if height == 0 {
                break;
            }
            let rect = Rect::new(inner.x, cursor_y, content_width as u16, height);
            cursor_y += height;
            if let ListRow::Group(group_index) = visual_row {
                let group = self.groups.as_ref().unwrap()[*group_index].clone();
                let selected = self.selected_group.as_deref() == Some(group.key.as_str());
                let target = HitTarget::Group {
                    key: group.key.clone(),
                    revision: group.revision,
                };
                let hovered = self.hover.as_ref() == Some(&target);
                let matching = group
                    .agent_ids
                    .iter()
                    .filter(|id| self.is_filtered_id(id))
                    .count();
                frame.render_widget(
                    Block::default().style(Style::default().bg(if selected {
                        palette.raised_fill()
                    } else {
                        palette.panel
                    })),
                    rect,
                );
                let marker = if selected || hovered { "›" } else { " " };
                let disclosure = if self.group_is_collapsed(&group) {
                    "▸"
                } else {
                    "▾"
                };
                let pin = if group.pinned { " ★" } else { "" };
                let status = if group.unresolved {
                    " ?"
                } else if group.orphan {
                    " ×"
                } else {
                    ""
                };
                let count = format!(" {matching}");
                let reserved = cell_width(marker)
                    + 1
                    + cell_width(disclosure)
                    + 1
                    + cell_width(pin)
                    + cell_width(status)
                    + cell_width(&count);
                let label = ellipsize(&group.label, content_width.saturating_sub(reserved));
                let line = vec![
                    Span::styled(
                        format!("{marker} {disclosure} "),
                        Style::default().fg(palette.accent),
                    ),
                    Span::styled(
                        label,
                        Style::default()
                            .fg(palette.text)
                            .add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(pin, Style::default().fg(palette.warning)),
                    Span::styled(status, palette.muted_style()),
                    Span::styled(count, palette.muted_style()),
                ];
                frame.render_widget(
                    Paragraph::new(clip_line(line, content_width)),
                    Rect::new(rect.x, rect.y, rect.width, 1),
                );
                if selected {
                    palette.raise(frame, rect);
                }
                self.push_hit(rect, target, 1);
                continue;
            }
            let ListRow::Agent(row_idx) = visual_row else {
                unreachable!()
            };
            let observation = &self.rows[*row_idx];
            let selected = self.selected_id.as_deref() == Some(observation.id.as_str());
            let target = HitTarget::Row {
                id: observation.id.clone(),
                revision: observation.attention_revision.clone(),
            };
            let hovered = self.hover.as_ref() == Some(&target);
            frame.render_widget(
                Block::default().style(Style::default().bg(if selected {
                    palette.raised_fill()
                } else {
                    palette.panel
                })),
                rect,
            );
            let marker = Span::styled(
                if selected || hovered { "› " } else { "  " },
                if selected {
                    Style::default().fg(palette.accent)
                } else {
                    palette.muted_style()
                }
                .add_modifier(Modifier::BOLD),
            );
            let id_style = Style::default().fg(palette.text).add_modifier(
                if selected || (two_line && observation.pending) {
                    Modifier::BOLD
                } else {
                    Modifier::empty()
                },
            );
            let (state, state_tone) = self.row_state(observation, brief);
            let state_style = palette.tone_style(state_tone);
            let attention = self
                .row_attention(observation, verbose)
                .into_iter()
                .map(|(text, tone, bold)| {
                    Span::styled(
                        text,
                        palette.tone_style(tone).add_modifier(if bold {
                            Modifier::BOLD
                        } else {
                            Modifier::empty()
                        }),
                    )
                })
                .collect::<Vec<_>>();
            if two_line {
                // Identity left, state right; attention on its own line.
                let room = content_width.saturating_sub(2 + 2 + cell_width(state) + 1);
                let id = ellipsize(&observation.id, room);
                let pad_len =
                    content_width.saturating_sub(2 + cell_width(&id) + cell_width(state) + 1);
                let first = vec![
                    marker,
                    Span::styled(id, id_style),
                    Span::raw(" ".repeat(pad_len)),
                    Span::styled(state, state_style),
                ];
                frame.render_widget(
                    Paragraph::new(clip_line(first, content_width)),
                    Rect::new(rect.x, rect.y, rect.width, 1),
                );
                if height > 1 {
                    // Indent line 2 to align under the agent name, and right-align the
                    // Seen/Unseen token to match the line-1 status column when space allows.
                    let indent = if spans_width(&attention) + 2 <= content_width {
                        "  "
                    } else {
                        ""
                    };
                    let second = if attention.len() == 2 {
                        let left = attention[0].clone();
                        let right_text = attention[1].content.trim_start().to_owned();
                        let right = Span::styled(right_text, attention[1].style);
                        let used = cell_width(indent)
                            + cell_width(left.content.as_ref())
                            + cell_width(right.content.as_ref())
                            + 1;
                        if used < content_width {
                            let gap = content_width.saturating_sub(used);
                            vec![Span::raw(indent), left, Span::raw(" ".repeat(gap)), right]
                        } else {
                            let mut fallback = vec![Span::raw(indent)];
                            fallback.extend(attention);
                            fallback
                        }
                    } else {
                        let mut fallback = vec![Span::raw(indent)];
                        fallback.extend(attention);
                        fallback
                    };
                    frame.render_widget(
                        Paragraph::new(clip_line(second, content_width)),
                        Rect::new(rect.x, rect.y + 1, rect.width, 1),
                    );
                }
            } else {
                // Marker, identity, activity and attention in aligned columns.
                let room = content_width.saturating_sub(2 + 2 + state_width + 2);
                let id_column = id_width.min(room.saturating_sub(attention_width));
                let line = vec![
                    marker,
                    Span::styled(
                        pad(&ellipsize(&observation.id, id_column), id_column),
                        id_style,
                    ),
                    Span::raw("  "),
                    Span::styled(pad(state, state_width), state_style),
                    Span::raw("  "),
                ]
                .into_iter()
                .chain(attention)
                .collect();
                frame.render_widget(
                    Paragraph::new(clip_line(line, content_width)),
                    Rect::new(rect.x, rect.y, rect.width, 1),
                );
            }
            if selected {
                palette.raise(frame, rect);
            }
            self.push_hit(rect, target, 1);
        }
        if has_scroll {
            self.draw_scrollbar(
                frame,
                Rect::new(inner.right() - 1, inner.y, 1, inner.height),
                self.list_scroll,
                self.list_page,
                visual_rows.len(),
                HitTarget::ListTrack,
                HitTarget::ListThumb,
                palette,
                2,
            );
        }
    }

    /// Explains why the list is empty without implying a completed state.
    fn empty_list_text(&self) -> (&'static str, &'static str) {
        if self.rows.is_empty() {
            if self.connected {
                if self.managed {
                    (
                        tr(self.language, Text::NoManagedAgents),
                        tr(self.language, Text::NoManagedAgentsHint),
                    )
                } else {
                    (
                        tr(self.language, Text::NoAgentsObserved),
                        tr(self.language, Text::NoAgentsHint),
                    )
                }
            } else {
                (
                    tr(
                        self.language,
                        if self.managed {
                            Text::ConnectingNative
                        } else {
                            Text::Connecting
                        },
                    ),
                    "",
                )
            }
        } else if !self.search.is_empty() {
            (
                tr(self.language, Text::NoRows),
                tr(self.language, Text::NoRowsHint),
            )
        } else if self.filter == Filter::Attention
            && self.connected
            && !self.rows.iter().any(Observation::is_unavailable)
        {
            (
                tr(self.language, Text::NoPending),
                tr(self.language, Text::ChooseAllHint),
            )
        } else {
            (
                tr(self.language, Text::NoRows),
                tr(self.language, Text::ChooseAllHint),
            )
        }
    }

    fn draw_divider(&mut self, frame: &mut Frame, divider: Rect, palette: Palette) {
        let dragging = matches!(self.drag, Some(super::model::Drag::Divider { .. }));
        let hovered = self.hover == Some(HitTarget::Divider);
        frame.render_widget(
            Block::default().style(Style::default().bg(if dragging {
                palette.accent
            } else {
                palette.panel
            })),
            divider,
        );
        if hovered && !dragging {
            let grip = divider.height.min(3);
            let top = divider.y + divider.height.saturating_sub(grip) / 2;
            frame.render_widget(
                Paragraph::new(vec![Line::from("┃"); grip as usize]).style(
                    Style::default()
                        .fg(palette.accent)
                        .add_modifier(Modifier::BOLD),
                ),
                Rect::new(divider.x, top, 1, grip),
            );
        }
        self.push_hit(divider, HitTarget::Divider, 1);
    }

    fn draw_inspector(&mut self, frame: &mut Frame, area: Rect, palette: Palette) {
        if area.width == 0 || area.height == 0 {
            return;
        }
        let block = self.region_block(Text::Inspector, self.focus == Focus::Inspector, palette);
        let inner = inset(area, 1);
        frame.render_widget(block, area);
        if inner.width == 0 || inner.height == 0 {
            self.inspector_page = 1;
            return;
        }
        let page = inner.height.max(1) as usize;
        let padded = |scroll: bool| inset_x(inner, 1).width.saturating_sub(u16::from(scroll));
        let key = InspectorCacheKey {
            width: inner.width,
            height: inner.height,
            language: self.language,
            theme: self.theme,
            connected: self.connected,
            native_available: self.native_available,
            managed: self.managed,
            rows_version: self.rows_version,
            details_version: self.details_version,
            selected_id: self.selected_id.clone(),
            selected_group: self
                .selected_group()
                .map(|group| (group.key.clone(), group.revision)),
        };
        let cache_hit = self
            .inspector_cache
            .as_ref()
            .is_some_and(|cached| cached.key == key);
        if !cache_hit {
            let entries = self.inspector_entries();
            // Wrapping depends on whether a scrollbar takes a column.
            let mut lines =
                Self::format_inspector_entries(&entries, padded(false) as usize, palette);
            let has_scroll = lines.len() > page;
            if has_scroll {
                lines = Self::format_inspector_entries(&entries, padded(true) as usize, palette);
            }
            self.inspector_cache = Some(InspectorCache {
                key,
                has_scroll,
                lines,
            });
        }
        let (line_count, has_scroll) = {
            let cached = self.inspector_cache.as_ref().expect("populated cache");
            (cached.lines.len(), cached.has_scroll)
        };
        self.inspector_lines = line_count;
        self.inspector_page = page;
        self.clamp_selection_and_scroll();
        let content = Rect::new(
            inner.x + 1.min(inner.width),
            inner.y,
            padded(has_scroll),
            inner.height,
        );
        let visible = {
            let cached = self.inspector_cache.as_ref().expect("populated cache");
            cached
                .lines
                .iter()
                .skip(self.inspector_scroll)
                .take(self.inspector_page)
                .cloned()
                .collect::<Vec<_>>()
        };
        frame.render_widget(Paragraph::new(visible), content);
        self.push_hit(inner, HitTarget::InspectorBody, 1);
        if has_scroll {
            self.draw_scrollbar(
                frame,
                Rect::new(inner.right() - 1, inner.y, 1, inner.height),
                self.inspector_scroll,
                self.inspector_page,
                self.inspector_lines,
                HitTarget::InspectorTrack,
                HitTarget::InspectorThumb,
                palette,
                2,
            );
        }
    }

    fn freshness(&self, value: &str) -> (String, Tone) {
        if !self.connected {
            return (tr(self.language, Text::LastKnown).to_owned(), Tone::Warn);
        }
        let tone = match value {
            "fresh" => Tone::Good,
            "syncing" | "connecting" => Tone::Warn,
            _ => Tone::Bad,
        };
        (evidence_label(self.language, value).to_owned(), tone)
    }

    fn inspector_entries(&self) -> Vec<Entry> {
        let language = self.language;
        if let Some(group) = self.selected_group() {
            let mut status = Vec::new();
            if group.pinned {
                status.push(tr(language, Text::GroupPinned));
            }
            if self.group_is_collapsed(group) {
                status.push(tr(language, Text::GroupCollapsed));
            }
            if group.unresolved {
                status.push(tr(language, Text::GroupUnresolved));
            } else if group.orphan {
                status.push(tr(language, Text::GroupOrphan));
            }
            let matching = group
                .agent_ids
                .iter()
                .filter(|id| self.is_filtered_id(id))
                .count();
            let mut entries = vec![
                Entry::Title(group.label.clone()),
                Entry::Field(
                    tr(language, Text::GroupAgents),
                    matching.to_string(),
                    Tone::Normal,
                ),
                Entry::Field(
                    tr(language, Text::GroupStatus),
                    if status.is_empty() {
                        "--".to_owned()
                    } else {
                        status.join(", ")
                    },
                    if group.unresolved || group.orphan {
                        Tone::Warn
                    } else {
                        Tone::Normal
                    },
                ),
            ];
            if !group.detail.is_empty() {
                entries.push(Entry::Gap);
                entries.push(Entry::Raw(group.detail.clone()));
            }
            return entries;
        }
        let Some(row) = self.selected() else {
            return vec![Entry::Placeholder(
                tr(language, Text::NoSelection).to_owned(),
            )];
        };
        let mut entries = Vec::new();
        if !self.connected {
            entries.push(Entry::Banner(tr(language, Text::StaleEvidence).to_owned()));
            entries.push(Entry::Gap);
        }
        entries.push(Entry::Title(row.id.clone()));
        if let Some(location) = self.locations.get(&row.id) {
            entries.push(Entry::Location(location.clone()));
        }
        let activity_tone = if !self.connected || row.is_unavailable() {
            Tone::Muted
        } else {
            match row.activity.as_str() {
                "working" => Tone::Good,
                "retrying" | "blocked" => Tone::Warn,
                "idle" => Tone::Normal,
                _ => Tone::Muted,
            }
        };
        entries.push(Entry::Field(
            tr(language, Text::Activity),
            activity_label(language, &row.activity).to_owned(),
            activity_tone,
        ));
        if let Some(last) = &row.last_activity {
            entries.push(Entry::Field(
                tr(language, Text::LastActivity),
                activity_label(language, last).to_owned(),
                Tone::Normal,
            ));
        }
        let kind = attention_label(language, &row.attention_kind);
        entries.push(if row.pending {
            let tone = if !self.connected || row.acknowledged {
                Tone::Normal
            } else {
                Tone::Warn
            };
            Entry::Field(
                tr(language, Text::Attention),
                format!(
                    "{kind} / {}",
                    tr(
                        language,
                        if row.acknowledged {
                            Text::Seen
                        } else {
                            Text::Unseen
                        }
                    )
                ),
                tone,
            )
        } else {
            Entry::Field(tr(language, Text::Attention), kind.to_owned(), Tone::Muted)
        });
        entries.push(Entry::Field(
            tr(language, Text::Approval),
            row.permission_count.to_string(),
            Tone::Normal,
        ));
        entries.push(Entry::Field(
            tr(language, Text::Question),
            row.question_count.to_string(),
            Tone::Normal,
        ));
        if row.pending_count > 0 {
            entries.push(Entry::Field(
                tr(language, Text::NeedsInput),
                row.pending_count.to_string(),
                Tone::Warn,
            ));
        }

        entries.push(Entry::Gap);
        entries.push(Entry::Heading(tr(language, Text::NativeSection).to_owned()));
        entries.push(Entry::Field(
            tr(language, Text::Source),
            row.source_id.clone(),
            Tone::Normal,
        ));
        let session_display = if row.session_id == "unverified" && language == Language::Korean {
            "미확인".to_owned()
        } else {
            row.session_id.clone()
        };
        entries.push(Entry::Field(
            tr(language, Text::Session),
            session_display,
            if row.session_id == "unverified" {
                Tone::Muted
            } else {
                Tone::Normal
            },
        ));
        entries.push(Entry::Field(
            tr(language, Text::Pane),
            row.pane_id.clone().unwrap_or_else(|| "--".to_owned()),
            Tone::Normal,
        ));
        let (native, native_tone) = self.freshness(&row.native_freshness);
        entries.push(Entry::Field(
            tr(language, Text::Freshness),
            native,
            native_tone,
        ));
        // The managed desk stamps a row when its projection changes, not
        // when it was last read, so it has no observation time to show.
        if !self.managed {
            entries.push(Entry::Field(
                tr(language, Text::Observed),
                utc_timestamp(row.observed_at_ms),
                Tone::Normal,
            ));
        }
        let (binding, binding_tone) = match row.binding.as_str() {
            "explicit_unverified" => (Text::ConfiguredUnverified, Tone::Warn),
            "invalidated" => (Text::BindingInvalidated, Tone::Bad),
            "managed_reported" => (Text::BindingReported, Tone::Normal),
            "managed_reported_origin" => (Text::BindingReportedOrigin, Tone::Normal),
            "managed_requested" => (Text::BindingRequested, Tone::Warn),
            "managed_conflict" => (Text::BindingConflict, Tone::Bad),
            "managed_none" => (Text::BindingNone, Tone::Muted),
            _ => (Text::StateUnavailable, Tone::Bad),
        };
        entries.push(Entry::Field(
            tr(language, Text::Binding),
            tr(language, binding).to_owned(),
            binding_tone,
        ));
        entries.push(Entry::Field(
            tr(language, Text::FrontendVerified),
            tr(
                language,
                if row.frontend_verified {
                    Text::Verified
                } else {
                    Text::NotVerified
                },
            )
            .to_owned(),
            Tone::Normal,
        ));

        entries.push(Entry::Gap);
        entries.push(Entry::Heading(tr(language, Text::CoreSection).to_owned()));
        let process = process_label(language, &row.core_process);
        entries.push(if self.connected {
            Entry::Field(
                tr(language, Text::Process),
                process.to_owned(),
                match row.core_process.as_str() {
                    "running" => Tone::Good,
                    "exited" | "removed" => Tone::Bad,
                    _ => Tone::Muted,
                },
            )
        } else {
            Entry::Field(
                tr(language, Text::Process),
                format!("{process} ({})", tr(language, Text::LastKnown)),
                Tone::Warn,
            )
        });
        let (core, core_tone) = self.freshness(&row.core_freshness);
        entries.push(Entry::Field(tr(language, Text::Freshness), core, core_tone));
        entries.push(Entry::Field(
            tr(language, Text::PtyGeneration),
            row.pty_generation
                .clone()
                .unwrap_or_else(|| "--".to_owned()),
            Tone::Normal,
        ));
        let note = if !self.connected {
            Some(Text::NavigationUnavailable)
        } else if !self.native_available {
            Some(Text::NativeUnavailable)
        } else if !self.action_enabled(Action::GoToPane) {
            Some(Text::NavigationUnavailable)
        } else {
            None
        };
        if let Some(note) = note {
            entries.push(Entry::Gap);
            entries.push(Entry::Note(tr(language, note).to_owned()));
        }
        if let Some(details) = self.details.get(&row.id) {
            entries.push(Entry::Gap);
            entries.push(Entry::Heading(
                tr(language, Text::RawDetails).to_uppercase(),
            ));
            let mut raw = Vec::new();
            flatten_details(details, "", 0, &mut raw);
            entries.extend(raw.into_iter().map(Entry::Raw));
        }
        entries
    }

    /// Wraps inspector entries to `width`. Values wrap under their own
    /// column, so a narrow panel never drops the end of an evidence label.
    fn format_inspector_entries(
        entries: &[Entry],
        width: usize,
        palette: Palette,
    ) -> Vec<Line<'static>> {
        let label_width = entries
            .iter()
            .filter_map(|entry| match entry {
                Entry::Field(label, _, _) => Some(cell_width(label)),
                _ => None,
            })
            .max()
            .unwrap_or(0)
            + 2;
        // Stack labels above values when two columns would squeeze values.
        let stacked = width < label_width + 20;
        let muted = palette.muted_style();
        let mut lines = Vec::new();
        for entry in entries {
            match entry {
                Entry::Gap => lines.push(Line::default()),
                Entry::Banner(text) => lines.extend(wrap(text, width).into_iter().map(|line| {
                    Line::styled(
                        line,
                        Style::default()
                            .fg(palette.warning)
                            .add_modifier(Modifier::BOLD),
                    )
                })),
                Entry::Location(location) => {
                    lines.push(Line::styled(location.render(width), muted))
                }
                Entry::Title(text) => lines.extend(wrap(text, width).into_iter().map(|line| {
                    Line::styled(
                        line,
                        Style::default()
                            .fg(palette.text)
                            .add_modifier(Modifier::BOLD),
                    )
                })),
                Entry::Heading(text) => {
                    let wrapped = wrap(text, width);
                    let last_idx = wrapped.len().saturating_sub(1);
                    let heading_style = muted.add_modifier(Modifier::BOLD);
                    let rule_style = Style::default().fg(palette.track);
                    for (index, line) in wrapped.into_iter().enumerate() {
                        if index == last_idx {
                            let used = cell_width(&line);
                            let rule_len = width.saturating_sub(used + 1);
                            if rule_len >= 3 {
                                lines.push(Line::from(vec![
                                    Span::styled(line, heading_style),
                                    Span::raw(" "),
                                    Span::styled("─".repeat(rule_len), rule_style),
                                ]));
                                continue;
                            }
                        }
                        lines.push(Line::styled(line, heading_style));
                    }
                }
                Entry::Note(text) => lines.extend(
                    wrap(text, width)
                        .into_iter()
                        .map(|line| Line::styled(line, Style::default().fg(palette.warning))),
                ),
                Entry::Placeholder(text) => lines.extend(
                    wrap(text, width)
                        .into_iter()
                        .map(|line| Line::styled(line, muted)),
                ),
                Entry::Raw(text) => lines.extend(
                    wrap(text, width)
                        .into_iter()
                        .map(|line| Line::styled(line, Style::default().fg(palette.text))),
                ),
                Entry::Field(label, value, tone) => {
                    let value_style = palette.tone_style(*tone);
                    if stacked {
                        lines.push(Line::styled(clip(label, width), muted));
                        lines.extend(wrap(value, width.saturating_sub(2)).into_iter().map(
                            |line| {
                                Line::from(vec![Span::raw("  "), Span::styled(line, value_style)])
                            },
                        ));
                    } else {
                        let values = wrap(value, width.saturating_sub(label_width));
                        for (index, line) in values.into_iter().enumerate() {
                            let lead = if index == 0 {
                                Span::styled(pad(label, label_width), muted)
                            } else {
                                Span::raw(" ".repeat(label_width))
                            };
                            lines.push(Line::from(vec![lead, Span::styled(line, value_style)]));
                        }
                    }
                }
            }
        }
        lines
    }

    fn action_levels(&self, actions: &[Action], expanded: bool) -> Vec<Vec<Control>> {
        let waiting = self.ack_in_flight.is_some();
        let control = |action: Action, compact: bool, key_only: bool| {
            let is_waiting = action == Action::MarkSeen && waiting;
            let is_expanded = expanded && action == Action::Expand;
            let label = if key_only {
                ""
            } else if compact {
                compact_action_label(self.language, action, is_waiting, is_expanded)
            } else {
                action_label(self.language, action, is_waiting, is_expanded)
            };
            Control::new(action_shortcut(action), label)
        };
        [(false, false), (true, false), (false, true)]
            .into_iter()
            .map(|(compact, key_only)| {
                actions
                    .iter()
                    .map(|action| control(*action, compact, key_only))
                    .collect()
            })
            .collect()
    }

    fn draw_actions(
        &mut self,
        frame: &mut Frame,
        area: Rect,
        palette: Palette,
        dense: bool,
        expanded: bool,
        gutter: u16,
    ) {
        frame.render_widget(
            Block::default().style(Style::default().bg(palette.panel)),
            area,
        );
        let actions = self.visible_actions();
        let levels = self.action_levels(&actions, expanded);
        self.action_controls = 0;
        self.action_focus = self.action_focus.min(actions.len().saturating_sub(1));
        if ((self.compact && self.last_area.width < 60) || self.last_area.width < 52) && !dense {
            let grid = inset_x(area, u16::from(area.width >= 36));
            let left_w = grid.width.saturating_sub(1) / 2;
            let right_w = grid.width.saturating_sub(left_w + 1);
            let level = levels
                .iter()
                .position(|controls| controls.iter().all(|control| control.width() <= left_w))
                .unwrap_or(levels.len() - 1);
            for (index, action) in actions.into_iter().enumerate() {
                let column = (index % 2) as u16;
                let row = (index / 2) as u16;
                if row >= grid.height {
                    break;
                }
                let (x, w) = if column == 0 {
                    (grid.x, left_w)
                } else {
                    (grid.x + left_w + 1, right_w)
                };
                let rect = Rect::new(x, grid.y + row, w, 1);
                self.draw_control(
                    frame,
                    rect,
                    &levels[level][index],
                    HitTarget::Action(action),
                    palette,
                    self.focus == Focus::Actions && self.action_focus == index,
                );
                self.action_controls += 1;
            }
            self.action_focus = self
                .action_focus
                .min(self.action_controls.saturating_sub(1));
            return;
        }
        let line = inset_x(Rect::new(area.x, area.y, area.width, 1), gutter);
        let level = fit_level(&levels, 1, line.width);
        let mut x = line.x;
        for (index, action) in actions.into_iter().enumerate() {
            let control = &levels[level][index];
            let width = control.width();
            if x + width > line.right() {
                break;
            }
            self.draw_control(
                frame,
                Rect::new(x, line.y, width, 1),
                control,
                HitTarget::Action(action),
                palette,
                self.focus == Focus::Actions && self.action_focus == index,
            );
            self.action_controls += 1;
            x += width + 1;
        }
        self.action_focus = self
            .action_focus
            .min(self.action_controls.saturating_sub(1));
    }

    fn draw_footer(&mut self, frame: &mut Frame, area: Rect, palette: Palette, gutter: u16) {
        if area.height == 0 {
            return;
        }
        frame.render_widget(
            Block::default().style(Style::default().bg(palette.canvas)),
            area,
        );
        let line = inset_x(area, gutter);
        let width = line.width as usize;
        let is_warning_toast = self.toast.as_deref().is_some_and(|m| {
            m.contains("MASIL_CLIENT_KEY")
                || m.contains("not kept")
                || m.contains("damaged")
                || m.contains("unavailable")
                || m.contains("cannot")
                || m.contains("failed")
                || m.contains("저장하지")
                || m.contains("손상")
                || m.contains("불가")
                || m.contains("실패")
                || m.contains("없습니다")
        });
        let style = if is_warning_toast {
            Style::default().fg(palette.warning)
        } else if self.toast.is_some() {
            Style::default().fg(palette.accent)
        } else if self.connected {
            palette.muted_style()
        } else {
            Style::default().fg(palette.warning)
        };
        let status = match (&self.persistence_status, &self.endpoint_line) {
            (Some((persistence, warning)), Some((endpoint, offline))) => {
                Some((format!("{persistence} · {endpoint}"), *warning || *offline))
            }
            (Some((persistence, warning)), None) => Some((persistence.clone(), *warning)),
            (None, Some((endpoint, offline))) => Some((endpoint.clone(), *offline)),
            (None, None) => None,
        };
        // A message keeps priority. With room, persistence/server status owns
        // the final row; in a one-row footer it replaces a disposable hint.
        let rows = area.height - u16::from(area.height > 1 && status.is_some());
        let formatted_toast = self.toast.as_deref().map(|msg| {
            if msg.contains("MASIL_CLIENT_KEY") && width < 56 {
                match self.language {
                    Language::English => "! Set MASIL_CLIENT_KEY to keep view".to_owned(),
                    Language::Korean => "! 뷰 유지: MASIL_CLIENT_KEY 설정".to_owned(),
                }
            } else if is_warning_toast && !msg.starts_with("! ") {
                format!("! {msg}")
            } else {
                msg.to_owned()
            }
        });
        let primary = formatted_toast
            .as_deref()
            .or(self.connection_message.as_deref());
        let lines = match primary {
            Some(message) => wrap_rows(message, width, rows as usize),
            None if status.is_some() && area.height == 1 => Vec::new(),
            None => {
                let hints = self.current_hint();
                let first = usize::from(
                    (self.compact && self.last_area.width < 60) || self.last_area.width < 52,
                );
                let hint = hints[first..]
                    .iter()
                    .find(|hint| cell_width(hint) <= width)
                    .unwrap_or(&hints[2]);
                vec![ellipsize(hint, width)]
            }
        };
        for (index, text) in lines.iter().enumerate() {
            frame.render_widget(
                Paragraph::new(text.as_str()).style(style),
                Rect::new(line.x, line.y + index as u16, line.width, 1),
            );
        }
        if area.height as usize <= lines.len() {
            return;
        }
        let y = area.bottom() - 1;
        if let Some((note, warning)) = status {
            let bar_style = if warning {
                Style::default().fg(palette.warning)
            } else {
                palette.muted_style()
            }
            .bg(palette.panel);
            frame.render_widget(
                Block::default().style(bar_style),
                Rect::new(area.x, y, area.width, 1),
            );
            frame.render_widget(
                Paragraph::new(ellipsize(&note, width)).style(bar_style),
                Rect::new(line.x, y, line.width, 1),
            );
        } else if self.compact {
            frame.render_widget(
                Paragraph::new(ellipsize(
                    tr(self.language, Text::SharedSidebarShort),
                    width,
                ))
                .style(palette.muted_style()),
                Rect::new(line.x, y, line.width, 1),
            );
        }
    }

    /// The hint for the hovered target or focus: full, short, then minimal.
    /// "  Inbox N" in the header while the inbox is on, warning-coloured
    /// when something is unseen.
    /// How many agents in column windows need attention; they may be off
    /// screen. Empty when none do.
    fn columns_span(&self, palette: Palette) -> Span<'static> {
        let count = self
            .rows
            .iter()
            .filter(|row| row.columns && row.pending && row.attention_available)
            .count();
        if count == 0 {
            return Span::raw("");
        }
        let label = tr(self.language, Text::ColumnsAttention);
        Span::styled(
            format!("  {label} {count}"),
            Style::default().fg(palette.warning),
        )
    }

    fn inbox_span(&self, palette: Palette) -> Span<'static> {
        match self.inbox_label() {
            Some(label) => {
                let style = if self.inbox.view.unseen > 0 || self.inbox.mismatch {
                    Style::default().fg(palette.warning)
                } else {
                    palette.muted_style()
                };
                Span::styled(format!("  {label}"), style)
            }
            None => Span::raw(""),
        }
    }

    fn current_hint(&self) -> [&'static str; 3] {
        if self.managed && self.inbox.open {
            let hint = self.inbox_hint();
            return [hint, hint, tr(self.language, Text::HelpHintShort)];
        }
        let hint = |full, short| {
            [
                tr(self.language, full),
                tr(self.language, short),
                tr(self.language, Text::HelpHintShort),
            ]
        };
        match &self.hover {
            Some(HitTarget::Action(Action::MarkSeen)) if !self.action_enabled(Action::MarkSeen) => {
                return hint(Text::AckUnavailable, Text::AckUnavailableShort);
            }
            Some(HitTarget::Action(Action::GoToPane)) if !self.action_enabled(Action::GoToPane) => {
                return hint(
                    Text::NavigationUnavailable,
                    Text::NavigationUnavailableShort,
                );
            }
            Some(HitTarget::Action(Action::SendPrompt))
                if !self.action_enabled(Action::SendPrompt) =>
            {
                return hint(
                    Text::SendPromptUnavailable,
                    Text::SendPromptUnavailableShort,
                );
            }
            Some(HitTarget::Action(Action::ResumeAgent))
                if !self.action_enabled(Action::ResumeAgent) =>
            {
                return hint(Text::ResumeUnavailable, Text::ResumeUnavailableShort);
            }
            Some(HitTarget::Action(Action::Answer)) if !self.action_enabled(Action::Answer) => {
                return hint(Text::AnswerUnavailable, Text::AnswerUnavailableShort);
            }
            Some(HitTarget::Action(action)) if !self.action_enabled(*action) => {
                return hint(
                    Text::ManagedActionUnavailable,
                    Text::ManagedActionUnavailableShort,
                );
            }
            Some(HitTarget::Divider) => return hint(Text::DividerHint, Text::DividerHintShort),
            Some(HitTarget::Search | HitTarget::ClearSearch) => {
                return hint(Text::SearchHint, Text::SearchHintShort);
            }
            Some(HitTarget::Group { .. }) => {
                return hint(Text::GroupListHint, Text::GroupListHintShort);
            }
            Some(HitTarget::Row { .. }) => {
                return hint(Text::ListHint, Text::ListHintShort);
            }
            _ => {}
        }
        match self.focus {
            Focus::Filters => hint(Text::FilterHint, Text::FilterHintShort),
            Focus::Search => hint(Text::SearchHint, Text::SearchHintShort),
            Focus::List if self.selected_group().is_some() => {
                hint(Text::GroupListHint, Text::GroupListHintShort)
            }
            Focus::List => hint(Text::ListHint, Text::ListHintShort),
            Focus::Inspector => hint(Text::InspectorHint, Text::InspectorHintShort),
            Focus::Actions => hint(Text::ActionHint, Text::ActionHintShort),
            Focus::Header => hint(Text::ClipboardHint, Text::ClipboardHintShort),
        }
    }

    fn draw_overlay(&mut self, frame: &mut Frame, area: Rect, palette: Palette) {
        match self.overlay {
            Some(Overlay::Help) => self.draw_help(frame, area, palette),
            Some(Overlay::Context) => self.draw_context(frame, area, palette),
            None => {}
        }
    }

    fn help_text(&self, width: usize, palette: Palette) -> Vec<Line<'static>> {
        let items = help_items(self.language, self.managed);
        let key_width = items
            .iter()
            .filter_map(|item| match item {
                HelpItem::Key(key, _) => Some(cell_width(key)),
                _ => None,
            })
            .max()
            .unwrap_or(0)
            + 2;
        let stacked = width < key_width + 20;
        let key_style = Style::default()
            .fg(palette.accent)
            .add_modifier(Modifier::BOLD);
        let mut lines = Vec::new();
        for item in items {
            match item {
                HelpItem::Gap => lines.push(Line::default()),
                HelpItem::Group(name) => lines.extend(wrap(name, width).into_iter().map(|line| {
                    Line::styled(line, palette.muted_style().add_modifier(Modifier::BOLD))
                })),
                HelpItem::Note(text) => lines.extend(
                    wrap(text, width)
                        .into_iter()
                        .map(|line| Line::styled(line, Style::default().fg(palette.text))),
                ),
                HelpItem::Key(key, text) if stacked => {
                    lines.extend(
                        wrap(key, width)
                            .into_iter()
                            .map(|line| Line::styled(line, key_style)),
                    );
                    lines.extend(wrap(text, width.saturating_sub(2)).into_iter().map(|line| {
                        Line::from(vec![
                            Span::raw("  "),
                            Span::styled(line, Style::default().fg(palette.text)),
                        ])
                    }));
                }
                HelpItem::Key(key, text) => {
                    for (index, line) in wrap(text, width.saturating_sub(key_width))
                        .into_iter()
                        .enumerate()
                    {
                        let lead = if index == 0 {
                            Span::styled(pad(key, key_width), key_style)
                        } else {
                            Span::raw(" ".repeat(key_width))
                        };
                        lines.push(Line::from(vec![
                            lead,
                            Span::styled(line, Style::default().fg(palette.text)),
                        ]));
                    }
                }
            }
        }
        lines
    }

    fn draw_help(&mut self, frame: &mut Frame, area: Rect, palette: Palette) {
        let width = area.width.saturating_sub(4).clamp(24, 86).min(area.width);
        let text_width = |scroll: bool| width.saturating_sub(4 + u16::from(scroll)) as usize;
        let max_height = area.height.saturating_sub(2).max(7).min(area.height);
        let mut lines = self.help_text(text_width(false), palette);
        let page = max_height.saturating_sub(2).max(1) as usize;
        let has_scroll = lines.len() > page;
        if has_scroll {
            lines = self.help_text(text_width(true), palette);
        }
        let height = (lines.len() as u16 + 2).clamp(7, max_height);
        let modal = centered(area, width, height);
        frame.render_widget(Clear, modal);
        // The close control sits in the top border so every row holds help;
        // the title and the control label shorten to share that border.
        let full_close = Control::new("Esc", tr(self.language, Text::Close));
        let border = modal.width.saturating_sub(4) as usize;
        let (title, close) = [
            (Text::HelpTitle, full_close.clone()),
            (Text::Help, full_close),
            (Text::Help, Control::new("Esc", "")),
        ]
        .into_iter()
        .map(|(title, close)| (format!(" {} ", tr(self.language, title)), close))
        .find(|(title, close)| cell_width(title) + 1 + close.width() as usize <= border)
        .unwrap_or_else(|| (String::new(), Control::new("Esc", "")));
        let block = Block::default()
            .borders(Borders::ALL)
            .title(title)
            .title_style(
                Style::default()
                    .fg(palette.accent)
                    .add_modifier(Modifier::BOLD),
            )
            .border_style(Style::default().fg(palette.accent))
            .style(Style::default().bg(palette.panel).fg(palette.text));
        let inner = inset(modal, 1);
        frame.render_widget(block, modal);
        self.push_hit(modal, HitTarget::OverlaySurface, 100);
        let close_width = close.width().min(modal.width.saturating_sub(2));
        let close_rect = Rect::new(
            modal.right().saturating_sub(close_width + 2),
            modal.y,
            close_width,
            1,
        );
        self.draw_control(
            frame,
            close_rect,
            &close,
            HitTarget::DismissOverlay,
            palette,
            false,
        );
        if let Some(hit) = self.hits.last_mut() {
            hit.z = 102;
        }
        self.help_lines = lines.len();
        self.help_page = inner.height.max(1) as usize;
        self.clamp_selection_and_scroll();
        let text_area = Rect::new(
            inner.x + 1.min(inner.width),
            inner.y,
            text_width(has_scroll) as u16,
            inner.height,
        );
        let visible = lines
            .into_iter()
            .skip(self.help_scroll)
            .take(self.help_page)
            .collect::<Vec<_>>();
        frame.render_widget(Paragraph::new(visible), text_area);
        self.push_hit(inner, HitTarget::HelpBody, 101);
        if has_scroll {
            self.draw_scrollbar(
                frame,
                Rect::new(inner.right() - 1, inner.y, 1, inner.height),
                self.help_scroll,
                self.help_page,
                self.help_lines,
                HitTarget::HelpTrack,
                HitTarget::HelpThumb,
                palette,
                102,
            );
        }
    }

    fn draw_context(&mut self, frame: &mut Frame, area: Rect, palette: Palette) {
        let actions = self.context_actions();
        let waiting = self.ack_in_flight.is_some();
        let items = actions
            .iter()
            .map(|action| {
                let mut control = Control::new(
                    menu_shortcut(*action),
                    action_label(
                        self.language,
                        *action,
                        *action == Action::MarkSeen && waiting,
                        false,
                    ),
                );
                control.key_right = true;
                control
            })
            .collect::<Vec<_>>();
        let title = format!(
            " {} ",
            tr(
                self.language,
                if self.selected_group().is_some() {
                    Text::GroupMenu
                } else {
                    Text::ContextMenu
                }
            )
        );
        let width = items
            .iter()
            .map(|control| control.width() + 3)
            .max()
            .unwrap_or(0)
            .max(cell_width(&title) as u16 + 4)
            .min(area.width.saturating_sub(2));
        let height = (items.len() as u16 + 2).min(area.height);
        let x = self
            .context_anchor
            .0
            .min(area.right().saturating_sub(width));
        let y = self
            .context_anchor
            .1
            .min(area.bottom().saturating_sub(height));
        let menu = Rect::new(x, y, width, height);
        frame.render_widget(Clear, menu);
        frame.render_widget(
            Block::default()
                .borders(Borders::ALL)
                .title(title)
                .title_style(
                    Style::default()
                        .fg(palette.accent)
                        .add_modifier(Modifier::BOLD),
                )
                .border_style(Style::default().fg(palette.accent))
                .style(Style::default().bg(palette.panel)),
            menu,
        );
        self.push_hit(menu, HitTarget::OverlaySurface, 100);
        let inner = inset(menu, 1);
        self.context_selection = self.context_selection.min(actions.len().saturating_sub(1));
        // A menu taller than the screen scrolls to keep the selection shown.
        let first = (self.context_selection + 1).saturating_sub(inner.height as usize);
        let hidden_below = actions.len() > first + inner.height as usize;
        for (shown, y) in [
            (first > 0, menu.y),
            (hidden_below, menu.bottom().saturating_sub(1)),
        ] {
            if shown && menu.width > 3 {
                frame.render_widget(
                    Paragraph::new(if y == menu.y { "↑" } else { "↓" })
                        .style(Style::default().fg(palette.accent).bg(palette.panel)),
                    Rect::new(menu.right() - 2, y, 1, 1),
                );
            }
        }
        for (row, (index, (action, control))) in actions
            .into_iter()
            .zip(items)
            .enumerate()
            .skip(first)
            .take(inner.height as usize)
            .enumerate()
        {
            let rect = Rect::new(inner.x, inner.y + row as u16, inner.width, 1);
            self.draw_control(
                frame,
                rect,
                &control,
                HitTarget::ContextItem(action),
                palette,
                self.context_selection == index,
            );
            if let Some(hit) = self.hits.last_mut() {
                hit.z = 101;
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn draw_scrollbar(
        &mut self,
        frame: &mut Frame,
        track: Rect,
        offset: usize,
        page: usize,
        total: usize,
        track_target: HitTarget,
        thumb_target: HitTarget,
        palette: Palette,
        z: u8,
    ) {
        if track.width == 0 || track.height == 0 || total <= page {
            return;
        }
        let active_bar = match thumb_target {
            HitTarget::ListThumb => self.focus == Focus::List,
            HitTarget::InspectorThumb => self.focus == Focus::Inspector,
            _ => true,
        } || self.hover.as_ref() == Some(&thumb_target)
            || self.hover.as_ref() == Some(&track_target);
        frame.render_widget(
            Block::default().style(Style::default().bg(palette.track)),
            track,
        );
        self.push_hit(track, track_target, z);
        let thumb_height = ((track.height as usize * page) / total)
            .max(1)
            .min(track.height as usize);
        let max_offset = total.saturating_sub(page).max(1);
        let travel = track.height as usize - thumb_height;
        let thumb_y = track.y + (travel * offset.min(max_offset) / max_offset) as u16;
        let thumb = Rect::new(track.x, thumb_y, 1, thumb_height as u16);
        let thumb_color = if active_bar {
            palette.accent
        } else {
            palette.muted
        };
        frame.render_widget(
            Block::default().style(Style::default().bg(thumb_color)),
            thumb,
        );
        self.push_hit(thumb, thumb_target, z + 1);
    }

    fn draw_control(
        &mut self,
        frame: &mut Frame,
        rect: Rect,
        control: &Control,
        target: HitTarget,
        palette: Palette,
        selected: bool,
    ) {
        if rect.width == 0 || rect.height == 0 {
            return;
        }
        let hovered = self.hover.as_ref() == Some(&target);
        let pressed = self
            .pressed
            .as_ref()
            .is_some_and(|pressed| pressed.target == target);
        let enabled = match target {
            HitTarget::Action(action) | HitTarget::ContextItem(action) => {
                self.action_enabled(action)
            }
            _ => true,
        };
        let plain = |color: Color| Style::default().fg(color);
        let muted = palette.muted_style();
        // A focused disabled control keeps its muted text. The raised fill
        // and a marker show where the focus is.
        let focused_disabled = selected && !enabled;
        let (label_style, key_style, bg, raised) = if !enabled {
            let fill = if selected {
                palette.raised_fill()
            } else {
                palette.panel
            };
            (muted, muted, fill, selected)
        } else if pressed {
            let text = plain(palette.accent_text);
            (text, text, palette.warning, false)
        } else if selected || hovered {
            let text = plain(palette.accent_text);
            (text, text, palette.accent, false)
        } else if control.key_right {
            (plain(palette.text), muted, palette.panel, false)
        } else {
            (
                if control.quiet {
                    muted
                } else {
                    plain(palette.text)
                },
                plain(palette.accent),
                palette.raised_fill(),
                true,
            )
        };
        let weight = if selected {
            Modifier::BOLD
        } else {
            Modifier::empty()
        };
        let base = label_style.bg(bg).add_modifier(weight);
        let key = Span::styled(
            control.key.clone(),
            key_style
                .bg(bg)
                .add_modifier(if enabled { Modifier::BOLD } else { weight }),
        );
        let lead = Span::styled(if focused_disabled { "›" } else { " " }, base);
        let spans = if control.key_right {
            let inner = (rect.width as usize).saturating_sub(2);
            let key_width = cell_width(&control.key);
            let label = clip(&control.label, inner.saturating_sub(key_width + 1));
            let gap = inner.saturating_sub(cell_width(&label) + key_width);
            vec![
                lead,
                Span::styled(label, base),
                Span::raw(" ".repeat(gap)),
                key,
                Span::raw(" "),
            ]
        } else {
            let gap = if control.key.is_empty() || control.label.is_empty() {
                ""
            } else {
                " "
            };
            vec![
                lead,
                key,
                Span::raw(gap),
                Span::styled(control.label.clone(), base),
                Span::raw(" "),
            ]
        };
        frame.render_widget(
            Paragraph::new(clip_line(spans, rect.width as usize)).style(base),
            rect,
        );
        if raised {
            palette.raise(frame, rect);
        }
        self.push_hit(rect, target, 1);
    }

    fn push_hit(&mut self, rect: Rect, target: HitTarget, z: u8) {
        if let Some(rect) = intersection(rect, self.last_area)
            && rect.width > 0
            && rect.height > 0
        {
            self.hits.push(HitRegion { rect, target, z });
        }
    }
}

fn header_target(focus_index: usize) -> HitTarget {
    match focus_index {
        0 => HitTarget::Close,
        1 => HitTarget::Help,
        2 => HitTarget::Theme,
        _ => HitTarget::Language,
    }
}

fn spans_width(spans: &[Span]) -> usize {
    spans.iter().map(|span| cell_width(&span.content)).sum()
}

/// Clips styled spans to `width` terminal cells.
pub(super) fn clip_line(spans: Vec<Span<'static>>, width: usize) -> Line<'static> {
    let mut used = 0;
    let mut output = Vec::new();
    for span in spans {
        if used >= width {
            break;
        }
        let text = clip(&span.content, width - used);
        used += cell_width(&text);
        output.push(Span::styled(text, span.style));
    }
    Line::from(output)
}

/// Decimal digit count without formatting to a String.
fn decimal_digits(mut value: u64) -> usize {
    let mut digits = 1;
    while value >= 10 {
        value /= 10;
        digits += 1;
    }
    digits
}

/// Clips to `width` cells and pads with spaces to exactly that width.
pub(super) fn pad(text: &str, width: usize) -> String {
    let mut output = clip(text, width);
    let used = cell_width(&output);
    let spaces = width.saturating_sub(used);
    output.reserve(spaces);
    for _ in 0..spaces {
        output.push(' ');
    }
    output
}

/// Word-wraps by rendered cell width; words wider than a line break by grapheme.
pub(super) fn wrap(text: &str, width: usize) -> Vec<String> {
    if width == 0 {
        return Vec::new();
    }
    let text = sanitize(text);
    let mut lines = Vec::new();
    let mut line = String::new();
    let mut used = 0;
    for word in text.split(' ') {
        let word_width = cell_width(word);
        let space = usize::from(!line.is_empty());
        if used + space + word_width <= width {
            if space == 1 {
                line.push(' ');
            }
            line.push_str(word);
            used += space + word_width;
            continue;
        }
        if !line.is_empty() {
            lines.push(std::mem::take(&mut line));
            used = 0;
        }
        if word_width <= width {
            line.push_str(word);
            used = word_width;
            continue;
        }
        for grapheme in word.graphemes(true) {
            let next = cell_width(grapheme);
            if used + next > width && !line.is_empty() {
                lines.push(std::mem::take(&mut line));
                used = 0;
            }
            line.push_str(grapheme);
            used += next;
        }
    }
    if !line.is_empty() || lines.is_empty() {
        lines.push(line);
    }
    lines
}

pub(super) fn inset_x(rect: Rect, amount: u16) -> Rect {
    Rect::new(
        rect.x.saturating_add(amount),
        rect.y,
        rect.width.saturating_sub(amount.saturating_mul(2)),
        rect.height,
    )
}

fn flatten_details(value: &serde_json::Value, prefix: &str, depth: usize, lines: &mut Vec<String>) {
    if depth > 3 || lines.len() > 120 {
        return;
    }
    match value {
        serde_json::Value::Object(map) => {
            for (key, value) in map {
                let name = if prefix.is_empty() {
                    key.clone()
                } else {
                    format!("{prefix}.{key}")
                };
                match value {
                    serde_json::Value::Object(_) | serde_json::Value::Array(_) => {
                        flatten_details(value, &name, depth + 1, lines)
                    }
                    _ => lines.push(format!("{name}: {}", plain_json(value))),
                }
            }
        }
        serde_json::Value::Array(values) => {
            for (index, value) in values.iter().enumerate().take(64) {
                let name = format!("{prefix}[{index}]");
                match value {
                    serde_json::Value::Object(_) | serde_json::Value::Array(_) => {
                        flatten_details(value, &name, depth + 1, lines)
                    }
                    _ => lines.push(format!("{name}: {}", plain_json(value))),
                }
            }
        }
        _ => lines.push(format!("{prefix}: {}", plain_json(value))),
    }
}

fn plain_json(value: &serde_json::Value) -> String {
    match value {
        serde_json::Value::String(text) => sanitize(text),
        other => other.to_string(),
    }
}

pub(super) fn action_shortcut(action: Action) -> &'static str {
    match action {
        Action::MarkSeen => "a",
        Action::GoToPane => "g",
        Action::Details => "Enter",
        Action::CopyId => "c",
        Action::Expand => "z",
        Action::Retry => "r",
        Action::NewAgent => "n",
        Action::RenameAgent => "r",
        Action::ResumeAgent => "s",
        Action::PrepareDraft => "d",
        Action::SendPrompt => "p",
        Action::InterruptAgent => "x",
        Action::ReadScreen => "v",
        Action::CloseAgent => "X",
        Action::Answer => "y",
        Action::Queue => "e",
        Action::Changes => "f",
        Action::Dictate => "m",
        Action::Inbox => "i",
        Action::NextUnseen => "u",
        Action::Attention => "",
        Action::PreviousAttention => "U",
        Action::AttentionPagePrevious => "[",
        Action::AttentionPageNext => "]",
        Action::CollapseGroup | Action::ExpandGroup => "Enter",
        Action::PinGroup | Action::UnpinGroup => "",
        Action::RenameGroup => "",
        Action::MoveGroupUp | Action::MoveGroupDown => "",
        Action::ForgetGroup => "",
        Action::DensityAuto | Action::DensityDense | Action::DensityComfortable => "",
    }
}

/// The key printed beside an action in a menu or the palette. Enter runs
/// the highlighted entry there, so Details shows no key of its own.
pub(super) fn menu_shortcut(action: Action) -> &'static str {
    match action {
        Action::Details
        | Action::Attention
        | Action::PinGroup
        | Action::UnpinGroup
        | Action::RenameGroup
        | Action::MoveGroupUp
        | Action::MoveGroupDown
        | Action::ForgetGroup
        | Action::DensityAuto
        | Action::DensityDense
        | Action::DensityComfortable => "",
        other => action_shortcut(other),
    }
}

pub(super) fn utc_timestamp(milliseconds: u64) -> String {
    let seconds = milliseconds / 1_000;
    let millis = milliseconds % 1_000;
    let days = (seconds / 86_400) as i64;
    let day_seconds = seconds % 86_400;
    let hour = day_seconds / 3_600;
    let minute = day_seconds % 3_600 / 60;
    let second = day_seconds % 60;

    // Proleptic Gregorian conversion from Unix days. Keeping it local avoids
    // a time dependency and, unlike an age label, needs no idle redraw clock.
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let day_of_era = z - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let mut year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_prime = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_prime + 2) / 5 + 1;
    let month = month_prime + if month_prime < 10 { 3 } else { -9 };
    year += i64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}:{second:02}.{millis:03} UTC")
}

pub(super) fn search_window(text: &str, cursor: usize, width: usize) -> (String, usize, usize) {
    if width == 0 {
        return (String::new(), 0, cursor);
    }
    let graphemes = text.graphemes(true).collect::<Vec<_>>();
    let cursor = cursor.min(graphemes.len());
    let mut start = cursor;
    let mut used = 0;
    while start > 0 {
        let next = UnicodeWidthStr::width(graphemes[start - 1]);
        if used + next > width.saturating_sub(1) {
            break;
        }
        start -= 1;
        used += next;
    }
    let cursor_x = graphemes[start..cursor]
        .iter()
        .map(|grapheme| UnicodeWidthStr::width(*grapheme))
        .sum();
    let mut shown = String::new();
    let mut cells = 0;
    for grapheme in graphemes.iter().skip(start) {
        let next = UnicodeWidthStr::width(*grapheme);
        if cells + next > width {
            break;
        }
        shown.push_str(grapheme);
        cells += next;
    }
    (shown, cursor_x, start)
}

pub(super) fn clip(text: &str, width: usize) -> String {
    fit(text, width).0
}

/// Clips to `width` cells and marks a cut with an ellipsis.
pub(super) fn ellipsize(text: &str, width: usize) -> String {
    let (output, cut) = fit(text, width);
    if !cut || width == 0 {
        return output;
    }
    let (mut output, _) = fit(text, width - 1);
    output.push('…');
    output
}

/// Word-wraps into at most `rows` lines; a cut ends with an ellipsis.
pub(super) fn wrap_rows(text: &str, width: usize, rows: usize) -> Vec<String> {
    let mut lines = wrap(text, width);
    if lines.len() > rows {
        let rest = lines.split_off(rows).join(" ");
        if let Some(last) = lines.pop() {
            lines.push(ellipsize(&format!("{last} {rest}"), width));
        }
    }
    lines
}

/// The longest prefix of `text` within `width` cells, and whether it was cut.
fn fit(text: &str, width: usize) -> (String, bool) {
    if width == 0 {
        return (String::new(), !text.is_empty());
    }
    let mut output = String::new();
    let mut used = 0;
    for grapheme in text.graphemes(true) {
        let safe = if grapheme.chars().any(char::is_control) {
            " "
        } else {
            grapheme
        };
        let next = UnicodeWidthStr::width(safe);
        if used + next > width {
            return (output, true);
        }
        output.push_str(safe);
        used += next;
    }
    (output, false)
}

fn sanitize(text: &str) -> String {
    text.chars()
        .map(|character| {
            if character.is_control() {
                ' '
            } else {
                character
            }
        })
        .collect()
}

pub(super) fn cell_width(text: &str) -> usize {
    UnicodeWidthStr::width(text)
}

pub(super) fn inset(rect: Rect, amount: u16) -> Rect {
    Rect::new(
        rect.x.saturating_add(amount),
        rect.y.saturating_add(amount),
        rect.width.saturating_sub(amount.saturating_mul(2)),
        rect.height.saturating_sub(amount.saturating_mul(2)),
    )
}

fn inset_y(rect: Rect, amount: u16) -> Rect {
    Rect::new(
        rect.x,
        rect.y.saturating_add(amount),
        rect.width,
        rect.height.saturating_sub(amount.saturating_mul(2)).max(1),
    )
}

fn centered(area: Rect, width: u16, height: u16) -> Rect {
    Rect::new(
        area.x + area.width.saturating_sub(width) / 2,
        area.y + area.height.saturating_sub(height) / 2,
        width.min(area.width),
        height.min(area.height),
    )
}

fn intersection(left: Rect, right: Rect) -> Option<Rect> {
    let x = left.x.max(right.x);
    let y = left.y.max(right.y);
    let right_edge = left.right().min(right.right());
    let bottom = left.bottom().min(right.bottom());
    (right_edge > x && bottom > y).then(|| Rect::new(x, y, right_edge - x, bottom - y))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::model::Group;
    use crate::ui::{App, Language, Theme};
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use serde_json::json;

    fn snapshot() -> serde_json::Value {
        json!({
            "epoch": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "revision": "1",
            "observations": [{
                "id": "build_agent", "source_id": "local", "session_id": "세션_one", "pane_id": "%2",
                "native": {"exists": true, "activity": "working", "last_activity": null,
                    "attention": "approval", "permission_count": 1, "question_count": 0,
                    "freshness": "fresh", "observed_at_ms": 42},
                "core": {"process": "running", "pty_generation": "9", "freshness": "fresh"},
                "binding": "explicit_unverified", "frontend_verified": false,
                "attention": {"revision": "3", "acknowledged": false, "pending": true, "available": true}
            }]
        })
    }

    fn draw_at(width: u16, height: u16, compact: bool, language: Language) -> App {
        let backend = TestBackend::new(width, height);
        let mut terminal = Terminal::new(backend).unwrap();
        let mut app = App::new(compact, language, Theme::Dark);
        app.apply_snapshot(snapshot());
        app.set_connection(true, None);
        app.set_native_available(true);
        terminal.draw(|frame| app.draw(frame)).unwrap();
        app
    }

    #[test]
    fn location_context_stays_cell_bounded_without_replacing_state_or_actions() {
        for width in [34u16, 80, 120] {
            let mut app = App::new(false, Language::English, Theme::Dark);
            app.managed = true;
            app.apply_snapshot(snapshot());
            app.set_connection(true, None);
            app.set_native_available(true);
            let id = app.rows[0].id.clone();
            app.select_id(&id);
            app.locations.insert(
                id.clone(),
                crate::managed::location::DisplayContext {
                    agent: "builder".into(),
                    host: "edge".into(),
                    project: Some("한글프로젝트".repeat(8)),
                    branch: Some("feature/작업".into()),
                    cwd: "/remote/긴경로/".repeat(20),
                },
            );
            let entries = app.inspector_entries();
            let lines = App::format_inspector_entries(
                &entries,
                width as usize,
                Palette::for_theme(Theme::Dark),
            );
            let text = lines
                .iter()
                .map(|line| {
                    line.spans
                        .iter()
                        .map(|span| span.content.as_ref())
                        .collect::<String>()
                })
                .collect::<Vec<_>>();
            assert!(text.iter().any(|line| line.starts_with("edge/builder")));
            assert!(text.iter().any(|line| line.contains("Activity")));
            assert!(text.iter().all(|line| cell_width(line) <= width as usize));
            assert_eq!(app.selected_id.as_deref(), Some(id.as_str()));
        }
    }

    #[test]
    fn the_inbox_view_replaces_the_agent_controls() {
        use crate::managed::inbox::{InboxItem, InboxView};
        let width = 110;
        let height = 24;
        let backend = TestBackend::new(width, height);
        let mut terminal = Terminal::new(backend).unwrap();
        let mut app = App::new(false, Language::English, Theme::Dark);
        app.managed = true;
        app.apply_snapshot(snapshot());
        app.set_connection(true, None);
        app.set_native_available(true);
        app.inbox.apply(InboxView {
            enabled: true,
            instance: Some(1),
            unseen: 1,
            attention_total: 1,
            events: vec![InboxItem {
                id: 7,
                seq: 40,
                source: "hook:claude".into(),
                pane: "%3".into(),
                run: "r".into(),
                revision: None,
                kind: "approval_requested".into(),
                summary: Some(serde_json::json!({"tool": "Bash", "command": "cargo test"})),
                observed_ms: 0,
                read: false,
                resolution: None,
            }],
        });
        app.inbox
            .set_names(vec![("%3".into(), "r".into(), "builder".into())]);
        app.toggle_inbox();
        terminal.draw(|frame| app.draw(frame)).unwrap();
        let buffer = terminal.backend().buffer();
        let text: String = (0..height)
            .map(|y| {
                (0..width)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect::<String>()
                    + "\n"
            })
            .collect();
        for wanted in [
            "Inbox 1",
            "Approval",
            "builder",
            "hook:claude",
            "Bash: cargo test",
            // The event's time is this machine's local date and time.
            crate::ui::inbox::local_stamp(0).as_str(),
        ] {
            assert!(text.contains(wanted), "{wanted} missing in\n{text}");
        }
        assert!(
            app.hits
                .iter()
                .any(|hit| matches!(&hit.target, HitTarget::InboxRow(selection)
                    if selection.target.id == 7 && selection.target.seq == 40))
        );
        assert!(
            !app.hits
                .iter()
                .any(|hit| matches!(hit.target, HitTarget::Filter(_) | HitTarget::Action(_)))
        );
        // The same inbox again changes nothing to draw.
        assert!(!app.dirty);
        assert!(!app.inbox.apply(app.inbox.view.clone()));
    }

    #[test]
    fn responsive_views_only_register_visible_geometry() {
        for (width, height, compact) in [(120, 34, false), (80, 24, false), (34, 18, true)] {
            let app = draw_at(width, height, compact, Language::English);
            assert!(!app.hits.is_empty());
            assert!(app.hits.iter().all(|hit| {
                hit.rect.width > 0
                    && hit.rect.height > 0
                    && hit.rect.right() <= width
                    && hit.rect.bottom() <= height
            }));
            assert!(
                app.hits
                    .iter()
                    .any(|hit| matches!(hit.target, HitTarget::Row { .. }))
            );
        }
    }

    #[test]
    fn tiny_view_keeps_a_close_target() {
        let app = draw_at(20, 6, false, Language::English);
        assert_eq!(app.hits.len(), 1);
        assert_eq!(app.hits[0].target, HitTarget::Close);
    }

    #[test]
    fn korean_sidebar_renders_and_keeps_actions_reachable() {
        let app = draw_at(34, 18, true, Language::Korean);
        assert!(
            app.hits
                .iter()
                .any(|hit| matches!(hit.target, HitTarget::Action(Action::MarkSeen)))
        );
        assert!(
            app.hits
                .iter()
                .any(|hit| matches!(hit.target, HitTarget::Action(Action::Expand)))
        );
    }

    #[test]
    fn compact_filters_and_actions_keep_names_and_hit_targets() {
        let backend = TestBackend::new(34, 20);
        let mut terminal = Terminal::new(backend).unwrap();
        let mut app = App::new(true, Language::English, Theme::Dark);
        app.apply_snapshot(snapshot());
        app.set_connection(true, None);
        app.set_native_available(true);
        terminal.draw(|frame| app.draw(frame)).unwrap();
        let buffer = terminal.backend().buffer();
        let mut screen = String::new();
        for y in 0..20 {
            for x in 0..34 {
                screen.push_str(buffer.cell((x, y)).map(|cell| cell.symbol()).unwrap_or(" "));
            }
            screen.push('\n');
        }
        for label in [
            "All",
            "Attention",
            "Working",
            "Unavailable",
            "Mark seen",
            "Go to pane",
            "Details",
            "Expand",
        ] {
            assert!(
                screen.contains(label),
                "missing compact label {label:?}\n{screen}"
            );
        }
        assert_eq!(
            app.hits
                .iter()
                .filter(|hit| matches!(hit.target, HitTarget::Filter(_)))
                .count(),
            4
        );
        assert_eq!(
            app.hits
                .iter()
                .filter(|hit| matches!(hit.target, HitTarget::Action(_)))
                .count(),
            4
        );
    }

    #[test]
    fn no_pending_attention_is_neither_seen_nor_unseen() {
        let mut value = snapshot();
        value["observations"][0]["native"]["attention"] = json!("none");
        value["observations"][0]["native"]["permission_count"] = json!(0);
        value["observations"][0]["attention"]["pending"] = json!(false);
        let mut app = App::new(false, Language::English, Theme::Dark);
        app.apply_snapshot(value);
        let entries = app.inspector_entries();
        assert!(entries.contains(&Entry::Field("Attention", "None".into(), Tone::Muted)));
        let text = format!("{entries:?}");
        assert!(!text.contains("Unseen"));
        assert!(!text.contains("Seen"));
    }

    #[test]
    fn empty_attention_view_claims_nothing_without_current_evidence() {
        let mut value = snapshot();
        value["observations"][0]["attention"]["pending"] = json!(false);
        let mut app = App::new(false, Language::English, Theme::Dark);
        app.apply_snapshot(value.clone());
        app.filter = Filter::Attention;
        app.set_connection(true, None);
        assert_eq!(app.empty_list_text().0, "No pending requests.");
        app.set_connection(false, None);
        assert_eq!(app.empty_list_text().0, "No agents match this view.");
        value["observations"][0]["native"]["freshness"] = json!("stale");
        app.apply_snapshot(value);
        app.set_connection(true, None);
        assert_eq!(app.empty_list_text().0, "No agents match this view.");
        app.filter = Filter::All;
        app.clamp_selection_and_scroll();
        let entries = app.inspector_entries();
        assert!(entries.contains(&Entry::Field("Activity", "Working".into(), Tone::Muted)));
    }

    #[test]
    fn tiny_view_prefers_minimum_size_over_current_size() {
        let backend = TestBackend::new(24, 5);
        let mut terminal = Terminal::new(backend).unwrap();
        let mut app = App::new(false, Language::English, Theme::Dark);
        terminal.draw(|frame| app.draw(frame)).unwrap();
        let buffer = terminal.backend().buffer();
        let text = (0..5)
            .flat_map(|y| (0..24).map(move |x| (x, y)))
            .map(|cell| buffer.cell(cell).unwrap().symbol().to_owned())
            .collect::<String>();
        assert!(text.contains("Minimum"), "{text}");
        let narrow = draw_at(4, 9, false, Language::English);
        assert!(narrow.hits.iter().any(|hit| hit.target == HitTarget::Close));
    }

    fn screen(width: u16, height: u16, compact: bool) -> String {
        let backend = TestBackend::new(width, height);
        let mut terminal = Terminal::new(backend).unwrap();
        let mut app = App::new(compact, Language::English, Theme::Dark);
        app.apply_snapshot(snapshot());
        app.set_connection(true, None);
        app.set_native_available(true);
        app.details_open = true;
        terminal.draw(|frame| app.draw(frame)).unwrap();
        let buffer = terminal.backend().buffer();
        (0..height)
            .map(|y| {
                (0..width)
                    .map(|x| buffer.cell((x, y)).map(|cell| cell.symbol()).unwrap_or(" "))
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn the_header_counts_agents_needing_attention_in_column_windows() {
        let header = |language: Language, columns: bool| {
            let backend = TestBackend::new(120, 24);
            let mut terminal = Terminal::new(backend).unwrap();
            let mut app = App::new(false, language, Theme::Dark);
            let mut snapshot = snapshot();
            if columns {
                snapshot["observations"][0]["columns"] = json!(true);
            }
            app.apply_snapshot(snapshot);
            app.set_connection(true, None);
            app.set_native_available(true);
            terminal.draw(|frame| app.draw(frame)).unwrap();
            let buffer = terminal.backend().buffer();
            (0..3)
                .flat_map(|y| (0..120).map(move |x| (x, y)))
                .map(|cell| buffer.cell(cell).map(|cell| cell.symbol()).unwrap_or(" "))
                .collect::<String>()
        };
        assert!(header(Language::English, true).contains("Column windows: attention 1"));
        // A wide character leaves a blank cell after it.
        assert!(
            header(Language::Korean, true)
                .replace(' ', "")
                .contains("열window주의1")
        );
        assert!(!header(Language::English, false).contains("Column windows"));
    }

    /// Draws `app` and returns its rows with the terminal it was drawn on.
    fn rendered(app: &mut App, width: u16, height: u16) -> (Vec<String>, Terminal<TestBackend>) {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal.draw(|frame| app.draw(frame)).unwrap();
        let buffer = terminal.backend().buffer();
        let rows = (0..height)
            .map(|y| {
                (0..width)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect();
        (rows, terminal)
    }

    fn ready(compact: bool, language: Language, theme: Theme) -> App {
        let mut app = App::new(compact, language, theme);
        app.apply_snapshot(snapshot());
        app.set_connection(true, None);
        app.set_native_available(true);
        app
    }

    #[test]
    fn a_focused_disabled_control_shows_where_the_focus_is() {
        let mut value = snapshot();
        value["observations"][0]["attention"]["pending"] = json!(false);
        let mut app = App::new(false, Language::English, Theme::Dark);
        app.apply_snapshot(value);
        app.set_connection(true, None);
        assert!(!app.action_enabled(Action::MarkSeen));
        let palette = Palette::for_theme(Theme::Dark);
        let cell = |app: &mut App| {
            let (_, terminal) = rendered(app, 100, 30);
            let rect = app
                .hits
                .iter()
                .find(|hit| hit.target == HitTarget::Action(Action::MarkSeen))
                .unwrap()
                .rect;
            terminal.backend().buffer()[(rect.x, rect.y)].clone()
        };
        let idle = cell(&mut app);
        assert_eq!((idle.symbol(), idle.bg), (" ", palette.panel));
        app.focus = Focus::Actions;
        app.action_focus = 0;
        let focused = cell(&mut app);
        assert_eq!(focused.symbol(), "›");
        assert_eq!((focused.fg, focused.bg), (palette.muted, palette.raised));
    }

    #[test]
    fn the_terminal_theme_uses_the_host_colours_for_muted_and_raised() {
        let mut app = ready(false, Language::English, Theme::Terminal);
        let (rows, terminal) = rendered(&mut app, 100, 30);
        let buffer = terminal.backend().buffer();
        // The selected row is in reverse video with no colour of its own.
        let row = app
            .hits
            .iter()
            .find(|hit| matches!(hit.target, HitTarget::Row { .. }))
            .unwrap()
            .rect;
        for x in row.left()..row.right() {
            let cell = &buffer[(x, row.y)];
            assert!(cell.modifier.contains(Modifier::REVERSED));
            assert!(!cell.modifier.contains(Modifier::DIM));
            assert_eq!((cell.fg, cell.bg), (Color::Reset, Color::Reset));
        }
        // Muted text is the host's foreground, dimmed: the search hint.
        let (y, line) = rows
            .iter()
            .enumerate()
            .find(|(_, line)| line.contains("Search agents"))
            .unwrap();
        let x = line.chars().take_while(|c| *c != 'S').count() as u16;
        let cell = &buffer[(x, y as u16)];
        assert_eq!(cell.fg, Color::Reset);
        assert!(cell.modifier.contains(Modifier::DIM));
        // The fixed themes keep their colours and draw nothing reversed.
        let mut dark = ready(false, Language::English, Theme::Dark);
        let (_, terminal) = rendered(&mut dark, 100, 30);
        let buffer = terminal.backend().buffer();
        assert!(
            buffer
                .content()
                .iter()
                .all(|cell| !cell.modifier.intersects(Modifier::REVERSED | Modifier::DIM))
        );
        assert_eq!(
            Palette::for_theme(Theme::Light).accent_text,
            Color::Rgb(255, 255, 255)
        );
    }

    #[test]
    fn the_managed_inspector_shows_no_observation_time() {
        let mut app = ready(false, Language::English, Theme::Dark);
        let labels = |app: &App| {
            app.inspector_entries()
                .into_iter()
                .filter_map(|entry| match entry {
                    Entry::Field(label, _, _) => Some(label),
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        assert!(labels(&app).contains(&"Observed at"));
        app.set_managed();
        assert!(!labels(&app).contains(&"Observed at"));
        assert!(labels(&app).contains(&"Evidence"));
    }

    #[test]
    fn a_blocked_agent_reads_as_waiting_for_input() {
        let mut value = snapshot();
        value["observations"][0]["native"]["activity"] = json!("blocked");
        for (language, wanted) in [
            (Language::English, "Waiting for input"),
            (Language::Korean, "입력 대기"),
        ] {
            let mut app = App::new(false, language, Theme::Dark);
            app.set_managed();
            app.apply_snapshot(value.clone());
            app.set_connection(true, None);
            let row = app.selected().unwrap().clone();
            assert_eq!(app.row_state(&row, false), (wanted, Tone::Warn));
            assert!(app.inspector_entries().contains(&Entry::Field(
                tr(language, Text::Activity),
                wanted.into(),
                Tone::Warn
            )));
            // Waiting is not working: the filter and the prompt guard agree.
            assert_eq!(app.filter_counts()[2], 0);
            assert!(!app.action_enabled(Action::SendPrompt));
        }
    }

    #[test]
    fn a_narrow_row_keeps_the_identity_beside_a_waiting_agent() {
        let mut value = snapshot();
        value["observations"][0]["native"]["activity"] = json!("blocked");
        let drawn = |compact: bool, width: u16| {
            let mut app = App::new(compact, Language::English, Theme::Dark);
            app.set_managed();
            app.apply_snapshot(value.clone());
            app.set_connection(true, None);
            let (rows, _) = rendered(&mut app, width, 24);
            rows.join("\n")
        };
        for width in [28, 34] {
            let screen = drawn(true, width);
            // The long label left the identity 4 cells at 28 columns and
            // 10 at 34. The short one leaves room for all 11.
            let row = screen
                .lines()
                .find(|line| line.contains("› build_agent "))
                .unwrap_or_else(|| panic!("{width}: the identity was cut\n{screen}"));
            assert!(row.contains("Waiting"), "{width}\n{screen}");
            assert!(!screen.contains("Waiting for"), "{width}\n{screen}");
        }
        // A one-line row with room keeps the long label: at 90 columns the
        // list takes the whole width.
        let screen = drawn(false, 90);
        let row = screen
            .lines()
            .find(|line| line.contains("› build_agent "))
            .expect("the selected row");
        assert!(row.contains("Waiting for input"), "{row}");
    }

    #[test]
    fn the_context_menu_prints_no_key_for_details() {
        for managed in [false, true] {
            let mut app = ready(false, Language::English, Theme::Dark);
            app.managed = managed;
            app.overlay = Some(Overlay::Context);
            app.context_anchor = (10, 5);
            let (rows, _) = rendered(&mut app, 100, 40);
            let details = rows
                .iter()
                .find(|row| row.contains("│ Details"))
                .expect("Details is listed");
            assert!(!details.contains("Enter"), "{details}");
            let pane = rows
                .iter()
                .find(|row| row.contains("│ Go to pane"))
                .unwrap();
            assert!(pane.contains(" g │"), "{pane}");
        }
    }

    #[test]
    fn a_window_above_the_desk_keeps_the_search_cursor_away() {
        let mut app = ready(false, Language::English, Theme::Dark);
        app.focus = Focus::Search;
        app.search = "ab".into();
        app.search_cursor = 2;
        let (_, mut terminal) = rendered(&mut app, 100, 30);
        let field = app
            .hits
            .iter()
            .find(|hit| hit.target == HitTarget::Search)
            .unwrap()
            .rect;
        let cursor = terminal.get_cursor_position().unwrap();
        assert_eq!((cursor.x, cursor.y), (field.x + 2, field.y));
        app.modal_open = true;
        let (_, mut terminal) = rendered(&mut app, 100, 30);
        let cursor = terminal.get_cursor_position().unwrap();
        assert_ne!((cursor.x, cursor.y), (field.x + 2, field.y));
    }

    #[test]
    fn a_narrow_korean_sidebar_keeps_its_action_labels() {
        for width in [28, 31, 34] {
            let mut app = ready(true, Language::Korean, Theme::Dark);
            app.set_managed();
            let (rows, _) = rendered(&mut app, width, 20);
            let screen = rows.join("\n").replace(' ', "");
            for label in ["새로", "pane이동", "상세", "확장"] {
                assert!(screen.contains(label), "{width}: {label} missing\n{screen}");
            }
        }
    }

    #[test]
    fn narrow_inspector_wraps_instead_of_dropping_evidence() {
        let text = screen(34, 40, true);
        let joined = text
            .lines()
            .map(|line| line.trim_matches(|c: char| c == '│' || c.is_whitespace()))
            .collect::<Vec<_>>()
            .join(" ");
        assert!(joined.contains("foreground agent not verified"), "{text}");
    }

    #[test]
    fn wrap_respects_cell_width_and_breaks_long_words() {
        assert_eq!(wrap("alpha beta gamma", 10), vec!["alpha beta", "gamma"]);
        assert_eq!(wrap("한글한글한글", 4), vec!["한글", "한글", "한글"]);
        assert_eq!(wrap("abcdefghij", 4), vec!["abcd", "efgh", "ij"]);
        assert!(wrap("anything", 0).is_empty());
    }

    #[test]
    fn list_columns_align_identity_across_activity_labels() {
        let mut value = snapshot();
        let mut idle = value["observations"][0].clone();
        idle["id"] = json!("zz_idle");
        idle["native"]["activity"] = json!("idle");
        idle["attention"]["pending"] = json!(false);
        value["observations"].as_array_mut().unwrap().push(idle);
        let backend = TestBackend::new(80, 24);
        let mut terminal = Terminal::new(backend).unwrap();
        let mut app = App::new(false, Language::English, Theme::Dark);
        app.apply_snapshot(value);
        app.set_connection(true, None);
        terminal.draw(|frame| app.draw(frame)).unwrap();
        let buffer = terminal.backend().buffer();
        let column = |needle: &str| {
            (0..24).find_map(|y| {
                let line = (0..80)
                    .map(|x| buffer.cell((x, y)).unwrap().symbol().to_owned())
                    .collect::<String>();
                line.find(needle).map(|byte| line[..byte].chars().count())
            })
        };
        let working = column("Working  ").unwrap();
        let idle = column("Idle").unwrap();
        assert_eq!(working, idle, "activity column must align");
    }

    #[test]
    fn every_small_and_breakpoint_geometry_is_panic_free() {
        for width in 1..=105 {
            for height in 1..=25 {
                let backend = TestBackend::new(width, height);
                let mut terminal = Terminal::new(backend).unwrap();
                let mut app = App::new(width < 50, Language::English, Theme::Terminal);
                app.apply_snapshot(snapshot());
                terminal.draw(|frame| app.draw(frame)).unwrap();
                assert!(app.hits.iter().all(|hit| {
                    hit.rect.width > 0
                        && hit.rect.height > 0
                        && hit.rect.right() <= width
                        && hit.rect.bottom() <= height
                }));
            }
        }
    }

    #[test]
    #[ignore]
    fn bench_ui_draw_50_agents() {
        let mut observations = Vec::with_capacity(50);
        for index in 0..50 {
            let pending = index % 5 == 0;
            let activity = match index % 4 {
                0 => "blocked",
                1 => "working",
                2 => "idle",
                _ => "retrying",
            };
            observations.push(json!({
                "id": format!("agent-{index:02}-worker"),
                "source_id": "claude",
                "session_id": format!("ses_{index:08x}"),
                "pane_id": format!("%{index}"),
                "native": {
                    "exists": true,
                    "activity": activity,
                    "attention": if pending { "approval" } else { "none" },
                    "permission_count": u64::from(pending),
                    "question_count": 0,
                    "pending_count": 0,
                    "freshness": "fresh",
                    "observed_at_ms": 1_700_000_000_000u64 + index as u64,
                },
                "core": {
                    "process": "running",
                    "pty_generation": "1",
                    "freshness": "fresh",
                },
                "binding": "managed_reported",
                "frontend_verified": false,
                "attention": {
                    "revision": format!("rev-{index}"),
                    "acknowledged": false,
                    "pending": pending,
                    "available": pending,
                },
            }));
        }
        let snap = json!({"epoch": "boot-1", "revision": "1", "observations": observations});
        let mut app = App::new(false, Language::English, Theme::Dark);
        app.set_managed();
        app.set_connection(true, None);
        app.set_native_available(true);
        app.apply_snapshot(snap);
        app.search = "worker".into();

        let backend = TestBackend::new(120, 40);
        let mut terminal = Terminal::new(backend).unwrap();
        // Warm up.
        for _ in 0..20 {
            terminal.draw(|frame| app.draw(frame)).unwrap();
        }
        let frames = 2000usize;
        let start = std::time::Instant::now();
        for index in 0..frames {
            app.hover = Some(HitTarget::Row {
                id: format!("agent-{:02}-worker", index % 50),
                revision: format!("rev-{}", index % 50),
            });
            terminal.draw(|frame| app.draw(frame)).unwrap();
        }
        let elapsed = start.elapsed();
        eprintln!(
            "BENCH_WIDE_50_DRAW: total_ms={:.2} us_per_frame={:.2}",
            elapsed.as_secs_f64() * 1000.0,
            elapsed.as_secs_f64() * 1_000_000.0 / frames as f64
        );
    }

    #[test]
    fn a_new_group_header_is_visible_when_the_entire_list_fits() {
        let mut app = draw_at(120, 40, false, Language::English);
        app.set_groups(Some(vec![Group {
            key: "project/a".into(),
            label: "Project".into(),
            detail: String::new(),
            agent_ids: vec!["build_agent".into()],
            collapsed: false,
            pinned: false,
            orphan: false,
            unresolved: false,
            revision: 1,
        }]));
        let (lines, _) = rendered(&mut app, 120, 40);
        assert_eq!(app.list_scroll, 0);
        assert!(lines.iter().any(|line| line.contains("Project")));
    }

    #[test]
    fn explicit_group_navigation_reveals_a_two_line_row_after_short_rows() {
        let mut data = snapshot();
        let base = data["observations"][0].clone();
        data["observations"] = serde_json::Value::Array(
            (0..8)
                .map(|i| {
                    let mut row = base.clone();
                    row["id"] = json!(format!("agent-{i}"));
                    row["attention"]["pending"] = json!(i >= 4);
                    row
                })
                .collect(),
        );
        let mut app = App::new(false, Language::English, Theme::Dark);
        app.managed = true;
        app.apply_snapshot(data);
        app.set_groups(Some(vec![Group {
            key: "project/a".into(),
            label: "Project".into(),
            detail: String::new(),
            agent_ids: (0..8).map(|i| format!("agent-{i}")).collect(),
            collapsed: false,
            pinned: false,
            orphan: false,
            unresolved: false,
            revision: 1,
        }]));
        app.select_id("agent-3");
        let mut terminal = Terminal::new(TestBackend::new(40, 7)).unwrap();
        let draw = |app: &mut App, terminal: &mut Terminal<TestBackend>| {
            app.last_area = Rect::new(0, 0, 40, 7);
            app.hits.clear();
            terminal
                .draw(|frame| {
                    app.draw_list(
                        frame,
                        Rect::new(0, 0, 40, 7),
                        Palette::for_theme(Theme::Dark),
                        true,
                    )
                })
                .unwrap();
        };
        draw(&mut app, &mut terminal);
        app.handle(
            crossterm::event::Event::Key(crossterm::event::KeyEvent::new(
                crossterm::event::KeyCode::Down,
                crossterm::event::KeyModifiers::NONE,
            )),
            std::time::Instant::now(),
        );
        draw(&mut app, &mut terminal);
        assert_eq!(app.active_agent_id(), Some("agent-4"));
        let hit = app
            .hits
            .iter()
            .find(|hit| matches!(&hit.target, HitTarget::Row {id, ..} if id == "agent-4"))
            .expect("selected row must be visible");
        assert_eq!(hit.rect.height, 2);
        assert!(hit.rect.bottom() <= 6);
    }

    #[test]
    fn passive_group_refresh_preserves_scrolled_anchor_through_narrow_draw() {
        for width in [28, 120] {
            let mut data = snapshot();
            let base = data["observations"][0].clone();
            data["observations"] = serde_json::Value::Array(
                (0..20)
                    .map(|i| {
                        let mut row = base.clone();
                        row["id"] = json!(format!("agent-{i:02}"));
                        row
                    })
                    .collect(),
            );
            let mut app = App::new(false, Language::English, Theme::Dark);
            app.apply_snapshot(data.clone());
            let groups = vec![Group {
                key: "project/a".into(),
                label: "Project".into(),
                detail: String::new(),
                agent_ids: (0..20).map(|i| format!("agent-{i:02}")).collect(),
                collapsed: false,
                pinned: false,
                orphan: false,
                unresolved: false,
                revision: 1,
            }];
            app.set_groups(Some(groups.clone()));
            rendered(&mut app, width, 14);
            app.list_scroll = 8;
            rendered(&mut app, width, 14);
            let anchor = app.list_row_key(&app.visual_rows()[app.list_scroll]);
            data["revision"] = json!("2");
            app.apply_snapshot(data);
            app.set_groups(Some(groups));
            rendered(&mut app, width, 14);
            assert_eq!(
                app.list_row_key(&app.visual_rows()[app.list_scroll]),
                anchor,
                "width {width}"
            );
        }
    }

    #[test]
    fn narrow_group_header_and_inspector_stay_bounded() {
        let backend = TestBackend::new(28, 12);
        let mut terminal = Terminal::new(backend).unwrap();
        let mut app = App::new(true, Language::Korean, Theme::Dark);
        app.apply_snapshot(snapshot());
        app.set_groups(Some(vec![Group {
            key: "local/project/very-long-stable-key".into(),
            label: "매우 긴 프로젝트 표시 이름".into(),
            detail: "/a/very/long/project/path/that/must/wrap".into(),
            agent_ids: vec!["build_agent".into()],
            collapsed: true,
            pinned: true,
            orphan: false,
            unresolved: true,
            revision: 9,
        }]));
        terminal.draw(|frame| app.draw(frame)).unwrap();
        assert!(
            app.hits
                .iter()
                .all(|hit| { hit.rect.right() <= 28 && hit.rect.bottom() <= 12 })
        );
        assert!(app.hits.iter().any(|hit| matches!(
            &hit.target,
            HitTarget::Group { key, revision }
                if key == "local/project/very-long-stable-key" && *revision == 9
        )));
    }

    fn many_rows(count: usize) -> serde_json::Value {
        let mut data = snapshot();
        let base = data["observations"][0].clone();
        data["observations"] = serde_json::Value::Array(
            (0..count)
                .map(|index| {
                    let mut row = base.clone();
                    row["id"] = json!(format!("agent-{index:02}"));
                    row
                })
                .collect(),
        );
        data
    }

    #[test]
    fn density_changes_agent_height_but_never_group_header_height() {
        let mut app = App::new(false, Language::English, Theme::Dark);
        app.apply_snapshot(many_rows(12));
        app.set_groups(Some(vec![Group {
            key: "project/a".into(),
            label: "Project".into(),
            detail: String::new(),
            agent_ids: (0..12).map(|index| format!("agent-{index:02}")).collect(),
            collapsed: false,
            pinned: false,
            orphan: false,
            unresolved: false,
            revision: 1,
        }]));
        // M09 preserves the pre-group top agent at index 1. This geometry
        // test intentionally starts at the header to measure both row kinds.
        app.list_scroll = 0;

        app.set_density(Density::Comfortable);
        rendered(&mut app, 80, 24);
        let comfortable_page = app.list_page;
        assert!(
            app.hits.iter().any(|hit| {
                matches!(&hit.target, HitTarget::Group { .. }) && hit.rect.height == 1
            })
        );
        assert!(
            app.hits.iter().any(|hit| {
                matches!(&hit.target, HitTarget::Row { .. }) && hit.rect.height == 2
            })
        );

        app.set_density(Density::Dense);
        rendered(&mut app, 80, 24);
        assert!(app.list_page > comfortable_page);
        assert!(
            app.hits.iter().any(|hit| {
                matches!(&hit.target, HitTarget::Group { .. }) && hit.rect.height == 1
            })
        );
        assert!(
            app.hits.iter().any(|hit| {
                matches!(&hit.target, HitTarget::Row { .. }) && hit.rect.height == 1
            })
        );
    }

    #[test]
    fn passive_scroll_keeps_an_offscreen_selection_until_explicit_navigation() {
        let mut app = App::new(false, Language::English, Theme::Dark);
        app.apply_snapshot(many_rows(12));
        app.set_groups(Some(vec![Group {
            key: "project/a".into(),
            label: "Project".into(),
            detail: String::new(),
            agent_ids: (0..12).map(|index| format!("agent-{index:02}")).collect(),
            collapsed: false,
            pinned: false,
            orphan: false,
            unresolved: false,
            revision: 1,
        }]));
        app.set_density(Density::Comfortable);
        app.list_page = 0;
        app.restore_scroll(6);
        rendered(&mut app, 80, 18);
        assert_eq!(app.list_scroll, 6);
        assert_eq!(app.active_agent_id(), Some("agent-00"));
        assert!(app.pending_scroll_restore.is_none());
        assert!(
            !app.hits
                .iter()
                .any(|hit| matches!(&hit.target, HitTarget::Row { id, .. } if id == "agent-00"))
        );

        assert!(app.select_id("agent-00"));
        rendered(&mut app, 80, 18);
        assert_eq!(app.list_scroll, 1);
        let selected = app
            .hits
            .iter()
            .find(|hit| matches!(&hit.target, HitTarget::Row { id, .. } if id == "agent-00"))
            .expect("explicit selection is visible");
        assert_eq!(selected.rect.height, 2);
    }

    #[test]
    fn persistence_status_is_stable_in_normal_and_narrow_footers() {
        let mut english = ready(false, Language::English, Theme::Dark);
        english.persistence_status = Some(("View: terminal abcdef".into(), false));
        let (rows, _) = rendered(&mut english, 80, 24);
        assert!(rows.iter().any(|row| row.contains("View: terminal abcdef")));

        let mut korean = ready(true, Language::Korean, Theme::Dark);
        korean.persistence_status = Some(("보기: 이 데스크에만".into(), true));
        korean.endpoint_line = Some(("서버 온라인".into(), false));
        let (rows, _) = rendered(&mut korean, 32, 12);
        let status = rows
            .iter()
            .map(|row| row.replace(' ', ""))
            .find(|row| row.contains("보기:이데스크에만"))
            .expect("narrow footer prioritizes persistence status");
        assert!(status.find("보기").unwrap() < status.find("서버").unwrap_or(usize::MAX));

        korean.toast = Some("작업을 저장했습니다".into());
        let (rows, _) = rendered(&mut korean, 32, 12);
        assert!(
            rows.iter()
                .map(|row| row.replace(' ', ""))
                .any(|row| row.contains("작업을저장했습니다"))
        );
    }
}
