//! Feature 3: the pane listing branches, for checking one out.

use crate::app::{Action, Confirm};
use crate::git::{self, Branch, Repo};
use crate::picker::{Outcome, Picker};
use crate::ui;
use anyhow::Result;
use ratatui::Frame;
use ratatui::crossterm::event::{KeyCode, KeyEvent};
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use std::collections::HashMap;

/// Also read by the app, which writes key marks right after it.
pub const TITLE: &str = " Branches ";

/// A remote's copy of a local branch, for the drop-down.
struct RemoteRow {
    name: String,
    ahead: usize,
    behind: usize,
    is_upstream: bool,
}

/// What a branch's row shows besides its name, worked out when the branches
/// are read rather than each time the list is drawn.
struct RowInfo {
    is_remote: bool,
    ahead_behind: Option<(usize, usize)>,
    /// How many remote branches belong to it, for a local branch.
    remotes: usize,
    /// The other worktree it's checked out in, if any.
    elsewhere: Option<String>,
}

/// A local branch opened to show its remotes.
struct DropDown {
    branch: String,
    remotes: Vec<RemoteRow>,
}

pub struct BranchesPanel {
    repo: Repo,
    picker: Picker,
    branches: Vec<Branch>,
    /// Each branch's row, by name.
    rows: HashMap<String, RowInfo>,
    /// The checked-out branch. None on a detached HEAD.
    current: Option<String>,
    drop_downs: Vec<DropDown>,
    scroll: usize,
    /// The search last looked up as a sha, and whether it was a commit, so
    /// that only a changed search runs git again.
    sha_search: Option<(String, bool)>,
    /// How many times the branches were read, for tests.
    #[cfg(test)]
    pub reads: usize,
}

/// The remote branches belonging to a local one: those with its name, plus
/// whatever it tracks, which can have a different name.
fn remotes_of<'a>(branches: &'a [Branch], local: &Branch) -> Vec<&'a Branch> {
    let tracks = |branch: &Branch| local.upstream.as_deref() == Some(branch.name.as_str());
    branches
        .iter()
        .filter(|branch| branch.is_remote && (branch.local_name == local.name || tracks(branch)))
        .collect()
}

/// The names to list: every local branch, then remote branches not already
/// covered by a local one, since selecting those would only switch to it.
fn listed_names(branches: &[Branch]) -> Vec<String> {
    let locals: Vec<&Branch> = branches.iter().filter(|branch| !branch.is_remote).collect();
    let covered = |remote: &Branch| {
        locals.iter().any(|local| {
            local.name == remote.local_name
                || local.upstream.as_deref() == Some(remote.name.as_str())
        })
    };
    branches
        .iter()
        .filter(|branch| !branch.is_remote || !covered(branch))
        .map(|branch| branch.name.clone())
        .collect()
}

impl BranchesPanel {
    pub fn new(repo: &Repo) -> BranchesPanel {
        BranchesPanel {
            repo: repo.clone(),
            picker: Picker::single("", Vec::new()),
            branches: Vec::new(),
            rows: HashMap::new(),
            current: None,
            drop_downs: Vec::new(),
            scroll: 0,
            sha_search: None,
            #[cfg(test)]
            reads: 0,
        }
    }

    pub fn is_typing(&self) -> bool {
        self.picker.is_typing()
    }

    /// Whether a search is filtering the list, typed or not.
    fn is_searching(&self) -> bool {
        self.picker.is_searching()
    }

    /// The keys that do something now, for the status line. While typing a
    /// search, every other key is typed into it, ? and q included, and the
    /// search box says what esc does.
    pub fn hints(&self) -> Vec<ui::Hint<'static>> {
        if self.is_typing() {
            return vec![("", "type to filter"), ("enter", "check out")];
        }
        vec![
            ("enter", "check out"),
            ("c", "compare"),
            ("space", "remotes"),
            ("i", "search"),
        ]
    }

    /// What esc does, if anything.
    pub fn esc_hint(&self) -> Option<&'static str> {
        self.is_searching().then_some("clear search")
    }

    pub fn refresh(&mut self) -> Result<()> {
        #[cfg(test)]
        {
            self.reads += 1;
        }
        self.set_branches(git::branches(&self.repo)?);
        self.picker.set_items(listed_names(&self.branches));
        // The branches may have moved, so a searched sha is looked up again.
        self.sha_search = None;
        self.search_sha();

        // The cursor goes to the new branch, however the switch happened.
        let current = git::current_branch(&self.repo);
        if current != self.current {
            if let Some(name) = &current {
                self.picker.select_item(name);
            }
            self.current = current;
        }

        // Open drop-downs stay open, with up-to-date counts.
        let open: Vec<String> = self.drop_downs.iter().map(|d| d.branch.clone()).collect();
        self.drop_downs = open
            .iter()
            .filter_map(|name| self.load_drop_down(name))
            .collect();
        Ok(())
    }

    /// The branch under the cursor.
    pub fn highlighted(&self) -> Option<&Branch> {
        self.find(self.picker.highlighted()?)
    }

    /// The checked-out branch. None on a detached HEAD.
    pub fn current(&self) -> Option<&Branch> {
        self.find(self.current.as_deref()?)
    }

    /// Every branch, local and remote, as of the last refresh.
    pub fn list(&self) -> &[Branch] {
        &self.branches
    }

    fn set_branches(&mut self, branches: Vec<Branch>) {
        self.branches = branches;
        self.rows = self
            .branches
            .iter()
            .map(|branch| (branch.name.clone(), self.row_info(branch)))
            .collect();
    }

    fn row_info(&self, branch: &Branch) -> RowInfo {
        RowInfo {
            is_remote: branch.is_remote,
            ahead_behind: branch.ahead_behind,
            remotes: if branch.is_remote {
                0
            } else {
                remotes_of(&self.branches, branch).len()
            },
            elsewhere: self.other_worktree(branch),
        }
    }

    /// The other worktree a branch is checked out in, if any.
    fn other_worktree(&self, branch: &Branch) -> Option<String> {
        git::other_worktree(&self.repo, branch.worktree.as_deref()?)
    }

    fn find(&self, name: &str) -> Option<&Branch> {
        self.branches.iter().find(|branch| branch.name == name)
    }

    /// None if `name` is no longer a local branch with remotes.
    fn load_drop_down(&self, name: &str) -> Option<DropDown> {
        let local = self.find(name).filter(|branch| !branch.is_remote)?;
        let remotes: Vec<RemoteRow> = remotes_of(&self.branches, local)
            .into_iter()
            .map(|remote| {
                let (ahead, behind) =
                    git::ahead_behind(&self.repo, name, &remote.name).unwrap_or((0, 0));
                let is_upstream = local.upstream.as_deref() == Some(remote.name.as_str());
                RemoteRow {
                    name: remote.name.clone(),
                    ahead,
                    behind,
                    is_upstream,
                }
            })
            .collect();
        (!remotes.is_empty()).then(|| DropDown {
            branch: name.to_string(),
            remotes,
        })
    }

    /// A search that's a commit's sha lists the branches holding that commit,
    /// rather than the names it fuzzy matches. It's looked up before each draw,
    /// rather than for each letter, so that a pasted sha runs git once.
    pub fn search_sha(&mut self) {
        let query = self.picker.query().to_string();
        if self
            .sha_search
            .as_ref()
            .is_some_and(|(searched, _)| *searched == query)
        {
            return;
        }
        let containing = git::looks_like_sha(&query)
            .then(|| git::branches_containing(&self.repo, &query))
            .flatten();
        self.sha_search = Some((query, containing.is_some()));
        self.picker.set_only(containing);
    }

    /// Whether the search is a commit's sha, listing the branches holding it.
    fn is_sha_search(&self) -> bool {
        self.sha_search
            .as_ref()
            .is_some_and(|(_, is_commit)| *is_commit)
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> Action {
        // Whatever acts on the list, like enter, sees it as it is for the search.
        let edits_search =
            self.picker.is_typing() && matches!(key.code, KeyCode::Char(_) | KeyCode::Backspace);
        if !edits_search {
            self.search_sha();
        }
        if !self.picker.is_typing() {
            match key.code {
                KeyCode::Char(' ') => return self.toggle_drop_down(),
                KeyCode::Char('c') => return self.compare_with_current(),
                _ => {}
            }
        }
        match self.picker.handle_key(key) {
            Outcome::Open => Action::None,
            Outcome::Cancelled => {
                self.picker.clear_query();
                Action::None
            }
            Outcome::Picked(picked) => {
                let name = picked.first().cloned().unwrap_or_default();
                self.check_out(&name)
            }
        }
    }

    /// Compares the checked-out branch, as A, with the highlighted one: the
    /// usual question of how a branch differs from where you are.
    fn compare_with_current(&self) -> Action {
        let Some(name) = self.picker.highlighted() else {
            return Action::None;
        };
        let current = self.current.clone().unwrap_or_else(|| "HEAD".to_string());
        if *name == current {
            return Action::Message("That's the checked-out branch".to_string());
        }
        Action::Compare(current, name.clone())
    }

    fn toggle_drop_down(&mut self) -> Action {
        let Some(name) = self.picker.highlighted().cloned() else {
            return Action::None;
        };
        if self
            .drop_downs
            .iter()
            .any(|drop_down| drop_down.branch == name)
        {
            self.drop_downs.retain(|drop_down| drop_down.branch != name);
            return Action::None;
        }
        if self.find(&name).is_none_or(|branch| branch.is_remote) {
            return Action::Message("This branch is remote only".to_string());
        }
        match self.load_drop_down(&name) {
            Some(drop_down) => {
                self.drop_downs.push(drop_down);
                Action::None
            }
            None => Action::Message("No remote has this branch".to_string()),
        }
    }

    fn check_out(&mut self, name: &str) -> Action {
        self.picker.stop_typing();
        // git won't check out a branch in two worktrees at once, so it offers
        // to go where it's checked out instead.
        if let Some(branch) = self.find(name)
            && let Some(place) = self.other_worktree(branch)
            && let Some(folder) = branch.worktree.as_deref()
        {
            return Action::Confirm(Confirm::SwitchWorktree {
                branch: name.to_string(),
                folder: folder.into(),
                place,
            });
        }
        let is_remote = self.find(name).is_some_and(|branch| branch.is_remote);
        let result = if is_remote {
            git::switch_track(&self.repo, name)
        } else {
            git::switch(&self.repo, name)
        };
        if result.is_ok() {
            self.picker.clear_query();
            self.picker.select_item(name);
        }
        Action::after_change(result)
    }

    /// The rows it asks for: the checked-out branch alone while unfocused,
    /// the whole list while focused.
    pub fn wanted_height(&self, focused: bool) -> u16 {
        if !focused {
            return 1;
        }
        let search = usize::from(self.picker.is_searching());
        let rows: usize = self
            .picker
            .matched_items()
            .into_iter()
            .map(|name| 1 + self.drop_down_rows(name))
            .sum();
        (rows.max(1) + search) as u16
    }

    /// How many remotes `name`'s drop-down shows, if it's open.
    fn drop_down_rows(&self, name: &str) -> usize {
        self.drop_downs
            .iter()
            .find(|d| d.branch == name)
            .map_or(0, |d| d.remotes.len())
    }

    /// `note` goes at the right of the title: when the remotes were fetched.
    pub fn render(&mut self, frame: &mut Frame, area: Rect, focused: bool, note: Option<&str>) {
        let mut block = ui::panel(TITLE.to_string(), focused);
        if let Some(note) = note.filter(|note| note_fits(note, area.width)) {
            let note = Line::styled(format!(" {note} "), Style::default().fg(ui::DIM));
            block = block.title(note.right_aligned());
        }
        let mut list = block.inner(area);
        frame.render_widget(block, area);

        if !focused {
            let line = match &self.current {
                Some(name) => self.branch_line(name, false, list.width as usize),
                None => Line::styled("detached HEAD", Style::default().fg(ui::DIM)),
            };
            frame.render_widget(line, list);
            return;
        }

        // The search line only takes up room while it's in use.
        if self.picker.is_searching() && list.height > 0 {
            let query = Rect { height: 1, ..list };
            self.picker.render_query(frame, query);
            if self.is_sha_search() {
                let note = Line::styled("branches with this commit ", Style::default().fg(ui::DIM));
                frame.render_widget(note.right_aligned(), query);
            }
            list.y += 1;
            list.height -= 1;
        }

        let (lines, selected_line) = self.list_lines(focused, list.width as usize);
        if lines.is_empty() {
            let note = if self.branches.is_empty() {
                "No branches yet"
            } else if self.is_sha_search() {
                "No branch has this commit"
            } else {
                "No match"
            };
            frame.render_widget(Line::styled(note, Style::default().fg(ui::DIM)), list);
            return;
        }
        self.scroll = ui::keep_visible(self.scroll, selected_line, list.height as usize);
        let lines = lines.into_iter().skip(self.scroll).collect();
        ui::render_lines(frame, list, lines);
    }

    /// Every row of the list, and which of them holds the cursor.
    fn list_lines(&self, focused: bool, width: usize) -> (Vec<Line<'static>>, usize) {
        let mut lines = Vec::new();
        let mut selected_line = 0;
        for (row, name) in self.picker.matched_items().into_iter().enumerate() {
            let selected = row == self.picker.selected_row();
            if selected {
                selected_line = lines.len();
            }
            lines.push(self.branch_line(name, selected && focused, width));
            let drop_down = self.drop_downs.iter().find(|d| d.branch == name);
            if let Some(drop_down) = drop_down {
                lines.extend(drop_down.remotes.iter().map(remote_line));
            }
        }
        (lines, selected_line)
    }

    /// A branch's row. Its name gives way to how it stands, which comes after.
    fn branch_line(&self, name: &str, selected: bool, width: usize) -> Line<'static> {
        let is_current = self.current.as_deref() == Some(name);
        let row = self.rows.get(name);
        let is_remote = row.is_some_and(|row| row.is_remote);
        let style = if is_current {
            Style::default()
                .fg(Color::Green)
                .add_modifier(Modifier::BOLD)
        } else if is_remote {
            Style::default().fg(ui::DIM)
        } else {
            Style::default()
        };

        // `+` for a branch checked out in another worktree, as `git branch`
        // marks it.
        let elsewhere = row.and_then(|row| row.elsewhere.as_ref());
        let mark = if is_current {
            "* "
        } else if elsewhere.is_some() {
            "+ "
        } else {
            "  "
        };
        let mut spans = vec![Span::styled(format!("{mark}{name}"), style)];
        // How it stands against its upstream, only when it's not in sync, so
        // that unpushed work shows at a glance, even with the pane collapsed.
        if let Some((ahead, behind)) = row.and_then(|row| row.ahead_behind) {
            if ahead > 0 {
                spans.push(Span::styled(
                    format!("  ↑{ahead}"),
                    Style::default().fg(Color::Green),
                ));
            }
            if behind > 0 {
                let gap = if ahead > 0 { " " } else { "  " };
                spans.push(Span::styled(
                    format!("{gap}↓{behind}"),
                    Style::default().fg(Color::Red),
                ));
            }
        }
        let count = row.map_or(0, |row| row.remotes);
        if count > 0 {
            let noun = if count == 1 { "remote" } else { "remotes" };
            spans.push(Span::styled(
                format!("  {count} {noun}"),
                Style::default().fg(ui::DIM),
            ));
        }
        // Where it's checked out goes first when there's no room, as the `+`
        // still says it's elsewhere. Then the name, of which the start stays.
        // Too little of it to read goes altogether, rather than leave `in …`.
        let mut place = Vec::new();
        let taken = Line::from(spans.clone()).width();
        let room = width.saturating_sub(taken);
        if let Some(elsewhere) = elsewhere {
            let text = format!("  in {elsewhere}");
            if text.chars().count() <= room || room >= 12 {
                place.push((spans.len(), 0));
                spans.push(Span::styled(text, Style::default().fg(ui::DIM)));
            }
        }
        let line = ui::fit_middle(Line::from(spans), &place, width);
        let line = ui::fit(line, &[(0, 10)], width);
        // Only while focused, as the list shows just the checked-out
        // branch otherwise: `selected` is false then.
        ui::selected(line, selected, true)
    }
}

fn remote_line(remote: &RemoteRow) -> Line<'static> {
    let dim = Style::default().fg(ui::DIM);
    let mut spans = vec![Span::styled(format!("    {}  ", remote.name), dim)];
    if remote.ahead == 0 && remote.behind == 0 {
        spans.push(Span::styled("in sync", dim));
    } else {
        spans.push(Span::styled(
            format!("↑{}", remote.ahead),
            Style::default().fg(Color::Green),
        ));
        spans.push(Span::raw(" "));
        spans.push(Span::styled(
            format!("↓{}", remote.behind),
            Style::default().fg(Color::Red),
        ));
    }
    if remote.is_upstream {
        spans.push(Span::styled("  tracked", dim));
    }
    Line::from(spans)
}

/// Whether the note fits on the top border, to the right of the title and of
/// the `[h]` or `[l]` the app marks after it, rather than running into them.
fn note_fits(note: &str, width: u16) -> bool {
    // The corners, the title, its mark, and the note with a space each side.
    let taken = 2 + TITLE.chars().count() + "[h] ".len() + note.chars().count() + 2;
    taken < width as usize
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_fetch_note_only_shows_where_it_fits() {
        assert!(note_fits("fetched just now", 60));
        assert!(!note_fits("fetched just now", 30));
    }

    fn local(name: &str, upstream: Option<&str>) -> Branch {
        Branch {
            name: name.to_string(),
            local_name: name.to_string(),
            is_remote: false,
            upstream: upstream.map(str::to_string),
            tracks: None,
            ahead_behind: upstream.map(|_| (0, 0)),
            worktree: None,
        }
    }

    fn panel_on(names: &[&str], current: &str, highlighted: &str) -> BranchesPanel {
        let mut panel = BranchesPanel::new(&Repo::nowhere());
        panel.set_branches(names.iter().map(|name| local(name, None)).collect());
        panel
            .picker
            .set_items(names.iter().map(|name| name.to_string()).collect());
        panel.picker.select_item(highlighted);
        panel.current = Some(current.to_string());
        panel
    }

    fn line_text(panel: &BranchesPanel, name: &str) -> String {
        let line = panel.branch_line(name, false, 200);
        line.spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect()
    }

    #[test]
    fn a_branch_line_shows_how_it_stands_against_its_upstream() {
        let mut panel = panel_on(&["main"], "main", "main");
        let mut line = |ahead_behind| {
            panel.set_branches(vec![Branch {
                ahead_behind: Some(ahead_behind),
                ..local("main", None)
            }]);
            line_text(&panel, "main")
        };
        assert_eq!(line((2, 0)), "* main  ↑2");
        assert_eq!(line((2, 1)), "* main  ↑2 ↓1");
        assert_eq!(line((0, 3)), "* main  ↓3");
        // In sync, nothing is added.
        assert_eq!(line((0, 0)), "* main");
    }

    #[test]
    fn a_branch_in_another_worktree_is_marked_and_says_where_while_it_fits() {
        let mut panel = panel_on(&["main", "feature"], "main", "main");
        panel.rows.get_mut("feature").unwrap().elsewhere = Some("../app-feature".into());
        assert_eq!(line_text(&panel, "feature"), "+ feature  in ../app-feature");
        // Short of room, where gives way in the middle, as paths do.
        let shorter = panel.branch_line("feature", false, 24);
        let shorter: String = shorter.spans.iter().map(|s| s.content.as_ref()).collect();
        assert_eq!(shorter, "+ feature  in ../…eature");
        // Then it goes, as the + still says it's elsewhere.
        let narrow = panel.branch_line("feature", false, 12);
        let narrow: String = narrow.spans.iter().map(|s| s.content.as_ref()).collect();
        assert_eq!(narrow, "+ feature");
    }

    #[test]
    fn c_compares_the_checked_out_branch_with_the_highlighted_one() {
        let mut panel = panel_on(&["main", "feature"], "main", "feature");
        let action = panel.handle_key(KeyEvent::from(KeyCode::Char('c')));
        assert!(matches!(action, Action::Compare(a, b) if a == "main" && b == "feature"));
    }

    #[test]
    fn c_on_the_checked_out_branch_only_says_so() {
        let mut panel = panel_on(&["main", "feature"], "main", "main");
        let action = panel.handle_key(KeyEvent::from(KeyCode::Char('c')));
        assert!(matches!(action, Action::Message(_)));
    }

    fn remote(name: &str) -> Branch {
        Branch {
            name: name.to_string(),
            local_name: name.split_once('/').unwrap().1.to_string(),
            is_remote: true,
            upstream: None,
            tracks: None,
            ahead_behind: None,
            worktree: None,
        }
    }

    #[test]
    fn remotes_with_a_local_branch_are_not_listed() {
        let branches = [
            local("main", None),
            remote("origin/main"),
            remote("origin/new"),
        ];
        assert_eq!(listed_names(&branches), ["main", "origin/new"]);
    }

    #[test]
    fn a_tracked_remote_with_another_name_is_not_listed() {
        let branches = [
            local("mine", Some("origin/theirs")),
            remote("origin/theirs"),
        ];
        assert_eq!(listed_names(&branches), ["mine"]);
    }

    #[test]
    fn the_same_remote_only_branch_is_listed_per_remote() {
        let branches = [remote("origin/new"), remote("upstream/new")];
        assert_eq!(listed_names(&branches), ["origin/new", "upstream/new"]);
    }

    #[test]
    fn a_local_branch_has_every_remote_with_its_name() {
        let main = local("main", Some("origin/main"));
        let branches = [
            main.clone(),
            remote("origin/main"),
            remote("upstream/main"),
            remote("origin/other"),
        ];
        let names: Vec<&str> = remotes_of(&branches, &main)
            .iter()
            .map(|b| b.name.as_str())
            .collect();
        assert_eq!(names, ["origin/main", "upstream/main"]);
    }

    #[test]
    fn a_local_branch_has_its_upstream_even_with_another_name() {
        let mine = local("mine", Some("origin/theirs"));
        let branches = [mine.clone(), remote("origin/theirs")];
        assert_eq!(remotes_of(&branches, &mine).len(), 1);
    }

    #[test]
    fn a_nested_branch_name_matches_its_remote() {
        let nested = local("a/b", None);
        let branches = [nested.clone(), remote("origin/a/b")];
        assert_eq!(remotes_of(&branches, &nested).len(), 1);
    }
}
