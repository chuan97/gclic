//! Finding the git repos under a folder, for `:cd` to switch between them.
//! It only reads folders, so it needs no git calls, apart from the list of
//! the current repo's worktrees, which git keeps.

use crate::git::Worktree;
use crate::picker::Picker;
use crate::ui;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use std::fs;
use std::path::{Path, PathBuf};

/// The keys of the list of repos, at startup and for `:cd`.
pub const PICKER_KEYS: [(&str, &str); 3] = [("i", "type"), ("enter", "open"), ("esc", "close")];

/// How many folders down from the search folder a repo can be.
const MAX_DEPTH: usize = 5;
/// Folders that hold dependencies or build output, never a repo worth opening,
/// and can be huge.
const SKIPPED: &[&str] = &[
    "node_modules",
    "target",
    "venv",
    "__pycache__",
    "build",
    "dist",
];

/// The entry that moves the search up a folder.
pub const UP: &str = "..";

/// The repos in `root` and the folders under it, sorted by path. A repo is a
/// folder with a `.git` folder, or a `.git` file as worktrees have. Repos
/// inside a repo, such as submodules, are left out, as are hidden folders.
pub fn find(root: &Path) -> Vec<PathBuf> {
    let mut repos = Vec::new();
    search(root, 0, &mut repos);
    repos.sort();
    repos
}

fn search(folder: &Path, depth: usize, repos: &mut Vec<PathBuf>) {
    if folder.join(".git").exists() {
        repos.push(folder.to_path_buf());
        return;
    }
    if depth == MAX_DEPTH {
        return;
    }
    // A folder that can't be read is skipped, as it can't hold a repo for us.
    let Ok(entries) = fs::read_dir(folder) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        // Not following links to folders, which could lead in circles.
        let is_folder = entry.file_type().is_ok_and(|kind| kind.is_dir());
        if is_folder && !name.starts_with('.') && !SKIPPED.contains(&name.as_ref()) {
            search(&entry.path(), depth + 1, repos);
        }
    }
}

/// How a repo is listed: its path from the search folder, or its name if it's
/// the search folder itself. Folders are separated by `/` on every platform,
/// as git shows paths, so `:cd group/repo` works on Windows too.
pub fn label(root: &Path, repo: &Path) -> String {
    match repo.strip_prefix(root) {
        Ok(relative) if relative.as_os_str().is_empty() => repo.file_name().map_or_else(
            || repo.display().to_string(),
            |name| name.to_string_lossy().into_owned(),
        ),
        Ok(relative) => {
            let folders: Vec<_> = relative
                .components()
                .map(|part| part.as_os_str().to_string_lossy())
                .collect();
            folders.join("/")
        }
        Err(_) => repo.display().to_string(),
    }
}

/// What the finder lists, and how it's divided.
pub struct Finder {
    /// Each entry's label, and where it leads.
    pub entries: Vec<(String, PathBuf)>,
    /// The picker's sections, a title and how many entries each: none for a
    /// repo with no other worktrees, as the list is all repos then.
    pub sections: Vec<(String, usize)>,
}

impl Finder {
    /// The picker to choose from it, titled `title`.
    pub fn picker(&self, title: &str) -> Picker {
        let labels = self
            .entries
            .iter()
            .map(|(label, _)| label.clone())
            .collect();
        let picker = Picker::single(title, labels)
            .with_hints(&PICKER_KEYS)
            .with_item_lines(item_line)
            .typing();
        if self.sections.is_empty() {
            picker
        } else {
            picker.with_sections(self.sections.clone())
        }
    }
}

/// What the finder lists for a search folder: the current repo's worktrees,
/// if it has more than one, then `..` for the folder above, if there is
/// one, and each repo found, as its label and where it is. With worktrees,
/// the two are sections of their own. A worktree is listed once, in its
/// section, even where the search finds it too.
pub fn finder(root: &Path, worktrees: &[Worktree], current: Option<&Path>) -> Finder {
    let group = if worktrees.len() > 1 {
        worktree_entries(worktrees, current)
    } else {
        Vec::new()
    };
    let grouped: Vec<PathBuf> = group
        .iter()
        .filter_map(|(_, path)| path.canonicalize().ok())
        .collect();
    let up = root
        .parent()
        .map(|parent| (UP.to_string(), parent.to_path_buf()));
    let repos: Vec<(String, PathBuf)> = up
        .into_iter()
        .chain(
            find(root)
                .into_iter()
                .filter(|repo| {
                    repo.canonicalize()
                        .map_or(true, |repo| !grouped.contains(&repo))
                })
                .map(|repo| (label(root, &repo), repo)),
        )
        .collect();
    let sections = match worktrees.first() {
        Some(main) if !group.is_empty() => vec![
            (
                format!("Worktrees of {}", place(&main.path, &main.path)),
                group.len(),
            ),
            (format!("Repos in {}", tilde(root)), repos.len()),
        ],
        _ => Vec::new(),
    };
    Finder {
        entries: group.into_iter().chain(repos).collect(),
        sections,
    }
}

/// A repo's worktrees, each labelled by its branch, or where its HEAD is if
/// detached, then a tab and its place from the main worktree, then for the
/// one gclic is in, a tab and `*`. A branch's name can't hold a tab.
fn worktree_entries(worktrees: &[Worktree], current: Option<&Path>) -> Vec<(String, PathBuf)> {
    let Some(main) = worktrees.first() else {
        return Vec::new();
    };
    worktrees
        .iter()
        .map(|worktree| {
            let here = current.is_some_and(|current| same_folder(&worktree.path, current));
            let name = match &worktree.branch {
                Some(branch) => branch.clone(),
                None => worktree.head.chars().take(7).collect(),
            };
            let place = place(&main.path, &worktree.path);
            let label = if here {
                format!("{name}\t{place}\t{HERE}")
            } else {
                format!("{name}\t{place}")
            };
            (label, worktree.path.clone())
        })
        .collect()
}

/// What ends the label of the worktree gclic is in.
const HERE: &str = "*";

/// A worktree's label taken apart: whether gclic is in it, its branch, and
/// its place. None for a repo's label.
fn worktree_parts(label: &str) -> Option<(bool, &str, &str)> {
    let mut parts = label.split('\t');
    let (name, place) = (parts.next()?, parts.next()?);
    Some((parts.next() == Some(HERE), name, place))
}

/// Where `path` is, as written from the folder `from`: its name if it's
/// `from` itself, its path from there if it's inside, as an agent's worktree
/// in `.claude/worktrees/` is, `../name` if they're side by side, as
/// worktrees usually are, and otherwise the whole path, from `~` if it can.
pub fn place(from: &Path, path: &Path) -> String {
    let name = |path: &Path| {
        path.file_name()
            .map_or_else(|| tilde(path), |name| name.to_string_lossy().into_owned())
    };
    if path == from {
        return name(path);
    }
    if let Ok(inside) = path.strip_prefix(from) {
        let parts: Vec<_> = inside
            .components()
            .map(|part| part.as_os_str().to_string_lossy())
            .collect();
        return parts.join("/");
    }
    if path.parent().is_some() && path.parent() == from.parent() {
        return format!("../{}", name(path));
    }
    tilde(path)
}

/// A path's spans: its folders dimmed, then its last name.
fn path_spans(path: &str) -> Vec<Span<'_>> {
    match path.rfind(['/', '\\']) {
        Some(slash) => {
            let (folders, name) = path.split_at(slash + 1);
            vec![
                Span::styled(folders, Style::default().fg(ui::DIM)),
                Span::raw(name),
            ]
        }
        None => vec![Span::raw(path)],
    }
}

/// How the finder shows an entry. A repo's folders are dimmed, its name in
/// full, the folders giving way in the middle so where they start and end
/// still shows. A worktree's branch comes first, as it says what's in it,
/// green for the one gclic is in, then its place, which gives way first,
/// down to its last folder, and then the branch, which keeps its start.
pub fn item_line(label: &str, width: usize) -> Line<'_> {
    if label == UP {
        return Line::raw(label);
    }
    let Some((here, name, place)) = worktree_parts(label) else {
        let spans = path_spans(label);
        let folders = if spans.len() > 1 {
            vec![(0, 1)]
        } else {
            Vec::new()
        };
        return ui::fit_middle(Line::from(spans), &folders, width);
    };
    // The one gclic is in as the Branches pane shows the checked-out branch.
    let style = if here {
        Style::default()
            .fg(Color::Green)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default()
    };
    let mut spans = vec![Span::styled(name, style), Span::raw("  ")];
    let place = path_spans(place);
    let has_folders = place.len() > 1;
    spans.extend(place);
    let line = Line::from(spans);
    let line = if has_folders {
        ui::fit_middle(line, &[(2, 0)], width)
    } else {
        line
    };
    // At least the start of the branch stays, as in the Branches pane.
    ui::fit(line, &[(0, 10)], width)
}

/// Where `:cd` with a name leads.
#[derive(Debug, PartialEq)]
pub enum Target {
    /// To this repo, the only one the name can mean.
    Repo(PathBuf),
    /// To the finder, as several repos match.
    Choose,
    None,
}

/// Which repo a name typed after `:cd` means: the one whose path or folder
/// name it is exactly, or failing that the only one it fuzzy matches.
pub fn target(name: &str, entries: &[(String, PathBuf)]) -> Target {
    // On Windows, a typed \ means the same as the labels' /. Elsewhere it can
    // be part of a folder's name.
    let name = if cfg!(windows) {
        name.replace('\\', "/")
    } else {
        name.to_string()
    };
    let name = name.as_str();
    let repos: Vec<&(String, PathBuf)> = entries.iter().filter(|(label, _)| label != UP).collect();
    let folder_name = |repo: &Path| {
        repo.file_name()
            .map(|name| name.to_string_lossy().into_owned())
    };
    // A worktree goes by its branch too.
    let exact = repos.iter().find(|(label, repo)| {
        label == name
            || folder_name(repo).as_deref() == Some(name)
            || worktree_parts(label).is_some_and(|(_, branch, _)| branch == name)
    });
    if let Some((_, repo)) = exact {
        return Target::Repo(repo.clone());
    }
    let mut matching = repos
        .iter()
        .filter(|(label, _)| crate::picker::fuzzy_score(name, label).is_some());
    match (matching.next(), matching.next()) {
        (Some((_, repo)), None) => Target::Repo(repo.clone()),
        (Some(_), Some(_)) => Target::Choose,
        (None, _) => Target::None,
    }
}

/// A path as it's shown, with `~` for the home folder.
pub fn tilde(path: &Path) -> String {
    let home = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"));
    match home.and_then(|home| path.strip_prefix(home).ok().map(Path::to_path_buf)) {
        Some(rest) if rest.as_os_str().is_empty() => "~".to_string(),
        Some(rest) => format!("~{}{}", std::path::MAIN_SEPARATOR, rest.display()),
        None => path.display().to_string(),
    }
}

/// Whether two paths are the same folder, however each is written: through
/// a link, or on Windows as `C:/…` by git and `\\?\C:\…` by `canonicalize`.
pub fn same_folder(a: &Path, b: &Path) -> bool {
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => a == b,
    }
}

/// Where `:cd` looks for repos: the folder holding the repo gclic is in, so
/// its siblings are listed, or the folder itself if it isn't in a repo.
pub fn search_root(start: &Path, repo_root: Option<&Path>) -> PathBuf {
    match repo_root {
        Some(root) => root.parent().unwrap_or(root).to_path_buf(),
        None => start.to_path_buf(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A fresh, empty folder for one test.
    fn scratch(name: &str) -> PathBuf {
        let folder =
            std::env::temp_dir().join(format!("gclic-repos-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&folder);
        fs::create_dir_all(&folder).unwrap();
        folder
    }

    fn repo(folder: &Path, head: &str) {
        fs::create_dir_all(folder.join(".git")).unwrap();
        fs::write(folder.join(".git/HEAD"), head).unwrap();
    }

    #[test]
    fn finds_repos_but_not_inside_them_or_in_skipped_folders() {
        let root = scratch("find");
        repo(&root.join("a"), "ref: refs/heads/main\n");
        repo(&root.join("a/sub"), "ref: refs/heads/main\n"); // a submodule, say
        repo(&root.join("group/b"), "ref: refs/heads/main\n");
        repo(&root.join("node_modules/c"), "ref: refs/heads/main\n");
        repo(&root.join(".hidden/d"), "ref: refs/heads/main\n");
        fs::create_dir_all(root.join("empty")).unwrap();
        assert_eq!(find(&root), [root.join("a"), root.join("group/b")]);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_worktree_counts() {
        let root = scratch("worktree");
        repo(&root.join("main"), "ref: refs/heads/main\n");
        let worktree_git = root.join("main/.git/worktrees/wt");
        fs::create_dir_all(&worktree_git).unwrap();
        fs::write(worktree_git.join("HEAD"), "ref: refs/heads/feature\n").unwrap();
        fs::create_dir_all(root.join("wt")).unwrap();
        fs::write(
            root.join("wt/.git"),
            format!("gitdir: {}\n", worktree_git.display()),
        )
        .unwrap();
        assert_eq!(find(&root), [root.join("main"), root.join("wt")]);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn repos_are_labelled_by_their_path_from_the_search_folder() {
        let root = scratch("label");
        repo(&root.join("group/b"), "ref: refs/heads/dev\n");
        // Joined a part at a time, as a search finds it, so Windows has its own
        // separator in it, which the label doesn't.
        let found = root.join("group").join("b");
        assert_eq!(label(&root, &found), "group/b");
        assert_eq!(
            label(&root, &root),
            root.file_name().unwrap().to_string_lossy()
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn the_list_starts_with_the_way_up() {
        let root = scratch("entries");
        repo(&root.join("a"), "ref: refs/heads/main\n");
        let entries = finder(&root, &[], None).entries;
        assert_eq!(
            entries[0],
            (UP.to_string(), root.parent().unwrap().to_path_buf())
        );
        assert_eq!(entries[1], ("a".to_string(), root.join("a")));
        assert!(
            super::finder(Path::new("/"), &[], None)
                .entries
                .iter()
                .all(|(label, _)| label != UP)
        );
        let _ = fs::remove_dir_all(&root);
    }

    fn listed(paths: &[&str]) -> Vec<(String, PathBuf)> {
        let mut entries = vec![(UP.to_string(), PathBuf::from("/"))];
        entries.extend(
            paths
                .iter()
                .map(|path| (path.to_string(), Path::new("/code").join(path))),
        );
        entries
    }

    #[test]
    fn a_name_leads_straight_to_the_repo_it_can_only_mean() {
        let entries = listed(&["skycast", "skycast-conflict", "work/gclic"]);
        // Exact, though skycast-conflict matches too.
        assert_eq!(
            target("skycast", &entries),
            Target::Repo("/code/skycast".into())
        );
        // The folder's name, without the folders around it.
        assert_eq!(
            target("gclic", &entries),
            Target::Repo("/code/work/gclic".into())
        );
        // The only fuzzy match.
        assert_eq!(
            target("conf", &entries),
            Target::Repo("/code/skycast-conflict".into())
        );
        assert_eq!(target("sky", &entries), Target::Choose);
        assert_eq!(target("zzz", &entries), Target::None);
    }

    #[cfg(windows)]
    #[test]
    fn on_windows_a_backslash_works_as_the_labels_slash() {
        let entries = listed(&["group/b", "other"]);
        assert_eq!(
            target(r"group\b", &entries),
            Target::Repo(Path::new("/code").join("group/b"))
        );
    }

    #[test]
    fn the_search_starts_beside_the_repo_or_where_gclic_started() {
        let (code, repo) = (Path::new("/code"), Path::new("/code/gclic"));
        assert_eq!(search_root(Path::new("/code/gclic/src"), Some(repo)), code);
        assert_eq!(search_root(code, None), code);
    }

    fn worktree(path: &Path, branch: Option<&str>) -> Worktree {
        Worktree {
            path: path.to_path_buf(),
            branch: branch.map(str::to_string),
            head: "0123456789abcdef".to_string(),
        }
    }

    #[test]
    fn a_repos_worktrees_come_first_wherever_they_are_and_once() {
        let root = scratch("worktrees");
        repo(&root.join("app"), "ref: refs/heads/main\n");
        repo(&root.join("app-feature"), "ref: refs/heads/feature\n");
        repo(&root.join("other"), "ref: refs/heads/main\n");
        let worktrees = [
            worktree(&root.join("app"), Some("main")),
            worktree(&root.join("app-feature"), Some("feature")),
            // Hidden, inside the repo: the search would never find it.
            worktree(&root.join("app/.claude/worktrees/otter"), Some("fix")),
            worktree(&root.join("app/.claude/worktrees/lynx"), None),
        ];
        let finder = finder(&root, &worktrees, Some(&root.join("app")));
        let labels: Vec<&str> = finder
            .entries
            .iter()
            .map(|(label, _)| label.as_str())
            .collect();
        assert_eq!(
            labels,
            [
                "main\tapp\t*",
                "feature\t../app-feature",
                "fix\t.claude/worktrees/otter",
                "0123456\t.claude/worktrees/lynx",
                UP,
                "other",
            ]
        );
        assert_eq!(
            finder.sections,
            [
                ("Worktrees of app".to_string(), 4),
                (format!("Repos in {}", tilde(&root)), 2),
            ]
        );
        // A repo with only its main worktree lists none, and no sections.
        let alone = super::finder(&root, &worktrees[..1], Some(&root.join("app")));
        assert_eq!(alone.entries[0].0, UP);
        assert_eq!(alone.entries[1].0, "app");
        assert!(alone.sections.is_empty());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_place_is_written_from_the_folder_it_is_seen_from() {
        let main = Path::new("/code/app");
        assert_eq!(place(main, main), "app");
        assert_eq!(place(main, Path::new("/code/app/.wt/a")), ".wt/a");
        assert_eq!(place(main, Path::new("/code/app-b")), "../app-b");
        assert_eq!(place(main, Path::new("/elsewhere/b")), "/elsewhere/b");
    }

    #[test]
    fn a_worktree_can_be_named_by_its_branch() {
        let mut entries = listed(&["app"]);
        entries.push(("fix-login\t.claude/worktrees/otter".into(), "/wt".into()));
        assert_eq!(target("fix-login", &entries), Target::Repo("/wt".into()));
    }

    fn text(line: &Line) -> String {
        line.spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect()
    }

    #[test]
    fn a_long_place_gives_way_in_the_middle_before_the_branch() {
        let label = "fix-the-login-redirect\t.claude/worktrees/brave-otter";
        assert_eq!(
            text(&item_line(label, 80)),
            "fix-the-login-redirect  .claude/worktrees/brave-otter"
        );
        // The folders give way in the middle.
        assert_eq!(
            text(&item_line(label, 46)),
            "fix-the-login-redirect  .clau…rees/brave-otter"
        );
        // Down to the last folder, then the branch keeps its start.
        assert_eq!(
            text(&item_line(label, 35)),
            "fix-the-login-redirect  brave-otter"
        );
        assert_eq!(text(&item_line(label, 28)), "fix-the-login-…  brave-otter");
        // The one gclic is in is green, as the checked-out branch is.
        let here = item_line("main\tapp\t*", 80);
        assert_eq!(text(&here), "main  app");
        assert_eq!(here.spans[0].style.fg, Some(Color::Green));
    }

    #[test]
    fn a_repos_folders_give_way_in_the_middle_and_its_name_stays() {
        let line = item_line("group/sub/deeper/repo", 12);
        let parts: Vec<(&str, Option<Color>)> = line
            .spans
            .iter()
            .map(|span| (span.content.as_ref(), span.style.fg))
            .collect();
        assert_eq!(parts, [("grou…er/", Some(ui::DIM)), ("repo", None)]);
    }
}
