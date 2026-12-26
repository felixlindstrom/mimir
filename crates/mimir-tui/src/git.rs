//! Small synchronous git queries shared by the client (the daemon runs its git commands
//! asynchronously in `daemon::worktree`).

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Branch {
    /// `feature/x` for a local branch, `origin/feature/x` for a remote one.
    pub name: String,
    pub remote: bool,
    /// For a local branch: the worktree it is checked out in, if any. Git won't check out
    /// the same branch in a second worktree.
    pub checked_out: Option<PathBuf>,
}

impl Branch {
    pub fn local(name: impl Into<String>) -> Self {
        Branch {
            name: name.into(),
            remote: false,
            checked_out: None,
        }
    }
    pub fn remote(name: impl Into<String>) -> Self {
        Branch {
            name: name.into(),
            remote: true,
            checked_out: None,
        }
    }
}

/// Branches to offer for a new session, most recently committed first. Local branches
/// carry the worktree they are checked out in, if any. Leaves out remote `HEAD` aliases and
/// remote branches that already have a local branch of the same name.
pub fn list_branches(repo: &Path) -> Vec<Branch> {
    let out = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args([
            "for-each-ref",
            "--sort=-committerdate",
            "--format=%(refname)%00%(worktreepath)",
            "refs/heads",
            "refs/remotes",
        ])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output();
    let Ok(out) = out else { return vec![] };
    if !out.status.success() {
        return vec![];
    }
    parse_refs(&String::from_utf8_lossy(&out.stdout))
}

fn git_out(dir: &Path, args: &[&str]) -> Option<String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Whether the repository has any git remote (`git remote` prints something).
pub fn has_remote(repo: &Path) -> bool {
    git_out(repo, &["remote"]).is_some_and(|s| !s.trim().is_empty())
}

/// The branch checked out in `repo` (`git rev-parse --abbrev-ref HEAD`); `None` when git
/// fails or HEAD is detached.
pub fn current_branch(repo: &Path) -> Option<String> {
    let b = git_out(repo, &["rev-parse", "--abbrev-ref", "HEAD"])?;
    let b = b.trim();
    (!b.is_empty() && b != "HEAD").then(|| b.to_string())
}

/// The base branch the daemon picks for `repo` when `[factory] pr_base` is unset (mirrors
/// `mimir_daemon::factory::compute_base`): the remote's default branch, else a local `main`
/// / `master`, else "main".
pub fn default_branch(repo: &Path) -> String {
    if let Some(r) = git_out(
        repo,
        &["symbolic-ref", "--short", "refs/remotes/origin/HEAD"],
    ) {
        let r = r.trim();
        let b = r.strip_prefix("origin/").unwrap_or(r);
        if !b.is_empty() {
            return b.to_string();
        }
    }
    for b in ["main", "master"] {
        if git_out(
            repo,
            &[
                "rev-parse",
                "--verify",
                "--quiet",
                &format!("refs/heads/{b}"),
            ],
        )
        .is_some()
        {
            return b.to_string();
        }
    }
    "main".into()
}

/// A worktree's changes against the point it branched off `base` (or the repo's default
/// branch): committed and uncommitted, followed by the untracked files. Read-only.
pub fn worktree_diff(dir: &Path, base: Option<&str>) -> Result<String, String> {
    if !dir.exists() {
        return Err(format!("{} does not exist", dir.display()));
    }
    let origin_head =
        git_out(dir, &["rev-parse", "--abbrev-ref", "origin/HEAD"]).map(|s| s.trim().to_string());
    let mut candidates: Vec<String> = base.map(String::from).into_iter().collect();
    candidates.extend(origin_head);
    candidates.extend(["origin/main", "main", "origin/master", "master"].map(String::from));
    let merge_base = candidates
        .iter()
        .find_map(|c| git_out(dir, &["merge-base", "HEAD", c]).map(|s| s.trim().to_string()))
        .unwrap_or_else(|| "HEAD".into());
    let diff = git_out(dir, &["diff", "--no-color", "--no-ext-diff", &merge_base])
        .ok_or_else(|| format!("git diff failed in {}", dir.display()))?;
    let untracked =
        git_out(dir, &["ls-files", "--others", "--exclude-standard"]).unwrap_or_default();
    let mut text = diff;
    if !untracked.trim().is_empty() {
        text.push_str("\nUntracked files:\n");
        for f in untracked.lines() {
            text.push_str(&format!("  {f}\n"));
        }
    }
    if text.trim().is_empty() {
        text = "No changes.".into();
    }
    Ok(text)
}

fn parse_refs(text: &str) -> Vec<Branch> {
    let rows: Vec<(&str, &str)> = text.lines().filter_map(|l| l.split_once('\0')).collect();
    let locals: Vec<&str> = rows
        .iter()
        .filter_map(|(r, _)| r.strip_prefix("refs/heads/"))
        .collect();
    let mut branches = vec![];
    for (refname, wt_path) in &rows {
        if let Some(name) = refname.strip_prefix("refs/heads/") {
            let checked_out = (!wt_path.is_empty()).then(|| PathBuf::from(wt_path));
            branches.push(Branch {
                checked_out,
                ..Branch::local(name)
            });
        } else if let Some(name) = refname.strip_prefix("refs/remotes/") {
            let Some((_, short)) = name.split_once('/') else {
                continue;
            };
            if short == "HEAD" || locals.contains(&short) {
                continue;
            }
            branches.push(Branch::remote(name));
        }
    }
    branches
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse() {
        let text = "refs/heads/main\0/src/repo\n\
                    refs/heads/feature/x\0\n\
                    refs/remotes/origin/HEAD\0\n\
                    refs/remotes/origin/main\0\n\
                    refs/remotes/origin/feature/x\0\n\
                    refs/remotes/origin/their-work\0\n";
        assert_eq!(
            parse_refs(text),
            vec![
                Branch {
                    checked_out: Some("/src/repo".into()),
                    ..Branch::local("main")
                },
                Branch::local("feature/x"),
                Branch::remote("origin/their-work"),
            ]
        );
    }

    #[test]
    fn real_repo() {
        let dir = std::env::temp_dir().join(format!("mimir-git-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let git = |args: &[&str]| {
            let ok = Command::new("git")
                .arg("-C")
                .arg(&dir)
                .args([
                    "-c",
                    "user.name=t",
                    "-c",
                    "user.email=t@t",
                    "-c",
                    "commit.gpgsign=false",
                ])
                .args(args)
                .output()
                .unwrap()
                .status
                .success();
            assert!(ok, "git {args:?}");
        };
        git(&["init", "-q", "-b", "main"]);
        git(&["commit", "-q", "--allow-empty", "-m", "x"]);
        git(&["branch", "other"]);
        // `main` is checked out in the repo itself.
        assert!(!has_remote(&dir));
        assert!(!has_remote(Path::new("/nonexistent/mimir")));
        assert_eq!(default_branch(&dir), "main");
        assert_eq!(default_branch(Path::new("/nonexistent/mimir")), "main");
        assert_eq!(current_branch(&dir).as_deref(), Some("main"));
        assert_eq!(current_branch(Path::new("/nonexistent/mimir")), None);
        let branches = list_branches(&dir);
        assert_eq!(branches.len(), 2);
        assert!(branches.contains(&Branch::local("other")));
        let main = branches.iter().find(|b| b.name == "main").unwrap();
        let canon = |p: &Path| std::fs::canonicalize(p).unwrap();
        assert_eq!(canon(main.checked_out.as_deref().unwrap()), canon(&dir));
        assert!(list_branches(Path::new("/nonexistent/mimir")).is_empty());

        // Worktree diff: committed and uncommitted changes since main, plus untracked files.
        git(&["checkout", "-q", "-b", "feature"]);
        std::fs::write(dir.join("a.txt"), "one\n").unwrap();
        git(&["add", "a.txt"]);
        git(&["commit", "-q", "-m", "a"]);
        std::fs::write(dir.join("a.txt"), "one\ntwo\n").unwrap();
        std::fs::write(dir.join("new.txt"), "x").unwrap();
        assert_eq!(current_branch(&dir).as_deref(), Some("feature"));
        let d = worktree_diff(&dir, None).unwrap();
        assert!(d.contains("+one") && d.contains("+two"), "{d}");
        assert!(d.contains("Untracked files:\n  new.txt"), "{d}");
        assert!(worktree_diff(Path::new("/nonexistent/mimir"), None).is_err());

        git(&["remote", "add", "origin", "https://example.invalid/x.git"]);
        assert!(has_remote(&dir));
    }
}
