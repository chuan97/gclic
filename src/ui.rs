//! Small drawing helpers shared by the panels.

use crate::accent::Accent;
use crate::git::{DiffSource, FileEntry, Lines};
use ratatui::Frame;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Clear};
use std::cell::Cell;

/// The selected row's background: the editor's, inside Neovim, which its
/// plugin passes in `$GCLIC_SELECTED_BG` as `#rrggbb`, so gclic looks like
/// the colour scheme around it, or else a grey that suits dark terminals.
/// The grey in tests, wherever they run.
pub fn selected_bg() -> Color {
    static COLOR: std::sync::OnceLock<Color> = std::sync::OnceLock::new();
    *COLOR.get_or_init(|| {
        let editor = (!cfg!(test))
            .then(|| std::env::var("GCLIC_SELECTED_BG").ok())
            .flatten()
            .and_then(|value| crate::accent::parse_hex(value.trim()));
        match editor {
            Some((r, g, b)) => Color::Rgb(r, g, b),
            None => GREY_BG,
        }
    })
}

/// gclic's own selection, and the diff's active line everywhere, which a
/// list's selection colour would drown in a colour scheme's.
pub const GREY_BG: Color = Color::Indexed(237);

/// gclic's one accent, for what's focused or selected, where to type, and
/// headings: cyan, or inside Neovim the colour its floating windows are
/// outlined in, or its text's, so gclic reads as the editor's own.
pub fn accent() -> Color {
    crate::theme::ui_colors()
        .focused_border
        .unwrap_or(Color::Cyan)
}

thread_local! {
    /// The repo's colour, for `here` and `border`. Only the thread that draws
    /// has one.
    static REPO_COLOR: Cell<Option<Accent>> = const { Cell::new(None) };
}

/// Sets the repo's colour, for the showing tab and the panes' outlines. With
/// None they're in the accent, and grey where not focused.
pub fn set_repo_color(color: Option<Accent>) {
    REPO_COLOR.set(color);
}

/// Where the user is, the focused pane's outline and the showing tab: in the
/// repo's colour, inside Neovim too, or with the bar off the accent.
pub fn here() -> Color {
    let repo = REPO_COLOR.get().map(|color| color.color());
    repo.unwrap_or_else(accent)
}

/// What a pane's border is drawn in: the repo's colour, dimmed unless it's
/// focused, as Neovim's plugin has the lines between windows. With the bar
/// off, the accent, and the editor's colour or grey where not focused.
pub fn border(focused: bool) -> Color {
    if focused {
        here()
    } else {
        let repo = REPO_COLOR.get().map(|color| color.dimmed());
        repo.or(crate::theme::ui_colors().border).unwrap_or(DIM)
    }
}

pub fn added() -> Color {
    crate::theme::ui_colors().added.unwrap_or(Color::Green)
}

pub fn removed() -> Color {
    crate::theme::ui_colors().removed.unwrap_or(Color::Red)
}

pub fn error() -> Color {
    crate::theme::ui_colors().error.unwrap_or(Color::Red)
}

pub fn warning() -> Color {
    crate::theme::ui_colors().warning.unwrap_or(Color::Yellow)
}

pub const DIM: Color = Color::DarkGray;

/// A list's row, highlighted if it's the selected one: on the selection's
/// background, so the row stays marked when the list isn't focused, and bold
/// while it is.
pub fn selected(line: Line<'_>, selected: bool, focused: bool) -> Line<'_> {
    match (selected, focused) {
        (false, _) => line,
        (true, false) => line.style(Style::default().bg(selected_bg())),
        (true, true) => line.style(
            Style::default()
                .bg(selected_bg())
                .add_modifier(Modifier::BOLD),
        ),
    }
}
/// What a set of changes adds and removes together: the files' counts summed,
/// binary only if they all are, and unknown if none is known.
pub fn total_lines(lines: impl IntoIterator<Item = Lines>) -> Lines {
    let mut total = Lines::Unknown;
    for lines in lines {
        total = match (total, lines) {
            (
                Lines::Counted { added, removed },
                Lines::Counted {
                    added: a,
                    removed: r,
                },
            ) => Lines::Counted {
                added: added + a,
                removed: removed + r,
            },
            (Lines::Counted { .. }, _) => total,
            (_, Lines::Counted { .. }) => lines,
            (Lines::Binary, _) | (_, Lines::Binary) => Lines::Binary,
            _ => Lines::Unknown,
        };
    }
    total
}

/// `+12 −3`, in green and red, leaving out a side that's 0. Nothing for
/// lines not known, and "binary" for a binary file.
pub fn line_count_spans(lines: Lines) -> Vec<Span<'static>> {
    let (added, removed) = match lines {
        Lines::Unknown => return Vec::new(),
        Lines::Binary => return vec![Span::styled("binary", Style::default().fg(DIM))],
        Lines::Counted { added, removed } => (added, removed),
    };
    let mut spans = Vec::new();
    if added > 0 {
        spans.push(Span::styled(
            format!("+{added}"),
            Style::default().fg(self::added()),
        ));
    }
    if removed > 0 {
        if added > 0 {
            spans.push(Span::raw(" "));
        }
        spans.push(Span::styled(
            format!("−{removed}"),
            Style::default().fg(self::removed()),
        ));
    }
    spans
}

/// `text` cut to `width` characters, ending in `…` where it was cut.
pub fn shorten(text: &str, width: usize) -> String {
    if text.chars().count() <= width {
        return text.to_string();
    }
    if width == 0 {
        return String::new();
    }
    let kept: String = text.chars().take(width.saturating_sub(1)).collect();
    format!("{kept}…")
}

/// `text` cut to `width` characters by taking from its middle, which `…`
/// marks, so both ends show: a branch's prefix and what tells it apart.
pub fn shorten_middle(text: &str, width: usize) -> String {
    let length = text.chars().count();
    if length <= width {
        return text.to_string();
    }
    if width <= 1 {
        return "…".chars().take(width).collect();
    }
    let kept = width - 1;
    let head: String = text.chars().take(kept.div_ceil(2)).collect();
    let tail: String = text.chars().skip(length - kept / 2).collect();
    format!("{head}…{tail}")
}

/// The fewest characters worth showing of a span that can go altogether.
const FEWEST_KEPT: usize = 6;

/// `line` made to fit in `width` columns, so what's at its end, like line
/// counts or an author, still shows. Each `(span, keep)` in `shrinkable` is
/// cut short in turn, as far as needed, down to `keep` characters after its
/// leading spaces. A span allowed to keep nothing goes, spaces and all, once
/// there's only room for too little of it to read.
pub fn fit<'a>(line: Line<'a>, shrinkable: &[(usize, usize)], width: usize) -> Line<'a> {
    fit_with(line, shrinkable, width, shorten)
}

/// The same as `fit`, cutting each span from its middle instead, so both its
/// ends still show, as for a path, where both the start and the last folders
/// say where it is.
pub fn fit_middle<'a>(line: Line<'a>, shrinkable: &[(usize, usize)], width: usize) -> Line<'a> {
    fit_with(line, shrinkable, width, shorten_middle)
}

fn fit_with<'a>(
    mut line: Line<'a>,
    shrinkable: &[(usize, usize)],
    width: usize,
    cut: fn(&str, usize) -> String,
) -> Line<'a> {
    for &(index, keep) in shrinkable {
        let over = line.width().saturating_sub(width);
        if over == 0 {
            break;
        }
        let Some(span) = line.spans.get_mut(index) else {
            continue;
        };
        let text = span.content.as_ref();
        let text_start = text.len() - text.trim_start_matches(' ').len();
        let (gap, text) = text.split_at(text_start);
        let length = text.chars().count();
        let room = length.saturating_sub(over).max(keep);
        if room >= length {
            continue;
        }
        span.content = if keep == 0 && room < FEWEST_KEPT {
            String::new()
        } else {
            format!("{gap}{}", cut(text, room))
        }
        .into();
    }
    line
}

/// `line`, then the lines its change adds and removes, two spaces after.
pub fn with_line_counts(mut line: Line<'_>, lines: Lines) -> Line<'_> {
    let counts = line_count_spans(lines);
    if !counts.is_empty() {
        line.spans.push(Span::raw("  "));
        line.spans.extend(counts);
    }
    line
}

/// A list of files' changes in all: `+34 −41 · 2 files`.
pub fn files_summary(files: &[FileEntry]) -> Vec<Span<'static>> {
    let mut spans = line_count_spans(total_lines(files.iter().map(|file| file.lines)));
    if !spans.is_empty() {
        spans.push(Span::styled(" · ", Style::default().fg(DIM)));
    }
    let noun = if files.len() == 1 { "file" } else { "files" };
    spans.push(Span::styled(
        format!("{} {noun}", files.len()),
        Style::default().fg(DIM),
    ));
    spans
}

/// `gg` to go to the top, the same everywhere: the first g waits, kept in
/// `pending`, and the second comes back as the one g to handle. Any other key
/// after a g is dropped. None while there's no key to handle yet. The panes
/// wait for theirs in the app, as their g also starts gc and gC.
pub fn gg(pending: &mut bool, key: KeyEvent) -> Option<KeyEvent> {
    let is_g = key.code == KeyCode::Char('g') && key.modifiers.is_empty();
    if std::mem::take(pending) {
        return is_g.then_some(key);
    }
    if is_g {
        *pending = true;
        return None;
    }
    Some(key)
}

/// Typing into `text`, the same in every search and text box: a character
/// typed without ctrl goes at the end, and backspace takes the last one off.
/// Whether `key` was one of those, so that the text may have changed.
pub fn type_into(text: &mut String, key: KeyEvent) -> bool {
    match key.code {
        KeyCode::Backspace => {
            text.pop();
            true
        }
        KeyCode::Char(ch) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
            text.push(ch);
            true
        }
        _ => false,
    }
}

/// A cursor in a list, and the scroll that keeps it on screen. j and k stop
/// at the ends, as in a Vim buffer, and gg and G go to them, the same in
/// every list.
#[derive(Default)]
pub struct Cursor {
    pub index: usize,
    /// The first row drawn.
    scroll: usize,
}

impl Cursor {
    pub fn down(&mut self, len: usize) {
        self.index = below(self.index, len);
    }

    pub fn up(&mut self) {
        self.index = above(self.index);
    }

    /// Moves with j/k and the arrows, stopping at the ends, and g/G, in a list
    /// of `len`.
    /// Whether the key was one of them.
    pub fn handle_key(&mut self, key: KeyEvent, len: usize) -> bool {
        match key.code {
            KeyCode::Char('j') | KeyCode::Down => self.down(len),
            KeyCode::Char('k') | KeyCode::Up => self.up(),
            KeyCode::Char('g') => self.index = 0,
            KeyCode::Char('G') => self.index = len.saturating_sub(1),
            _ => return false,
        }
        true
    }

    /// Keeps the cursor in a list of `len`, as after it got shorter.
    pub fn clamp(&mut self, len: usize) {
        self.index = self.index.min(len.saturating_sub(1));
    }

    /// The first row to draw, `height` rows high, for the cursor's `row` to
    /// show, scrolling as little as possible. The row differs from the index
    /// where headings go between the items.
    pub fn scroll_to(&mut self, row: usize, height: usize) -> usize {
        self.scroll = keep_visible(self.scroll, row, height);
        self.scroll
    }

    /// The positions one key away in a list of `len`, most likely first: the
    /// cursor's, then where j, k, g and G lead. Used to prefetch diffs.
    pub fn one_key_away(&self, len: usize) -> Vec<usize> {
        one_key_away(self.index, len)
    }
}

/// Scrolling through text taller than its area, as the help, a `:git`
/// command's output and a commit's details do. How far it can go is known
/// once drawn, from `fit`.
#[derive(Default)]
pub struct Scroll {
    /// The first line shown.
    offset: usize,
    /// Rows of text on screen.
    page: usize,
    /// The furthest it can scroll.
    max: usize,
}

impl Scroll {
    /// Scrolled to the end, as a log opens, to its newest lines.
    pub fn at_end() -> Scroll {
        Scroll {
            offset: usize::MAX,
            ..Scroll::default()
        }
    }

    pub fn offset(&self) -> usize {
        self.offset
    }

    /// Scrolls with j/k and the arrows, ctrl-d/u by half a page, and g/G to
    /// the ends. False for any other key.
    pub fn handle_key(&mut self, key: KeyEvent) -> bool {
        let half_page = (self.page / 2).max(1);
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Char('j') | KeyCode::Down => self.offset = (self.offset + 1).min(self.max),
            KeyCode::Char('k') | KeyCode::Up => self.offset = self.offset.saturating_sub(1),
            KeyCode::Char('d') if ctrl => self.offset = (self.offset + half_page).min(self.max),
            KeyCode::Char('u') if ctrl => self.offset = self.offset.saturating_sub(half_page),
            KeyCode::Char('g') => self.offset = 0,
            KeyCode::Char('G') => self.offset = self.max,
            _ => return false,
        }
        true
    }

    /// Takes the rows on screen, `page`, and the text's, `total`, as drawn,
    /// keeping the offset within them.
    pub fn fit(&mut self, page: usize, total: usize) {
        self.page = page;
        self.max = total.saturating_sub(page);
        self.offset = self.offset.min(self.max);
    }
}

/// A popup of text that scrolls when it doesn't fit, such as the help: drawn
/// over what's at `popup`, in `block`, whose bottom border says how to
/// scroll it and that any other key closes it.
pub fn text_popup(
    frame: &mut Frame,
    popup: Rect,
    block: Block,
    lines: Vec<Line>,
    scroll: &mut Scroll,
) {
    scroll.fit(popup.height.saturating_sub(2) as usize, lines.len());
    let room = popup.width.saturating_sub(2);
    let closing = if scroll.max > 0 {
        key_hints(
            &[("j/k", "scroll"), ("any other key", "closes")],
            None,
            room,
        )
    } else {
        key_hints(&[("any key", "closes")], None, room)
    };
    frame.render_widget(Clear, popup);
    let block = block.title_bottom(closing);
    let inner = block.inner(popup);
    frame.render_widget(block, popup);
    render_lines(
        frame,
        inner,
        lines.into_iter().skip(scroll.offset).collect(),
    );
}

/// The colour of keys wherever they're listed: popups and the help.
pub const KEY: Color = Color::Yellow;

/// A key and what it does, as the status line and the popups list them. An
/// empty key is for words with no key, as in "type to filter".
pub type Hint<'a> = (&'a str, &'a str);

/// Enter on a file shows its diff, or moves into the diff if it's the one
/// showing, `shown`.
pub fn enter_diff_hint(
    selected: Option<DiffSource>,
    shown: Option<&DiffSource>,
) -> Option<Hint<'static>> {
    let selected = selected?;
    Some(if shown == Some(&selected) {
        ("enter", "focus diff")
    } else {
        ("enter", "diff")
    })
}

/// Keys and what they do, for a popup's bottom border: keys in `KEY` and
/// actions in the normal colour. The key for the action named `danger`, if
/// any, is bold red instead, as it's the key that's about to be pressed.
///
/// Those that don't fit in `room` columns, between the border's corners, are
/// left out, the last ones first. So the key that matters most goes first and
/// `esc` last, as it closes anything and is the one to guess.
pub fn key_hints(hints: &[Hint], danger: Option<&str>, room: u16) -> Line<'static> {
    let fitting = (1..=hints.len())
        .rev()
        .find(|&count| all_key_hints(&hints[..count], danger).width() <= room as usize)
        .unwrap_or(hints.len().min(1));
    all_key_hints(&hints[..fitting], danger)
}

/// `key_hints`, whether or not they fit.
fn all_key_hints(hints: &[Hint], danger: Option<&str>) -> Line<'static> {
    // Nothing at all, as even padding would cut into the border.
    if hints.is_empty() {
        return Line::default();
    }
    let mut spans = vec![Span::raw(" ")];
    for (i, (key, action)) in hints.iter().enumerate() {
        if i > 0 {
            spans.push(Span::styled(" · ", Style::default().fg(DIM)));
        }
        let key_style = if danger == Some(*action) {
            Style::default().fg(error()).add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(KEY)
        };
        spans.push(Span::styled(key.to_string(), key_style));
        // Reset rather than left unset, as a border's colour would show through.
        spans.push(Span::styled(
            format!(" {action}"),
            Style::default().fg(Color::Reset),
        ));
    }
    spans.push(Span::raw(" "));
    Line::from(spans).right_aligned()
}

/// A pane's outline and title.
pub fn panel(title: String, focused: bool) -> Block<'static> {
    outlined(title, border(focused))
}

/// A popup's outline and title: in the accent rather than the repo's colour,
/// which could be a red like an error's, or the yellow of its keys.
pub fn popup(title: String) -> Block<'static> {
    outlined(title, accent())
}

fn outlined(title: String, color: Color) -> Block<'static> {
    Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(color))
        .title(title)
}

/// The scroll offset that keeps `selected` on screen, moving as little as possible.
pub fn keep_visible(scroll: usize, selected: usize, height: usize) -> usize {
    if selected < scroll {
        selected
    } else if selected >= scroll + height {
        selected + 1 - height
    } else {
        scroll
    }
}

/// The position after `index` in a list of `len`, staying on the last.
pub fn below(index: usize, len: usize) -> usize {
    (index + 1).min(len.saturating_sub(1))
}

/// The position before `index`, staying on the first.
pub fn above(index: usize) -> usize {
    index.saturating_sub(1)
}

/// The next position among `len` places to cycle through, as panes and
/// tabs are, wrapping past the end to the start.
pub fn next_index(index: usize, len: usize) -> usize {
    if index + 1 >= len { 0 } else { index + 1 }
}

/// The previous position among `len` places to cycle through, wrapping past
/// the start to the end.
pub fn previous_index(index: usize, len: usize) -> usize {
    if index == 0 {
        len.saturating_sub(1)
    } else {
        index - 1
    }
}

/// The positions one key away in a list of `len`, most likely first: the
/// selected one, then where j, k, g and G lead. Used to prefetch diffs.
fn one_key_away(selected: usize, len: usize) -> Vec<usize> {
    if len == 0 {
        return Vec::new();
    }
    let mut positions = Vec::new();
    let candidates = [selected, below(selected, len), above(selected), 0, len - 1];
    for position in candidates {
        if !positions.contains(&position) {
            positions.push(position);
        }
    }
    positions
}

/// Draws `lines` one per row. Unlike a Paragraph, a line's background style
/// fills its whole row, which is what makes a selection bar span the panel.
pub fn render_lines(frame: &mut Frame, area: Rect, lines: Vec<Line>) {
    for (i, line) in lines.into_iter().take(area.height as usize).enumerate() {
        let row = Rect {
            y: area.y + i as u16,
            height: 1,
            ..area
        };
        frame.render_widget(line, row);
    }
}

/// A line of text broken into lines of at most `width` characters, at
/// spaces where it can be.
pub fn wrap(text: &str, width: usize) -> Vec<String> {
    let width = width.max(10);
    let mut lines = Vec::new();
    let mut line = String::new();
    for word in text.split(' ') {
        let mut word = word.to_string();
        // A word too long for a line of its own is cut.
        while word.chars().count() > width {
            if !line.is_empty() {
                lines.push(std::mem::take(&mut line));
            }
            let cut = word
                .char_indices()
                .nth(width)
                .map_or(word.len(), |(i, _)| i);
            lines.push(word[..cut].to_string());
            word = word[cut..].to_string();
        }
        let needed = if line.is_empty() {
            word.chars().count()
        } else {
            line.chars().count() + 1 + word.chars().count()
        };
        if needed > width && !line.is_empty() {
            lines.push(std::mem::take(&mut line));
        }
        if !line.is_empty() {
            line.push(' ');
        }
        line.push_str(&word);
    }
    lines.push(line);
    lines
}

pub fn centered(area: Rect, width: u16, height: u16) -> Rect {
    let width = width.min(area.width);
    let height = height.min(area.height);
    Rect {
        x: area.x + (area.width - width) / 2,
        y: area.y + (area.height - height) / 2,
        width,
        height,
    }
}

/// The colour of a file's status letter: the editor's git colours inside
/// Neovim, or as VS Code's Dark Modern theme colours files in its git panel.
/// The letters stay git's own.
pub fn status_color(status: char) -> Color {
    let theme = crate::theme::ui_colors();
    let editor = match status {
        'A' | '?' => theme.added,
        'D' => theme.removed,
        'U' => theme.error,
        _ => theme.changed,
    };
    if let Some(color) = editor {
        return color;
    }
    match status {
        'A' => Color::Rgb(0x81, 0xB8, 0x8B), // added
        '?' => Color::Rgb(0x73, 0xC9, 0x91), // untracked
        'D' => Color::Rgb(0xC7, 0x4E, 0x39), // deleted
        'U' => Color::Rgb(0xE4, 0x67, 0x6B), // conflicted
        _ => Color::Rgb(0xE2, 0xC0, 0x8D),   // modified, and anything else
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_wraps_at_spaces_and_cuts_words_too_long_for_a_line() {
        assert_eq!(
            wrap("Is thirty seconds enough", 12),
            ["Is thirty", "seconds", "enough"]
        );
        assert_eq!(wrap("", 12), [""]);
        assert_eq!(
            wrap("a abcdefghijklmnop b", 10),
            ["a", "abcdefghij", "klmnop b"]
        );
    }

    #[test]
    fn moving_in_a_list_stops_at_both_ends() {
        assert_eq!(below(1, 3), 2);
        assert_eq!(below(2, 3), 2);
        assert_eq!(above(1), 0);
        assert_eq!(above(0), 0);
        assert_eq!(below(0, 0), 0);
    }

    #[test]
    fn cycling_wraps_around_both_ends() {
        assert_eq!(next_index(0, 3), 1);
        assert_eq!(next_index(2, 3), 0);
        assert_eq!(previous_index(1, 3), 0);
        assert_eq!(previous_index(0, 3), 2);
    }

    #[test]
    fn key_hints_colour_keys_and_the_dangerous_action() {
        let line = key_hints(
            &[("enter", "discard"), ("esc", "cancel")],
            Some("discard"),
            80,
        );
        let text: String = line
            .spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect();
        assert_eq!(text, " enter discard · esc cancel ");
        let style_of = |content: &str| {
            line.spans
                .iter()
                .find(|s| s.content == content)
                .unwrap()
                .style
        };
        assert_eq!(style_of("enter").fg, Some(Color::Red));
        assert_eq!(style_of("esc").fg, Some(KEY));
        assert_eq!(style_of(" discard").fg, Some(Color::Reset));
        assert_eq!(style_of(" cancel").fg, Some(Color::Reset));
    }

    #[test]
    fn key_hints_without_room_go_from_the_last() {
        let hints = [("enter", "apply"), ("d", "drop"), ("esc", "close")];
        let shown = |room| {
            let line = key_hints(&hints, None, room);
            line.spans.iter().map(|s| s.content.as_ref()).collect()
        };
        let all: String = shown(34);
        assert_eq!(all, " enter apply · d drop · esc close ");
        let without_esc: String = shown(33);
        assert_eq!(without_esc, " enter apply · d drop ");
        // The first stays, however narrow.
        let first: String = shown(5);
        assert_eq!(first, " enter apply ");
    }

    #[test]
    fn no_hints_leave_the_border_whole() {
        assert_eq!(key_hints(&[], None, 80).width(), 0);
    }

    #[test]
    fn one_key_away_lists_each_position_once_most_likely_first() {
        assert_eq!(one_key_away(2, 10), [2, 3, 1, 0, 9]);
        assert_eq!(one_key_away(0, 3), [0, 1, 2]);
        assert!(one_key_away(0, 0).is_empty());
    }

    #[test]
    fn moving_in_an_empty_list_stays_at_zero() {
        assert_eq!(next_index(0, 0), 0);
        assert_eq!(previous_index(0, 0), 0);
        let mut cursor = Cursor::default();
        for key in ['j', 'k', 'g', 'G'] {
            assert!(cursor.handle_key(KeyEvent::from(KeyCode::Char(key)), 0));
            assert_eq!(cursor.index, 0);
        }
    }

    #[test]
    fn totals_add_the_known_counts_and_ignore_the_rest() {
        let counted = |added, removed| Lines::Counted { added, removed };
        assert_eq!(
            total_lines([counted(3, 1), Lines::Binary, counted(2, 0)]),
            counted(5, 1)
        );
        assert_eq!(total_lines([Lines::Binary, Lines::Unknown]), Lines::Binary);
        assert_eq!(total_lines([]), Lines::Unknown);
    }

    #[test]
    fn shortening_ends_in_an_ellipsis_only_when_cut() {
        assert_eq!(shorten("fix the bug", 20), "fix the bug");
        assert_eq!(shorten("fix the bug", 7), "fix th…");
        assert_eq!(shorten("fix", 0), "");
    }

    #[test]
    fn shortening_in_the_middle_keeps_both_ends() {
        assert_eq!(shorten_middle("feature", 20), "feature");
        assert_eq!(shorten_middle("feature/login", 7), "fea…gin");
        assert_eq!(shorten_middle("feature/login", 6), "fea…in");
        assert_eq!(shorten_middle("main", 1), "…");
        assert_eq!(shorten_middle("main", 0), "");
    }

    #[test]
    fn fitting_shortens_the_spans_given_in_turn() {
        let text = |line: Line| {
            line.spans
                .iter()
                .map(|span| span.content.to_string())
                .collect::<String>()
        };
        let row = || {
            Line::from(vec![
                Span::raw(" M "),
                Span::raw("model.py"),
                Span::raw("  src/data"),
                Span::raw("  +3 −20"),
            ])
        };
        // It fits already.
        assert_eq!(
            text(fit(row(), &[(2, 0), (1, 1)], 40)),
            " M model.py  src/data  +3 −20"
        );
        // The folder gives way first, keeping its gap.
        assert_eq!(
            text(fit(row(), &[(2, 0), (1, 1)], 27)),
            " M model.py  src/d…  +3 −20"
        );
        // From its middle, if asked to.
        assert_eq!(
            text(fit_middle(row(), &[(2, 0), (1, 1)], 27)),
            " M model.py  src…ta  +3 −20"
        );
        // Too little of it to read goes altogether.
        assert_eq!(
            text(fit(row(), &[(2, 0), (1, 1)], 26)),
            " M model.py  +3 −20"
        );
        // Then the name is cut.
        assert_eq!(text(fit(row(), &[(2, 0), (1, 1)], 16)), " M mode…  +3 −20");
        // Never past what a span keeps: the end is cut off then.
        assert_eq!(text(fit(row(), &[(2, 0), (1, 1)], 5)), " M …  +3 −20");
    }

    #[test]
    fn counts_follow_the_name() {
        let text = |line: Line| {
            line.spans
                .iter()
                .map(|span| span.content.to_string())
                .collect::<String>()
        };
        let counted = |added, removed| Lines::Counted { added, removed };
        assert_eq!(
            text(with_line_counts(Line::raw(" M a.rs"), counted(4, 3))),
            " M a.rs  +4 −3"
        );
        // A side that's 0 is left out.
        assert_eq!(
            text(with_line_counts(Line::raw(" A b.rs"), counted(4, 0))),
            " A b.rs  +4"
        );
        assert_eq!(
            text(with_line_counts(Line::raw(" D c.rs"), counted(0, 3))),
            " D c.rs  −3"
        );
        assert_eq!(
            text(with_line_counts(Line::raw(" M d.sh"), counted(0, 0))),
            " M d.sh"
        );
        assert_eq!(
            text(with_line_counts(Line::raw(" M a.png"), Lines::Binary)),
            " M a.png  binary"
        );
        assert_eq!(
            text(with_line_counts(Line::raw(" M a.rs"), Lines::Unknown)),
            " M a.rs"
        );
    }

    #[test]
    fn gg_waits_for_the_second_g_and_drops_anything_else() {
        let mut pending = false;
        let g = KeyEvent::from(KeyCode::Char('g'));
        let j = KeyEvent::from(KeyCode::Char('j'));
        assert_eq!(gg(&mut pending, j), Some(j));
        assert_eq!(gg(&mut pending, g), None);
        assert_eq!(gg(&mut pending, g), Some(g));
        assert_eq!(gg(&mut pending, g), None);
        assert_eq!(gg(&mut pending, j), None);
        assert!(!pending);
    }

    #[test]
    fn typing_adds_characters_and_backspace_takes_them_off_but_ctrl_types_nothing() {
        let mut text = String::new();
        assert!(type_into(&mut text, KeyEvent::from(KeyCode::Char('a'))));
        assert!(type_into(&mut text, KeyEvent::from(KeyCode::Char(' '))));
        assert_eq!(text, "a ");
        let ctrl_s = KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL);
        assert!(!type_into(&mut text, ctrl_s));
        assert!(!type_into(&mut text, KeyEvent::from(KeyCode::Enter)));
        assert_eq!(text, "a ");
        for _ in 0..3 {
            assert!(type_into(&mut text, KeyEvent::from(KeyCode::Backspace)));
        }
        assert_eq!(text, "");
    }

    #[test]
    fn a_cursor_stops_at_the_ends_and_takes_only_its_keys() {
        let mut cursor = Cursor::default();
        let press = |cursor: &mut Cursor, key| cursor.handle_key(KeyEvent::from(key), 3);
        assert!(press(&mut cursor, KeyCode::Char('k')));
        assert!(press(&mut cursor, KeyCode::Down));
        assert!(!press(&mut cursor, KeyCode::Enter));
        assert_eq!(cursor.index, 1);
        press(&mut cursor, KeyCode::Char('j'));
        press(&mut cursor, KeyCode::Char('j'));
        assert_eq!(cursor.index, 2);
        cursor.handle_key(KeyEvent::from(KeyCode::Char('G')), 3);
        assert_eq!(cursor.index, 2);
        cursor.clamp(1);
        assert_eq!(cursor.index, 0);
    }
}
