//! Feature 2: the commit chain. `layout` and `reach_masks` are pure functions
//! over commits; `GraphPanel` holds the state and draws them.

use crate::app::Action;
use crate::app::StashAction;
use crate::file_list::{FOLDER, NAME, NAME_KEPT, file_line};
use crate::git::{self, Branch, Commit, DiffSource, FileEntry, Repo, Stash};
use crate::ui;
use anyhow::Result;
use ratatui::Frame;
use ratatui::crossterm::event::{KeyCode, KeyEvent};
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use std::collections::{HashMap, HashSet};
use std::thread;

/// Also read by the app, which writes key marks right after it.
pub const TITLE: &str = " Graph ";

/// How many commits the graph reads at first. Nearing the last one read, it
/// reads twice as many, as long as git has more.
const COMMIT_LIMIT: usize = 500;
/// The number of refs that fit in the bitmask `reach_masks` builds.
const MAX_MASK_BITS: usize = 64;
const PALETTE: [Color; 6] = [
    Color::Green,
    Color::LightBlue,
    Color::Magenta,
    Color::Yellow,
    Color::Cyan,
    Color::Red,
];
/// Stashes hang off the history rather than belong to a branch, so they get
/// a muted colour of their own, apart from the branches' palette.
const STASH_COLOR: Color = Color::Indexed(245);

/// Puts each stash just above the commit it was made on, as a commit with that
/// one parent, so it hangs off it like a short branch. Stashes made on commits
/// not shown are left out. They come newest first, and a newer one goes above
/// an older one on the same commit. Returns the commits and the stashes shown.
fn with_stashes(mut commits: Vec<Commit>, stashes: Vec<Stash>) -> (Vec<Commit>, Vec<Stash>) {
    let mut shown = Vec::new();
    for stash in stashes {
        let Some(base) = commits.iter().position(|commit| commit.sha == stash.base) else {
            continue;
        };
        let commit = Commit {
            sha: stash.sha.clone(),
            parents: vec![stash.base.clone()],
            // Its age where a commit's author goes.
            author: stash.age.clone(),
            subject: stash.message.clone(),
        };
        commits.insert(base, commit);
        shown.push(stash);
    }
    (commits, shown)
}

/// One character of the drawing. `commit` is the commit it leads to, whose
/// color it takes, so a line changes color where the history changes owner.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Glyph {
    pub ch: char,
    pub commit: Option<usize>,
}

/// The drawing for one commit. `layout` returns one per commit, in the same order.
#[derive(Debug, PartialEq)]
pub struct Row {
    /// The bead, the lines passing it, and any lines forking or joining at it.
    pub glyphs: Vec<Glyph>,
    /// The lines leaving this commit, drawn alongside its files when it is expanded.
    pub below: Vec<Glyph>,
}

/// Assigns each commit a column and draws the lines between them.
///
/// `lanes` holds, per column, the sha that the line running through it is
/// heading for. Commits must be ordered with children before parents.
pub fn layout(commits: &[Commit]) -> Vec<Row> {
    let index_of: HashMap<&str, usize> = commits
        .iter()
        .enumerate()
        .map(|(i, commit)| (commit.sha.as_str(), i))
        .collect();
    let mut lanes: Vec<Option<&str>> = Vec::new();
    let mut rows = Vec::with_capacity(commits.len());

    for (index, commit) in commits.iter().enumerate() {
        let sha = commit.sha.as_str();

        // A commit continues the leftmost line heading for it. With no such
        // line it is a branch tip and starts a new one.
        let column = lanes
            .iter()
            .position(|lane| *lane == Some(sha))
            .unwrap_or_else(|| free_lane(&mut lanes, 0));
        let above = lanes.clone();

        // The lines reaching the bead sideways, as their column and the commit
        // they lead to. First, any other lines heading for this commit join it.
        let mut sideways: Vec<(usize, Option<usize>)> = (column + 1..lanes.len())
            .filter(|&other| lanes[other] == Some(sha))
            .map(|other| (other, Some(index)))
            .collect();

        // The first parent continues straight down.
        lanes[column] = commit.parents.first().map(String::as_str);

        // Merge commits send a line to each further parent.
        for parent in commit.parents.iter().skip(1) {
            let parent = parent.as_str();
            let lane = lanes
                .iter()
                .position(|lane| *lane == Some(parent))
                .unwrap_or_else(|| {
                    let new = free_lane(&mut lanes, column + 1);
                    lanes[new] = Some(parent);
                    new
                });
            if lane != column {
                sideways.push((lane, index_of.get(parent).copied()));
            }
        }

        // Only freed now, as a new line starting in a column where another ends
        // would look like a single line running through.
        for lane in lanes.iter_mut().filter(|lane| **lane == Some(sha)) {
            *lane = None;
        }

        let glyphs = commit_glyphs(index, column, &above, &lanes, sideways, &index_of);
        rows.push(Row {
            glyphs,
            below: lane_glyphs(&lanes, &index_of),
        });

        while lanes.last() == Some(&None) {
            lanes.pop();
        }
    }
    rows
}

/// The first empty column at or after `from`, adding one if needed.
fn free_lane(lanes: &mut Vec<Option<&str>>, from: usize) -> usize {
    match (from..lanes.len()).find(|&i| lanes[i].is_none()) {
        Some(free) => free,
        None => {
            lanes.push(None);
            lanes.len() - 1
        }
    }
}

/// A row with a vertical line for every active lane. Each column is two
/// characters wide: the lane itself, then a gap that connectors can cross.
fn lane_glyphs(lanes: &[Option<&str>], index_of: &HashMap<&str, usize>) -> Vec<Glyph> {
    let mut glyphs = Vec::with_capacity(lanes.len() * 2);
    for lane in lanes {
        match lane {
            Some(sha) => glyphs.push(Glyph {
                ch: '│',
                commit: index_of.get(*sha).copied(),
            }),
            None => glyphs.push(Glyph {
                ch: ' ',
                commit: None,
            }),
        }
        glyphs.push(Glyph {
            ch: ' ',
            commit: None,
        });
    }
    glyphs
}

/// A commit's row: its bead, with `above` and `below` being the lanes on either
/// side of it and `sideways` the lines running horizontally from it.
fn commit_glyphs(
    index: usize,
    column: usize,
    above: &[Option<&str>],
    below: &[Option<&str>],
    mut sideways: Vec<(usize, Option<usize>)>,
    index_of: &HashMap<&str, usize>,
) -> Vec<Glyph> {
    let is_active =
        |lanes: &[Option<&str>], lane: usize| lanes.get(lane).is_some_and(|l| l.is_some());

    // New lanes only exist below, the ones that just ended only above.
    let lanes: Vec<Option<&str>> = (0..above.len().max(below.len()))
        .map(|lane| {
            below
                .get(lane)
                .copied()
                .flatten()
                .or(above.get(lane).copied().flatten())
        })
        .collect();
    let mut glyphs = lane_glyphs(&lanes, index_of);

    // The farthest go first, so where lines overlap each cell takes the color
    // of the nearest one, and every line shows up to where it ends.
    sideways.sort_by_key(|(lane, _)| std::cmp::Reverse(lane.abs_diff(column)));
    for &(lane, commit) in &sideways {
        let (from, to) = (lane.min(column) * 2, lane.max(column) * 2);
        for (x, glyph) in glyphs.iter_mut().enumerate().take(to + 1).skip(from) {
            glyph.commit = commit;
            if x % 2 == 1 {
                glyph.ch = '─';
            }
        }
    }

    let reach = |pick: fn(usize, usize) -> usize| {
        sideways
            .iter()
            .fold(column, |far, (lane, _)| pick(far, *lane))
    };
    let (left, right) = (reach(usize::min), reach(usize::max));
    for lane in left..=right {
        let (up, down) = (is_active(above, lane), is_active(below, lane));
        glyphs[lane * 2].ch = box_char(up, down, lane > left, lane < right);
    }
    let ch = bead_char(
        is_active(above, column),
        is_active(below, column),
        left < column,
        right > column,
    );
    glyphs[column * 2] = Glyph {
        ch,
        commit: Some(index),
    };
    glyphs
}

/// The filled bead whose lines reach the given edges of its cell, so that beads
/// on consecutive rows are joined by an unbroken line. These are the "branch
/// drawing" symbols in the Private Use Area, which kitty introduced for git
/// graphs: U+F5EE to U+F60D, alternating filled and hollow. Ghostty and kitty
/// draw them themselves, but other terminals need a font that has them.
fn bead_char(up: bool, down: bool, left: bool, right: bool) -> char {
    match (up, down, left, right) {
        (false, false, false, false) => '\u{f5ee}',
        (false, false, false, true) => '\u{f5f0}',
        (false, false, true, false) => '\u{f5f2}',
        (false, false, true, true) => '\u{f5f4}',
        (false, true, false, false) => '\u{f5f6}',
        (true, false, false, false) => '\u{f5f8}',
        (true, true, false, false) => '\u{f5fa}',
        (false, true, false, true) => '\u{f5fc}',
        (false, true, true, false) => '\u{f5fe}',
        (true, false, false, true) => '\u{f600}',
        (true, false, true, false) => '\u{f602}',
        (true, true, false, true) => '\u{f604}',
        (true, true, true, false) => '\u{f606}',
        (false, true, true, true) => '\u{f608}',
        (true, false, true, true) => '\u{f60a}',
        (true, true, true, true) => '\u{f60c}',
    }
}

/// Overrides whether the beads use the branch drawing symbols: `1` to use
/// them, `0` for plain beads. Unset, gclic goes by the terminal.
const BRANCH_SYMBOLS_VARIABLE: &str = "GCLIC_BRANCH_SYMBOLS";

/// Whether the terminal draws the branch drawing symbols itself, so the beads
/// can use them. Elsewhere they'd show as empty boxes, so plain beads are used.
fn draws_branch_symbols() -> bool {
    static DRAWS: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *DRAWS.get_or_init(|| branch_symbols_from(|name| std::env::var(name).ok()))
}

/// No terminal can be asked whether it draws a character, so this goes by the
/// override if there is one, and otherwise by how the terminal identifies
/// itself.
fn branch_symbols_from(var: impl Fn(&str) -> Option<String>) -> bool {
    match var(BRANCH_SYMBOLS_VARIABLE).as_deref().map(str::trim) {
        Some("1" | "true" | "yes" | "on") => return true,
        Some("0" | "false" | "no" | "off") => return false,
        _ => {}
    }
    let var = |name: &str| var(name).unwrap_or_default();
    // WezTerm's nightly builds draw them too, but its stable release
    // doesn't, so it gets plain beads.
    matches!(var("TERM_PROGRAM").as_str(), "ghostty" | "rex")
        || var("TERM") == "xterm-kitty"
        || !var("KITTY_WINDOW_ID").is_empty()
}

fn is_bead(ch: char) -> bool {
    ('\u{f5ee}'..='\u{f60d}').contains(&ch)
}

/// The hollow bead that comes right after each filled one in `bead_char`.
fn hollow(bead: char) -> char {
    char::from_u32(bead as u32 + 1).unwrap_or(bead)
}

/// The box-drawing character with arms in the given directions.
fn box_char(up: bool, down: bool, left: bool, right: bool) -> char {
    match (up, down, left, right) {
        (true, true, true, true) => '┼',
        (true, true, true, false) => '┤',
        (true, true, false, true) => '├',
        (true, false, true, true) => '┴',
        (false, true, true, true) => '┬',
        (true, false, true, false) => '╯',
        (true, false, false, true) => '╰',
        (false, true, true, false) => '╮',
        (false, true, false, true) => '╭',
        (_, _, true, _) | (_, _, _, true) => '─',
        (true, _, _, _) | (_, true, _, _) => '│',
        _ => ' ',
    }
}

/// For each commit, a bitmask of which tips can reach it (bit i = tips[i]).
/// One pass is enough because children come before their parents.
pub fn reach_masks(commits: &[Commit], tips: &[String]) -> Vec<u64> {
    let mut reach: HashMap<&str, u64> = HashMap::new();
    for (i, tip) in tips.iter().enumerate().take(MAX_MASK_BITS) {
        *reach.entry(tip.as_str()).or_default() |= 1 << i;
    }
    let mut masks = Vec::with_capacity(commits.len());
    for commit in commits {
        let mask = reach.get(commit.sha.as_str()).copied().unwrap_or(0);
        masks.push(mask);
        for parent in &commit.parents {
            *reach.entry(parent.as_str()).or_default() |= mask;
        }
    }
    masks
}

/// The branch each ref belongs to, numbered in the order they come. Refs with
/// the same key are one branch, the key being the branch name without its
/// remote, so `feature` and `origin/feature` match. The exception is when one
/// branch is all that's selected: telling it apart from its remote is then the
/// point of the view, so each ref counts as a branch of its own.
fn ref_branches(keys: &[String]) -> Vec<usize> {
    if keys.iter().all(|key| *key == keys[0]) {
        return (0..keys.len()).collect();
    }
    let mut seen: Vec<&String> = Vec::new();
    keys.iter()
        .map(|key| {
            seen.iter().position(|k| *k == key).unwrap_or_else(|| {
                seen.push(key);
                seen.len() - 1
            })
        })
        .collect()
}

/// A branch's color, by its number from `ref_branches`.
fn branch_color(branch: usize) -> Color {
    PALETTE[branch % PALETTE.len()]
}

/// The color of each commit, given which refs reach it (see `reach_masks`) and
/// the branch each ref belongs to: that of the branch furthest behind among
/// them, the one with the fewest commits since they parted. So if `feature` is
/// ahead of `main`, the history they share takes main's color, and only the
/// commits ahead take feature's. A branch is as far along as the furthest of
/// its refs, so that pushing or pulling it changes no color. Between branches
/// as far along as each other, the first one selected gives it.
fn commit_colors(masks: &[u64], branches: &[usize]) -> Vec<Color> {
    // Masks only have room for the first MAX_MASK_BITS refs.
    let refs = branches.len().min(MAX_MASK_BITS);
    // What two refs share counts the same for both, so the one that reaches
    // fewer commits in all has fewer since they parted.
    let reached: Vec<usize> = (0..refs)
        .map(|bit| masks.iter().filter(|&mask| mask & (1 << bit) != 0).count())
        .collect();
    let furthest = |branch: usize| {
        let its_refs = (0..refs).filter(|&bit| branches[bit] == branch);
        its_refs.map(|bit| reached[bit]).max()
    };
    let mut order: Vec<usize> = (0..refs).collect();
    // Stable, so ties keep the order they were selected in.
    order.sort_by_cached_key(|&bit| furthest(branches[bit]));
    masks
        .iter()
        .map(|mask| {
            let first = order.iter().find(|&&bit| mask & (1 << bit) != 0);
            first.map_or(PALETTE[0], |&bit| branch_color(branches[bit]))
        })
        .collect()
}

/// A named ref on screen and the commit it points at.
pub struct Tip {
    name: String,
    sha: String,
}

/// A commit opened as a drop-down, listing its changed files under it.
struct Expanded {
    sha: String,
    files: Vec<FileEntry>,
}

/// One row on screen.
enum Display {
    /// An index into `commits`.
    Commit(usize),
    /// A file of an expanded commit, as indexes into `commits` and its files.
    File { commit: usize, file: usize },
}

pub struct GraphPanel {
    repo: Repo,
    /// Refs the user picked. Empty means the default view.
    custom_refs: Vec<String>,
    tips: Vec<Tip>,
    /// The color of each tip, in the same order.
    colors: Vec<Color>,
    /// Per commit, parallel to `commits`.
    commit_colors: Vec<Color>,
    unpushed: Vec<bool>,
    commits: Vec<Commit>,
    rows: Vec<Row>,
    /// Index into `commits`.
    selected: usize,
    scroll: usize,
    expanded: Vec<Expanded>,
    /// The file under the cursor, in the selected commit. None while the
    /// cursor is on the commit itself.
    selected_file: Option<usize>,
    /// The stashes among `commits`.
    stashes: Vec<Stash>,
    /// The search `i` types: a sha's start, or words in a commit's title or
    /// its author's name. Matches are marked, and n and N go between them.
    search: String,
    /// Whether keys go to the search.
    typing: bool,
    /// Where the cursor was when typing began, to search on from.
    search_from: usize,
    /// n found no match below among the commits read, while git has more:
    /// more are read, and the next match looked for in them.
    search_on: bool,
    /// How many commits to read: `COMMIT_LIMIT` at first, then twice as
    /// many each time the cursor nears the last one read.
    limit: usize,
    /// Whether git had more commits than the last read took in.
    more: bool,
    /// The refs fingerprint the commits were last asked for at. Nothing the
    /// graph shows changes until a ref moves, so until then they aren't read
    /// again.
    asked_at: Option<String>,
    /// The read under way on the worker, by its number. Only its result is
    /// taken: any other is for refs or a limit since replaced.
    pending: Option<u64>,
    /// Whether the commits have been read, and shown, at least once.
    read_once: bool,
    /// Rows the commits last had on screen, which is how near the last one
    /// read the cursor gets before more are read.
    page: usize,
    /// How many times commits were read and taken in, for tests.
    #[cfg(test)]
    pub reads: usize,
}

/// What the graph asks the worker to read.
pub struct Request {
    /// The refs picked with b, or none for the default ones.
    pub refs: Vec<String>,
    pub limit: usize,
}

/// The commits read for the graph, laid out, ready to show. Read on the
/// worker, or here for the first read.
pub struct Loaded {
    tips: Vec<Tip>,
    commits: Vec<Commit>,
    stashes: Vec<Stash>,
    rows: Vec<Row>,
    unpushed: HashSet<String>,
    more: bool,
}

/// Reads the commits reachable from `refs`, or the default refs if there are
/// none, up to `limit`, with the stashes made on them.
pub fn load(repo: &Repo, refs: &[String], limit: usize) -> Result<Loaded> {
    let refs = if refs.is_empty() {
        git::default_refs(repo)
    } else {
        refs.to_vec()
    };
    let shas = git::resolve_all(repo, &refs);
    let tips: Vec<Tip> = refs
        .into_iter()
        .zip(shas)
        .filter_map(|(name, sha)| Some(Tip { name, sha: sha? }))
        .collect();

    let names: Vec<String> = tips.iter().map(|tip| tip.name.clone()).collect();
    let (commits, unpushed, stashes) = if names.is_empty() {
        (Vec::new(), HashSet::new(), Vec::new())
    } else {
        // Three separate git calls, so they run at once.
        thread::scope(|scope| {
            let unpushed = scope.spawn(|| git::unpushed(repo, &names));
            // Without them the graph still shows the history.
            let stashes = scope.spawn(|| git::stashes(repo).unwrap_or_default());
            let commits = git::log(repo, &names, limit);
            let unpushed = unpushed
                .join()
                .unwrap_or_else(|_| Err(anyhow::anyhow!("git crashed")));
            let stashes = stashes.join().unwrap_or_default();
            Ok::<_, anyhow::Error>((commits?, unpushed?, stashes))
        })?
    };
    let more = commits.len() == limit;
    let (commits, stashes) = with_stashes(commits, stashes);
    let rows = layout(&commits);
    Ok(Loaded {
        tips,
        commits,
        stashes,
        rows,
        unpushed,
        more,
    })
}

impl GraphPanel {
    pub fn new(repo: &Repo) -> GraphPanel {
        GraphPanel {
            repo: repo.clone(),
            custom_refs: Vec::new(),
            tips: Vec::new(),
            colors: Vec::new(),
            commit_colors: Vec::new(),
            unpushed: Vec::new(),
            commits: Vec::new(),
            rows: Vec::new(),
            selected: 0,
            scroll: 0,
            expanded: Vec::new(),
            selected_file: None,
            stashes: Vec::new(),
            search: String::new(),
            typing: false,
            search_from: 0,
            search_on: false,
            limit: COMMIT_LIMIT,
            more: false,
            asked_at: None,
            pending: None,
            read_once: false,
            page: 0,
            #[cfg(test)]
            reads: 0,
        }
    }

    /// Whether keys go to the search.
    pub fn is_typing(&self) -> bool {
        self.typing
    }

    /// Whether a search is under way, typed or not, which takes n and N.
    pub fn is_searching(&self) -> bool {
        self.typing || !self.search.is_empty()
    }

    /// Whether the commit at `index` matches the search.
    fn is_match(&self, index: usize) -> bool {
        self.commits
            .get(index)
            .is_some_and(|commit| commit_matches(commit, &self.search))
    }

    /// The commits matching the search, top to bottom.
    fn matches(&self) -> Vec<usize> {
        (0..self.commits.len())
            .filter(|&index| self.is_match(index))
            .collect()
    }

    /// Onto the first match from where the search began, or above it if
    /// there's none below. Where it began, if nothing matches.
    fn go_to_first_match(&mut self) {
        let matches = self.matches();
        let target = matches
            .iter()
            .find(|&&index| index >= self.search_from)
            .or(matches.first())
            .copied()
            .unwrap_or(self.search_from);
        self.select_commit(target);
    }

    /// n and N while searching: the next match down, or up, round past the
    /// ends. Past the last commit read, while git has more, n reads more
    /// and looks on in them instead.
    fn go_to_match(&mut self, forward: bool) {
        let matches = self.matches();
        if forward && self.more && !matches.iter().any(|&index| index > self.selected) {
            self.search_on = true;
            return;
        }
        let target = if forward {
            matches
                .iter()
                .find(|&&index| index > self.selected)
                .or(matches.first())
        } else {
            matches
                .iter()
                .rev()
                .find(|&&index| index < self.selected)
                .or(matches.last())
        };
        if let Some(&target) = target {
            self.select_commit(target);
        }
    }

    /// Typing a search: letters go into it, and the cursor jumps to the
    /// first match as it grows. enter or esc stop typing, keeping it.
    fn type_search(&mut self, key: KeyEvent) {
        self.search_on = false;
        match key.code {
            KeyCode::Enter | KeyCode::Esc => self.typing = false,
            _ => {
                if ui::type_into(&mut self.search, key) {
                    self.go_to_first_match();
                }
            }
        }
    }

    /// What the search line says at its right: which match the cursor is on,
    /// or how many there are, or that none of the loaded commits match.
    fn search_note(&self) -> Option<String> {
        if self.search.is_empty() {
            return None;
        }
        let matches = self.matches();
        Some(
            match matches.iter().position(|&index| index == self.selected) {
                _ if self.search_on => format!("looking past the last {}…", self.commits_read()),
                _ if matches.is_empty() && self.has_more_history() => {
                    format!("none in the last {}", self.commits_read())
                }
                _ if matches.is_empty() => "none".to_string(),
                Some(at) => format!("{} of {}", at + 1, matches.len()),
                None => format!("{} found", matches.len()),
            },
        )
    }

    /// The stash at this row, if it is one.
    fn stash_at(&self, index: usize) -> Option<&Stash> {
        let sha = &self.commits.get(index)?.sha;
        self.stashes.iter().find(|stash| stash.sha == *sha)
    }

    /// Whether git had more commits than the graph read.
    fn has_more_history(&self) -> bool {
        self.more
    }

    /// Whether more commits are being read, past the last one shown.
    fn is_reading_more(&self) -> bool {
        self.pending.is_some() && self.more && self.limit > self.commits_read()
    }

    /// How many commits were read, not counting the stashes among them.
    fn commits_read(&self) -> usize {
        self.commits.len() - self.stashes.len()
    }

    fn is_on_stash(&self) -> bool {
        self.stash_at(self.selected).is_some()
    }

    /// The refs on screen, whether picked or the default view's.
    /// The commits' titles, top to bottom.
    #[cfg(test)]
    pub fn shown_subjects(&self) -> Vec<String> {
        self.commits
            .iter()
            .map(|commit| commit.subject.clone())
            .collect()
    }

    pub fn shown_refs(&self) -> Vec<String> {
        self.tips.iter().map(|tip| tip.name.clone()).collect()
    }

    pub fn is_default_view(&self) -> bool {
        self.custom_refs.is_empty()
    }

    /// Shows the history of other refs, read here, from the top: as many
    /// commits as at first.
    pub fn set_refs(&mut self, refs: Vec<String>, branches: &[Branch]) -> Result<()> {
        self.custom_refs = refs;
        self.limit = COMMIT_LIMIT;
        self.search_on = false;
        self.expanded.clear();
        self.selected = 0;
        self.selected_file = None;
        let result = self.refresh();
        self.color_by(branches);
        result
    }

    fn is_on_file(&self) -> bool {
        self.selected_file.is_some()
    }

    /// The commit under the cursor, or the one its file belongs to.
    pub fn selected_sha(&self) -> Option<&str> {
        self.commits
            .get(self.selected)
            .map(|commit| commit.sha.as_str())
    }

    fn is_selected_expanded(&self) -> bool {
        self.expanded_at(self.selected).is_some()
    }

    fn has_expanded(&self) -> bool {
        !self.expanded.is_empty()
    }

    /// The keys that do something now, for the status line. Some depend on
    /// what's open on the right: the diff `shown`, and the commit whose
    /// details show.
    pub fn hints(
        &self,
        shown: Option<&DiffSource>,
        details: Option<&str>,
    ) -> Vec<ui::Hint<'static>> {
        if self.typing {
            return vec![("", "type a sha, title words or author"), ("enter", "done")];
        }
        // space shows the selected commit's details, or moves into them if
        // they show.
        let details = if details.is_some() && details == self.selected_sha() {
            ("space", "focus details")
        } else {
            ("space", "details")
        };
        let mut hints = Vec::new();
        if !self.search.is_empty() {
            hints.push(("n/N", "match"));
        }
        if self.is_on_file() {
            hints.extend(ui::enter_diff_hint(self.selected_file_source(), shown));
            if shown.is_none() && self.search.is_empty() {
                hints.push(("n/N", "commit"));
            }
            hints.extend([details, ("y", "copy sha")]);
            return hints;
        }
        hints.push(if self.is_selected_expanded() {
            ("enter", "collapse")
        } else {
            ("enter", "expand")
        });
        if self.is_on_stash() {
            hints.extend([("a", "apply"), ("p", "pop"), ("d", "drop")]);
        }
        hints.extend([
            details,
            ("i", "search"),
            ("c", "compare"),
            ("y", "copy sha"),
            ("b", "choose branches"),
        ]);
        // Only worth it when open commits' files are in the way.
        if self.has_expanded() && shown.is_none() && self.search.is_empty() {
            hints.push(("n/N", "commit"));
        }
        hints
    }

    /// What esc does, if anything.
    pub fn esc_hint(&self) -> Option<&'static str> {
        if !self.search.is_empty() {
            Some("clear search")
        } else if self.is_on_file() || self.is_selected_expanded() {
            Some("collapse")
        } else if self.has_expanded() {
            Some("collapse all")
        } else {
            None
        }
    }

    /// The drop-down of the commit at `index`, if it is open.
    fn expanded_at(&self, index: usize) -> Option<&Expanded> {
        let sha = &self.commits.get(index)?.sha;
        self.expanded.iter().find(|expanded| expanded.sha == *sha)
    }

    /// Whether a read asked of the worker hasn't come back yet.
    #[cfg(test)]
    pub fn is_reading(&self) -> bool {
        self.pending.is_some()
    }

    /// Whether the commits have been read yet, which the first time happens
    /// here rather than on the worker, so the graph never starts out empty.
    pub fn has_read(&self) -> bool {
        self.read_once
    }

    /// Forgets the read under way, as when the worker had to be restarted,
    /// so the next refresh asks for one again.
    pub fn ask_again(&mut self) {
        self.pending = None;
        self.asked_at = None;
    }

    /// Reads the commits here, waiting for git, as of the refs `fingerprint`.
    pub fn read_now(&mut self, fingerprint: &str) -> Result<()> {
        self.refresh()?;
        self.asked_at = Some(fingerprint.to_string());
        Ok(())
    }

    /// The read to ask the worker for, numbered `id`, if a ref has moved since
    /// the commits were last asked for, by `fingerprint`: staging or
    /// restoring files leaves the graph as it was.
    pub fn ask_if_moved(&mut self, fingerprint: &str, id: u64) -> Option<Request> {
        if self.asked_at.as_deref() == Some(fingerprint) {
            return None;
        }
        self.asked_at = Some(fingerprint.to_string());
        Some(self.ask(id))
    }

    /// The read to ask the worker for, numbered `id`, if the cursor is within
    /// a page of the last commit read, or a search looks past it, and git has
    /// more: twice as many.
    pub fn ask_for_more(&mut self, id: u64) -> Option<Request> {
        let near_end = self.selected + self.page.max(1) >= self.commits.len();
        if !self.more || self.pending.is_some() || !(near_end || self.search_on) {
            return None;
        }
        self.limit *= 2;
        Some(self.ask(id))
    }

    /// Numbered `id`, this read replaces any under way.
    fn ask(&mut self, id: u64) -> Request {
        self.pending = Some(id);
        Request {
            refs: self.custom_refs.clone(),
            limit: self.limit,
        }
    }

    /// Takes in a read from the worker, unless another has been asked for
    /// since. Whether it was taken. Failed, the next refresh asks again.
    pub fn take(&mut self, id: u64, loaded: Result<Loaded>) -> Result<bool> {
        if self.pending != Some(id) {
            return Ok(false);
        }
        self.pending = None;
        match loaded {
            Ok(loaded) => {
                self.show(loaded);
                Ok(true)
            }
            Err(error) => {
                self.asked_at = None;
                Err(error)
            }
        }
    }

    /// Reads the commits here, waiting for git. Any read under way on the
    /// worker is for what this replaces, so its result is dropped.
    pub fn refresh(&mut self) -> Result<()> {
        let loaded = load(&self.repo, &self.custom_refs, self.limit)?;
        self.pending = None;
        self.show(loaded);
        Ok(())
    }

    /// Shows commits just read, with the cursor on the same commit, or on
    /// the tip as new commits arrive while it's at the top.
    fn show(&mut self, loaded: Loaded) {
        #[cfg(test)]
        {
            self.reads += 1;
        }
        self.read_once = true;
        let selected_sha = self.commits.get(self.selected).map(|c| c.sha.clone());
        // Browsing the top of the chain follows new commits as they arrive.
        // A selected file stays selected, along with the commit it belongs to.
        let follow_tip = self.selected == 0 && !self.is_on_file();
        let Loaded {
            tips,
            commits,
            stashes,
            rows,
            unpushed,
            more,
        } = loaded;
        self.tips = tips;
        self.commits = commits;
        self.stashes = stashes;
        self.rows = rows;
        self.more = more;
        self.unpushed = self
            .commits
            .iter()
            .map(|commit| unpushed.contains(&commit.sha))
            .collect();

        let commits = &self.commits;
        self.expanded
            .retain(|expanded| commits.iter().any(|commit| commit.sha == expanded.sha));

        if follow_tip {
            // The tip, below any stashes made on it.
            self.selected = (0..self.commits.len())
                .find(|&index| self.stash_at(index).is_none())
                .unwrap_or(0);
        } else {
            let same_commit = selected_sha
                .and_then(|sha| self.commits.iter().position(|commit| commit.sha == sha));
            self.selected = same_commit
                .unwrap_or(self.selected)
                .min(self.commits.len().saturating_sub(1));
        }
        if self.expanded_at(self.selected).is_none() {
            self.selected_file = None;
        }
        // A search looking past the last commit read goes on in the new ones.
        if std::mem::take(&mut self.search_on) && !self.search.is_empty() {
            self.go_to_match(true);
        }
    }

    /// Colours the refs and commits, which needs the list of branches: a
    /// branch and its remotes share a colour. Kept apart from `refresh` so the
    /// list is fetched once, by the Branches pane, while the graph loads.
    pub fn color_by(&mut self, branches: &[Branch]) {
        let color_keys: Vec<String> = self
            .tips
            .iter()
            .map(|tip| {
                let branch = branches.iter().find(|branch| branch.name == tip.name);
                branch.map_or(tip.name.clone(), |branch| branch.local_name.clone())
            })
            .collect();
        let ref_branches = ref_branches(&color_keys);
        self.colors = ref_branches.iter().map(|&b| branch_color(b)).collect();
        let shas: Vec<String> = self.tips.iter().map(|tip| tip.sha.clone()).collect();
        self.commit_colors = commit_colors(&reach_masks(&self.commits, &shas), &ref_branches);
        for index in 0..self.commits.len() {
            if self.stash_at(index).is_some() {
                self.commit_colors[index] = STASH_COLOR;
            }
        }
    }

    /// The first ref on screen pointing at this commit, in the order they were
    /// picked, or the sha if none does. A comparison then names the branch,
    /// and follows it if it moves.
    fn name_for(&self, sha: String) -> String {
        self.tips
            .iter()
            .find(|tip| tip.sha == sha)
            .map_or(sha, |tip| tip.name.clone())
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> Action {
        if self.typing {
            self.type_search(key);
            return Action::None;
        }
        // Checked first, as it's the way out if the chosen branches were deleted.
        if key.code == KeyCode::Char('b') {
            return Action::OpenGraphPicker;
        }
        let Some(sha) = self.commits.get(self.selected).map(|c| c.sha.clone()) else {
            return Action::None;
        };
        if let Some(stash) = self.stash_at(self.selected) {
            let action = StashAction::from_key(key.code);
            if let Some(action) = action {
                return Action::Stash(action, stash.clone());
            }
        }
        match key.code {
            KeyCode::Char('y') => return Action::Copy(sha),
            KeyCode::Char('c') => return Action::CompareWith(self.name_for(sha)),
            // The search, as in the Branches pane, to edit if there is one.
            KeyCode::Char('i') => {
                self.typing = true;
                self.search_from = self.selected;
                return Action::None;
            }
            KeyCode::Esc if !self.search.is_empty() => {
                self.search.clear();
                self.search_on = false;
                return Action::None;
            }
            KeyCode::Char(' ') => {
                return match git::commit_details(&self.repo, &sha) {
                    Ok(details) => Action::OpenDetails(details),
                    Err(error) => Action::Error(error.to_string()),
                };
            }
            _ => {}
        }

        let last = self.commits.len() - 1;
        match key.code {
            KeyCode::Char('j') | KeyCode::Down => self.move_down(),
            KeyCode::Char('k') | KeyCode::Up => self.move_up(),
            KeyCode::Char('g') => self.select_commit(0),
            KeyCode::Char('G') => self.select_commit(last),
            KeyCode::Char('n') if !self.search.is_empty() => self.go_to_match(true),
            KeyCode::Char('N') if !self.search.is_empty() => self.go_to_match(false),
            KeyCode::Char('n') => self.next_commit(),
            KeyCode::Char('N') => self.previous_commit(),
            KeyCode::Enter => return self.open_selection(sha),
            KeyCode::Esc => {
                self.collapse();
                return Action::None;
            }
            _ => return Action::None,
        }
        match self.selected_file_source() {
            Some(source) => Action::PreviewDiff(source),
            None => Action::None,
        }
    }

    fn select_commit(&mut self, index: usize) {
        self.selected = index;
        self.selected_file = None;
    }

    /// Closes the selected commit's drop-down. On a closed commit, closes them all.
    fn collapse(&mut self) {
        if self.expanded_at(self.selected).is_some() {
            self.remove_selected_drop_down();
        } else {
            self.expanded.clear();
        }
    }

    fn remove_selected_drop_down(&mut self) {
        let sha = self.commits[self.selected].sha.clone();
        self.expanded.retain(|expanded| expanded.sha != sha);
        self.selected_file = None;
    }

    /// Walks down through a commit's files, if it is expanded, then on to the
    /// next commit. On the last row, it stays.
    fn move_down(&mut self) {
        if let Some(expanded) = self.expanded_at(self.selected) {
            let next = self.selected_file.map_or(0, |file| file + 1);
            if next < expanded.files.len() {
                self.selected_file = Some(next);
                return;
            }
        }
        self.next_commit();
    }

    /// Jumps to the next commit, past the files of an expanded one. On the
    /// last commit, it stays.
    fn next_commit(&mut self) {
        if self.selected + 1 < self.commits.len() {
            self.select_commit(self.selected + 1);
        }
    }

    /// Jumps to the previous commit, past the files of an expanded one. From
    /// one of a commit's files, goes back up to the commit first, like going
    /// to the start of a hunk.
    fn previous_commit(&mut self) {
        if self.selected_file.is_some() {
            self.selected_file = None;
        } else if self.selected > 0 {
            self.select_commit(self.selected - 1);
        }
    }

    /// The mirror of `move_down`: into the files of an expanded commit from below.
    fn move_up(&mut self) {
        if let Some(file) = self.selected_file {
            self.selected_file = file.checked_sub(1);
            return;
        }
        // On the first row, it stays.
        if self.selected == 0 {
            return;
        }
        self.select_commit(self.selected - 1);
        self.selected_file = self
            .expanded_at(self.selected)
            .and_then(|expanded| expanded.files.len().checked_sub(1));
    }

    /// The diffs one key away among the open commits' files, most likely
    /// first: the selected file's, then the files j and k lead to. From a
    /// commit, j leads into its first file and k into the last file above.
    /// The other jumps (n/N, g/G) land on commits, which have no diff.
    pub fn file_sources_around(&self) -> Vec<DiffSource> {
        // Every file row, in the order they're shown.
        let files: Vec<(usize, usize)> = (0..self.commits.len())
            .filter_map(|commit| self.expanded_at(commit).map(|e| (commit, e.files.len())))
            .flat_map(|(commit, count)| (0..count).map(move |file| (commit, file)))
            .collect();
        let picks: Vec<(usize, usize)> = match self.selected_file {
            Some(file) => {
                let Some(here) = files.iter().position(|&row| row == (self.selected, file)) else {
                    return Vec::new();
                };
                [Some(here), Some(here + 1), here.checked_sub(1)]
                    .into_iter()
                    .flatten()
                    .filter_map(|index| files.get(index).copied())
                    .collect()
            }
            None => {
                let below = files.iter().find(|(commit, _)| *commit == self.selected);
                let above = files
                    .iter()
                    .rev()
                    .find(|(commit, _)| commit + 1 == self.selected);
                below.into_iter().chain(above).copied().collect()
            }
        };
        picks
            .into_iter()
            .filter_map(|(commit, file)| self.file_source(commit, file))
            .collect()
    }

    fn file_source(&self, commit: usize, file: usize) -> Option<DiffSource> {
        let expanded = self.expanded_at(commit)?;
        let entry = expanded.files.get(file)?;
        let (sha, path) = (expanded.sha.clone(), entry.path.clone());
        Some(match self.stash_at(commit) {
            Some(_) => DiffSource::Stash {
                sha,
                path,
                untracked: entry.status == '?',
            },
            None => DiffSource::Commit { sha, path },
        })
    }

    pub fn selected_file_source(&self) -> Option<DiffSource> {
        self.file_source(self.selected, self.selected_file?)
    }

    /// Enter: on a file opens its diff, on a commit toggles its drop-down.
    fn open_selection(&mut self, sha: String) -> Action {
        if let Some(source) = self.selected_file_source() {
            return Action::OpenDiff(source);
        }
        if self.expanded_at(self.selected).is_some() {
            self.remove_selected_drop_down();
            return Action::None;
        }
        let files = match self.stash_at(self.selected) {
            Some(stash) => git::stash_files(&self.repo, stash),
            None => git::commit_files(&self.repo, &sha),
        };
        match files {
            Ok(files) if files.is_empty() => {
                Action::Message("No files changed in this commit".to_string())
            }
            Ok(files) => {
                self.expanded.push(Expanded { sha, files });
                Action::None
            }
            Err(error) => Action::Error(error.to_string()),
        }
    }

    pub fn render(&mut self, frame: &mut Frame, area: Rect, focused: bool) {
        let block = ui::panel(TITLE.to_string(), focused);
        let mut inner = block.inner(area);
        frame.render_widget(block, area);

        // The search line only takes up room while it's in use.
        if self.is_searching() && inner.height > 0 {
            let line = Rect { height: 1, ..inner };
            self.render_search(frame, line);
            inner.y += 1;
            inner.height -= 1;
        }
        self.render_chain(frame, inner, focused);
    }

    fn render_chain(&mut self, frame: &mut Frame, area: Rect, focused: bool) {
        if self.commits.is_empty() {
            let note = Line::styled("No commits yet", Style::default().fg(ui::DIM));
            frame.render_widget(note, area);
            return;
        }
        let display = self.display_rows();
        let selected_line = display
            .iter()
            .position(|row| match row {
                Display::File { commit, file } => {
                    *commit == self.selected && self.selected_file == Some(*file)
                }
                Display::Commit(index) => self.selected_file.is_none() && *index == self.selected,
            })
            .unwrap_or(0);

        // Opening a drop-down shows as many of its files as fit.
        let height = area.height as usize;
        self.page = height;
        if self.selected_file.is_none()
            && let Some(expanded) = self.expanded_at(self.selected)
        {
            let files = expanded.files.len();
            self.scroll = ui::keep_visible(self.scroll, selected_line + files, height);
        }
        self.scroll = ui::keep_visible(self.scroll, selected_line, height);

        let width = area.width as usize;
        let mut lines: Vec<Line> = display
            .iter()
            .skip(self.scroll)
            .take(height)
            .map(|row| match row {
                Display::Commit(index) => self.commit_line(*index, focused, width),
                Display::File { commit, file } => {
                    self.file_row_line(*commit, *file, focused, width)
                }
            })
            .collect();
        let at_end = self.scroll + lines.len() == display.len();
        if at_end && self.is_reading_more() {
            lines.push(Line::styled("┊ loading…", Style::default().fg(ui::DIM)));
        } else if at_end && self.has_more_history() {
            lines.push(Line::styled("┊", Style::default().fg(ui::DIM)));
        }
        ui::render_lines(frame, area, lines);
    }

    /// The search, as the pickers show theirs, with how it's going at the right.
    fn render_search(&self, frame: &mut Frame, area: Rect) {
        let mut spans = vec![
            Span::styled("> ", Style::default().fg(ui::accent())),
            Span::raw(self.search.as_str()),
        ];
        if self.typing {
            spans.push(Span::styled("▏", Style::default().fg(ui::accent())));
            spans.push(Span::styled(" enter done", Style::default().fg(ui::DIM)));
        }
        frame.render_widget(Line::from(spans), area);
        if let Some(note) = self.search_note() {
            let note = Line::styled(format!("{note} "), Style::default().fg(ui::DIM));
            frame.render_widget(note.right_aligned(), area);
        }
    }

    /// One row per commit, with each expanded commit's files inserted under it.
    fn display_rows(&self) -> Vec<Display> {
        let mut display = Vec::with_capacity(self.rows.len());
        for commit in 0..self.rows.len() {
            display.push(Display::Commit(commit));
            if let Some(expanded) = self.expanded_at(commit) {
                display
                    .extend((0..expanded.files.len()).map(|file| Display::File { commit, file }));
            }
        }
        display
    }

    fn glyph_span(&self, glyph: &Glyph) -> Span<'static> {
        let color = glyph
            .commit
            .and_then(|i| self.commit_colors.get(i).copied());
        let color = color.unwrap_or(PALETTE[0]);
        let unpushed = glyph.commit.is_some_and(|i| self.unpushed[i]);
        let ch = match (is_bead(glyph.ch), unpushed, draws_branch_symbols()) {
            (true, true, true) => hollow(glyph.ch),
            // Plain beads, which every terminal can draw, though their lines
            // don't reach them.
            (true, true, false) => '○',
            (true, false, false) => '●',
            _ => glyph.ch,
        };
        Span::styled(ch.to_string(), Style::default().fg(color))
    }

    /// A commit's row. Its message starts right after the lines on its own
    /// row, so only rows where the graph is wide get pushed right.
    fn commit_line(&self, index: usize, focused: bool, width: usize) -> Line<'_> {
        let glyphs = &self.rows[index].glyphs;
        let selected = index == self.selected && !self.is_on_file();
        let drawn = &glyphs[..drawn_width(glyphs)];
        let mut spans: Vec<Span> = drawn.iter().map(|g| self.glyph_span(g)).collect();
        spans.push(Span::raw(GAP));

        let commit = &self.commits[index];
        // A match stands out in the accent, as the search line's > does.
        let subject = if !self.search.is_empty() && self.is_match(index) {
            ui::accent()
        } else if selected && focused {
            Color::White
        } else {
            Color::Gray
        };
        let subject_at = spans.len();
        spans.push(Span::styled(
            commit.subject.as_str(),
            Style::default().fg(subject),
        ));
        // Expanded, what it changes in all, as its files show what each does.
        if let Some(expanded) = self.expanded_at(index) {
            let total = ui::total_lines(expanded.files.iter().map(|f| f.lines));
            spans.extend(ui::with_line_counts(Line::default(), total).spans);
        }
        spans.push(Span::styled(
            format!("  {}", commit.author),
            Style::default().fg(ui::DIM),
        ));
        if let Some(stash) = self.stash_at(index) {
            let style = Style::default()
                .fg(STASH_COLOR)
                .add_modifier(Modifier::BOLD);
            spans.push(Span::raw("  "));
            spans.push(Span::styled(stash.name.as_str(), style));
        }
        for (tip, color) in self.tips.iter().zip(&self.colors) {
            if tip.sha == commit.sha {
                let style = Style::default().fg(*color).add_modifier(Modifier::BOLD);
                spans.push(Span::raw("  "));
                spans.push(Span::styled(tip.name.as_str(), style));
            }
        }

        // The message gives way to what follows it, but its first words stay.
        let line = ui::fit(Line::from(spans), &[(subject_at, SUBJECT_KEPT)], width);
        ui::selected(line, selected, focused)
    }

    /// A file in the drop-down, with the graph's lines carrying on beside it.
    /// The files line up with their commit's message, or further right if
    /// lines pass beside them.
    /// A file of an expanded commit, with the lines it adds and removes.
    fn file_row_line(&self, commit: usize, file: usize, focused: bool, width: usize) -> Line<'_> {
        let Some(expanded) = self.expanded_at(commit) else {
            return Line::default();
        };
        let selected = commit == self.selected && self.selected_file == Some(file);
        let mut line = file_line(&expanded.files[file], selected, focused);
        let mut spans = self.lines_below(commit);
        let at = spans.len();
        spans.append(&mut line.spans);
        line.spans = spans;
        // The folder gives way to the counts, then most of the name.
        let line = ui::with_line_counts(line, expanded.files[file].lines);
        ui::fit_middle(line, &[(at + FOLDER, 0), (at + NAME, NAME_KEPT)], width)
    }

    /// The graph's lines carrying on below a commit, then the gap to where
    /// its message starts, for the rows under it.
    fn lines_below(&self, commit: usize) -> Vec<Span<'_>> {
        let row = &self.rows[commit];
        let (below, message_at) = (
            &row.below[..drawn_width(&row.below)],
            drawn_width(&row.glyphs),
        );
        let mut spans: Vec<Span> = below.iter().map(|g| self.glyph_span(g)).collect();
        spans.push(Span::raw(
            " ".repeat(message_at.saturating_sub(below.len())),
        ));
        spans.push(Span::raw(GAP));
        spans
    }
}

/// Between a row's lines and its text.
const GAP: &str = "  ";

/// How much of a commit's message stays when the row is short of room:
/// its first few words, which usually say enough.
const SUBJECT_KEPT: usize = 24;

/// Whether a commit matches a search: words in its title, its author's name,
/// ignoring case, or, four characters or more, the start of its sha.
fn commit_matches(commit: &Commit, search: &str) -> bool {
    let search = search.trim().to_lowercase();
    if search.is_empty() {
        return false;
    }
    let sha = search.len() >= 4
        && search.chars().all(|ch| ch.is_ascii_hexdigit())
        && commit.sha.starts_with(&search);
    sha || commit.subject.to_lowercase().contains(&search)
        || commit.author.to_lowercase().contains(&search)
}

/// How much of a row the graph draws on: up to its rightmost line or bead.
fn drawn_width(glyphs: &[Glyph]) -> usize {
    glyphs
        .iter()
        .rposition(|glyph| glyph.ch != ' ')
        .map_or(0, |last| last + 1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_repo::TestRepo;

    fn commit(sha: &str, parents: &[&str]) -> Commit {
        Commit {
            sha: sha.to_string(),
            parents: parents.iter().map(|p| p.to_string()).collect(),
            author: String::new(),
            subject: String::new(),
        }
    }

    /// Renders rows as text so tests can compare against a picture.
    fn draw(commits: &[Commit]) -> Vec<String> {
        layout(commits)
            .iter()
            .map(|row| {
                let text: String = row
                    .glyphs
                    .iter()
                    .map(|g| if is_bead(g.ch) { '●' } else { g.ch })
                    .collect();
                text.trim_end().to_string()
            })
            .collect()
    }

    fn stash(sha: &str, base: &str) -> Stash {
        Stash {
            sha: sha.to_string(),
            base: base.to_string(),
            has_untracked: false,
            name: format!("stash@{{{sha}}}"),
            message: String::new(),
            age: String::new(),
        }
    }

    #[test]
    fn stashes_hang_above_their_base_newest_first_and_only_if_it_shows() {
        let commits = vec![commit("c", &["b"]), commit("b", &["a"]), commit("a", &[])];
        let stashes = vec![stash("s0", "b"), stash("s1", "b"), stash("s2", "elsewhere")];
        let (commits, shown) = with_stashes(commits, stashes);
        let order: Vec<&str> = commits.iter().map(|commit| commit.sha.as_str()).collect();
        assert_eq!(order, ["c", "s0", "s1", "b", "a"]);
        assert_eq!(commits[1].parents, ["b"]);
        assert_eq!(shown.len(), 2);
    }

    #[test]
    fn a_read_that_fills_its_limit_has_more_with_stashes_shown_too() {
        let repo = TestRepo::with_history();
        repo.write("README.md", "stashed\n");
        repo.git(&["stash", "-q"]);
        // main has three commits, and a stash is made on its tip.
        let refs = ["main".to_string()];
        let loaded = load(&repo, &refs, 2).unwrap();
        assert!(loaded.more && loaded.commits.len() == 3 && loaded.stashes.len() == 1);
        // A read that stops short of its limit has all of it.
        assert!(!load(&repo, &refs, 4).unwrap().more);
    }

    /// A graph of main's history, read two commits at a time at first.
    fn graph_reading_two(repo: &TestRepo) -> GraphPanel {
        let mut graph = GraphPanel::new(repo);
        graph.custom_refs = vec!["main".to_string()];
        graph.limit = 2;
        graph.page = 1;
        graph.refresh().unwrap();
        graph
    }

    #[test]
    fn nearing_the_last_commit_read_asks_for_twice_as_many() {
        let repo = TestRepo::with_history();
        let mut graph = graph_reading_two(&repo);
        assert!(graph.has_more_history() && graph.commits.len() == 2);
        // Far from the end, nothing more is asked for.
        assert!(graph.ask_for_more(1).is_none());
        // On the last commit read, it is, once, while it's being read.
        graph.select_commit(1);
        let sha = graph.selected_sha().unwrap().to_string();
        let request = graph.ask_for_more(2).unwrap();
        assert_eq!(
            (request.refs.as_slice(), request.limit),
            (&graph.custom_refs[..], 4)
        );
        assert!(graph.is_reading_more() && graph.ask_for_more(3).is_none());
        // It reads the rest, which is all there is, with the cursor where it was.
        let loaded = load(&repo, &request.refs, request.limit);
        assert!(graph.take(2, loaded).unwrap());
        assert!(!graph.has_more_history() && !graph.is_reading());
        assert_eq!(graph.commits.len(), 3);
        assert_eq!(graph.selected_sha(), Some(sha.as_str()));
        assert!(graph.ask_for_more(4).is_none());
    }

    #[test]
    fn n_past_the_last_match_read_looks_on_in_more_commits() {
        let repo = TestRepo::with_history();
        let mut graph = graph_reading_two(&repo);
        graph.page = 0;
        // "First" is main's first commit, past the two read.
        graph.search = "First".to_string();
        assert_eq!(graph.search_note().as_deref(), Some("none in the last 2"));
        graph.handle_key(KeyEvent::from(KeyCode::Char('n')));
        assert_eq!(graph.selected, 0, "it doesn't go round to the top");
        assert_eq!(
            graph.search_note().as_deref(),
            Some("looking past the last 2…")
        );
        let request = graph.ask_for_more(1).unwrap();
        let loaded = load(&repo, &request.refs, request.limit);
        assert!(graph.take(1, loaded).unwrap());
        assert_eq!(graph.commits[graph.selected].subject, "First");
        assert_eq!(graph.search_note().as_deref(), Some("1 of 1"));
    }

    #[test]
    fn a_read_asked_for_before_another_is_dropped() {
        let repo = TestRepo::with_history();
        let mut graph = graph_reading_two(&repo);
        graph.select_commit(1);
        let older = graph.ask_for_more(1).unwrap();
        // Picking other refs reads them here, which makes the read under way
        // pointless.
        graph.set_refs(vec!["feature".to_string()], &[]).unwrap();
        let loaded = load(&repo, &older.refs, older.limit);
        assert!(!graph.take(1, loaded).unwrap());
        assert_eq!(graph.shown_refs(), ["feature"]);
        // And they're read from the top, as many as at first.
        assert_eq!(graph.limit, COMMIT_LIMIT);
    }

    #[test]
    fn a_read_only_happens_once_a_ref_has_moved() {
        let repo = TestRepo::with_history();
        let mut graph = GraphPanel::new(&repo);
        assert!(!graph.has_read());
        graph.read_now("before").unwrap();
        assert!(graph.has_read() && graph.ask_if_moved("before", 1).is_none());
        assert!(graph.ask_if_moved("after", 2).is_some());
        // A failed read is asked for again on the next refresh.
        assert!(graph.take(2, Err(anyhow::anyhow!("git failed"))).is_err());
        assert!(graph.ask_if_moved("after", 3).is_some());
    }

    #[test]
    fn linear_history_is_one_row_per_commit() {
        let commits = [commit("c", &["b"]), commit("b", &["a"]), commit("a", &[])];
        assert_eq!(draw(&commits), ["●", "●", "●"]);
    }

    #[test]
    fn diverged_branches_join_above_their_common_ancestor() {
        let commits = [
            commit("l2", &["l1"]),
            commit("l1", &["base"]),
            commit("r1", &["base"]),
            commit("base", &["root"]),
            commit("root", &[]),
        ];
        assert_eq!(draw(&commits), ["●", "●", "│ ●", "●─╯", "●"]);
    }

    #[test]
    fn merge_forks_then_rejoins() {
        let commits = [
            commit("m", &["p1", "p2"]),
            commit("p1", &["base"]),
            commit("p2", &["base"]),
            commit("base", &[]),
        ];
        assert_eq!(draw(&commits), ["●─╮", "● │", "│ ●", "●─╯"]);
    }

    #[test]
    fn merge_into_an_existing_lane_uses_a_tee() {
        // tip's line heads for `shared`, which is also the merge's second parent.
        let commits = [
            commit("tip", &["shared"]),
            commit("m", &["first", "shared"]),
            commit("first", &["shared"]),
            commit("shared", &[]),
        ];
        assert_eq!(draw(&commits), ["●", "├─●", "│ ●", "●─╯"]);
    }

    #[test]
    fn three_tips_join_on_one_row() {
        let commits = [
            commit("a", &["base"]),
            commit("b", &["base"]),
            commit("c", &["base"]),
            commit("base", &[]),
        ];
        assert_eq!(draw(&commits), ["●", "│ ●", "│ │ ●", "●─┴─╯"]);
    }

    #[test]
    fn connector_passing_over_a_lane_draws_a_crossing() {
        let commits = [
            commit("a", &["merge"]),
            commit("b", &["other"]),
            commit("c", &["far"]),
            commit("merge", &["first", "far"]),
        ];
        assert_eq!(draw(&commits).last().unwrap(), "●─┼─┤");
    }

    #[test]
    fn beads_reach_the_edges_their_lines_leave_through() {
        let commits = [
            commit("a", &["m"]),
            commit("m", &["p1", "p2"]),
            commit("p1", &["root"]),
            commit("p2", &["root"]),
            commit("root", &[]),
        ];
        let beads: Vec<char> = layout(&commits)
            .iter()
            .map(|row| row.glyphs.iter().find(|g| is_bead(g.ch)).unwrap().ch)
            .collect();
        assert_eq!(
            beads,
            [
                bead_char(false, true, false, false), // a tip: only down
                bead_char(true, true, false, true),   // the merge forks right
                bead_char(true, true, false, false),  // straight through
                bead_char(true, true, false, false),  // p2 in the second lane
                bead_char(true, false, false, true),  // the join comes from the right
            ]
        );
    }

    #[test]
    fn each_rows_text_starts_after_its_own_lines() {
        // l2 and l1 sit alone in the first lane, r1 beside a line in the second.
        let commits = [
            commit("l2", &["l1"]),
            commit("l1", &["base"]),
            commit("r1", &["base"]),
            commit("base", &[]),
        ];
        let widths: Vec<usize> = layout(&commits)
            .iter()
            .map(|row| drawn_width(&row.glyphs))
            .collect();
        assert_eq!(widths, [1, 1, 3, 3]);
    }

    #[test]
    fn a_lone_commit_has_no_lines() {
        assert_eq!(layout(&[commit("a", &[])])[0].glyphs[0].ch, '\u{f5ee}');
    }

    #[test]
    fn a_bead_reaches_left_when_merging_into_a_lane_on_its_left() {
        let commits = [
            commit("tip", &["shared"]),
            commit("m", &["first", "shared"]),
        ];
        // m is a new tip in the second lane, so nothing comes in from above.
        assert_eq!(
            layout(&commits)[1].glyphs[2].ch,
            bead_char(false, true, true, false)
        );
    }

    #[test]
    fn every_bead_has_a_hollow_version_next_to_it() {
        for ch in ['\u{f5ee}', '\u{f60c}'] {
            assert!(is_bead(hollow(ch)));
        }
        assert_eq!(hollow('\u{f5ee}'), '\u{f5ef}');
    }

    fn env<'a>(pairs: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<String> + 'a {
        move |name| {
            pairs
                .iter()
                .find(|(n, _)| *n == name)
                .map(|(_, v)| v.to_string())
        }
    }

    #[test]
    fn terminals_that_draw_branch_symbols_get_them() {
        assert!(branch_symbols_from(env(&[("TERM_PROGRAM", "ghostty")])));
        assert!(branch_symbols_from(env(&[("TERM_PROGRAM", "rex")])));
        assert!(branch_symbols_from(env(&[("TERM", "xterm-kitty")])));
        assert!(!branch_symbols_from(env(&[(
            "TERM_PROGRAM",
            "Apple_Terminal"
        )])));
        assert!(!branch_symbols_from(env(&[])));
    }

    #[test]
    fn the_override_wins_over_the_terminal() {
        let vars = [("TERM_PROGRAM", "ghostty"), (BRANCH_SYMBOLS_VARIABLE, "0")];
        assert!(!branch_symbols_from(env(&vars)));
        let vars = [("TERM_PROGRAM", "WezTerm"), (BRANCH_SYMBOLS_VARIABLE, "1")];
        assert!(branch_symbols_from(env(&vars)));
        let vars = [("TERM_PROGRAM", "rex"), (BRANCH_SYMBOLS_VARIABLE, "maybe")];
        assert!(branch_symbols_from(env(&vars)));
    }

    #[test]
    fn a_merge_does_not_reuse_the_column_of_a_line_joining_it() {
        let commits = [
            commit("a", &["m"]),
            commit("b", &["m"]),
            commit("m", &["p1", "p2"]),
            commit("p1", &[]),
            commit("p2", &[]),
        ];
        assert_eq!(draw(&commits), ["●", "│ ●", "●─┴─╮", "●   │", "    ●"]);
    }

    #[test]
    fn a_merge_can_start_a_line_inside_one_joining_it() {
        let commits = [
            commit("a", &["m"]),
            commit("x", &["z"]),
            commit("b", &["m"]),
            commit("z", &[]),
            commit("m", &["p1", "p2"]),
        ];
        assert_eq!(draw(&commits).last().unwrap(), "●─┬─╯");
    }

    #[test]
    fn a_finished_history_frees_its_lane() {
        let commits = [commit("a", &[]), commit("b", &[])];
        assert_eq!(draw(&commits), ["●", "●"]);
    }

    #[test]
    fn masks_separate_local_remote_and_shared_commits() {
        let commits = [
            commit("local", &["base"]),
            commit("remote", &["base"]),
            commit("base", &["root"]),
            commit("root", &[]),
        ];
        let masks = reach_masks(&commits, &["local".to_string(), "remote".to_string()]);
        assert_eq!(masks, [0b01, 0b10, 0b11, 0b11]);
    }

    const LOCAL: Color = PALETTE[0];
    const REMOTE: Color = PALETTE[1];

    #[test]
    fn local_ahead_shows_shared_history_in_the_remote_color() {
        // A commit only on local, then history on both.
        assert_eq!(commit_colors(&[0b01, 0b11], &[0, 1]), [LOCAL, REMOTE]);
    }

    #[test]
    fn remote_ahead_shows_shared_history_in_the_local_color() {
        // A commit only on the remote, then history on both.
        assert_eq!(commit_colors(&[0b10, 0b11], &[0, 1]), [REMOTE, LOCAL]);
    }

    #[test]
    fn diverged_shows_shared_history_in_the_color_of_the_one_with_fewer_commits() {
        // Two commits only on local, one only on the remote.
        let colors = commit_colors(&[0b01, 0b01, 0b10, 0b11], &[0, 1]);
        assert_eq!(colors, [LOCAL, LOCAL, REMOTE, REMOTE]);
        let colors = commit_colors(&[0b01, 0b10, 0b10, 0b11], &[0, 1]);
        assert_eq!(colors, [LOCAL, REMOTE, REMOTE, LOCAL]);
    }

    #[test]
    fn diverged_by_as_many_commits_shows_shared_history_in_the_first_color() {
        let colors = commit_colors(&[0b01, 0b10, 0b11], &[0, 1]);
        assert_eq!(colors, [LOCAL, REMOTE, LOCAL]);
    }

    /// The colors of `commits` as the graph gives them, for refs given as
    /// their branch's name and the commit they point at.
    fn colors_with(commits: &[Commit], refs: &[(&str, &str)]) -> Vec<Color> {
        let keys: Vec<String> = refs.iter().map(|(key, _)| key.to_string()).collect();
        let tips: Vec<String> = refs.iter().map(|(_, sha)| sha.to_string()).collect();
        commit_colors(&reach_masks(commits, &tips), &ref_branches(&keys))
    }

    #[test]
    fn a_branch_ahead_of_main_leaves_mains_history_its_color() {
        let commits = [
            commit("unpushed", &["pushed"]),
            commit("pushed", &["base"]),
            commit("base", &[]),
        ];
        let (first, second) = (PALETTE[0], PALETTE[1]);
        // Whichever is selected first, and with or without its remotes.
        let (local, remote) = (("feature", "unpushed"), ("feature", "pushed"));
        let main = ("main", "base");
        assert_eq!(
            colors_with(&commits, &[local, remote, main]),
            [first, first, second]
        );
        assert_eq!(
            colors_with(&commits, &[local, remote, main, main]),
            [first, first, second]
        );
        assert_eq!(
            colors_with(&commits, &[main, local, remote]),
            [second, second, first]
        );
        // With everything pushed.
        assert_eq!(
            colors_with(&commits[1..], &[remote, remote, main]),
            [first, second]
        );
    }

    #[test]
    fn branches_stacked_on_each_other_each_show_their_own_commits() {
        let commits = [
            commit("top", &["middle"]),
            commit("middle", &["base"]),
            commit("base", &[]),
        ];
        let refs = [("top", "top"), ("middle", "middle"), ("main", "base")];
        assert_eq!(colors_with(&commits, &refs), PALETTE[..3]);
    }

    #[test]
    fn a_branch_counts_as_far_along_as_the_furthest_of_it_and_its_remote() {
        // feature's three commits, one of them pushed, and two on main.
        let commits = [
            commit("f3", &["f2"]),
            commit("f2", &["f1"]),
            commit("f1", &["base"]),
            commit("m2", &["m1"]),
            commit("m1", &["base"]),
            commit("base", &[]),
        ];
        let (feature, main) = (PALETTE[0], PALETTE[1]);
        let expected = [feature, feature, feature, main, main, main];
        // However much of feature is pushed, or fetched but not pulled.
        for (local, remote) in [("f3", "f1"), ("f3", "f3"), ("f1", "f3")] {
            let refs = [("feature", local), ("feature", remote), ("main", "m2")];
            assert_eq!(colors_with(&commits, &refs), expected);
        }
    }

    #[test]
    fn a_branch_diverged_from_its_remote_counts_as_the_longer_of_the_two() {
        // feature amended after a push, so each side has a commit of its own,
        // which together would be as many as main's two.
        let commits = [
            commit("m2", &["m1"]),
            commit("m1", &["base"]),
            commit("amended", &["base"]),
            commit("pushed", &["base"]),
            commit("base", &[]),
        ];
        let refs = [
            ("main", "m2"),
            ("feature", "amended"),
            ("feature", "pushed"),
        ];
        let (main, feature) = (PALETTE[0], PALETTE[1]);
        assert_eq!(
            colors_with(&commits, &refs),
            [main, main, feature, feature, feature]
        );
    }

    #[test]
    fn in_sync_is_all_the_first_color() {
        assert_eq!(commit_colors(&[0b11, 0b11], &[0, 1]), [LOCAL, LOCAL]);
    }

    #[test]
    fn more_refs_than_fit_in_a_mask_do_not_crash() {
        let tips: Vec<String> = (0..70).map(|i| format!("tip{i}")).collect();
        let commits: Vec<Commit> = tips.iter().map(|tip| commit(tip, &[])).collect();
        let masks = reach_masks(&commits, &tips);
        let colors = commit_colors(&masks, &ref_branches(&tips));
        assert_eq!(colors.len(), 70);
    }

    #[test]
    fn a_lone_branch_and_its_remote_get_different_colors() {
        let keys = ["feature", "feature"].map(str::to_string);
        assert_eq!(ref_branches(&keys), [0, 1]);
    }

    #[test]
    fn no_refs_means_no_colors() {
        assert!(ref_branches(&[]).is_empty());
    }

    #[test]
    fn a_branch_and_its_remotes_share_a_color() {
        let keys = ["feature", "main", "feature"].map(str::to_string);
        assert_eq!(ref_branches(&keys), [0, 1, 0]);
    }

    #[test]
    fn lines_take_the_color_of_the_commit_they_lead_to() {
        let commits = [
            commit("a", &["base"]),
            commit("b", &["base"]),
            commit("base", &[]),
        ];
        let rows = layout(&commits);
        assert_eq!(
            rows[2].glyphs[2],
            Glyph {
                ch: '╯',
                commit: Some(2)
            }
        );
        // The line passing `b` is also heading for `base`.
        assert_eq!(
            rows[1].glyphs[0],
            Glyph {
                ch: '│',
                commit: Some(2)
            }
        );
    }

    #[test]
    fn overlapping_lines_show_each_color_up_to_where_it_ends() {
        let commits = [
            commit("a", &["m"]),
            commit("b", &["m"]),
            commit("m", &["p1", "p2"]),
            commit("p1", &[]),
            commit("p2", &[]),
        ];
        let glyphs = &layout(&commits)[2].glyphs;
        let leads_to: Vec<_> = glyphs[1..5].iter().map(|g| g.commit).collect();
        assert_eq!(leads_to, [Some(2), Some(2), Some(4), Some(4)]);
    }

    #[test]
    fn lines_below_a_commit_are_kept_for_its_drop_down() {
        let commits = [commit("a", &["b"]), commit("b", &[])];
        let rows = layout(&commits);
        assert_eq!(rows[0].below[0].ch, '│');
        assert_eq!(rows[1].below[0].ch, ' ');
    }

    #[test]
    fn a_merges_second_line_runs_beside_its_drop_down() {
        let commits = [
            commit("m", &["p1", "p2"]),
            commit("p1", &[]),
            commit("p2", &[]),
        ];
        let rows = layout(&commits);
        let below: String = rows[0].below.iter().map(|g| g.ch).collect();
        assert_eq!(below.trim_end(), "│ │");
    }

    /// A panel showing `shas` as a linear history, with the given commits expanded.
    fn panel_with_expanded(shas: &[&str], open: &[&str], files: &[&str]) -> GraphPanel {
        let mut panel = GraphPanel::new(&Repo::nowhere());
        panel.commits = shas.iter().map(|sha| commit(sha, &[])).collect();
        for sha in open {
            panel.expanded.push(Expanded {
                sha: sha.to_string(),
                files: files
                    .iter()
                    .map(|path| FileEntry {
                        status: 'M',
                        path: path.to_string(),
                        ..Default::default()
                    })
                    .collect(),
            });
        }
        panel
    }

    fn panel_with_expanded_first_commit(shas: &[&str], files: &[&str]) -> GraphPanel {
        panel_with_expanded(shas, &shas[..1], files)
    }

    #[test]
    fn a_long_message_gives_way_to_the_author_and_branch_but_keeps_its_first_words() {
        let mut panel = panel_with_expanded(&["a"], &[], &[]);
        panel.commits[0].subject =
            "Migrate to zarr 3 and move hazard models to the async interface".to_string();
        panel.commits[0].author = "Joe".to_string();
        panel.tips = vec![Tip {
            name: "main".to_string(),
            sha: "a".to_string(),
        }];
        panel.colors = vec![Color::Green];
        panel.unpushed = vec![false];
        panel.rows = layout(&panel.commits);
        // Without the bead, which differs between terminals.
        let text = |width| -> String {
            panel.commit_line(0, false, width).spans[1..]
                .iter()
                .map(|span| span.content.as_ref())
                .collect()
        };
        assert_eq!(
            text(200),
            "  Migrate to zarr 3 and move hazard models to the async interface  Joe  main"
        );
        assert_eq!(text(40), "  Migrate to zarr 3 and mov…  Joe  main");
        // Short of room even for its first words, the end is what's cut off.
        assert_eq!(text(20), "  Migrate to zarr 3 and m…  Joe  main");
    }

    #[test]
    fn comparing_a_branch_tip_names_the_branch() {
        let mut panel = panel_with_expanded(&["a", "b"], &[], &[]);
        let tip = |name: &str, sha: &str| Tip {
            name: name.to_string(),
            sha: sha.to_string(),
        };
        panel.tips = vec![
            tip("feature", "a"),
            tip("origin/feature", "a"),
            tip("main", "b"),
        ];
        assert_eq!(panel.name_for("a".to_string()), "feature");
        assert_eq!(panel.name_for("b".to_string()), "main");
        assert_eq!(panel.name_for("c".to_string()), "c");
    }

    #[test]
    fn the_cursor_walks_through_every_open_drop_down() {
        let mut panel = panel_with_expanded(&["a", "b", "c"], &["a", "b"], &["x"]);
        panel.move_down();
        assert_eq!((panel.selected, panel.selected_file), (0, Some(0)));
        panel.move_down();
        assert_eq!((panel.selected, panel.selected_file), (1, None));
        panel.move_down();
        assert_eq!((panel.selected, panel.selected_file), (1, Some(0)));
        panel.move_down();
        assert_eq!((panel.selected, panel.selected_file), (2, None));
    }

    #[test]
    fn n_and_shift_n_skip_over_the_files_of_open_commits() {
        let mut panel = panel_with_expanded(&["a", "b", "c"], &["a", "b"], &["x", "y"]);
        panel.next_commit();
        assert_eq!((panel.selected, panel.selected_file), (1, None));
        panel.next_commit();
        assert_eq!((panel.selected, panel.selected_file), (2, None));
        panel.previous_commit();
        assert_eq!((panel.selected, panel.selected_file), (1, None));
    }

    #[test]
    fn shift_n_on_a_file_goes_back_to_its_commit() {
        let mut panel = panel_with_expanded(&["a", "b"], &["b"], &["x", "y"]);
        panel.selected = 1;
        panel.selected_file = Some(1);
        panel.previous_commit();
        assert_eq!((panel.selected, panel.selected_file), (1, None));
        panel.previous_commit();
        assert_eq!((panel.selected, panel.selected_file), (0, None));
    }

    #[test]
    fn n_on_a_file_goes_to_the_next_commit() {
        let mut panel = panel_with_expanded(&["a", "b"], &["a"], &["x", "y"]);
        panel.selected_file = Some(0);
        panel.next_commit();
        assert_eq!((panel.selected, panel.selected_file), (1, None));
    }

    fn paths(sources: Vec<DiffSource>) -> Vec<String> {
        sources
            .iter()
            .map(|source| {
                format!(
                    "{}:{}",
                    match source {
                        DiffSource::Commit { sha, .. } => sha.as_str(),
                        _ => "?",
                    },
                    source.path()
                )
            })
            .collect()
    }

    #[test]
    fn the_files_around_a_file_are_its_neighbours_across_commits() {
        let mut panel = panel_with_expanded(&["a", "b"], &["a", "b"], &["x", "y"]);
        panel.selected_file = Some(1);
        assert_eq!(paths(panel.file_sources_around()), ["a:y", "b:x", "a:x"]);
    }

    #[test]
    fn the_files_around_a_commit_are_its_first_and_the_last_above() {
        let mut panel = panel_with_expanded(&["a", "b", "c"], &["a", "b"], &["x", "y"]);
        panel.selected = 1;
        assert_eq!(paths(panel.file_sources_around()), ["b:x", "a:y"]);
        panel.selected = 2;
        assert_eq!(paths(panel.file_sources_around()), ["b:y"]);
    }

    #[test]
    fn esc_collapses_only_the_selected_commit() {
        let mut panel = panel_with_expanded(&["a", "b", "c"], &["a", "b"], &["x"]);
        panel.selected = 1;
        panel.selected_file = Some(0);
        panel.collapse();
        assert_eq!(panel.selected_file, None);
        assert_eq!(panel.selected, 1);
        assert!(panel.expanded_at(0).is_some());
        assert!(panel.expanded_at(1).is_none());
    }

    #[test]
    fn esc_on_a_closed_commit_collapses_everything() {
        let mut panel = panel_with_expanded(&["a", "b", "c"], &["a", "b"], &["x"]);
        panel.selected = 2;
        panel.collapse();
        assert!(panel.expanded.is_empty());
    }

    #[test]
    fn moving_down_walks_through_the_files_then_to_the_next_commit() {
        let mut panel = panel_with_expanded_first_commit(&["a", "b"], &["x", "y"]);
        panel.move_down();
        assert_eq!(panel.selected_file, Some(0));
        panel.move_down();
        assert_eq!(panel.selected_file, Some(1));
        panel.move_down();
        assert_eq!(panel.selected, 1);
        assert_eq!(panel.selected_file, None);
    }

    #[test]
    fn moving_up_enters_the_files_from_below() {
        let mut panel = panel_with_expanded_first_commit(&["a", "b"], &["x", "y"]);
        panel.selected = 1;
        panel.move_up();
        assert_eq!(panel.selected, 0);
        assert_eq!(panel.selected_file, Some(1));
        panel.move_up();
        panel.move_up();
        assert_eq!(panel.selected_file, None);
        assert_eq!(panel.selected, 0);
    }

    #[test]
    fn moving_down_on_the_last_row_stays() {
        let mut panel = panel_with_expanded(&["a", "b"], &["b"], &["x"]);
        panel.selected = 1;
        panel.selected_file = Some(0);
        panel.move_down();
        assert_eq!((panel.selected, panel.selected_file), (1, Some(0)));
        panel.next_commit();
        assert_eq!((panel.selected, panel.selected_file), (1, Some(0)));
    }

    #[test]
    fn moving_up_on_the_first_row_stays() {
        let mut panel = panel_with_expanded(&["a", "b"], &["a"], &["x"]);
        panel.move_up();
        assert_eq!((panel.selected, panel.selected_file), (0, None));
        panel.previous_commit();
        assert_eq!((panel.selected, panel.selected_file), (0, None));
    }

    #[test]
    fn a_selected_file_points_its_diff_at_the_expanded_commit() {
        let mut panel = panel_with_expanded_first_commit(&["a", "b"], &["x"]);
        assert_eq!(panel.selected_file_source(), None);
        panel.move_down();
        let expected = DiffSource::Commit {
            sha: "a".to_string(),
            path: "x".to_string(),
        };
        assert_eq!(panel.selected_file_source(), Some(expected));
    }
}

#[cfg(test)]
mod search_tests {
    use super::*;

    /// Commits with these shas, titles and authors, top to bottom.
    fn panel_of(commits: &[(&str, &str, &str)]) -> GraphPanel {
        let mut panel = GraphPanel::new(&Repo::nowhere());
        panel.commits = commits
            .iter()
            .map(|(sha, subject, author)| Commit {
                sha: sha.to_string(),
                parents: Vec::new(),
                author: author.to_string(),
                subject: subject.to_string(),
            })
            .collect();
        panel
    }

    fn press(panel: &mut GraphPanel, code: KeyCode) {
        panel.handle_key(KeyEvent::from(code));
    }

    fn search(panel: &mut GraphPanel, text: &str) {
        press(panel, KeyCode::Char('i'));
        for ch in text.chars() {
            press(panel, KeyCode::Char(ch));
        }
    }

    fn history() -> GraphPanel {
        panel_of(&[
            ("a1b2c3d4", "Fix the login redirect", "Ana"),
            ("b5e6f7a8", "Add hourly forecasts", "Ben"),
            ("c9d0e1f2", "Cache the API's responses", "Ana"),
            ("d3e4f5a6", "Fix a typo in the README", "Cy"),
        ])
    }

    #[test]
    fn a_commit_matches_title_words_its_author_or_its_sha_s_start() {
        let commit = &history().commits[1];
        assert!(commit_matches(commit, "hourly"));
        assert!(commit_matches(commit, "ADD HOUR"));
        assert!(commit_matches(commit, "ben"));
        assert!(commit_matches(commit, "b5e6"));
        // A sha takes four characters, so a letter or two is a word.
        assert!(!commit_matches(commit, "b5e"));
        assert!(!commit_matches(commit, "e6f7"));
        assert!(!commit_matches(commit, "  "));
    }

    #[test]
    fn typing_jumps_to_the_first_match_from_the_cursor_and_n_goes_round() {
        let mut panel = history();
        panel.select_commit(1);
        search(&mut panel, "fix");
        assert!(panel.is_typing());
        // From the cursor down first: the typo, not the redirect above.
        assert_eq!(panel.selected, 3);
        assert_eq!(panel.search_note().as_deref(), Some("2 of 2"));
        press(&mut panel, KeyCode::Enter);
        assert!(!panel.is_typing() && panel.is_searching());
        // n goes on, round past the end; N back.
        press(&mut panel, KeyCode::Char('n'));
        assert_eq!(panel.selected, 0);
        press(&mut panel, KeyCode::Char('N'));
        assert_eq!(panel.selected, 3);
        // esc clears it, and n goes back to the next commit.
        press(&mut panel, KeyCode::Esc);
        assert!(!panel.is_searching());
        press(&mut panel, KeyCode::Char('N'));
        assert_eq!(panel.selected, 2);
    }

    #[test]
    fn letters_go_to_the_search_while_typing_and_backspace_widens_it() {
        let mut panel = history();
        search(&mut panel, "ana");
        assert_eq!(panel.matches(), [0, 2]);
        // i, b and c are letters here, not search, branches and compare.
        for ch in "ibc".chars() {
            press(&mut panel, KeyCode::Char(ch));
        }
        assert_eq!(panel.search, "anaibc");
        assert_eq!(panel.search_note().as_deref(), Some("none"));
        // Nothing matched: the cursor stayed where the search began.
        assert_eq!(panel.selected, 0);
        for _ in 0..3 {
            press(&mut panel, KeyCode::Backspace);
        }
        assert_eq!(panel.matches(), [0, 2]);
    }

    #[test]
    fn space_shows_the_commit_s_details_rather_than_i() {
        let mut panel = history();
        // Without a repo, the details fail to load, which says space asked.
        assert!(matches!(
            panel.handle_key(KeyEvent::from(KeyCode::Char(' '))),
            Action::Error(_) | Action::OpenDetails(_)
        ));
        assert!(matches!(
            panel.handle_key(KeyEvent::from(KeyCode::Char('i'))),
            Action::None
        ));
        assert!(panel.is_typing());
    }
}
