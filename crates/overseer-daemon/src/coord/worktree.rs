//! Git worktrees for planned tickets (Ruling 6): one folder per repo and
//! ticket under the worktree root, created when missing and reused when it
//! already belongs to the repo. Nothing is forced and nothing is removed.

use std::path::{Path, PathBuf};
use std::process::Stdio;

use tokio::process::Command;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Worktree {
    Created(PathBuf),
    Reused(PathBuf),
}

/// `<root>/<repo folder name>-<ticket>`.
pub fn worktree_path(root: &Path, repo: &Path, ticket: &str) -> PathBuf {
    let name = repo
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "repo".to_string());
    root.join(format!("{name}-{ticket}"))
}

/// Whether `path` is inside a git repository or worktree.
pub fn is_git_repo(path: &Path) -> bool {
    path.is_dir()
        && std::process::Command::new("git")
            .arg("-C")
            .arg(path)
            .args(["rev-parse", "--git-dir"])
            .env("GIT_TERMINAL_PROMPT", "0")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
}

struct Out {
    ok: bool,
    stdout: String,
    stderr: String,
}

/// The first `fatal:` or `error:` line of git's stderr without its prefix,
/// else the first non-empty line. `git worktree add` prints a progress line
/// ("Preparing worktree") before a later failure, which must not be the answer.
fn first_line(s: &str) -> String {
    let lines = || s.lines().map(str::trim).filter(|l| !l.is_empty());
    lines()
        .find_map(|l| {
            l.strip_prefix("fatal:")
                .or_else(|| l.strip_prefix("error:"))
                .map(|r| r.trim().to_string())
        })
        .or_else(|| lines().next().map(str::to_string))
        .unwrap_or_else(|| "git failed".to_string())
}

async fn git(dir: &Path, args: &[&str]) -> Result<Out, String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        // Untranslated messages, like the vault's git runner.
        .env("LC_ALL", "C")
        .env("LANG", "C")
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .output()
        .await
        .map_err(|e| format!("could not run git: {e}"))?;
    Ok(Out {
        ok: out.status.success(),
        stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
    })
}

/// The canonical git common dir of the repo or worktree at `dir`.
async fn common_dir(dir: &Path) -> Option<PathBuf> {
    let out = git(dir, &["rev-parse", "--git-common-dir"]).await.ok()?;
    if !out.ok {
        return None;
    }
    let raw = PathBuf::from(out.stdout.trim());
    // Relative output is relative to `dir`.
    dir.join(raw).canonicalize().ok()
}

/// Creates the worktree for `ticket` of `repo` under `root`, or reuses the
/// one already there. A folder at the path that is not a worktree of `repo`
/// is an error and is left alone.
pub async fn ensure_worktree(root: &Path, repo: &Path, ticket: &str) -> Result<Worktree, String> {
    std::fs::create_dir_all(root)
        .map_err(|e| format!("could not create {}: {e}", root.display()))?;
    let path = worktree_path(root, repo, ticket);
    if path.exists() {
        let mine = common_dir(repo).await;
        let theirs = common_dir(&path).await;
        return match (mine, theirs) {
            (Some(a), Some(b)) if a == b => Ok(Worktree::Reused(path)),
            _ => Err(format!(
                "{} exists and is not a worktree of {}",
                path.display(),
                repo.display()
            )),
        };
    }
    let path_arg = path.to_string_lossy().into_owned();
    let branch_ref = format!("refs/heads/{ticket}");
    let branch_exists = git(repo, &["show-ref", "--verify", "--quiet", &branch_ref])
        .await?
        .ok;
    let out = if branch_exists {
        git(repo, &["worktree", "add", "--", &path_arg, ticket]).await?
    } else {
        git(repo, &["worktree", "add", "-b", ticket, "--", &path_arg]).await?
    };
    if out.ok {
        Ok(Worktree::Created(path))
    } else {
        Err(first_line(&out.stderr))
    }
}

/// The worktree a kickoff starts in (#244), at the same path as
/// [`ensure_worktree`] and reused the same way. A branch `branch` that
/// already exists is checked out as it is, so earlier work is not hidden.
/// Otherwise the worktree is detached at the remote's main branch (or at
/// `HEAD` when there is no remote), on no branch, so nothing in it can be
/// pushed until go makes the branch. Never fetches.
pub async fn ensure_kickoff_worktree(
    root: &Path,
    repo: &Path,
    branch: &str,
) -> Result<Worktree, String> {
    std::fs::create_dir_all(root)
        .map_err(|e| format!("could not create {}: {e}", root.display()))?;
    let path = worktree_path(root, repo, branch);
    if path.exists() {
        let mine = common_dir(repo).await;
        let theirs = common_dir(&path).await;
        return match (mine, theirs) {
            (Some(a), Some(b)) if a == b => Ok(Worktree::Reused(path)),
            _ => Err(format!(
                "{} exists and is not a worktree of {}",
                path.display(),
                repo.display()
            )),
        };
    }
    let path_arg = path.to_string_lossy().into_owned();
    let branch_ref = format!("refs/heads/{branch}");
    let branch_exists = git(repo, &["show-ref", "--verify", "--quiet", &branch_ref])
        .await?
        .ok;
    let out = if branch_exists {
        git(repo, &["worktree", "add", "--", &path_arg, branch]).await?
    } else {
        let mut at = "HEAD";
        for main in crate::attention::MAIN_REFS {
            let spec = format!("{main}^{{commit}}");
            if git(repo, &["rev-parse", "--verify", "--quiet", &spec])
                .await?
                .ok
            {
                at = main;
                break;
            }
        }
        git(repo, &["worktree", "add", "--detach", "--", &path_arg, at]).await?
    };
    if out.ok {
        Ok(Worktree::Created(path))
    } else {
        Err(first_line(&out.stderr))
    }
}

/// What go did to a kickoff's worktree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BranchOutcome {
    /// The branch was made here and checked out.
    Created(String),
    /// The worktree was already on this branch, and was left alone.
    AlreadyOn(String),
}

/// Puts the kickoff worktree at `path` on its branch: left alone when it
/// is already on one; otherwise `git switch -c` with `branch`, or the next
/// free suffix when `repo` already has that name. The draft carries over.
pub async fn start_branch(path: &Path, repo: &Path, branch: &str) -> Result<BranchOutcome, String> {
    let head = git(path, &["symbolic-ref", "-q", "--short", "HEAD"]).await?;
    if head.ok {
        return Ok(BranchOutcome::AlreadyOn(head.stdout.trim().to_string()));
    }
    let repo = repo.to_path_buf();
    let name = super::start::unique_branch(branch, |b| super::start::has_branch(&repo, b))
        .ok_or_else(|| format!("every branch name from {branch} on is taken"))?;
    let out = git(path, &["switch", "-c", &name]).await?;
    if out.ok {
        Ok(BranchOutcome::Created(name))
    } else {
        Err(first_line(&out.stderr))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sh(dir: &Path, args: &[&str]) -> String {
        let o = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .unwrap();
        assert!(
            o.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&o.stderr)
        );
        String::from_utf8_lossy(&o.stdout).trim().to_string()
    }

    /// A repo named `demo-api` with one commit, and an empty worktree root.
    fn fixture() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let d = tempfile::tempdir().unwrap();
        let repo = d.path().join("demo-api");
        std::fs::create_dir_all(&repo).unwrap();
        sh(&repo, &["init", "-b", "main"]);
        sh(&repo, &["config", "user.name", "Test"]);
        sh(&repo, &["config", "user.email", "test@example.com"]);
        sh(&repo, &["config", "commit.gpgsign", "false"]);
        std::fs::write(repo.join("a.txt"), "a").unwrap();
        sh(&repo, &["add", "a.txt"]);
        sh(&repo, &["commit", "-m", "first"]);
        let root = d.path().join("worktrees");
        (d, repo, root)
    }

    #[test]
    fn path_is_root_repo_name_ticket() {
        assert_eq!(
            worktree_path(Path::new("/w"), Path::new("/r/demo-api"), "DEMO-12"),
            PathBuf::from("/w/demo-api-DEMO-12")
        );
    }

    #[tokio::test]
    async fn creates_a_worktree_on_a_new_branch() {
        let (_d, repo, root) = fixture();
        let w = ensure_worktree(&root, &repo, "DEMO-12").await.unwrap();
        let Worktree::Created(p) = w else {
            panic!("expected Created, got {w:?}")
        };
        assert_eq!(p, root.join("demo-api-DEMO-12"));
        assert_eq!(sh(&p, &["branch", "--show-current"]), "DEMO-12");
    }

    #[tokio::test]
    async fn reuses_its_own_worktree() {
        let (_d, repo, root) = fixture();
        ensure_worktree(&root, &repo, "DEMO-12").await.unwrap();
        let again = ensure_worktree(&root, &repo, "DEMO-12").await.unwrap();
        assert_eq!(again, Worktree::Reused(root.join("demo-api-DEMO-12")));
    }

    #[tokio::test]
    async fn uses_an_existing_branch() {
        let (_d, repo, root) = fixture();
        sh(&repo, &["branch", "DEMO-13"]);
        let w = ensure_worktree(&root, &repo, "DEMO-13").await.unwrap();
        let Worktree::Created(p) = w else {
            panic!("expected Created, got {w:?}")
        };
        assert_eq!(sh(&p, &["branch", "--show-current"]), "DEMO-13");
    }

    #[tokio::test]
    async fn refuses_a_folder_that_is_not_its_worktree() {
        let (_d, repo, root) = fixture();
        let path = root.join("demo-api-DEMO-12");
        std::fs::create_dir_all(&path).unwrap();
        std::fs::write(path.join("keep.txt"), "mine").unwrap();
        let err = ensure_worktree(&root, &repo, "DEMO-12").await.unwrap_err();
        assert_eq!(
            err,
            format!(
                "{} exists and is not a worktree of {}",
                path.display(),
                repo.display()
            )
        );
        assert_eq!(
            std::fs::read_to_string(path.join("keep.txt")).unwrap(),
            "mine"
        );
    }

    #[tokio::test]
    async fn refuses_a_worktree_of_another_repo() {
        let (d, repo, root) = fixture();
        let other = d.path().join("other");
        std::fs::create_dir_all(&other).unwrap();
        sh(&other, &["init", "-b", "main"]);
        sh(&other, &["config", "user.name", "Test"]);
        sh(&other, &["config", "user.email", "test@example.com"]);
        sh(&other, &["commit", "--allow-empty", "-m", "first"]);
        ensure_worktree(&root, &other, "DEMO-12").await.unwrap();
        // Same folder name rule: make the other repo's worktree sit at the demo-api path.
        std::fs::rename(root.join("other-DEMO-12"), root.join("demo-api-DEMO-12")).unwrap();
        let err = ensure_worktree(&root, &repo, "DEMO-12").await;
        assert!(err.unwrap_err().contains("is not a worktree of"));
    }

    #[tokio::test]
    async fn reports_the_real_cause_when_git_refuses() {
        let (_d, repo, root) = fixture();
        ensure_worktree(&root, &repo, "DEMO-12").await.unwrap();
        // The branch is checked out in the first worktree, so a second path fails.
        let other_root = root.join("second");
        let err = ensure_worktree(&other_root, &repo, "DEMO-12").await;
        // Same ticket under another root is a new path, on a branch already in use.
        let msg = err.unwrap_err();
        assert!(!msg.starts_with("Preparing worktree"), "{msg}");
        assert!(msg.contains("DEMO-12"), "{msg}");
        let bad = ensure_worktree(&root, &repo, "a..b").await.unwrap_err();
        assert!(!bad.starts_with("Preparing worktree"), "{bad}");
    }

    #[tokio::test]
    async fn a_new_ticket_starts_detached_at_main() {
        let (_d, repo, root) = fixture();
        let w = ensure_kickoff_worktree(&root, &repo, "demo-12-fix-timeout")
            .await
            .unwrap();
        let p = root.join("demo-api-demo-12-fix-timeout");
        assert_eq!(w, Worktree::Created(p.clone()));
        let detached = std::process::Command::new("git")
            .arg("-C")
            .arg(&p)
            .args(["symbolic-ref", "-q", "HEAD"])
            .status()
            .unwrap();
        assert!(!detached.success());
        assert!(!super::super::start::has_branch(
            &repo,
            "demo-12-fix-timeout"
        ));
        assert_eq!(
            sh(&p, &["rev-parse", "HEAD"]),
            sh(&repo, &["rev-parse", "HEAD"])
        );
        let again = ensure_kickoff_worktree(&root, &repo, "demo-12-fix-timeout")
            .await
            .unwrap();
        assert_eq!(again, Worktree::Reused(p));
    }

    #[tokio::test]
    async fn an_existing_branch_is_checked_out_as_it_is() {
        let (_d, repo, root) = fixture();
        sh(&repo, &["switch", "-q", "-c", "demo-12-fix-timeout"]);
        std::fs::write(repo.join("b.txt"), "b").unwrap();
        sh(&repo, &["add", "b.txt"]);
        sh(&repo, &["commit", "-q", "-m", "earlier work"]);
        let tip = sh(&repo, &["rev-parse", "HEAD"]);
        sh(&repo, &["switch", "-q", "main"]);
        let Worktree::Created(p) = ensure_kickoff_worktree(&root, &repo, "demo-12-fix-timeout")
            .await
            .unwrap()
        else {
            panic!("expected Created")
        };
        assert_eq!(sh(&p, &["branch", "--show-current"]), "demo-12-fix-timeout");
        assert_eq!(sh(&p, &["rev-parse", "HEAD"]), tip);
        // Go leaves it alone.
        assert_eq!(
            start_branch(&p, &repo, "demo-12-fix-timeout").await,
            Ok(BranchOutcome::AlreadyOn("demo-12-fix-timeout".into()))
        );
    }

    #[tokio::test]
    async fn go_makes_the_branch_or_the_next_free_one() {
        let (_d, repo, root) = fixture();
        let Worktree::Created(p) = ensure_kickoff_worktree(&root, &repo, "demo-12-fix-timeout")
            .await
            .unwrap()
        else {
            panic!("expected Created")
        };
        std::fs::write(p.join("draft.txt"), "draft").unwrap();
        // The name was taken after the start.
        sh(&repo, &["branch", "demo-12-fix-timeout"]);
        assert_eq!(
            start_branch(&p, &repo, "demo-12-fix-timeout").await,
            Ok(BranchOutcome::Created("demo-12-fix-timeout-2".into()))
        );
        assert_eq!(
            sh(&p, &["branch", "--show-current"]),
            "demo-12-fix-timeout-2"
        );
        assert!(p.join("draft.txt").exists());
    }

    #[test]
    fn first_line_prefers_the_fatal_line() {
        assert_eq!(
            first_line("Preparing worktree (new branch 'x')\nfatal: 'x' is already used\n"),
            "'x' is already used"
        );
        assert_eq!(first_line("plain\nmore"), "plain");
        assert_eq!(first_line(""), "git failed");
    }

    #[test]
    fn not_a_repo() {
        let (d, repo, _root) = fixture();
        let plain = d.path().join("plain");
        std::fs::create_dir_all(&plain).unwrap();
        // The temp dir itself is not inside a repo, so a plain folder is not one.
        assert!(!is_git_repo(&plain));
        assert!(is_git_repo(&repo));
        assert!(!is_git_repo(&d.path().join("missing")));
    }
}
