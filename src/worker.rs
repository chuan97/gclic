//! A background thread for slow reads: polling the repo for changes, reading
//! the graph's commits and a comparison again once a ref has moved, counting
//! a commit's size for its details, and colouring diffs. The UI hands it jobs
//! and picks up the results when they arrive, so keys never wait for them.
//!
//! Only reads happen here. Anything that changes the repo stays on the UI
//! thread, in order. Results say what they answer, so the UI can drop any
//! that are out of date by the time they arrive.

use crate::compare;
use crate::diff::{self, Colored, DiffView};
use crate::git::{self, ChangeSize, Repo, Status};
use crate::graph;
use anyhow::Result;
use std::collections::VecDeque;
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;

enum Job {
    /// What auto-refresh checks: the refs, the files' status, and the open diff.
    Poll {
        generation: u64,
        diff: Option<DiffView>,
    },
    /// The graph's commits, in a read numbered `id`.
    Graph { id: u64, request: graph::Request },
    /// A comparison, in a read numbered `id`.
    Compare { id: u64, from: String, to: String },
    /// How big a commit is, by its sha, for its details.
    Size(String),
    /// A diff with its syntax colours.
    Highlight(DiffView),
}

pub enum Done {
    /// `generation` is the UI's count of changes when it asked, so it can tell
    /// whether the repo changed under the poll.
    Poll {
        generation: u64,
        fingerprint: String,
        status: Result<Status>,
        diff: Option<(DiffView, Result<String>)>,
    },
    /// The read numbered `id`, which the UI takes if it's still the one
    /// it waits for.
    Graph {
        id: u64,
        loaded: Result<graph::Loaded>,
    },
    Compare {
        id: u64,
        loaded: Result<compare::Loaded>,
    },
    /// None if git couldn't count it.
    Size {
        sha: String,
        size: Option<ChangeSize>,
    },
    /// `text` is the diff the colours belong to.
    Highlight {
        view: DiffView,
        text: String,
        colored: Colored,
    },
}

/// The jobs waiting. A poll goes first, then the graph's and a comparison's
/// reads, then a commit's size, then any highlighting. There's at most one of
/// each but the highlights, as a newer one makes an older one pointless: the
/// refs have moved again, or the details have moved on to another commit.
#[derive(Default)]
struct Queue {
    poll: Option<Job>,
    graph: Option<Job>,
    compare: Option<Job>,
    size: Option<String>,
    highlights: VecDeque<DiffView>,
    /// The app let go of the worker, as when it moves to another repo, so
    /// the thread ends rather than wait for jobs that won't come.
    stopped: bool,
}

impl Queue {
    fn next(&mut self) -> Option<Job> {
        self.poll
            .take()
            .or_else(|| self.graph.take())
            .or_else(|| self.compare.take())
            .or_else(|| self.size.take().map(Job::Size))
            .or_else(|| self.highlights.pop_front().map(Job::Highlight))
    }
}

/// The queue, shared with the thread, and the signal that wakes it.
type Shared = Arc<(Mutex<Queue>, Condvar)>;

pub struct Worker {
    shared: Shared,
    results: Receiver<Done>,
}

impl Worker {
    /// Starts the thread, which runs git in `repo` until this is dropped, as
    /// when the app moves to another.
    pub fn start(repo: &Repo) -> Worker {
        let shared: Shared = Arc::new((Mutex::new(Queue::default()), Condvar::new()));
        let (sender, results) = mpsc::channel();
        let queue = Arc::clone(&shared);
        let repo = repo.clone();
        thread::spawn(move || work(&repo, &queue, &sender));
        Worker { shared, results }
    }

    /// Edits the queue and wakes the thread.
    fn with_queue(&self, edit: impl FnOnce(&mut Queue)) {
        let (queue, wake) = &*self.shared;
        // A panic on the thread poisons the lock, but the queue stays usable.
        let mut queue = queue
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        edit(&mut queue);
        wake.notify_one();
    }

    /// Asks for a poll, replacing one still waiting.
    pub fn poll(&self, generation: u64, diff: Option<DiffView>) {
        self.with_queue(|queue| queue.poll = Some(Job::Poll { generation, diff }));
    }

    /// Asks for the graph's commits, replacing a read still waiting.
    pub fn read_graph(&self, id: u64, request: graph::Request) {
        self.with_queue(|queue| queue.graph = Some(Job::Graph { id, request }));
    }

    /// Asks for a comparison, replacing a read still waiting.
    pub fn read_compare(&self, id: u64, from: String, to: String) {
        self.with_queue(|queue| queue.compare = Some(Job::Compare { id, from, to }));
    }

    /// Asks for a commit's size, replacing one still waiting.
    pub fn count_size(&self, sha: String) {
        self.with_queue(|queue| queue.size = Some(sha));
    }

    /// Replaces the diffs waiting to be coloured, most wanted first. Whatever
    /// was waiting is for where the cursor used to be, so it's dropped. A diff
    /// already being coloured is finished, and still useful to the cache.
    pub fn highlight(&self, views: Vec<DiffView>) {
        self.with_queue(|queue| queue.highlights = views.into());
    }

    /// The results that have arrived, without waiting. False once the thread
    /// has stopped, which only a panic on it would cause.
    pub fn receive(&self) -> (Vec<Done>, bool) {
        let mut results = Vec::new();
        loop {
            match self.results.try_recv() {
                Ok(done) => results.push(done),
                Err(TryRecvError::Empty) => return (results, true),
                Err(TryRecvError::Disconnected) => return (results, false),
            }
        }
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.with_queue(|queue| queue.stopped = true);
    }
}

/// The thread's loop: wait for a job, do it, send the result, until the
/// worker is dropped.
fn work(repo: &Repo, shared: &Shared, sender: &Sender<Done>) {
    loop {
        let job = {
            let (queue, wake) = &**shared;
            let mut queue = queue
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            loop {
                if queue.stopped {
                    return;
                }
                if let Some(job) = queue.next() {
                    break job;
                }
                queue = wake
                    .wait(queue)
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
            }
        };
        let Some(done) = run(repo, job) else {
            continue;
        };
        if sender.send(done).is_err() {
            return; // The worker was dropped while this job ran.
        }
    }
}

fn run(repo: &Repo, job: Job) -> Option<Done> {
    match job {
        // Three separate git calls, so they run at once.
        Job::Poll { generation, diff } => Some(thread::scope(|scope| {
            let fingerprint = scope.spawn(|| git::refs_fingerprint(repo));
            let diff = scope.spawn(|| {
                diff.map(|view| {
                    let text = git::diff(repo, &view.source, view.whole);
                    (view, text)
                })
            });
            let status = git::status(repo);
            Done::Poll {
                generation,
                fingerprint: fingerprint.join().unwrap_or_default(),
                status,
                diff: diff.join().unwrap_or(None),
            }
        })),
        Job::Graph { id, request } => Some(Done::Graph {
            id,
            loaded: graph::load(repo, &request.refs, request.limit),
        }),
        Job::Compare { id, from, to } => Some(Done::Compare {
            id,
            loaded: compare::load(repo, &from, &to),
        }),
        Job::Size(sha) => {
            let size = git::commit_size(repo, &sha).ok();
            Some(Done::Size { sha, size })
        }
        Job::Highlight(view) => {
            // Without its diff there's nothing to colour, and the UI shows the
            // error when it loads the diff itself.
            let text = git::diff(repo, &view.source, view.whole).ok()?;
            let mut rows = diff::rows_for(&view.source, &text);
            let file_lines = diff::highlight_rows(repo, &mut rows, &view.source);
            Some(Done::Highlight {
                view,
                text,
                colored: Colored { rows, file_lines },
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::diff::Row;
    use crate::git::DiffSource;
    use crate::test_repo::TestRepo;

    fn file(path: &str) -> DiffView {
        DiffView {
            source: DiffSource::Unstaged(path.to_string()),
            whole: false,
        }
    }

    #[test]
    fn a_poll_goes_first_then_a_size_then_highlights() {
        let mut queue = Queue {
            highlights: VecDeque::from([file("a")]),
            ..Queue::default()
        };
        queue.poll = Some(Job::Poll {
            generation: 1,
            diff: None,
        });
        queue.size = Some("abc".to_string());
        assert!(matches!(queue.next(), Some(Job::Poll { .. })));
        assert!(matches!(queue.next(), Some(Job::Size(sha)) if sha == "abc"));
        assert!(matches!(queue.next(), Some(Job::Highlight(view)) if view == file("a")));
        assert!(queue.next().is_none());
    }

    #[test]
    fn new_highlights_replace_the_waiting_ones() {
        let worker = Worker {
            shared: Arc::default(),
            results: mpsc::channel().1,
        };
        worker.highlight(vec![file("a"), file("b")]);
        worker.highlight(vec![file("c")]);
        let (queue, _) = &*worker.shared;
        let waiting: Vec<_> = queue.lock().unwrap().highlights.iter().cloned().collect();
        assert_eq!(waiting, [file("c")]);
    }

    #[test]
    fn the_thread_ends_once_the_worker_is_dropped() {
        let worker = Worker::start(&Repo::nowhere());
        let shared = Arc::clone(&worker.shared);
        drop(worker);
        // The thread held the other reference, and lets go of it as it ends.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while Arc::strong_count(&shared) > 1 {
            assert!(
                std::time::Instant::now() < deadline,
                "the thread is still waiting"
            );
            thread::yield_now();
        }
    }

    #[test]
    fn a_poll_reads_the_repo_the_worker_was_started_for() {
        let repo = TestRepo::with_history();
        repo.write("README.md", "polled\n");
        let worker = Worker::start(&repo);
        worker.poll(7, Some(file("README.md")));
        let done = worker
            .results
            .recv_timeout(std::time::Duration::from_secs(10))
            .unwrap();
        let Done::Poll {
            generation,
            fingerprint,
            status,
            diff,
        } = done
        else {
            panic!("expected a poll")
        };
        assert_eq!(generation, 7);
        assert_eq!(fingerprint, git::refs_fingerprint(&repo));
        assert_eq!(status.unwrap().unstaged.len(), 1);
        let (view, text) = diff.unwrap();
        assert_eq!(view, file("README.md"));
        assert!(text.unwrap().contains("+polled"));
    }

    #[test]
    fn counts_a_commit_s_size_in_the_background() {
        let repo = TestRepo::with_history();
        let worker = Worker::start(&repo);
        worker.count_size(repo.sha("HEAD"));
        let done = worker
            .results
            .recv_timeout(std::time::Duration::from_secs(10))
            .unwrap();
        let Done::Size { sha, size } = done else {
            panic!("expected a size")
        };
        assert_eq!(sha, repo.sha("HEAD"));
        assert_eq!(size, git::commit_size(&repo, "HEAD").ok());
        assert!(size.is_some());
    }

    #[test]
    fn colours_a_diff_in_the_background() {
        // The first commit adds a src/main.rs, which is Rust to colour.
        let repo = TestRepo::with_history();
        let source = DiffSource::Commit {
            sha: repo.sha("main~2"),
            path: "src/main.rs".to_string(),
        };
        let worker = Worker::start(&repo);
        worker.highlight(vec![DiffView {
            source: source.clone(),
            whole: false,
        }]);
        let done = worker
            .results
            .recv_timeout(std::time::Duration::from_secs(10))
            .unwrap();
        let Done::Highlight {
            view,
            colored: Colored { rows, .. },
            ..
        } = done
        else {
            panic!("expected colours")
        };
        assert_eq!(view.source, source);
        let colored = rows.iter().any(
            |row| matches!(row, Row::Lines { right: Some(cell), .. } if !cell.colors.is_empty()),
        );
        assert!(colored);
    }
}
