//! Owns all state and routes keys. Panels never touch each other: they
//! return an `Action` and `apply` carries it out here. The modules below
//! draw the screen, refresh, run commands and handle popups and comments.

mod changes;
mod commands;
mod comments;
mod fetcher;
mod layout;
mod popups;
mod refresh;
mod sidebar;
mod status_line;
mod sync;
#[cfg(test)]
mod tests;

pub(crate) use commands::COMMAND_HELP;
use commands::read_clipboard;
use comments::CommentBox;
use fetcher::Fetcher;
use layout::project_location;
use popups::{Modal, PickerUse, remember_yank};

use crate::accent::{self, Accent};
use crate::branches::BranchesPanel;
use crate::compare::ComparePanel;
use crate::details::DetailsPane;
use crate::diff::{self, ColorCache, Colored, DiffPane, DiffView};
use crate::editor::{self, Launch};
use crate::git::{self, Branch, CommitDetails, DiffSource, Repo, Stash};
use crate::graph::GraphPanel;
use crate::help::HelpPopup;
use crate::picker::{Outcome, Picker};
use crate::repos;
use crate::review::{self, Anchor, Comment, ListAction, Review, ReviewList};
use crate::running::{OutputPopup, Running};
use crate::staging::StagingPanel;
use crate::ui;
use crate::undo;
use crate::worker::{Done, Worker};
use anyhow::Result;
use ratatui::crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Clear, Paragraph, Wrap};
use ratatui::{DefaultTerminal, Frame};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

/// How often the repo is read again for changes made outside gclic, such
/// as in an editor or another terminal: often while it's in use, and rarely
/// once no key has been pressed for a while, as each time starts a few git
/// processes. The first key after that reads it again at once.
const REFRESH_IN_USE: Duration = Duration::from_secs(1);
const REFRESH_IDLE: Duration = Duration::from_secs(10);
const IDLE_AFTER: Duration = Duration::from_secs(30);
/// How often to check whether Neovim moved to another repo, which only
/// reads a file's date.
const FOLLOW_EVERY: Duration = Duration::from_millis(500);
/// How long to wait for a key before checking on the worker's results. Short,
/// so colours appear soon after they're ready.
const KEY_WAIT: Duration = Duration::from_millis(30);
const GLOBAL_HINTS: [ui::Hint; 3] = [(":", "command"), ("?", "help"), ("q", "quit")];
/// The keys shown on `:stash`'s list.
const STASH_PICKER_KEYS: [(&str, &str); 6] = [
    ("enter", "files"),
    ("a", "apply"),
    ("p", "pop"),
    ("d", "drop"),
    ("i", "search"),
    ("esc", "close"),
];
/// The keys shown on the pickers that choose refs to compare.
const COMPARE_PICKER_KEYS: [(&str, &str); 4] = [
    ("i", "type"),
    ("ctrl-v", "paste"),
    ("enter", "choose"),
    ("esc", "close"),
];
/// Below this width, a diff or details take the whole width rather than
/// share it with the panes, which would leave each too narrow to read.
const NARROW_BELOW: u16 = 60;

/// Whether the terminal is too narrow for the panes and a diff side by side.
/// Tests take it as wide, whatever terminal runs them.
fn narrow_terminal() -> bool {
    !cfg!(test) && ratatui::crossterm::terminal::size().is_ok_and(|(width, _)| width < NARROW_BELOW)
}
/// The preview's share of the width, focused or not. Zooming gives it all of it.
const DIFF_PERCENT: u16 = 80;
const REVIEW_DIFF_PERCENT: u16 = 60;
/// The most of the left column's height that Branches and Changes can take,
/// as percentages, so that the graph always keeps a good part of it.
const BRANCHES_MAX_PERCENT: u16 = 40;
const CHANGES_MAX_PERCENT: u16 = 30;
const CHANGES_FOCUSED_MAX_PERCENT: u16 = 50;

/// What a panel wants the app to do after handling a key.
pub enum Action {
    None,
    /// Show this diff, opening the pane if needed. If it's already showing,
    /// move into it.
    OpenDiff(DiffSource),
    /// The selection moved: update the diff, but only if one is already open.
    PreviewDiff(DiffSource),
    Refresh,
    Message(String),
    Error(String),
    Confirm(Confirm),
    OpenCommitBox,
    OpenGraphPicker,
    CloseCompare,
    /// Compare these two refs, A then B, on the Compare tab.
    Compare(String, String),
    /// Compare this commit with a ref the user picks.
    CompareWith(String),
    Copy(String),
    /// Show these commit details on the right. If they're already showing,
    /// move into them.
    OpenDetails(CommitDetails),
    /// Do this with a stash, from the stash view or the graph.
    Stash(StashAction, Stash),
    /// Leave the stash view, back to the list of stashes.
    CloseStash,
    /// Stage or unstage files, from the Changes pane, which the app does so
    /// it can be undone.
    Staging(Staging),
}

/// What the Changes pane stages or unstages.
pub enum Staging {
    Stage(String),
    Unstage(String),
    StageAll,
    UnstageAll,
}

/// What can be done with a stash. Making one is left to `:git stash`, which
/// has the options for what to put in it.
#[derive(Clone, Copy, PartialEq)]
pub enum StashAction {
    /// Its changes back, all unstaged, keeping it.
    Apply,
    /// Apply, then drop it, unless applying conflicted.
    Pop,
    Drop,
}

impl StashAction {
    /// The stash keys, the same in the graph, the stash view and `:stash`.
    pub fn from_key(key: KeyCode) -> Option<StashAction> {
        match key {
            KeyCode::Char('a') => Some(StashAction::Apply),
            KeyCode::Char('p') => Some(StashAction::Pop),
            KeyCode::Char('d') => Some(StashAction::Drop),
            _ => None,
        }
    }
}

impl Action {
    /// The outcome of a git command that changed the repository.
    pub fn after_change(result: Result<()>) -> Action {
        match result {
            Ok(()) => Action::Refresh,
            Err(error) => Action::Error(error.to_string()),
        }
    }
}

/// A destructive operation waiting for y/n.
pub enum Confirm {
    Restore(String),
    /// d inside a file's diff: the change the active line is in, as a patch
    /// to take back out of the file.
    RestoreChange {
        path: String,
        patch: String,
    },
    DeleteUntracked(String),
    /// D: every change not staged, as d would discard each.
    DiscardAll {
        restore: Vec<String>,
        delete: Vec<String>,
    },
    /// Closing loses refs the user may have taken a while to pick, and tab
    /// already leaves the comparison without losing it.
    CloseCompare,
    DropStash(Stash),
    /// d on the Review tab: this comment, by its index in the review.
    DeleteComment(usize),
    /// D on the Review tab: every comment.
    ClearReview,
    /// enter on a branch checked out in another worktree: switching there,
    /// as `:cd` would, since it can't be checked out here too.
    SwitchWorktree {
        branch: String,
        folder: std::path::PathBuf,
        /// Where it is, as the Branches pane shows it.
        place: String,
    },
}

/// The panes on the left. Each tab has its own: Branches, Changes and Graph
/// on the Repo tab, and one each on the others.
#[derive(Clone, Copy, PartialEq)]
enum Pane {
    Branches,
    Changes,
    Graph,
    Compare,
    /// The Review tab's list of comments.
    Review,
}

/// The views. Repo is the panes; each Compare shows how two refs differ, or
/// a stash, by its place among the comparisons open, and one shows empty
/// while none are; Review lists the comments written on diffs, and only shows
/// while there are some.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Tab {
    Repo,
    Compare(usize),
    Review,
}

/// A comparison open on its own tab, with that tab's view while another shows.
struct Comparison {
    panel: ComparePanel,
    saved: Option<View>,
}

/// The right-hand side: a diff or a commit's details, never both. Each stays
/// in its mode: moving onto a commit leaves a diff alone, and moving onto a
/// file leaves the details alone.
enum Preview {
    None,
    Diff(DiffPane),
    Details(DetailsPane),
}

/// What a tab shows, which it keeps while another tab shows.
struct View {
    /// The pane focused on the left, or the one esc goes back to from the
    /// preview.
    pane: Pane,
    /// Whether the user moved into the preview.
    in_preview: bool,
    preview: Preview,
    zoomed: bool,
    /// The refs fingerprint as the tab was put aside, so its diff can be
    /// read again on showing if a ref has moved since.
    put_aside_at: Option<String>,
}

impl View {
    /// A tab as it first opens: on its own list, with nothing on the right.
    fn fresh(tab: Tab) -> View {
        let pane = match tab {
            Tab::Repo => Pane::Changes,
            Tab::Compare(_) => Pane::Compare,
            Tab::Review => Pane::Review,
        };
        View {
            pane,
            in_preview: false,
            preview: Preview::None,
            zoomed: false,
            put_aside_at: None,
        }
    }

    /// Whether this pane has the focus, rather than another or the preview.
    fn focused(&self, pane: Pane) -> bool {
        !self.in_preview && self.pane == pane
    }

    fn diff(&self) -> Option<&DiffPane> {
        match &self.preview {
            Preview::Diff(diff) => Some(diff),
            _ => None,
        }
    }

    fn diff_mut(&mut self) -> Option<&mut DiffPane> {
        match &mut self.preview {
            Preview::Diff(diff) => Some(diff),
            _ => None,
        }
    }

    fn details(&self) -> Option<&DetailsPane> {
        match &self.preview {
            Preview::Details(details) => Some(details),
            _ => None,
        }
    }

    fn has_preview(&self) -> bool {
        !matches!(self.preview, Preview::None)
    }

    /// Closes the diff, leaving any details open.
    fn close_diff(&mut self) {
        if matches!(self.preview, Preview::Diff(_)) {
            self.preview = Preview::None;
        }
    }
}

pub struct App {
    /// The repo shown, which every git call runs in.
    repo: Repo,
    /// What `u` undoes: the stagings and discards made in this repo.
    history: undo::History,
    tab: Tab,
    /// The showing tab's focus and preview.
    view: View,
    /// The Repo and Review tabs while not showing, each put aside until it
    /// shows again. None for a tab that opens fresh. Comparisons keep theirs.
    saved_repo: Option<View>,
    saved_review: Option<View>,
    branches: BranchesPanel,
    staging: StagingPanel,
    graph: GraphPanel,
    /// The comparisons open, in their tabs' order.
    compares: Vec<Comparison>,
    /// Comments on diffs' lines, for whoever made the changes.
    review: Review,
    review_list: ReviewList,
    /// Diffs side by side or unified, once the user chooses with `s`. Until
    /// then it depends on the room there is.
    split: Option<bool>,
    /// Diffs show the whole file rather than just the changes, after `e`. It
    /// stays that way while moving between files, for reading with context.
    whole: bool,
    modal: Modal,
    /// `g` was pressed, and the next key says what for: `gg` the top, `gc`
    /// and `gC` a comment.
    pending_g: bool,
    commit_draft: String,
    /// The last commits yanked, oldest first, as labels starting with the sha.
    recent_yanks: Vec<String>,
    message: String,
    should_quit: bool,
    last_refresh: Instant,
    /// How refs and HEAD looked at the last full reload.
    refs_fingerprint: String,
    /// Editors, and messages to Neovim, started in the background and still
    /// running, collected once they end.
    editor_commands: Vec<Child>,
    /// The background thread doing slow reads: auto-refresh and colouring.
    worker: Worker,
    colors: ColorCache,
    /// A `:git` command running in the background.
    running: Option<Running>,
    /// The command to run next, after one that failed: what git suggested,
    /// or the same one in the terminal. The command line offers it, and tab
    /// takes it. Gone once any command runs.
    suggestion: Option<String>,
    fetcher: Fetcher,
    /// A `:!` command to run once the key that asked for it is handled, as
    /// it needs the terminal, which only the main loop has.
    shell_line: Option<String>,
    /// A terminal editor to open, for the same reason: what to show as its
    /// command, its name, and the command.
    editor_in_terminal: Option<(String, String, Command)>,
    /// Inside Neovim, how to follow its working folder to another repo.
    follow: Option<editor::Follow>,
    /// Inside Neovim, how to hear of files saved there, to show them at once.
    saved: Option<editor::Saved>,
    /// Inside Neovim's sidebar, its width: the Repo tab's panes keep it over
    /// the whole editor too, so they stay put as the right side comes and goes.
    sidebar: Option<u16>,
    /// What gclic last asked the sidebar's plugin for: the whole editor, or
    /// the sidebar, where it starts.
    asked_full: bool,
    /// The user went over the whole editor with z, and stays there until z
    /// or ctrl-g goes back, rather than when the diff closes.
    chose_full: bool,
    /// The Repo tab's panes' width beside a diff, if set, in columns.
    panes_width: Option<u16>,
    /// What `o` does, "open in nvim", naming the editor it opens.
    editor_hint: String,
    /// `gp` or `gP`, with how many commits it would bring over, when there
    /// are any. Kept here for the status line, which borrows its hints.
    sync_hints: Vec<(&'static str, String)>,
    /// Where `:cd` looks for repos. It stays put as the repo changes, so the
    /// same repos are a few keys away.
    search_root: PathBuf,
    /// Where the repo is, for the tab bar: the folder it's in, with `~` for
    /// home, and its own name.
    project: (String, String),
    /// The repo's colour, for the bar at the top.
    accent: Accent,
    /// Whether that bar shows, which `:color off` turns off for every repo.
    accent_bar: bool,
    /// Counts the refreshes, which follow every change gclic makes. A poll
    /// asked for before the latest one may have read the repo before a
    /// change, so its result is dropped.
    generation: u64,
    /// Numbers the reads asked of the worker for the graph and comparisons,
    /// so each pane takes only the result of the last one it asked for.
    reads: u64,
}

impl App {
    pub fn new(repo: Repo, search_root: PathBuf) -> App {
        let mut app = App {
            search_root,
            running: None,
            suggestion: None,
            fetcher: Fetcher::new(&repo),
            shell_line: None,
            editor_in_terminal: None,
            follow: editor::Follow::from_env(),
            saved: editor::Saved::from_env(),
            sidebar: editor::sidebar_width(),
            asked_full: false,
            chose_full: false,
            panes_width: editor::panes_width(),
            sync_hints: Vec::new(),
            editor_hint: match editor::parent_nvim() {
                Some(_) => "open in nvim".to_string(),
                None => format!("open in {}", editor::name(&editor::setting())),
            },
            tab: Tab::Repo,
            view: View::fresh(Tab::Repo),
            saved_repo: None,
            saved_review: None,
            review: Review::default(),
            review_list: ReviewList::new(),
            branches: BranchesPanel::new(&repo),
            staging: StagingPanel::new(&repo),
            graph: GraphPanel::new(&repo),
            compares: Vec::new(),
            split: None,
            whole: false,
            modal: Modal::None,
            pending_g: false,
            commit_draft: String::new(),
            recent_yanks: Vec::new(),
            message: String::new(),
            should_quit: false,
            last_refresh: Instant::now(),
            refs_fingerprint: String::new(),
            editor_commands: Vec::new(),
            worker: Worker::start(&repo),
            colors: ColorCache::default(),
            project: project_location(repo.root()),
            accent: Accent::of(&repo),
            accent_bar: accent::bar_shown(&repo),
            generation: 0,
            reads: 0,
            history: undo::History::default(),
            repo,
        };
        app.refresh();
        app
    }

    pub fn run(mut self, terminal: &mut DefaultTerminal) -> Result<()> {
        // gclic only draws after a key, a resize, or news from the worker, a
        // command or a fetch, and when the fetch note's "10s ago" moves on.
        let mut changed = true;
        let mut fetch_note = None;
        let mut last_key = Instant::now();
        // A key, or a file saved in Neovim: the user is at work, in gclic or
        // beside it, which keeps the remotes being fetched.
        let mut last_active = Instant::now();
        let mut followed = Instant::now();
        while !self.should_quit {
            changed |= self.take_worker_results();
            changed |= self.take_command_result();
            changed |= self.fetcher.keep_fetching(last_active.elapsed());
            self.branches.search_sha();
            let note = self.fetch_note();
            changed |= note != fetch_note;
            self.ask_for_layout();
            if changed {
                terminal.draw(|frame| self.render(frame))?;
                changed = false;
                fetch_note = note;
            }
            if event::poll(KEY_WAIT)? {
                let was_idle = last_key.elapsed() >= IDLE_AFTER;
                self.handle_waiting_keys(terminal)?;
                changed = true;
                last_key = Instant::now();
                last_active = last_key;
                // Back after a while away: what changed meanwhile shows now.
                if was_idle {
                    self.poll_repo();
                }
            }
            if followed.elapsed() >= FOLLOW_EVERY {
                changed |= self.follow_neovim();
                if self.saved_in_neovim() {
                    self.poll_repo();
                    last_active = Instant::now();
                }
                followed = Instant::now();
            }
            // Popups included, as they only cover part of the screen.
            if self.last_refresh.elapsed() >= refresh_every(last_key.elapsed()) {
                self.poll_repo();
            }
        }
        Ok(())
    }

    /// Handles every key already waiting before the next draw. A paste comes
    /// as one key per letter, so it then shows at once, not letter by letter.
    fn handle_waiting_keys(&mut self, terminal: &mut DefaultTerminal) -> Result<()> {
        loop {
            if let Event::Key(key) = event::read()?
                && key.kind == KeyEventKind::Press
            {
                self.handle_key(key);
                if let Some(line) = self.shell_line.take() {
                    let note = crate::terminal::run_in_terminal(terminal, self.repo.root(), &line)?;
                    self.refresh();
                    if let Some(note) = note {
                        self.message = note;
                    }
                }
                if let Some((shown, name, command)) = self.editor_in_terminal.take() {
                    let note =
                        crate::terminal::hand_terminal(terminal, &shown, &name, vec![command])?;
                    // The file may have changed.
                    self.refresh();
                    if let Some(note) = note {
                        self.message = note;
                    }
                }
            }
            if self.should_quit || !event::poll(Duration::ZERO)? {
                return Ok(());
            }
        }
    }

    fn close_preview(&mut self) {
        self.view.preview = Preview::None;
    }

    /// Scroll is kept when the diff is the same one, reloaded.
    /// A diff that was prefetched shows straight from the cache, without
    /// waiting for git. If the file has changed since, the next poll or
    /// refresh brings the newer version, as for any change made elsewhere.
    fn show_diff(&mut self, source: DiffSource) {
        if let Some(diff) = self.view.diff_mut()
            && diff.source == source
        {
            let result = diff.reload(&self.repo);
            self.report(result);
            return;
        }
        let view = self.view_of(&source);
        if let Some((text, colored)) = self.colors.latest(&view) {
            self.view.preview = Preview::Diff(DiffPane::colored(&self.repo, view, text, colored));
            return;
        }
        match DiffPane::load(&self.repo, view) {
            Ok(diff) => self.view.preview = Preview::Diff(diff),
            // A refresh can get here while a popup is open, such as the
            // command line while typing, which an error popup would replace.
            Err(error) if !matches!(self.modal, Modal::None) => self.message = error.to_string(),
            Err(error) => self.modal = Modal::Error(error.to_string()),
        }
    }

    /// Shows a commit's details on the right, and asks the worker how big
    /// it is, which the details show once it's counted.
    fn show_details(&mut self, details: CommitDetails) {
        self.worker.count_size(details.sha.clone());
        self.view.preview = Preview::Details(DetailsPane::new(details));
    }

    fn report(&mut self, result: Result<()>) {
        if let Err(error) = result {
            self.message = error.to_string();
        }
    }

    pub fn handle_key(&mut self, key: KeyEvent) {
        self.message.clear();
        // gg goes to the top in the popups too, as in the panes, where
        // handle_main_key waits for the second g.
        let takes_gg = matches!(&self.modal, Modal::Help(_) | Modal::Output(_))
            || matches!(&self.modal, Modal::Picker(picker, _) if !picker.is_typing());
        let key = if takes_gg {
            ui::gg(&mut self.pending_g, key)
        } else {
            Some(key)
        };
        let Some(key) = key else {
            return;
        };

        // Taken out of `self` so that handlers can freely use `self` while
        // holding it. Handlers put back whatever should stay open.
        match std::mem::replace(&mut self.modal, Modal::None) {
            Modal::None => self.handle_main_key(key),
            Modal::Picker(picker, usage) => self.handle_picker_key(picker, usage, key),
            Modal::Confirm(confirm) => self.handle_confirm_key(confirm, key),
            Modal::CommitBox => self.handle_commit_key(key),
            Modal::CommentBox(comment) => self.handle_comment_key(comment, key),
            Modal::ConfirmQuit => match key.code {
                KeyCode::Enter => self.should_quit = true,
                KeyCode::Esc => {}
                _ => self.modal = Modal::ConfirmQuit,
            },
            Modal::Help(mut help) => {
                if help.handle_key(key) {
                    self.modal = Modal::Help(help);
                }
            }
            // Any key dismisses it.
            Modal::Error(_) => {}
            Modal::Command(line) => self.handle_command_key(line, key),
            Modal::Output(mut output) => {
                if output.handle_key(key) {
                    self.modal = Modal::Output(output);
                }
            }
        }
        // The cursor may have moved, so the diffs one key away may have changed.
        self.request_colors();
    }

    fn handle_main_key(&mut self, key: KeyEvent) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            // While a command runs, ctrl-c stops it rather than gclic.
            KeyCode::Char('c') if ctrl && self.running.is_some() => {
                if let Some(running) = &mut self.running {
                    running.stop();
                }
            }
            // Asks first, as q does: pressed to stop a command just as it ends,
            // it would otherwise quit gclic.
            KeyCode::Char('c') if ctrl => self.modal = Modal::ConfirmQuit,
            // In Neovim's sidebar, ctrl-g goes back from the whole editor to
            // the sidebar, and from the sidebar hides gclic.
            KeyCode::Char('g') if ctrl && self.sidebar.is_some() => self.shrink(),
            // While searching branches or commits, letters belong to the search.
            _ if self.view.focused(Pane::Branches) && self.branches.is_typing() => {
                self.send_to_focused_panel(key);
            }
            _ if self.view.focused(Pane::Graph) && self.graph.is_typing() => {
                self.send_to_focused_panel(key);
            }
            // The key after g.
            _ if self.pending_g => {
                self.pending_g = false;
                match key.code {
                    KeyCode::Char('g') => {
                        self.send_to_focused_panel(KeyEvent::from(KeyCode::Char('g')))
                    }
                    KeyCode::Char('c') => self.comment_on_line(),
                    KeyCode::Char('C') => self.comment_on_file(),
                    KeyCode::Char('p') => self.pull(),
                    KeyCode::Char('P') => self.push(),
                    _ => {}
                }
            }
            KeyCode::Char('g') => self.pending_g = true,
            KeyCode::Char('u') if key.modifiers.is_empty() && self.where_staging_is() => {
                self.undo(false)
            }
            KeyCode::Char('r')
                if key.modifiers == KeyModifiers::CONTROL && self.where_staging_is() =>
            {
                self.undo(true)
            }
            KeyCode::Char('q') => self.modal = Modal::ConfirmQuit,
            // h and l move between the Repo tab's panes. Elsewhere they're the
            // pane's own: a diff scrolls sideways, Compare's tree folds.
            KeyCode::Char('h') if self.tab == Tab::Repo && !self.view.in_preview => {
                self.move_focus(false)
            }
            KeyCode::Char('l') if self.tab == Tab::Repo && !self.view.in_preview => {
                self.move_focus(true)
            }
            KeyCode::Char('?') => self.modal = Modal::Help(HelpPopup::new(self.help_section())),
            KeyCode::Char(':') => self.modal = Modal::Command(String::new()),
            KeyCode::Char('o') => self.open_in_editor(),
            KeyCode::Char('r') if self.compare().is_some() => self.swap_compare(),
            KeyCode::Tab => self.cycle_tab(true),
            KeyCode::BackTab => self.cycle_tab(false),
            KeyCode::Char('e') if self.view.diff().is_some() => self.toggle_whole_files(),
            // A diff on screen takes n and N from any pane, so its changes can
            // be stepped through while browsing files. The graph's own n and N,
            // between commits, work when there's no diff, and between a
            // search's matches always, until esc clears it.
            KeyCode::Char('n' | 'N')
                if !self.view.in_preview
                    && self.view.diff().is_some()
                    && !(self.view.focused(Pane::Graph) && self.graph.is_searching()) =>
            {
                if let Some(diff) = self.view.diff_mut() {
                    diff.handle_key(key);
                }
            }
            // Inside a working-tree diff, space takes the change the active
            // line is in, as it takes the file in the list.
            KeyCode::Char(' ') if self.in_working_tree_diff() => {
                self.stage_active_change();
            }
            KeyCode::Char('d') if key.modifiers.is_empty() && self.in_working_tree_diff() => {
                self.ask_to_restore_active_change();
            }
            KeyCode::Char('s') if self.view.diff().is_some() => {
                self.split = self.view.diff().map(|diff| !diff.is_split());
            }
            // On the Compare tab, c starts a new comparison, as c compares from
            // where the user is in the other panes.
            KeyCode::Char('c') if self.view.focused(Pane::Compare) => self.open_compare_picker(),
            // In Neovim's sidebar, z makes gclic bigger, and back from the
            // biggest it can be: from the sidebar over the whole editor, and
            // back without a diff or details, which z zooms as anywhere.
            KeyCode::Char('z') if self.sidebar.is_some() && !self.view.has_preview() => {
                self.grow_or_shrink()
            }
            KeyCode::Char('z') if self.view.has_preview() => {
                self.view.zoomed = !self.view.zoomed;
                if self.view.zoomed {
                    self.focus_preview();
                }
            }
            KeyCode::Esc => self.handle_escape(),
            _ => self.send_to_focused_panel(key),
        }
    }

    fn handle_escape(&mut self) {
        if self.view.in_preview {
            self.view.zoomed = false;
            self.view.in_preview = false;
            if let Some(diff) = self.view.diff_mut() {
                diff.reset_shift();
            }
        // A graph search goes first, as it takes n and N from the diff.
        } else if self.view.focused(Pane::Graph) && self.graph.is_searching() {
            self.send_to_focused_panel(KeyEvent::from(KeyCode::Esc));
        // A comparison's diff opens with it, but esc from its list still
        // closes the diff first, as the status line says, and only then the
        // comparison, after asking, or goes back to the stashes.
        } else if self.view.has_preview() {
            self.close_preview();
        } else if self.view.pane == Pane::Compare && self.compare().is_none() {
            self.go_to_tab(Tab::Repo);
        } else {
            self.send_to_focused_panel(KeyEvent::from(KeyCode::Esc));
        }
    }

    fn send_to_focused_panel(&mut self, key: KeyEvent) {
        let action = if self.view.in_preview {
            match &mut self.view.preview {
                Preview::Diff(diff) => {
                    diff.handle_key(key);
                    Action::None
                }
                Preview::Details(details) if key.code == KeyCode::Char('y') => {
                    Action::Copy(details.sha().to_string())
                }
                Preview::Details(details) => {
                    details.handle_key(key);
                    Action::None
                }
                Preview::None => Action::None,
            }
        } else {
            match self.view.pane {
                Pane::Branches => self.branches.handle_key(key),
                Pane::Changes => self.staging.handle_key(key),
                Pane::Graph => self.graph.handle_key(key),
                Pane::Compare => match self.compare_mut() {
                    Some(compare) => compare.handle_key(key),
                    None => Action::None,
                },
                Pane::Review => {
                    let action = self.review_list.handle_key(&self.review, key);
                    self.act_on_review(action);
                    Action::None
                }
            }
        };
        self.apply(action);
        if self.view.focused(Pane::Graph) {
            self.sync_details();
            self.ask_for_more_commits();
        }
    }

    fn apply(&mut self, action: Action) {
        match action {
            Action::None => {}
            Action::OpenDiff(source) => {
                if self.view.diff().is_some_and(|diff| diff.source == source) {
                    self.focus_preview();
                } else {
                    self.show_diff(source);
                }
            }
            Action::PreviewDiff(source) => {
                if self.view.diff().is_some() {
                    self.show_diff(source);
                }
            }
            Action::Refresh => self.refresh(),
            Action::Staging(staging) => self.stage(staging),
            Action::Message(message) => self.message = message,
            Action::Error(error) => self.modal = Modal::Error(error),
            Action::Confirm(confirm) => self.modal = Modal::Confirm(confirm),
            Action::OpenCommitBox => self.modal = Modal::CommitBox,
            Action::OpenGraphPicker => self.open_graph_picker(),
            Action::OpenDetails(details) => {
                if self
                    .view
                    .details()
                    .is_some_and(|shown| shown.sha() == details.sha)
                {
                    self.focus_preview();
                } else {
                    self.show_details(details);
                }
            }
            // Closing a comparison goes on to the next, or back to the Repo
            // tab after the last.
            Action::CloseCompare => self.modal = Modal::Confirm(Confirm::CloseCompare),
            Action::Stash(action, stash) => self.act_on_stash(action, stash),
            Action::CloseStash => {
                self.close_current_compare();
                self.open_stash_picker();
            }
            Action::Compare(a, b) => self.start_compare(a, b),
            Action::CompareWith(sha) => {
                self.open_compare_b_picker(git::display_ref(&self.repo, &sha))
            }
            Action::Copy(sha) => match copy_to_clipboard(&sha) {
                Ok(()) => {
                    if let Some(label) = git::commit_label(&self.repo, &sha) {
                        remember_yank(&mut self.recent_yanks, label);
                    }
                    self.message = format!("Copied {sha}");
                }
                Err(error) => self.modal = Modal::Error(error.to_string()),
            },
        }
    }

    fn swap_compare(&mut self) {
        if let Some(compare) = self.compare_mut() {
            let action = compare.swap();
            self.apply(action);
            // A read under way was of the other way round.
            self.ask_for_reads();
        }
    }

    /// Steps along the left-hand panes, wrapping around at the ends. The preview
    /// isn't one of them: Enter or i goes into it and Esc comes back.
    fn move_focus(&mut self, forward: bool) {
        // By the tab showing: a comparison kept on the Compare tab mustn't
        // take over h and l on the Repo tab.
        let order = match self.tab {
            Tab::Compare(_) => vec![Pane::Compare],
            Tab::Review => vec![Pane::Review],
            Tab::Repo => vec![Pane::Branches, Pane::Changes, Pane::Graph],
        };
        let current = order
            .iter()
            .position(|pane| *pane == self.view.pane)
            .unwrap_or(0);
        let next = if forward {
            ui::next_index(current, order.len())
        } else {
            ui::previous_index(current, order.len())
        };
        if next != current {
            self.focus_left(order[next]);
        }
    }

    fn focus_preview(&mut self) {
        self.view.in_preview = true;
    }

    /// Moves to a left-hand pane, which must be on screen, so zoom ends.
    fn focus_left(&mut self, pane: Pane) {
        self.view.zoomed = false;
        self.view.in_preview = false;
        self.view.pane = pane;
    }

    /// Shows how `a` and `b` differ on a Compare tab of its own, or goes to
    /// the one already open for them.
    fn start_compare(&mut self, a: String, b: String) {
        if let Some((index, reversed)) = self.find_compare(|c| c.compares(&a, &b)) {
            return self.go_to_compare(index, reversed);
        }
        match ComparePanel::new(&self.repo, a, b) {
            Ok(compare) => self.show_compare(compare),
            Err(error) => self.modal = Modal::Error(error.to_string()),
        }
    }

    /// The comparison open that `matches`, by its place, and whether it goes
    /// the other way round.
    fn find_compare(
        &self,
        matches: impl Fn(&ComparePanel) -> Option<bool>,
    ) -> Option<(usize, bool)> {
        self.compares
            .iter()
            .enumerate()
            .find_map(|(index, c)| matches(&c.panel).map(|reversed| (index, reversed)))
    }

    /// Goes to the comparison open at `index`, swapped round if `reversed`,
    /// as asked for again.
    fn go_to_compare(&mut self, index: usize, reversed: bool) {
        self.go_to_tab(Tab::Compare(index));
        if reversed {
            self.swap_compare();
        }
    }

    /// Puts a comparison, or a stash, on a tab of its own, after the
    /// comparison showing or else after the last, and goes to it, with its
    /// first file's diff. A stash already open is gone to instead.
    fn show_compare(&mut self, mut compare: ComparePanel) {
        if let Some(stash) = compare.stash_shown()
            && let Some((index, _)) = self.find_compare(|c| {
                c.stash_shown()
                    .is_some_and(|s| s.sha == stash.sha)
                    .then_some(false)
            })
        {
            return self.go_to_compare(index, false);
        }
        let at = match self.tab {
            Tab::Compare(index) if index < self.compares.len() => index + 1,
            _ => self.compares.len(),
        };
        let first = compare.selected_source();
        // Just read, as of the refs the last refresh saw. If they've moved
        // since, the next refresh reads it again.
        compare.read_at(&self.refs_fingerprint);
        self.compares.insert(
            at,
            Comparison {
                panel: compare,
                saved: None,
            },
        );
        // The empty Compare tab, if showing, becomes this one. Just read,
        // it's not read again.
        if self.tab == Tab::Compare(at) {
            self.view = View::fresh(self.tab);
        } else {
            self.switch_tab(Tab::Compare(at));
        }
        self.focus_left(Pane::Compare);
        // The first file's diff shows beside the list at once, where there's
        // room for both. Too narrow, it would hide the list.
        if let Some(source) = first.filter(|_| !narrow_terminal()) {
            self.show_diff(source);
        }
    }

    /// The comparison on the tab showing, if any.
    fn compare(&self) -> Option<&ComparePanel> {
        match self.tab {
            Tab::Compare(index) => self.compares.get(index).map(|c| &c.panel),
            _ => None,
        }
    }

    fn compare_mut(&mut self) -> Option<&mut ComparePanel> {
        match self.tab {
            Tab::Compare(index) => self.compares.get_mut(index).map(|c| &mut c.panel),
            _ => None,
        }
    }

    /// Closes the comparison showing, as esc does.
    fn close_current_compare(&mut self) {
        if let Tab::Compare(index) = self.tab {
            self.close_compare(index);
        }
    }

    /// Closes the comparison at `index`. Showing, the next one shows in its
    /// place, or after the last the one before it, or the Repo tab after the
    /// only one. Otherwise, as when popping the stash shown from the Repo
    /// tab, the tab showing stays as it is.
    fn close_compare(&mut self, index: usize) {
        if index >= self.compares.len() {
            return;
        }
        self.compares.remove(index);
        match self.tab {
            Tab::Compare(showing) if showing == index => {
                let next = if index < self.compares.len() {
                    Some(index)
                } else {
                    index.checked_sub(1)
                };
                // Its view goes with it, rather than being put aside.
                self.tab = match next {
                    Some(next) => Tab::Compare(next),
                    None => Tab::Repo,
                };
                let saved = match next {
                    Some(next) => self.compares[next].saved.take(),
                    None => self.saved_repo.take(),
                };
                self.view = saved.unwrap_or_else(|| View::fresh(self.tab));
                self.catch_up_view();
                self.ask_for_reads();
            }
            Tab::Compare(showing) if showing > index => self.tab = Tab::Compare(showing - 1),
            _ => {}
        }
    }

    /// Switches every diff between the whole file and just the changes. It
    /// stays that way while moving between files, for reading with context.
    fn toggle_whole_files(&mut self) {
        self.whole = !self.whole;
        // The cache keeps both kinds, so the other one, prefetched, shows
        // coloured at once.
        self.sync_whole();
    }

    /// Loads the open diff again if it's the other kind, whole or just the
    /// changes, as when `e` was pressed on another tab.
    fn sync_whole(&mut self) {
        let whole = self.whole;
        if let Some(diff) = self.view.diff_mut()
            && diff.whole != whole
        {
            let result = diff.reload_as(&self.repo, whole);
            self.report(result);
        }
    }

    /// The tabs `tab` goes through: a comparison's each, or one empty while
    /// there are none, and Review only while there are comments.
    fn tabs(&self) -> Vec<Tab> {
        let mut tabs = vec![Tab::Repo];
        tabs.extend((0..self.compares.len().max(1)).map(Tab::Compare));
        if !self.review.is_empty() {
            tabs.push(Tab::Review);
        }
        tabs
    }

    /// The tab `tab` leads to, or shift-tab when not `forward`.
    fn next_tab(&self, forward: bool) -> Tab {
        let tabs = self.tabs();
        let current = tabs.iter().position(|tab| *tab == self.tab).unwrap_or(0);
        let next = if forward {
            ui::next_index(current, tabs.len())
        } else {
            ui::previous_index(current, tabs.len())
        };
        tabs[next]
    }

    /// Brings a view just shown again up to date: its diff the kind the
    /// others are, whole or just the changes, and read again if it may have
    /// changed while put aside, and its details on the graph's commit.
    fn catch_up_view(&mut self) {
        let moved = self
            .view
            .put_aside_at
            .take()
            .is_some_and(|at| at != self.refs_fingerprint);
        if self.view.has_preview() {
            self.sync_diff(moved);
            self.sync_whole();
            self.sync_details();
            self.request_colors();
        }
    }

    /// Where `tab` keeps its view while another shows. None for the empty
    /// Compare tab, which opens fresh each time.
    fn saved_view(&mut self, tab: Tab) -> Option<&mut Option<View>> {
        match tab {
            Tab::Repo => Some(&mut self.saved_repo),
            Tab::Review => Some(&mut self.saved_review),
            Tab::Compare(index) => self.compares.get_mut(index).map(|c| &mut c.saved),
        }
    }

    fn cycle_tab(&mut self, forward: bool) {
        self.go_to_tab(self.next_tab(forward));
    }

    /// Shows another tab, as it was left, putting the showing one aside.
    fn go_to_tab(&mut self, tab: Tab) {
        if tab == self.tab {
            return;
        }
        self.switch_tab(tab);
        // Only the comparison showing is kept current, so one shown again
        // catches up on what's moved meanwhile.
        if matches!(tab, Tab::Compare(_)) {
            self.ask_for_reads();
        }
    }

    /// `go_to_tab`, but without reading a comparison again.
    fn switch_tab(&mut self, tab: Tab) {
        if tab == self.tab {
            return;
        }
        let view = self
            .saved_view(tab)
            .and_then(Option::take)
            .unwrap_or_else(|| View::fresh(tab));
        let mut showing = std::mem::replace(&mut self.view, view);
        showing.put_aside_at = Some(self.refs_fingerprint.clone());
        if let Some(saved) = self.saved_view(self.tab) {
            *saved = Some(showing);
        }
        // A read under way for the comparison left would be replaced on the
        // worker by the next one's, so it's asked for again when it shows.
        if let Some(compare) = self.compare_mut() {
            compare.drop_pending();
        }
        self.tab = tab;
        self.catch_up_view();
        // The Review tab opens on its selected comment's line.
        if tab == Tab::Review && self.view.diff().is_none() {
            self.show_selected_comment();
        }
    }
}

/// How often to read the repo again, after `idle` without a key.
fn refresh_every(idle: Duration) -> Duration {
    if idle < IDLE_AFTER {
        REFRESH_IN_USE
    } else {
        REFRESH_IDLE
    }
}

/// On Linux the copy may only last while gclic runs, as there the program
/// that copied holds the clipboard. macOS and Windows keep it.
/// Tests keep what they copy to themselves, rather than on the clipboard of
/// whoever runs them.
fn copy_to_clipboard(text: &str) -> Result<()> {
    #[cfg(test)]
    {
        COPIED.with(|copied| *copied.borrow_mut() = Some(text.to_string()));
        Ok(())
    }
    #[cfg(not(test))]
    {
        arboard::Clipboard::new()?.set_text(text)?;
        Ok(())
    }
}

#[cfg(test)]
thread_local! {
    /// What the test on this thread last copied.
    static COPIED: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
}

/// What the test on this thread last copied, taking it.
#[cfg(test)]
fn take_copied() -> Option<String> {
    COPIED.with(|copied| copied.borrow_mut().take())
}
