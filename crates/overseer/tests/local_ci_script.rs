//! scripts/local-ci.sh against a throwaway repository, with a fake `gh` and
//! a fake `cargo` that log every call. Nothing here reaches GitHub or builds
//! anything.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

struct Fake {
    dir: tempfile::TempDir,
}

impl Fake {
    /// A checkout whose origin has one commit at `refs/pull/5/head`.
    fn new() -> Fake {
        let f = Fake {
            dir: tempfile::tempdir().unwrap(),
        };
        let git = |dir: &Path, args: &[&str]| {
            let out = Command::new("git")
                .arg("-C")
                .arg(dir)
                .args(args)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?}: {}", stderr(&out));
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };
        let origin = f.dir.path().join("origin.git");
        let checkout = f.checkout();
        std::fs::create_dir_all(&checkout).unwrap();
        git(f.dir.path(), &["init", "-q", "--bare", "origin.git"]);
        git(&checkout, &["init", "-q"]);
        std::fs::write(checkout.join("README.md"), "demo\n").unwrap();
        git(&checkout, &["add", "README.md"]);
        git(
            &checkout,
            &[
                "-c",
                "user.name=Demo",
                "-c",
                "user.email=demo@example.test",
                "commit",
                "-q",
                "-m",
                "Demo change",
            ],
        );
        let sha = git(&checkout, &["rev-parse", "HEAD"]);
        git(
            &checkout,
            &["remote", "add", "origin", origin.to_str().unwrap()],
        );
        git(
            &checkout,
            &["push", "-q", "origin", "HEAD:refs/pull/5/head"],
        );
        std::fs::write(f.dir.path().join("sha"), &sha).unwrap();

        // `pr view` prints the head commit; every call is logged.
        f.script(
            "gh",
            r#"#!/bin/sh
echo "$*" >> "$FAKE/gh.log"
case "$1 $2" in
"repo view") echo demo/overseer ;;
"pr view") cat "$FAKE/sha" ;;
esac
"#,
        );
        // Logs each step with the commit it ran on, and fails a step whose
        // name (its first argument) is in $FAKE/fail.
        f.script(
            "cargo",
            r#"#!/bin/sh
echo "$* @ $(git rev-parse HEAD)" >> "$FAKE/cargo.log"
[ -f "$FAKE/fail" ] && [ "$(cat "$FAKE/fail")" = "$1" ] && { echo "$1 went wrong"; exit 1; }
exit 0
"#,
        );
        f
    }

    fn script(&self, name: &str, body: &str) {
        use std::os::unix::fs::PermissionsExt;
        let path = self.dir.path().join(name);
        std::fs::write(&path, body).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    fn checkout(&self) -> PathBuf {
        self.dir.path().join("checkout")
    }

    fn sha(&self) -> String {
        std::fs::read_to_string(self.dir.path().join("sha")).unwrap()
    }

    fn run(&self, args: &[&str]) -> Output {
        let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../scripts/local-ci.sh");
        let tmp = self.dir.path().join("tmp");
        std::fs::create_dir_all(&tmp).unwrap();
        Command::new("/bin/sh")
            .arg(script)
            .args(args)
            .current_dir(self.checkout())
            .env("FAKE", self.dir.path())
            .env("OVERSEER_GH", self.dir.path().join("gh"))
            .env("OVERSEER_CARGO", self.dir.path().join("cargo"))
            .env("OVERSEER_LOCAL_CI_LOG", self.dir.path().join("ci.log"))
            .env("TMPDIR", &tmp)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .unwrap()
    }

    fn lines(&self, name: &str) -> Vec<String> {
        std::fs::read_to_string(self.dir.path().join(name))
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect()
    }

    /// Nothing is left of the throwaway worktree.
    fn assert_cleaned_up(&self) {
        let left: Vec<_> = std::fs::read_dir(self.dir.path().join("tmp"))
            .unwrap()
            .collect();
        assert!(left.is_empty(), "left behind: {left:?}");
        let list = Command::new("git")
            .arg("-C")
            .arg(self.checkout())
            .args(["worktree", "list"])
            .output()
            .unwrap();
        assert_eq!(String::from_utf8_lossy(&list.stdout).lines().count(), 1);
    }
}

fn stderr(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).into_owned()
}

#[test]
fn a_green_run_checks_the_pr_head_and_posts_success() {
    let f = Fake::new();
    let out = f.run(&["5"]);
    assert!(out.status.success(), "{}", stderr(&out));
    let sha = f.sha();
    assert_eq!(
        f.lines("cargo.log"),
        [
            format!("fmt --check @ {sha}"),
            format!("clippy --workspace -- -D warnings @ {sha}"),
            format!("test --workspace @ {sha}"),
        ]
    );
    let posts: Vec<_> = f
        .lines("gh.log")
        .into_iter()
        .filter(|l| l.starts_with("api"))
        .collect();
    assert_eq!(
        posts,
        [format!(
            "api -X POST repos/demo/overseer/statuses/{sha} -f state=success \
             -f context=local-ci -f description=fmt, clippy and tests passed on this Mac"
        )]
    );
    f.assert_cleaned_up();
}

#[test]
fn a_failing_step_stops_the_run_and_posts_failure() {
    let f = Fake::new();
    std::fs::write(f.dir.path().join("fail"), "clippy").unwrap();
    let out = f.run(&["--repo", "demo/other", "5"]);
    assert!(!out.status.success());
    assert_eq!(
        f.lines("cargo.log").len(),
        2,
        "tests do not run after clippy"
    );
    let post = f
        .lines("gh.log")
        .into_iter()
        .find(|l| l.starts_with("api"))
        .expect("a status is posted");
    assert!(post.contains("repos/demo/other/statuses/"), "{post}");
    assert!(post.contains("state=failure"), "{post}");
    assert!(
        post.contains("description=failed: cargo clippy --workspace -- -D warnings"),
        "{post}"
    );
    let log = std::fs::read_to_string(f.dir.path().join("ci.log")).unwrap();
    assert!(log.contains("clippy went wrong"), "{log}");
    f.assert_cleaned_up();
}

#[test]
fn no_post_runs_the_checks_without_posting() {
    let f = Fake::new();
    let out = f.run(&["--no-post", "5"]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(f.lines("cargo.log").len(), 3);
    assert!(f.lines("gh.log").iter().all(|l| !l.starts_with("api")));
    f.assert_cleaned_up();
}

#[test]
fn a_pr_that_moved_since_it_was_read_is_not_checked() {
    let f = Fake::new();
    std::fs::write(
        f.dir.path().join("sha"),
        "0000000000000000000000000000000000000000",
    )
    .unwrap();
    let out = f.run(&["5"]);
    assert!(!out.status.success());
    assert!(stderr(&out).contains("the PR moved"), "{}", stderr(&out));
    assert!(f.lines("cargo.log").is_empty());
    assert!(f.lines("gh.log").iter().all(|l| !l.starts_with("api")));
}

#[test]
fn a_bad_pr_number_is_refused() {
    let f = Fake::new();
    let out = f.run(&["5a"]);
    assert!(!out.status.success());
    assert!(
        stderr(&out).contains("not a PR number: 5a"),
        "{}",
        stderr(&out)
    );
    assert!(f.lines("gh.log").is_empty());
}
