//! Feature 4: how two refs differ. The first is "from" and the second "to":
//! a trip through the commit graph, not an order in time. The diff goes from
//! one to the other, with the origin on the left and the destination on the right.
//!
//! The same view shows a stash, opened from `:stash`: its files, and each
//! one's diff against the commit it was made on.

use crate::app::{Action, StashAction};
use crate::file_list::FileList;
use crate::git::{self, DiffSource, FileEntry, Repo, Stash};
use crate::ui;
use anyhow::Result;
use ratatui::Frame;
use ratatui::crossterm::event::{KeyCode, KeyEvent};
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use std::thread;

/// What the view shows.
enum Subject {
    Refs {
        from: String,
        to: String,
        /// Commits only in `from`, and only in `to`.
        only_from: usize,
        only_to: usize,
        merge_base: Option<String>,
    },
    Stash(Stash),
}

pub struct ComparePanel {
    repo: Repo,
    subject: Subject,
    files: FileList,
    /// The refs fingerprint a comparison was last asked for at. It only
    /// changes when a ref moves, so until then it isn't read again.
    asked_at: Option<String>,
    /// The read under way on the worker, by its number. Only its result is
    /// taken: any other is for a comparison since replaced or swapped.
    pending: Option<u64>,
}

/// A comparison read on the worker, ready to show.
pub struct Loaded {
    from: String,
    to: String,
    /// Commits only in `from`, and only in `to`.
    counts: (usize, usize),
    merge_base: Option<String>,
    files: Vec<FileEntry>,
}

/// Reads how `to` differs from `from`, in three separate git calls, so they
/// run at once. The working tree's commits are HEAD's, which it sits on.
pub fn load(repo: &Repo, from: &str, to: &str) -> Result<Loaded> {
    let commit = if to == git::WORKING_TREE { "HEAD" } else { to };
    let (counts, merge_base, files) = thread::scope(|scope| {
        let base = scope.spawn(|| git::merge_base(repo, from, commit));
        let files = scope.spawn(|| git::changed_files(repo, from, to));
        let counts = git::ahead_behind(repo, from, commit);
        let crashed = || Err(anyhow::anyhow!("git crashed"));
        (
            counts,
            base.join().unwrap_or(None),
            files.join().unwrap_or_else(|_| crashed()),
        )
    });
    Ok(Loaded {
        from: from.to_string(),
        to: to.to_string(),
        counts: counts?,
        merge_base,
        files: files?,
    })
}

impl ComparePanel {
    pub fn new(repo: &Repo, from: String, to: String) -> Result<ComparePanel> {
        let files = FileList::new(from.clone(), to.clone(), Vec::new());
        let subject = Subject::Refs {
            from,
            to,
            only_from: 0,
            only_to: 0,
            merge_base: None,
        };
        let mut compare = ComparePanel {
            repo: repo.clone(),
            subject,
            files,
            asked_at: None,
            pending: None,
        };
        compare.refresh()?;
        Ok(compare)
    }

    pub fn stash(repo: &Repo, stash: Stash) -> Result<ComparePanel> {
        let files = FileList::stash(stash.sha.clone(), git::stash_files(repo, &stash)?);
        Ok(ComparePanel {
            repo: repo.clone(),
            subject: Subject::Stash(stash),
            files,
            asked_at: None,
            pending: None,
        })
    }

    /// Reads a comparison here, waiting for git, as when it opens.
    fn refresh(&mut self) -> Result<()> {
        let Subject::Refs { from, to, .. } = &self.subject else {
            return Ok(());
        };
        let loaded = load(&self.repo, from, to)?;
        self.show(loaded);
        Ok(())
    }

    /// Whether the read numbered `id` is the one it's waiting for.
    pub fn waits_for(&self, id: u64) -> bool {
        self.pending == Some(id)
    }

    /// Whether a read asked of the worker hasn't come back yet.
    #[cfg(test)]
    pub fn is_reading(&self) -> bool {
        self.pending.is_some()
    }

    /// Whether it compares with the working tree, which changes as files are
    /// edited, rather than only when a ref moves.
    pub fn tracks_working_tree(&self) -> bool {
        matches!(&self.subject, Subject::Refs { to, .. } if to == git::WORKING_TREE)
    }

    /// Whether it compares `a` with `b`: Some(false) as they are, Some(true)
    /// the other way round, and None for other refs or a stash.
    pub fn compares(&self, a: &str, b: &str) -> Option<bool> {
        match &self.subject {
            Subject::Refs { from, to, .. } if (from.as_str(), to.as_str()) == (a, b) => Some(false),
            Subject::Refs { from, to, .. } if (to.as_str(), from.as_str()) == (a, b) => Some(true),
            _ => None,
        }
    }

    /// Forgets a read under way, if any, so the next refresh asks for it
    /// again: its result, if it comes, is no longer taken.
    pub fn drop_pending(&mut self) {
        if self.pending.take().is_some() {
            self.asked_at = None;
        }
    }

    /// Forgets the read under way, as when the worker had to be restarted,
    /// so the next refresh asks for one again.
    pub fn ask_again(&mut self) {
        self.pending = None;
        self.asked_at = None;
    }

    /// Notes that the comparison was just read, as of the refs `fingerprint`.
    pub fn read_at(&mut self, fingerprint: &str) {
        self.asked_at = Some(fingerprint.to_string());
    }

    /// The refs to ask the worker to compare, in a read numbered `id`, if a
    /// ref has moved since the comparison was last asked for, by
    /// `fingerprint`. Never for a stash, which never changes, though it may
    /// be dropped, which actions on it find out.
    pub fn ask_if_moved(&mut self, fingerprint: &str, id: u64) -> Option<(String, String)> {
        let Subject::Refs { from, to, .. } = &self.subject else {
            return None;
        };
        // The working tree changes without a ref moving, so after any action.
        if self.asked_at.as_deref() == Some(fingerprint) && to != git::WORKING_TREE {
            return None;
        }
        self.asked_at = Some(fingerprint.to_string());
        self.pending = Some(id);
        Some((from.clone(), to.clone()))
    }

    /// Takes in a read from the worker, unless another has been asked for
    /// since. Whether it was taken. Failed, the next refresh asks again.
    pub fn take(&mut self, id: u64, loaded: Result<Loaded>) -> Result<bool> {
        if self.pending != Some(id) {
            return Ok(false);
        }
        self.pending = None;
        match loaded {
            Ok(loaded) => Ok(self.show(loaded)),
            Err(error) => {
                self.asked_at = None;
                Err(error)
            }
        }
    }

    /// Shows a comparison just read, if it's of the refs compared. Whether it
    /// was.
    fn show(&mut self, loaded: Loaded) -> bool {
        let Subject::Refs {
            from,
            to,
            only_from,
            only_to,
            merge_base,
        } = &mut self.subject
        else {
            return false;
        };
        if (&loaded.from, &loaded.to) != (from, to) {
            return false;
        }
        (*only_from, *only_to) = loaded.counts;
        *merge_base = loaded.merge_base;
        self.files.set_files(loaded.files);
        true
    }

    /// Swaps from and to. Nothing needs asking git again: the common
    /// ancestor stays, the commit counts trade places, and so do added and
    /// deleted files. An open diff follows, through the action returned.
    pub fn swap(&mut self) -> Action {
        let Subject::Refs {
            from,
            to,
            only_from,
            only_to,
            ..
        } = &mut self.subject
        else {
            return Action::Message("A stash only goes one way".to_string());
        };
        if to == git::WORKING_TREE {
            return Action::Message("The working tree only goes on the right".to_string());
        }
        std::mem::swap(from, to);
        std::mem::swap(only_from, only_to);
        self.files.swap_refs();
        // A read under way is of the refs the other way round, so it's asked
        // for again, the way they are now.
        self.drop_pending();
        match self.files.selected_source() {
            Some(source) => Action::PreviewDiff(source),
            None => Action::None,
        }
    }

    /// What's compared, as `A → B`, or the stash's name.
    pub fn refs(&self) -> String {
        match &self.subject {
            Subject::Refs { from, to, .. } => format!("{from} → {to}"),
            Subject::Stash(stash) => stash.name.clone(),
        }
    }

    /// The tab's label: the refs, each shortened in the middle to `max`
    /// characters if given, or the stash's name.
    pub fn tab_label(&self, max: Option<usize>) -> String {
        let short = |name: &str| match max {
            Some(max) => ui::shorten_middle(name, max),
            None => name.to_string(),
        };
        match &self.subject {
            Subject::Refs { from, to, .. } => format!("{} → {}", short(from), short(to)),
            Subject::Stash(stash) => format!("Stash {}", short(&stash.name)),
        }
    }

    /// The view's title.
    pub fn title(&self) -> String {
        match &self.subject {
            Subject::Refs { .. } => format!("Compare {}", self.refs()),
            Subject::Stash(stash) => format!("Stash {}", stash.name),
        }
    }

    pub fn stash_shown(&self) -> Option<&Stash> {
        match &self.subject {
            Subject::Stash(stash) => Some(stash),
            Subject::Refs { .. } => None,
        }
    }

    pub fn selected_source(&self) -> Option<DiffSource> {
        self.files.selected_source()
    }

    /// The keys that do something now, for the status line. Enter's depends
    /// on whether the selected file's diff is the one `shown`.
    pub fn hints(&self, shown: Option<&DiffSource>) -> Vec<ui::Hint<'static>> {
        let mut hints: Vec<ui::Hint> = ui::enter_diff_hint(self.selected_source(), shown)
            .into_iter()
            .collect();
        match self.subject {
            Subject::Stash(_) => {
                hints.extend([("h/l", "fold"), ("a", "apply"), ("p", "pop"), ("d", "drop")])
            }
            Subject::Refs { .. } => hints.extend([
                ("h/l", "fold"),
                ("r", "swap from and to"),
                ("c", "new comparison"),
            ]),
        }
        hints
    }

    /// Commits only in from, and only in to, and the files that differ.
    #[cfg(test)]
    pub fn counts_and_paths(&self) -> ((usize, usize), Vec<String>) {
        let counts = match &self.subject {
            Subject::Refs {
                only_from, only_to, ..
            } => (*only_from, *only_to),
            Subject::Stash(_) => (0, 0),
        };
        let paths = self.files.files().iter().map(|f| f.path.clone()).collect();
        (counts, paths)
    }

    /// What esc does.
    pub fn esc_hint(&self) -> &'static str {
        match self.subject {
            Subject::Stash(_) => "back to stashes",
            Subject::Refs { .. } => "close compare",
        }
    }

    /// The diffs one key away, most likely first: the selected file's, then
    /// for a comparison the same file with from and to swapped, which r leads
    /// to, then the files j, k, g and G lead to.
    pub fn sources_around(&self) -> Vec<DiffSource> {
        let mut sources = self.files.sources_around();
        if let Some(DiffSource::Refs { a, b, path }) = sources.first() {
            let swapped = DiffSource::Refs {
                a: b.clone(),
                b: a.clone(),
                path: path.clone(),
            };
            sources.insert(1, swapped);
        }
        sources
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> Action {
        if let Subject::Stash(stash) = &self.subject {
            if key.code == KeyCode::Esc {
                return Action::CloseStash;
            }
            if let Some(action) = StashAction::from_key(key.code) {
                return Action::Stash(action, stash.clone());
            }
        } else if key.code == KeyCode::Esc {
            return Action::CloseCompare;
        }
        self.files.handle_key(key)
    }

    /// `line`, then what the files change in all: `· +34 −41 · 2 files`.
    fn with_summary<'a>(&self, mut line: Line<'a>) -> Line<'a> {
        line.spans
            .push(Span::styled(" · ", Style::default().fg(ui::DIM)));
        line.spans.extend(ui::files_summary(self.files.files()));
        line
    }

    pub fn render(&mut self, frame: &mut Frame, area: Rect, focused: bool) {
        let block = ui::panel(format!(" {} ", self.title()), focused);
        let inner = block.inner(area);
        frame.render_widget(block, area);

        let [summary, list] =
            Layout::vertical([Constraint::Length(3), Constraint::Min(0)]).areas(inner);

        let bold = Style::default().add_modifier(Modifier::BOLD);
        let dim = Style::default().fg(ui::DIM);
        let lines = match &self.subject {
            Subject::Refs {
                from,
                to,
                only_from,
                only_to,
                merge_base,
            } => {
                let base = match merge_base {
                    Some(sha) => format!("common ancestor {}", git::short(sha)),
                    None => "no common ancestor".to_string(),
                };
                // From to's point of view: what it adds to from, and what it lacks.
                vec![
                    Line::from(vec![
                        Span::styled(to.as_str(), bold),
                        Span::raw(" is "),
                        Span::styled(format!("{only_to} ahead"), Style::default().fg(ui::added())),
                        Span::raw(", "),
                        Span::styled(
                            format!("{only_from} behind"),
                            Style::default().fg(ui::removed()),
                        ),
                        Span::raw(" "),
                        Span::styled(from.as_str(), bold),
                    ]),
                    self.with_summary(Line::styled(base, dim)),
                    Line::default(),
                ]
            }
            Subject::Stash(stash) => vec![
                Line::styled(stash.message.as_str(), bold),
                self.with_summary(Line::styled(
                    format!("made on {} · {}", git::short(&stash.base), stash.age),
                    dim,
                )),
                Line::default(),
            ],
        };
        ui::render_lines(frame, summary, lines);
        self.files.render(frame, list, focused);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::{FileEntry, Lines};

    fn panel() -> ComparePanel {
        // Already in the order the list sorts files in.
        let files = vec![
            FileEntry {
                status: 'M',
                path: "edited".to_string(),
                lines: Lines::Counted {
                    added: 4,
                    removed: 1,
                },
            },
            FileEntry {
                status: 'D',
                path: "gone".to_string(),
                ..Default::default()
            },
            FileEntry {
                status: 'A',
                path: "new".to_string(),
                ..Default::default()
            },
        ];
        ComparePanel {
            repo: Repo::nowhere(),
            subject: Subject::Refs {
                from: "main".to_string(),
                to: "feature".to_string(),
                only_from: 1,
                only_to: 3,
                merge_base: Some("abc".to_string()),
            },
            files: FileList::new("main".to_string(), "feature".to_string(), files),
            asked_at: None,
            pending: None,
        }
    }

    fn counts(compare: &ComparePanel) -> (usize, usize) {
        match &compare.subject {
            Subject::Refs {
                only_from, only_to, ..
            } => (*only_from, *only_to),
            Subject::Stash(_) => panic!("not a comparison"),
        }
    }

    #[test]
    fn swapping_mirrors_the_comparison_without_git() {
        let mut compare = panel();
        compare.swap();
        assert_eq!(compare.refs(), "feature → main");
        assert_eq!(counts(&compare), (3, 1));
        let source = compare.selected_source().unwrap();
        assert_eq!(
            source,
            DiffSource::Refs {
                a: "feature".into(),
                b: "main".into(),
                path: "edited".into()
            }
        );
    }

    #[test]
    fn swapping_flips_added_and_deleted_files() {
        let mut compare = panel();
        compare.swap();
        let statuses: Vec<char> = compare.files.statuses();
        assert_eq!(statuses, ['M', 'A', 'D']);
    }

    #[test]
    fn swapping_flips_added_and_removed_lines() {
        let mut compare = panel();
        compare.swap();
        assert_eq!(
            compare.files.lines()[0],
            Lines::Counted {
                added: 1,
                removed: 4
            }
        );
    }

    #[test]
    fn the_swapped_diff_is_prefetched_right_after_the_selected_one() {
        let sources = panel().sources_around();
        assert_eq!(
            sources[0],
            DiffSource::Refs {
                a: "main".into(),
                b: "feature".into(),
                path: "edited".into()
            }
        );
        assert_eq!(
            sources[1],
            DiffSource::Refs {
                a: "feature".into(),
                b: "main".into(),
                path: "edited".into()
            }
        );
    }

    fn stash_panel() -> ComparePanel {
        let stash = Stash {
            sha: "s1".to_string(),
            base: "base".to_string(),
            has_untracked: true,
            name: "stash@{0}".to_string(),
            message: "WIP on main: abc fix".to_string(),
            age: "2 hours ago".to_string(),
        };
        let files = vec![
            FileEntry {
                status: 'M',
                path: "edited".to_string(),
                lines: Lines::Counted {
                    added: 4,
                    removed: 1,
                },
            },
            FileEntry {
                status: '?',
                path: "new".to_string(),
                ..Default::default()
            },
        ];
        ComparePanel {
            repo: Repo::nowhere(),
            files: FileList::stash(stash.sha.clone(), files),
            subject: Subject::Stash(stash),
            asked_at: None,
            pending: None,
        }
    }

    #[test]
    fn a_stash_shows_its_files_as_stashed_changes() {
        let mut stash = stash_panel();
        assert_eq!(stash.title(), "Stash stash@{0}");
        let tracked = DiffSource::Stash {
            sha: "s1".into(),
            path: "edited".into(),
            untracked: false,
        };
        assert_eq!(stash.selected_source(), Some(tracked));
        stash.handle_key(KeyEvent::from(KeyCode::Char('j')));
        let untracked = DiffSource::Stash {
            sha: "s1".into(),
            path: "new".into(),
            untracked: true,
        };
        assert_eq!(stash.selected_source(), Some(untracked));
    }

    #[test]
    fn a_stash_has_its_own_keys_and_doesnt_swap() {
        let mut stash = stash_panel();
        assert!(matches!(
            stash.handle_key(KeyEvent::from(KeyCode::Char('p'))),
            Action::Stash(StashAction::Pop, _)
        ));
        assert!(matches!(
            stash.handle_key(KeyEvent::from(KeyCode::Esc)),
            Action::CloseStash
        ));
        assert!(matches!(stash.swap(), Action::Message(_)));
    }
}
