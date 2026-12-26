//! Git worktree naming and git commands.

use crate::model::slugify;
use std::path::{Path, PathBuf};

/// Decide the worktree path and branch for a new session.
/// Path: `<worktrees_dir>/<slug(project)>/<name>`. Branch: the given one (trimmed, if
/// non-empty) or `mimir/<name>`. `name` is deduped with `-2`, `-3`, … until the path is free
/// and, when the branch is defaulted, `branch_taken` is false for it too.
pub fn plan(
    worktrees_dir: &Path,
    project_name: &str,
    name: &str,
    branch: Option<&str>,
    path_taken: impl Fn(&Path) -> bool,
    branch_taken: impl Fn(&str) -> bool,
) -> (PathBuf, String) {
    let base = worktrees_dir.join(slugify(project_name));
    let given = branch.map(str::trim).filter(|b| !b.is_empty());
    let mut n = 1;
    loop {
        let slug = if n == 1 {
            name.to_string()
        } else {
            format!("{name}-{n}")
        };
        let path = base.join(&slug);
        let branch = given
            .map(str::to_string)
            .unwrap_or_else(|| format!("mimir/{slug}"));
        if !path_taken(&path) && (given.is_some() || !branch_taken(&branch)) {
            return (path, branch);
        }
        n += 1;
    }
}

/// Local branch names of `repo` (empty on error).
pub async fn local_branches(repo: &Path) -> Vec<String> {
    git(
        repo,
        &["for-each-ref", "--format=%(refname:short)", "refs/heads"],
    )
    .await
    .map(|s| s.lines().map(str::to_string).collect())
    .unwrap_or_default()
}

async fn git(repo: &Path, args: &[&str]) -> anyhow::Result<String> {
    let out = tokio::process::Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .stdin(std::process::Stdio::null())
        .output()
        .await?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).to_string())
    } else {
        anyhow::bail!(
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        )
    }
}

async fn ref_exists(repo: &Path, refname: &str) -> bool {
    git(repo, &["rev-parse", "--verify", "--quiet", refname])
        .await
        .is_ok()
}

/// Create the worktree at `path`. `branch` may be:
/// - an existing local branch: checked out as is;
/// - a remote branch like `origin/feature/x` with no local `feature/x`: a local tracking
///   branch `feature/x` is created from it;
/// - anything else: a new branch is created from HEAD.
///
/// Returns the local branch name and whether mimir created it.
pub async fn add(repo: &Path, path: &Path, branch: &str) -> anyhow::Result<(String, bool)> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let p = path.to_string_lossy();
    if ref_exists(repo, &format!("refs/heads/{branch}")).await {
        git(repo, &["worktree", "add", &p, branch]).await?;
        return Ok((branch.to_string(), false));
    }
    if let Some((_, local)) = branch.split_once('/')
        && ref_exists(repo, &format!("refs/remotes/{branch}")).await
    {
        if ref_exists(repo, &format!("refs/heads/{local}")).await {
            git(repo, &["worktree", "add", &p, local]).await?;
            return Ok((local.to_string(), false));
        }
        git(
            repo,
            &["worktree", "add", "--track", "-b", local, &p, branch],
        )
        .await?;
        return Ok((local.to_string(), true));
    }
    git(repo, &["worktree", "add", "-b", branch, &p]).await?;
    Ok((branch.to_string(), true))
}

/// Remove a worktree, and its branch if `delete_branch`. Only called when the client
/// explicitly asks.
pub async fn remove(
    repo: &Path,
    path: &Path,
    branch: &str,
    delete_branch: bool,
) -> anyhow::Result<()> {
    let p = path.to_string_lossy();
    git(repo, &["worktree", "remove", "--force", &p]).await?;
    if delete_branch {
        git(repo, &["branch", "-D", branch]).await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn naming() {
        let wt = Path::new("/data/worktrees");
        let (p, b) = plan(wt, "My Proj", "login-bug", None, |_| false, |_| false);
        assert_eq!(p, Path::new("/data/worktrees/my-proj/login-bug"));
        assert_eq!(b, "mimir/login-bug");

        let (_, b) = plan(wt, "p", "x", Some("  feature/y "), |_| false, |_| true);
        assert_eq!(b, "feature/y");
        let (_, b) = plan(wt, "p", "x", Some(""), |_| false, |_| false);
        assert_eq!(b, "mimir/x");
    }

    #[tokio::test]
    async fn add_existing_remote_and_new_branches() {
        let root = std::env::temp_dir().join(format!("mimir-wt-{}", std::process::id()));
        let (upstream, repo) = (root.join("upstream"), root.join("repo"));
        std::fs::create_dir_all(&upstream).unwrap();
        let run = |dir: &Path, args: &[&str]| {
            let st = std::process::Command::new("git")
                .arg("-C")
                .arg(dir)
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
                .unwrap();
            assert!(
                st.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&st.stderr)
            );
        };
        run(&upstream, &["init", "-q", "-b", "main"]);
        run(&upstream, &["commit", "-q", "--allow-empty", "-m", "x"]);
        run(&upstream, &["branch", "their-work"]);
        run(&root, &["clone", "-q", upstream.to_str().unwrap(), "repo"]);
        run(&repo, &["branch", "mine"]);

        let wt = root.join("wt");
        assert_eq!(
            add(&repo, &wt.join("a"), "mine").await.unwrap(),
            ("mine".into(), false)
        );
        assert_eq!(
            add(&repo, &wt.join("b"), "origin/their-work")
                .await
                .unwrap(),
            ("their-work".into(), true)
        );
        assert_eq!(
            add(&repo, &wt.join("c"), "mimir/new").await.unwrap(),
            ("mimir/new".into(), true)
        );

        // Removing a worktree on an existing branch keeps the branch.
        remove(&repo, &wt.join("a"), "mine", false).await.unwrap();
        assert!(ref_exists(&repo, "refs/heads/mine").await);
        remove(&repo, &wt.join("c"), "mimir/new", true)
            .await
            .unwrap();
        assert!(!ref_exists(&repo, "refs/heads/mimir/new").await);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn dedupe() {
        let wt = Path::new("/w");
        let taken = |p: &Path| p == Path::new("/w/p/task") || p == Path::new("/w/p/task-2");
        let (p, b) = plan(wt, "p", "task", None, taken, |_| false);
        assert_eq!(p, Path::new("/w/p/task-3"));
        assert_eq!(b, "mimir/task-3");

        // Path free but the branch exists: both get the suffix.
        let (p, b) = plan(wt, "q", "task", None, |_| false, |b| b == "mimir/task");
        assert_eq!(p, Path::new("/w/q/task-2"));
        assert_eq!(b, "mimir/task-2");

        // A given branch doesn't take part in deduping.
        let (p, b) = plan(wt, "q", "task", Some("mine"), |_| false, |_| true);
        assert_eq!(p, Path::new("/w/q/task"));
        assert_eq!(b, "mine");
    }
}
