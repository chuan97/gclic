//! `:commandlog`: the git commands gclic ran that change a repo or reach a
//! remote, so that what it did is never a mystery. Reads, which run all the
//! time and change nothing, aren't kept. Only in memory, for the session.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Instant;

/// How many it keeps, dropping the oldest.
pub const LIMIT: usize = 1000;

#[derive(Debug, Clone)]
pub struct Entry {
    pub at: Instant,
    /// The repo it ran in, None for the user's global git config.
    pub repo: Option<PathBuf>,
    /// As it would be typed, `git add -- README.md`.
    pub command: String,
    /// Why it failed, the first line of what git said, if it did.
    pub error: Option<String>,
}

/// Shared by every thread that runs git, the autofetch's included.
static LOG: Mutex<VecDeque<Entry>> = Mutex::new(VecDeque::new());

/// Adds one, dropping the oldest past `limit`.
fn push(log: &mut VecDeque<Entry>, entry: Entry, limit: usize) {
    if log.len() == limit {
        log.pop_front();
    }
    log.push_back(entry);
}

/// Keeps a git command that ran, with `args` as given to git.
pub fn record_git(repo: Option<&Path>, args: &[&str], error: Option<String>) {
    record(repo, format!("git {}", typed(args)), error);
}

/// Keeps something that ran, described as it would be typed.
pub fn record(repo: Option<&Path>, command: String, error: Option<String>) {
    let entry = Entry {
        at: Instant::now(),
        repo: repo.map(Path::to_path_buf),
        command,
        error: error.map(|error| first_line(&error)),
    };
    let mut log = LOG.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    push(&mut log, entry, LIMIT);
}

/// Every one kept, oldest first.
pub fn entries() -> Vec<Entry> {
    let log = LOG.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    log.iter().cloned().collect()
}

/// The arguments as a shell would take them: one with a space or a quote
/// in quotes, and a commit's message cut to its first line, as it can be
/// long.
fn typed(args: &[&str]) -> String {
    args.iter()
        .map(|arg| {
            let arg = first_line(arg);
            if arg.is_empty() || arg.contains([' ', '"', '\'', '\t']) {
                format!("\"{}\"", arg.replace('"', "\\\""))
            } else {
                arg
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn first_line(text: &str) -> String {
    let mut lines = text.trim().lines();
    let first = lines.next().unwrap_or_default().to_string();
    if lines.next().is_some() {
        format!("{first} …")
    } else {
        first
    }
}

/// How long ago, as `fetched 2 min ago` says it, to the second near now.
pub fn ago(at: Instant) -> String {
    let seconds = at.elapsed().as_secs();
    match seconds {
        0..60 => format!("{seconds}s ago"),
        60..3600 => format!("{} min ago", seconds / 60),
        _ => format!("{} h ago", seconds / 3600),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arguments_read_as_they_d_be_typed() {
        assert_eq!(typed(&["add", "--", "README.md"]), "add -- README.md");
        assert_eq!(
            typed(&["commit", "-m", "Fix the poll\n\nAt length."]),
            "commit -m \"Fix the poll …\""
        );
        assert_eq!(typed(&["add", "--", "a \"b\""]), "add -- \"a \\\"b\\\"\"");
    }

    #[test]
    fn past_its_limit_it_drops_the_oldest() {
        let mut log = VecDeque::new();
        for n in 0..5 {
            let entry = Entry {
                at: Instant::now(),
                repo: None,
                command: format!("git {n}"),
                error: None,
            };
            push(&mut log, entry, 3);
        }
        let commands: Vec<_> = log.iter().map(|entry| entry.command.as_str()).collect();
        assert_eq!(commands, ["git 2", "git 3", "git 4"]);
    }
}
