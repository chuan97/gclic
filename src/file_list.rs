//! The compare view's list of changed files, shown as a tree of folders, plus
//! the file row shared with the other panels' flat lists.

use crate::app::Action;
use crate::git::{DiffSource, FileEntry, Lines};
use crate::ui;
use ratatui::Frame;
use ratatui::crossterm::event::{KeyCode, KeyEvent};
use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use std::collections::{BTreeMap, HashSet};

/// What the files' diffs come from.
enum Diffs {
    /// Two refs, from one to the other.
    Refs { a: String, b: String },
    /// A stash, given by its sha.
    Stash(String),
}

pub struct FileList {
    diffs: Diffs,
    /// In the order the tree shows them, so moving through them goes down.
    files: Vec<FileEntry>,
    /// Every row of the tree, folded or not.
    rows: Vec<TreeRow>,
    /// The folders folded away, by path. All start open.
    collapsed: HashSet<String>,
    /// The row under the cursor, among the visible ones.
    cursor: ui::Cursor,
}

impl FileList {
    pub fn new(a: String, b: String, files: Vec<FileEntry>) -> FileList {
        FileList::with_diffs(Diffs::Refs { a, b }, files)
    }

    /// A stash's files, untracked ones marked `?`.
    pub fn stash(sha: String, files: Vec<FileEntry>) -> FileList {
        FileList::with_diffs(Diffs::Stash(sha), files)
    }

    fn with_diffs(diffs: Diffs, files: Vec<FileEntry>) -> FileList {
        let mut list = FileList {
            diffs,
            files: Vec::new(),
            rows: Vec::new(),
            collapsed: HashSet::new(),
            cursor: ui::Cursor::default(),
        };
        list.set_files(files);
        list
    }

    /// Takes a newer list, keeping folded folders folded and the cursor on the
    /// same folder or file, if it's still there. A list that was empty, as a
    /// comparison's is until it loads, puts the cursor on the first file, so
    /// enter opens a diff at once.
    pub fn set_files(&mut self, files: Vec<FileEntry>) {
        let here = self
            .visible()
            .get(self.cursor.index)
            .map(|row| self.row_key(row));
        (self.files, self.rows) = tree(files);
        let visible = self.visible();
        self.cursor.index = match here {
            Some(key) => {
                let found = visible.iter().position(|row| self.row_key(row) == key);
                found
                    .unwrap_or(self.cursor.index)
                    .min(visible.len().saturating_sub(1))
            }
            None => visible
                .iter()
                .position(|row| matches!(row, TreeRow::File { .. }))
                .unwrap_or(0),
        };
    }

    /// Going the other way, an added file is a deleted one and the reverse,
    /// and so are a file's added and removed lines.
    pub fn swap_refs(&mut self) {
        let Diffs::Refs { a, b } = &mut self.diffs else {
            return;
        };
        std::mem::swap(a, b);
        for file in &mut self.files {
            file.status = match file.status {
                'A' => 'D',
                'D' => 'A',
                other => other,
            };
            if let Lines::Counted { added, removed } = file.lines {
                file.lines = Lines::Counted {
                    added: removed,
                    removed: added,
                };
            }
        }
    }

    #[cfg(test)]
    pub fn lines(&self) -> Vec<Lines> {
        self.files.iter().map(|file| file.lines).collect()
    }

    #[cfg(test)]
    pub fn statuses(&self) -> Vec<char> {
        self.files.iter().map(|file| file.status).collect()
    }

    /// The rows shown: all of them, except inside folded folders.
    fn visible(&self) -> Vec<&TreeRow> {
        let mut visible = Vec::new();
        // Rows deeper than this are inside a folded folder.
        let mut folded_at: Option<usize> = None;
        for row in &self.rows {
            if folded_at.is_some_and(|depth| row.depth() > depth) {
                continue;
            }
            folded_at = match row {
                TreeRow::Folder { path, depth, .. } if self.collapsed.contains(path) => {
                    Some(*depth)
                }
                _ => None,
            };
            visible.push(row);
        }
        visible
    }

    /// What a row stands for, to find it again in a newer list.
    fn row_key(&self, row: &TreeRow) -> String {
        match row {
            TreeRow::Folder { path, .. } => format!("{path}/"),
            TreeRow::File { index, .. } => self.files[*index].path.clone(),
        }
    }

    /// The file under the cursor. None on a folder.
    fn selected_file(&self) -> Option<usize> {
        match self.visible().get(self.cursor.index) {
            Some(TreeRow::File { index, .. }) => Some(*index),
            _ => None,
        }
    }

    pub fn selected_source(&self) -> Option<DiffSource> {
        self.source_at(self.selected_file()?)
    }

    /// The diffs one key away, most likely first, for prefetching.
    pub fn sources_around(&self) -> Vec<DiffSource> {
        let visible = self.visible();
        let positions = self.cursor.one_key_away(visible.len());
        positions
            .into_iter()
            .filter_map(|position| match visible[position] {
                TreeRow::File { index, .. } => self.source_at(*index),
                TreeRow::Folder { .. } => None,
            })
            .collect()
    }

    fn source_at(&self, index: usize) -> Option<DiffSource> {
        let file = self.files.get(index)?;
        let path = file.path.clone();
        Some(match &self.diffs {
            Diffs::Refs { a, b } => DiffSource::Refs {
                a: a.clone(),
                b: b.clone(),
                path,
            },
            Diffs::Stash(sha) => DiffSource::Stash {
                sha: sha.clone(),
                path,
                untracked: file.status == '?',
            },
        })
    }

    /// Moves over files and folders. `h` folds a folder, or goes up to the
    /// folder a row is in; `l` unfolds a folder, or goes into an open one.
    pub fn handle_key(&mut self, key: KeyEvent) -> Action {
        let visible_len = self.visible().len();
        let before = self.cursor.index;
        match key.code {
            KeyCode::Char('h') | KeyCode::Left => self.fold_or_go_up(),
            KeyCode::Char('l') | KeyCode::Right => self.unfold_or_go_in(),
            KeyCode::Enter => {
                if let Some(path) = self.folder_under_cursor() {
                    self.toggle(path);
                    return Action::None;
                }
                return match self.selected_source() {
                    Some(source) => Action::OpenDiff(source),
                    None => Action::None,
                };
            }
            _ => {
                self.cursor.handle_key(key, visible_len);
            }
        }
        if self.cursor.index == before {
            return Action::None;
        }
        // On a folder the diff stays on the last file.
        match self.selected_source() {
            Some(source) => Action::PreviewDiff(source),
            None => Action::None,
        }
    }

    /// The files, in the order git listed them.
    pub fn files(&self) -> &[FileEntry] {
        &self.files
    }

    fn folder_under_cursor(&self) -> Option<String> {
        match self.visible().get(self.cursor.index) {
            Some(TreeRow::Folder { path, .. }) => Some(path.clone()),
            _ => None,
        }
    }

    fn toggle(&mut self, path: String) {
        if !self.collapsed.remove(&path) {
            self.collapsed.insert(path);
        }
    }

    fn fold_or_go_up(&mut self) {
        if let Some(path) = self.folder_under_cursor()
            && !self.collapsed.contains(&path)
        {
            self.collapsed.insert(path);
            return;
        }
        // Up to the nearest folder above that holds this row.
        let visible = self.visible();
        let Some(depth) = visible.get(self.cursor.index).map(|row| row.depth()) else {
            return;
        };
        let parent = (0..self.cursor.index)
            .rev()
            .find(|&i| visible[i].depth() < depth);
        if let Some(parent) = parent {
            self.cursor.index = parent;
        }
    }

    fn unfold_or_go_in(&mut self) {
        let Some(path) = self.folder_under_cursor() else {
            return;
        };
        if !self.collapsed.remove(&path) {
            // Already open: into its first row.
            self.cursor.down(self.visible().len());
        }
    }

    /// A folder's row: its name, and folded, what the files in it add and
    /// remove together, as their rows would say. Open, the files say it.
    fn folder_line(&self, name: &str, path: &str, depth: usize, width: usize) -> Line<'static> {
        let dim = Style::default().fg(ui::DIM);
        let folded = self.collapsed.contains(path);
        let arrow = if folded { '▶' } else { '▼' };
        let indent = "  ".repeat(depth);
        let line = Line::from(vec![
            Span::styled(format!(" {indent}{arrow} "), dim),
            Span::styled(format!("{name}/"), dim),
        ]);
        if !folded {
            return ui::fit_middle(line, &[(1, NAME_KEPT)], width);
        }
        let inside = format!("{path}/");
        let lines = ui::total_lines(
            self.files
                .iter()
                .filter(|file| file.path.starts_with(&inside))
                .map(|file| file.lines),
        );
        // Most of the name gives way to the counts, as in a file's row.
        ui::fit_middle(ui::with_line_counts(line, lines), &[(1, NAME_KEPT)], width)
    }

    pub fn render(&mut self, frame: &mut Frame, area: Rect, focused: bool) {
        if self.files.is_empty() {
            let note = Line::styled("No files changed", Style::default().fg(ui::DIM));
            frame.render_widget(note, area);
            return;
        }
        let scroll = self
            .cursor
            .scroll_to(self.cursor.index, area.height as usize);
        let width = area.width as usize;
        let lines: Vec<Line> = self
            .visible()
            .into_iter()
            .enumerate()
            .map(|(row_number, row)| {
                let selected = row_number == self.cursor.index;
                match row {
                    TreeRow::Folder { name, path, depth } => ui::selected(
                        self.folder_line(name, path, *depth, width),
                        selected,
                        focused,
                    ),
                    TreeRow::File { index, depth } => {
                        let file = &self.files[*index];
                        let indent = "  ".repeat(*depth);
                        let line = styled_file_line(
                            file,
                            name_of(&file.path),
                            None,
                            indent,
                            selected,
                            focused,
                        );
                        // Most of the name gives way to the counts.
                        ui::fit_middle(
                            ui::with_line_counts(line, file.lines),
                            &[(NAME, NAME_KEPT)],
                            width,
                        )
                    }
                }
            })
            .collect();
        ui::render_lines(frame, area, lines.into_iter().skip(scroll).collect());
    }
}

/// A row of the tree: a folder, by the name shown and its whole path, or a
/// file by its index, each at a depth.
#[derive(Debug, PartialEq)]
pub enum TreeRow {
    Folder {
        name: String,
        path: String,
        depth: usize,
    },
    File {
        index: usize,
        depth: usize,
    },
}

impl TreeRow {
    fn depth(&self) -> usize {
        match self {
            TreeRow::Folder { depth, .. } | TreeRow::File { depth, .. } => *depth,
        }
    }
}

/// Folders and files, as a tree is built from paths.
#[derive(Default)]
struct Node {
    folders: BTreeMap<String, Node>,
    files: Vec<FileEntry>,
}

/// Orders files as a tree of their folders shows them, and returns its rows.
/// As in VS Code, folders come before files at each level, and a folder that
/// holds only one folder is shown on one line with it, like `docs/images/`.
fn tree(files: Vec<FileEntry>) -> (Vec<FileEntry>, Vec<TreeRow>) {
    let mut root = Node::default();
    for file in files {
        let mut node = &mut root;
        let mut parts: Vec<String> = file.path.split('/').map(str::to_string).collect();
        parts.pop(); // the file's own name
        for part in parts {
            node = node.folders.entry(part).or_default();
        }
        node.files.push(file);
    }
    let mut ordered = Vec::new();
    let mut rows = Vec::new();
    add_rows(&root, "", 0, &mut ordered, &mut rows);
    (ordered, rows)
}

fn add_rows(
    node: &Node,
    parent: &str,
    depth: usize,
    ordered: &mut Vec<FileEntry>,
    rows: &mut Vec<TreeRow>,
) {
    for (name, folder) in &node.folders {
        let (mut name, mut folder) = (name.clone(), folder);
        while folder.files.is_empty() && folder.folders.len() == 1 {
            let Some((inner_name, inner)) = folder.folders.iter().next() else {
                break;
            };
            name = format!("{name}/{inner_name}");
            folder = inner;
        }
        let path = if parent.is_empty() {
            name.clone()
        } else {
            format!("{parent}/{name}")
        };
        rows.push(TreeRow::Folder {
            name,
            path: path.clone(),
            depth,
        });
        add_rows(folder, &path, depth + 1, ordered, rows);
    }
    let mut files: Vec<&FileEntry> = node.files.iter().collect();
    files.sort_by(|a, b| a.path.cmp(&b.path));
    for file in files {
        rows.push(TreeRow::File {
            index: ordered.len(),
            depth,
        });
        ordered.push(file.clone());
    }
}

/// The file's own name, the last part of its path.
fn name_of(path: &str) -> &str {
    path.trim_end_matches('/')
        .rsplit('/')
        .next()
        .unwrap_or(path)
}

/// The folder a file is in, if it's not at the top of the repo.
fn folder_of(path: &str) -> Option<&str> {
    path.trim_end_matches('/')
        .rsplit_once('/')
        .map(|(folder, _)| folder)
}

/// Where a file row built here has its name, and its folder if it has one.
pub const NAME: usize = 1;
pub const FOLDER: usize = 2;

/// How much of a file's name stays when its row is short of room, so it can
/// still be told apart. Past that, what comes after it is cut off instead.
pub const NAME_KEPT: usize = 12;

/// A file's row in a flat list, as VS Code lists changes: its name, then the
/// folder it's in, dimmed, like `app.rs  src/ui`.
pub fn file_line(file: &FileEntry, selected: bool, focused: bool) -> Line<'_> {
    styled_file_line(
        file,
        name_of(&file.path),
        folder_of(&file.path),
        String::new(),
        selected,
        focused,
    )
}

/// A file's row: its status letter, `name`, and `folder` if given, dimmed,
/// after `indent`.
fn styled_file_line<'a>(
    file: &FileEntry,
    name: &'a str,
    folder: Option<&'a str>,
    indent: String,
    selected: bool,
    focused: bool,
) -> Line<'a> {
    let letter = Span::styled(
        format!(" {indent}{} ", file.status),
        Style::default().fg(ui::status_color(file.status)),
    );
    let mut spans = vec![letter, Span::raw(name)];
    if let Some(folder) = folder {
        spans.push(Span::styled(
            format!("  {folder}"),
            Style::default().fg(ui::DIM),
        ));
    }
    ui::selected(Line::from(spans), selected, focused)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn files(paths: &[&str]) -> Vec<FileEntry> {
        paths
            .iter()
            .map(|path| FileEntry {
                status: 'M',
                path: path.to_string(),
                ..Default::default()
            })
            .collect()
    }

    /// The tree's rows as text, indented by depth.
    fn drawn(paths: &[&str]) -> Vec<String> {
        let (ordered, rows) = tree(files(paths));
        rows.iter()
            .map(|row| match row {
                TreeRow::Folder { name, depth, .. } => format!("{}{name}/", "  ".repeat(*depth)),
                TreeRow::File { index, depth } => {
                    format!("{}{}", "  ".repeat(*depth), ordered[*index].path)
                }
            })
            .collect()
    }

    fn text(line: &Line) -> String {
        line.spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect()
    }

    #[test]
    fn files_nest_under_their_folders_with_folders_first() {
        let rows = drawn(&[
            "README.md",
            "src/main.rs",
            "src/ui/app.rs",
            "src/ui/diff.rs",
            "Cargo.toml",
        ]);
        assert_eq!(
            rows,
            [
                "src/",
                "  ui/",
                "    src/ui/app.rs",
                "    src/ui/diff.rs",
                "  src/main.rs",
                "Cargo.toml",
                "README.md"
            ]
        );
    }

    #[test]
    fn a_folder_holding_only_a_folder_shares_its_line() {
        let rows = drawn(&["docs/images/a.svg", "docs/images/b.svg"]);
        assert_eq!(
            rows,
            ["docs/images/", "  docs/images/a.svg", "  docs/images/b.svg"]
        );
    }

    #[test]
    fn the_files_order_follows_the_tree() {
        let (ordered, _) = tree(files(&["z.md", "a/b.rs", "m.md"]));
        let paths: Vec<&str> = ordered.iter().map(|file| file.path.as_str()).collect();
        assert_eq!(paths, ["a/b.rs", "m.md", "z.md"]);
    }

    fn press(list: &mut FileList, ch: char) -> Action {
        list.handle_key(KeyEvent::from(KeyCode::Char(ch)))
    }

    /// The visible rows, as a folder's path or a file's path.
    fn shown(list: &FileList) -> Vec<String> {
        list.visible()
            .into_iter()
            .map(|row| list.row_key(row))
            .collect()
    }

    fn list(paths: &[&str]) -> FileList {
        FileList::new("a".to_string(), "b".to_string(), files(paths))
    }

    #[test]
    fn a_folded_folder_shows_what_its_files_add_and_remove() {
        let mut entries = files(&["src/a.rs", "src/ui/b.rs", "src/ui/c.png", "z.md"]);
        for (entry, lines) in entries.iter_mut().zip([
            Lines::Counted {
                added: 3,
                removed: 1,
            },
            Lines::Counted {
                added: 10,
                removed: 0,
            },
            Lines::Binary,
            Lines::Counted {
                added: 100,
                removed: 100,
            },
        ]) {
            entry.lines = lines;
        }
        let mut list = FileList::new("a".to_string(), "b".to_string(), entries);
        // Open, the files say it, and the folder doesn't.
        assert_eq!(text(&list.folder_line("src", "src", 0, 80)), " ▼ src/");
        list.toggle("src".to_string());
        assert_eq!(
            text(&list.folder_line("src", "src", 0, 80)),
            " ▶ src/  +13 −1"
        );
        // Inside, a folded folder counts only its own files.
        list.toggle("src/ui".to_string());
        assert_eq!(
            text(&list.folder_line("ui", "src/ui", 1, 80)),
            "   ▶ ui/  +10"
        );
    }

    #[test]
    fn h_folds_a_folder_and_l_unfolds_it() {
        let mut list = list(&["src/a.rs", "src/b.rs", "z.md"]);
        assert_eq!(shown(&list), ["src/", "src/a.rs", "src/b.rs", "z.md"]);
        press(&mut list, 'h'); // from a.rs up to src/
        press(&mut list, 'h'); // and folded
        assert_eq!(shown(&list), ["src/", "z.md"]);
        press(&mut list, 'l');
        assert_eq!(shown(&list), ["src/", "src/a.rs", "src/b.rs", "z.md"]);
    }

    #[test]
    fn h_on_a_file_goes_up_to_its_folder_and_l_goes_in() {
        let mut list = list(&["src/a.rs", "src/b.rs"]);
        assert_eq!(list.cursor.index, 1); // the first file
        press(&mut list, 'j');
        assert_eq!(list.cursor.index, 2); // src/b.rs
        press(&mut list, 'h');
        assert_eq!(list.cursor.index, 0); // src/
        press(&mut list, 'l');
        assert_eq!(list.cursor.index, 1); // into src/, onto a.rs
    }

    #[test]
    fn folders_have_no_diff_and_files_keep_theirs() {
        let mut list = list(&["src/a.rs"]);
        assert!(
            matches!(list.selected_source(), Some(DiffSource::Refs { path, .. }) if path == "src/a.rs")
        );
        // On the folder, there's no diff, and the one showing stays.
        assert!(matches!(press(&mut list, 'k'), Action::None));
        assert!(list.selected_source().is_none());
    }

    #[test]
    fn a_list_that_was_empty_starts_on_its_first_file() {
        let mut list = list(&[]);
        list.set_files(files(&["src/a.rs"]));
        assert_eq!(shown(&list)[list.cursor.index], "src/a.rs");
    }

    #[test]
    fn a_refresh_keeps_folders_folded_and_the_cursor_on_its_file() {
        let mut list = list(&["docs/x.md", "src/a.rs", "src/b.rs"]);
        press(&mut list, 'h'); // from x.md up to docs/
        press(&mut list, 'h'); // and folded
        press(&mut list, 'j');
        press(&mut list, 'j');
        assert_eq!(shown(&list)[list.cursor.index], "src/a.rs");
        list.set_files(files(&["docs/x.md", "docs/y.md", "src/a.rs", "src/b.rs"]));
        assert_eq!(shown(&list), ["docs/", "src/", "src/a.rs", "src/b.rs"]);
        assert_eq!(shown(&list)[list.cursor.index], "src/a.rs");
    }

    #[test]
    fn a_flat_row_shows_the_name_then_its_folder() {
        let file = &files(&["src/ui/app.rs"])[0];
        assert_eq!(text(&file_line(file, false, false)), " M app.rs  src/ui");
        let top = &files(&["README.md"])[0];
        assert_eq!(text(&file_line(top, false, false)), " M README.md");
    }

    #[test]
    fn a_name_too_long_for_its_row_keeps_both_ends() {
        let mut list = list(&["services/payments/src/test_user_authentication_flow.py"]);
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(21, 2)).unwrap();
        terminal
            .draw(|frame| list.render(frame, frame.area(), true))
            .unwrap();
        let screen = terminal.backend().to_string();
        assert!(screen.contains("▼ services/…nts/src/"), "{screen}");
        assert!(screen.contains("M test_use…flow.py"), "{screen}");
    }
}
