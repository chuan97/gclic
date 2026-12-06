//! `gp` and `gP`: pulling and pushing a branch, each as one plain git
//! command, run as `:git` runs one, so what it does is what it says. A pull
//! only fast-forwards and a push never forces: anything else, like a merge,
//! a rebase or local changes in the way, is git's to explain and the user's
//! to settle, on the command line.

use super::*;

impl App {
    /// `gp`: fast-forwards the branch to its upstream.
    pub(super) fn pull(&mut self) {
        let args = self
            .sync_target()
            .and_then(|(branch, current)| pull_args(branch, current));
        self.run_sync(args);
    }

    /// `gP`: pushes the branch to its upstream, or, the first time, to the
    /// only remote there is, which then becomes its upstream.
    pub(super) fn push(&mut self) {
        let args = self.sync_target().and_then(|(branch, _)| {
            let remotes = if branch.tracks.is_none() {
                git::remotes(&self.repo)
            } else {
                Vec::new()
            };
            push_args(branch, &remotes)
        });
        self.run_sync(args);
    }

    fn run_sync(&mut self, args: Result<Vec<String>, String>) {
        match args {
            Ok(args) => self.start_git(args),
            Err(message) => self.message = message,
        }
    }

    /// The branch `gp` and `gP` act on, and whether it's checked out: the one
    /// under the cursor in the Branches pane, the checked-out one elsewhere.
    fn sync_target(&self) -> Result<(&Branch, bool), String> {
        let current = self.branches.current();
        let branch = if self.view.focused(Pane::Branches) {
            self.branches.highlighted()
        } else {
            current
        };
        let Some(branch) = branch else {
            return Err("Not on a branch: check one out to pull or push it".to_string());
        };
        let is_current = current.is_some_and(|current| current.name == branch.name);
        Ok((branch, is_current))
    }

    /// What `gp` and `gP` would bring over, for the status line: only when
    /// there's something to, as last fetched, and it can go that way. Read
    /// before each draw, as the cursor in the Branches pane moves.
    pub(super) fn update_sync_hints(&mut self) {
        let counts = self
            .sync_target()
            .ok()
            .and_then(|(branch, _)| branch.ahead_behind);
        self.sync_hints = match counts {
            Some((0, behind)) if behind > 0 => vec![("gp", format!("pull {behind}"))],
            Some((ahead, 0)) if ahead > 0 => vec![("gP", format!("push {ahead}"))],
            _ => Vec::new(),
        };
    }
}

/// The git command for `gp`. The checked-out branch takes `git pull
/// --ff-only`. Another can be fast-forwarded without checking it out by
/// fetching its upstream into it, which git only does as a fast-forward.
fn pull_args(branch: &Branch, current: bool) -> Result<Vec<String>, String> {
    let name = &branch.name;
    if branch.is_remote {
        return Err(format!(
            "{name} is a remote branch: there's nothing to pull it into"
        ));
    }
    let Some((remote, on_remote)) = &branch.tracks else {
        return Err(format!("{name} has no upstream to pull from"));
    };
    if branch.ahead_behind.is_none() {
        return Err(format!("{name}'s upstream is gone from {remote}"));
    }
    let args: &[&str] = if current {
        &["pull", "-q", "--ff-only"]
    } else {
        &["fetch", "-q", remote, &format!("{on_remote}:{name}")]
    };
    Ok(args.iter().map(|arg| arg.to_string()).collect())
}

/// The git command for `gP`, which names where it pushes rather than
/// leaving it to `push.default`. A branch with no upstream goes to the
/// remote if there's only one, which `-u` makes its upstream.
fn push_args(branch: &Branch, remotes: &[String]) -> Result<Vec<String>, String> {
    let name = &branch.name;
    if branch.is_remote {
        return Err(format!(
            "{name} is a remote branch: there's nothing to push"
        ));
    }
    let args = match (&branch.tracks, remotes) {
        (Some((remote, on_remote)), _) if on_remote == name => {
            vec![
                "push".to_string(),
                "-q".to_string(),
                remote.clone(),
                name.clone(),
            ]
        }
        (Some((remote, on_remote)), _) => vec![
            "push".to_string(),
            "-q".to_string(),
            remote.clone(),
            format!("{name}:{on_remote}"),
        ],
        (None, [remote]) => vec![
            "push".to_string(),
            "-q".to_string(),
            "-u".to_string(),
            remote.clone(),
            name.clone(),
        ],
        (None, []) => return Err("There's no remote to push to".to_string()),
        (None, _) => {
            return Err(format!(
                "{name} has no upstream, and there are {} remotes: push it with :git push -u <remote> {name}",
                remotes.len()
            ));
        }
    };
    Ok(args)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn branch(name: &str, tracks: Option<(&str, &str)>) -> Branch {
        Branch {
            name: name.to_string(),
            local_name: name.to_string(),
            is_remote: false,
            upstream: tracks.map(|(remote, on)| format!("{remote}/{on}")),
            tracks: tracks.map(|(remote, on)| (remote.to_string(), on.to_string())),
            ahead_behind: tracks.map(|_| (0, 0)),
            worktree: None,
        }
    }

    fn words(args: Result<Vec<String>, String>) -> String {
        args.map(|args| args.join(" "))
            .unwrap_or_else(|error| error)
    }

    #[test]
    fn a_pull_is_the_checked_out_branch_s_or_a_fetch_into_another() {
        let main = branch("main", Some(("origin", "main")));
        assert_eq!(words(pull_args(&main, true)), "pull -q --ff-only");
        let other = branch("topic", Some(("my/fork", "dev")));
        assert_eq!(
            words(pull_args(&other, false)),
            "fetch -q my/fork dev:topic"
        );
        let gone = Branch {
            ahead_behind: None,
            ..main.clone()
        };
        assert_eq!(
            words(pull_args(&gone, true)),
            "main's upstream is gone from origin"
        );
        assert_eq!(
            words(pull_args(&branch("new", None), true)),
            "new has no upstream to pull from"
        );
    }

    #[test]
    fn a_push_says_where_it_goes() {
        let main = branch("main", Some(("origin", "main")));
        assert_eq!(words(push_args(&main, &[])), "push -q origin main");
        let renamed = branch("topic", Some(("origin", "dev")));
        assert_eq!(words(push_args(&renamed, &[])), "push -q origin topic:dev");
        // Without an upstream, to the only remote, or not at all.
        let new = branch("new", None);
        let one = ["origin".to_string()];
        assert_eq!(words(push_args(&new, &one)), "push -q -u origin new");
        assert_eq!(words(push_args(&new, &[])), "There's no remote to push to");
        let two = ["origin".to_string(), "fork".to_string()];
        assert!(words(push_args(&new, &two)).contains(":git push -u <remote> new"));
        let remote = Branch {
            is_remote: true,
            ..branch("origin/x", None)
        };
        assert!(words(push_args(&remote, &one)).contains("remote branch"));
    }
}
