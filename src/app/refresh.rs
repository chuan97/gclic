//! Refreshing: the repo read again, the background poll's and colouring's
//! results, and the open diff and details kept up to date.

use super::*;

impl App {
    /// Reloads everything from git, after an action. Runs here rather than
    /// on the worker, so a change gclic made shows straight away.
    pub(super) fn refresh(&mut self) {
        self.refresh_with(None);
    }

    /// `refresh`, taking the refs fingerprint and the status a poll has just
    /// read, if it has, rather than reading them again.
    fn refresh_with(&mut self, polled: Option<(String, git::Status)>) {
        self.generation += 1;
        let before = self.refs_fingerprint.clone();
        let result = self.reload_panels(polled);
        self.report(result);
        self.sync_diff(self.refs_fingerprint != before);
        self.sync_details();
        self.request_colors();
        self.last_refresh = Instant::now();
    }

    /// The panes' refreshes don't depend on each other, so they run at once,
    /// along with the refs fingerprint: each is a few git calls, and most of
    /// their time is waiting for git. The graph's colours wait for the branch
    /// list, which the Branches pane fetches.
    ///
    /// The Changes and Branches panes are read here, so the next key acts on
    /// what they show now. The graph and a comparison only change when a ref
    /// moves, and are then read on the worker, as they can take a while on a
    /// long history. Meanwhile they show what they did, which is safe to act
    /// on: their keys work on commits and refs by name, which git looks up
    /// again as they run. The graph's first read is here, so it never starts
    /// out empty.
    ///
    /// The Branches pane, like the graph, only changes when a ref moves, so
    /// it's only read then. `polled` is the fingerprint and status a poll has
    /// just read, which aren't read again.
    pub(super) fn reload_panels(&mut self, polled: Option<(String, git::Status)>) -> Result<()> {
        let App {
            repo,
            branches,
            staging,
            graph,
            refs_fingerprint: before,
            ..
        } = self;
        let (fingerprint, status) = polled.unzip();
        let (fingerprint, results) = thread::scope(|scope| {
            let staged = scope.spawn(|| match status {
                Some(status) => {
                    staging.set_status(status);
                    Ok(())
                }
                None => staging.refresh(),
            });
            let fingerprint = fingerprint.unwrap_or_else(|| git::refs_fingerprint(repo));
            let moved = fingerprint != *before;
            let listed = scope.spawn(move || if moved { branches.refresh() } else { Ok(()) });
            let graphed = if graph.has_read() {
                Ok(())
            } else {
                graph.read_now(&fingerprint)
            };
            let crashed = || Err(anyhow::anyhow!("A refresh crashed"));
            let results = [
                listed.join().unwrap_or_else(|_| crashed()),
                staged.join().unwrap_or_else(|_| crashed()),
                graphed,
            ];
            (fingerprint, results)
        });
        self.refs_fingerprint = fingerprint;
        self.graph.color_by(self.branches.list());
        self.ask_for_reads();
        results.into_iter().collect()
    }

    /// Asks the worker to read the graph and the comparison again, those a
    /// ref has moved for since they were last asked for.
    pub(super) fn ask_for_reads(&mut self) {
        self.reads += 1;
        if let Some(request) = self.graph.ask_if_moved(&self.refs_fingerprint, self.reads) {
            self.worker.read_graph(self.reads, request);
        }
        // Only the comparison showing: the others catch up as they show.
        self.reads += 1;
        let (fingerprint, id) = (self.refs_fingerprint.clone(), self.reads);
        if let Some(compare) = self.compare_mut()
            && let Some((from, to)) = compare.ask_if_moved(&fingerprint, id)
        {
            self.worker.read_compare(self.reads, from, to);
        }
    }

    /// Asks the worker for more of the graph's commits, if the cursor is
    /// nearing the last one read.
    pub(super) fn ask_for_more_commits(&mut self) {
        self.reads += 1;
        if let Some(request) = self.graph.ask_for_more(self.reads) {
            self.worker.read_graph(self.reads, request);
        }
    }

    /// Takes in the graph's commits, read on the worker.
    fn take_graph(&mut self, id: u64, loaded: Result<crate::graph::Loaded>) {
        match self.graph.take(id, loaded) {
            Ok(true) => {
                self.graph.color_by(self.branches.list());
                self.sync_details();
                // Still near the end, as after G, it reads on.
                self.ask_for_more_commits();
                self.request_colors();
            }
            Ok(false) => {}
            Err(error) => self.message = error.to_string(),
        }
    }

    /// Takes in a comparison, read on the worker, into the one that asked
    /// for it, which may be on a tab put aside since.
    fn take_compare(&mut self, id: u64, loaded: Result<crate::compare::Loaded>) {
        let Some(comparison) = self.compares.iter_mut().find(|c| c.panel.waits_for(id)) else {
            return;
        };
        match comparison.panel.take(id, loaded) {
            Ok(true) => self.request_colors(),
            Ok(false) => {}
            Err(error) => self.message = error.to_string(),
        }
    }

    /// Picks up what happened outside the app, such as git commands in another
    /// terminal. The worker does the reading, and `apply_poll` the rest.
    pub(super) fn poll_repo(&mut self) {
        // A ref that moves makes the poll read everything again, so only a
        // diff that changes without one, of the working tree, is read here.
        let diff = self
            .view
            .diff()
            .filter(|diff| may_change(&diff.source, false))
            .map(DiffPane::view);
        self.worker.poll(self.generation, diff);
        self.last_refresh = Instant::now();
    }

    /// Whether a file was saved in the Neovim gclic runs in since last asked,
    /// for the repo to be read again at once.
    pub(super) fn saved_in_neovim(&mut self) -> bool {
        self.saved.as_mut().is_some_and(editor::Saved::saved_since)
    }

    /// Switches to the repo Neovim moved to, if it did, and collects the
    /// editor commands that have finished, so none linger: checks cheap
    /// enough to make often, as they start no git. Whether it switched.
    pub(super) fn follow_neovim(&mut self) -> bool {
        self.editor_commands
            .retain_mut(|child| matches!(child.try_wait(), Ok(None)));
        // Not while a popup or the command line is open, which switching
        // repos would throw away: it waits for the next check after it.
        if matches!(self.modal, Modal::None)
            && let Some(root) = self
                .follow
                .as_mut()
                .and_then(|follow| follow.moved_to(self.repo.root()))
        {
            self.switch_repo(&root, false);
            let name = root
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default();
            self.message = format!("Followed Neovim to {name}");
            return true;
        }
        false
    }

    /// Takes in the worker's results. Whether there were any.
    pub(super) fn take_worker_results(&mut self) -> bool {
        let (results, alive) = self.worker.receive();
        let any = !results.is_empty() || !alive;
        for done in results {
            match done {
                Done::Poll {
                    generation,
                    fingerprint,
                    status,
                    diff,
                } => {
                    self.apply_poll(generation, fingerprint, status, diff);
                }
                Done::Graph { id, loaded } => self.take_graph(id, loaded),
                Done::Compare { id, loaded } => self.take_compare(id, loaded),
                Done::Size { sha, size } => self.apply_size(&sha, size),
                Done::Highlight {
                    view,
                    text,
                    colored,
                } => self.apply_highlight(view, text, colored),
            }
        }
        if !alive {
            self.worker = Worker::start(&self.repo);
            self.message = "The background worker stopped, so it was restarted".to_string();
            // Reads it was asked for are lost with it.
            self.graph.ask_again();
            for comparison in &mut self.compares {
                comparison.panel.ask_again();
            }
            self.ask_for_reads();
        }
        any
    }

    /// Takes in what a poll found. The graph only reloads, with everything
    /// else, when a ref or HEAD moved.
    pub(super) fn apply_poll(
        &mut self,
        generation: u64,
        fingerprint: String,
        status: Result<git::Status>,
        diff: Option<(DiffView, Result<String>)>,
    ) {
        if generation != self.generation {
            return; // A refresh has run since, which read the repo more recently.
        }
        if fingerprint != self.refs_fingerprint {
            match status {
                Ok(status) => self.refresh_with(Some((fingerprint, status))),
                Err(_) => self.refresh(),
            }
            return;
        }
        match status {
            Ok(status) => {
                // A file changed: a comparison with the working tree is read
                // again, as the Changes pane is.
                if self.staging.status() != &status
                    && self.compare().is_some_and(|c| c.tracks_working_tree())
                {
                    self.ask_for_reads();
                }
                self.staging.set_status(status);
            }
            Err(error) => self.message = error.to_string(),
        }
        // While browsing Changes the diff follows the selection, which the new
        // status may have moved. Otherwise it takes the newer text, if any.
        let current = self.view.diff().map(|diff| diff.source.clone());
        let follows = self.view.focused(Pane::Changes)
            && current.as_ref().is_some_and(|s| s.is_working_tree());
        let selected = self.staging.selected_source();
        if follows && selected != current {
            match selected {
                Some(source) => self.show_diff(source),
                None => self.view.close_diff(),
            }
        } else if let Some(open) = self.view.diff_mut()
            && let Some((view, Ok(text))) = diff
            && open.view() == view
        {
            open.set_text(text);
        }
        self.request_colors();
    }

    /// Fills in a commit's size, on the details still waiting for it, on
    /// this tab or one put aside meanwhile.
    pub(super) fn apply_size(&mut self, sha: &str, size: Option<git::ChangeSize>) {
        let saved = [&mut self.saved_repo, &mut self.saved_review]
            .into_iter()
            .chain(self.compares.iter_mut().map(|c| &mut c.saved))
            .flatten();
        let views = std::iter::once(&mut self.view).chain(saved);
        for view in views {
            if let Preview::Details(details) = &mut view.preview
                && details.sha_to_count() == Some(sha)
            {
                details.set_size(size);
            }
        }
    }

    pub(super) fn apply_highlight(&mut self, view: DiffView, text: String, colored: Colored) {
        if let Some(diff) = self.view.diff_mut()
            && diff.view() == view
            && diff.needs_colors()
        {
            // Only taken if the text matches, so not for the other kind of diff.
            diff.apply_colors(&text, colored.clone());
        }
        self.colors.insert(view, text, colored);
    }

    /// A diff as it would show now, whole or just the changes.
    pub(super) fn view_of(&self, source: &DiffSource) -> DiffView {
        DiffView {
            source: source.clone(),
            whole: self.whole,
        }
    }

    /// Colours the open diff from the cache if it can, and asks the worker for
    /// the rest: the open diff if still uncoloured, the same file the other
    /// way, whole or just the changes, which e leads to, then every diff one
    /// key away in the focused list, so they're ready when the user gets
    /// there. Without a diff open, only the file under the cursor, one enter
    /// away. Asking again replaces what's still waiting.
    pub(super) fn request_colors(&mut self) {
        let mut wanted = Vec::new();
        if let Some(diff) = self.view.diff_mut() {
            let view = diff.view();
            if diff.needs_colors() {
                match self.colors.get(&view, diff.text()) {
                    Some(colored) => {
                        let text = diff.text().to_string();
                        diff.apply_colors(&text, colored);
                    }
                    None => wanted.push(view.clone()),
                }
            }
            let other = DiffView {
                whole: !view.whole,
                ..view
            };
            if !self.colors.contains(&other) {
                wanted.push(other);
            }
        }
        let mut around = match self.view.pane {
            Pane::Changes => self.staging.sources_around(),
            Pane::Graph => self.graph.file_sources_around(),
            Pane::Compare => self
                .compare()
                .map(|c| c.sources_around())
                .unwrap_or_default(),
            Pane::Branches | Pane::Review => Vec::new(),
        };
        if self.view.diff().is_none() {
            around.truncate(1);
        }
        for source in around {
            let view = self.view_of(&source);
            if !wanted.contains(&view) && !self.colors.contains(&view) {
                wanted.push(view);
            }
        }
        self.worker.highlight(wanted);
    }

    /// Brings an open diff up to date. While browsing Changes it follows the
    /// selection, because staging a file moves the selection to another one.
    /// A diff that can't have changed is left as it is: see `may_change`.
    pub(super) fn sync_diff(&mut self, moved: bool) {
        if self.view.diff().is_none() {
            return;
        }
        let shows_working_tree = self
            .view
            .diff()
            .is_some_and(|diff| diff.source.is_working_tree());
        if self.view.focused(Pane::Changes) && shows_working_tree {
            match self.staging.selected_source() {
                Some(source) => self.show_diff(source),
                None => self.view.close_diff(),
            }
        } else if let Some(diff) = self.view.diff_mut()
            && may_change(&diff.source, moved)
        {
            let result = diff.reload(&self.repo);
            self.report(result);
        }
    }

    /// Keeps the details on the graph's selected commit, or the commit that
    /// the selected file belongs to.
    pub(super) fn sync_details(&mut self) {
        let Some(details) = self.view.details() else {
            return;
        };
        let Some(sha) = self.graph.selected_sha() else {
            self.close_preview();
            return;
        };
        if details.sha() != sha {
            match git::commit_details(&self.repo, sha) {
                Ok(details) => self.show_details(details),
                Err(error) => self.message = error.to_string(),
            }
        }
    }
}

/// Whether a diff may have changed since it was read, given whether a ref
/// has `moved` since. The working tree's can change at any time, a
/// comparison with it included. A commit's or a stash's never does, and
/// another comparison's only when a ref moves.
pub(super) fn may_change(source: &DiffSource, moved: bool) -> bool {
    match source {
        DiffSource::Commit { .. } | DiffSource::Stash { .. } => false,
        DiffSource::Refs { b, .. } if b == git::WORKING_TREE => true,
        DiffSource::Refs { .. } => moved,
        _ => source.is_working_tree(),
    }
}
