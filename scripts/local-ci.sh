#!/bin/sh
# Run CI's checks on a pull request's head commit on this Mac, and post the
# result to that commit as the `local-ci` status.
#
# Usage: scripts/local-ci.sh [--no-post] [--repo owner/name] <pr>
#
# Run it from a checkout of the repository. The PR's head is fetched from
# origin and checked out in a throwaway worktree, so the checkout you run it
# from is never changed. The steps are those of .github/workflows/ci.yml;
# keep the two in step. The build shares this checkout's target folder, so
# a warm cache makes a run quick.
#
# The full output goes to the log named at the end, which is kept. The exit
# status is 0 when every step passed and 1 when one failed.
#
# Environment:
#   OVERSEER_GH          the gh command (default gh)
#   OVERSEER_CARGO       the cargo command (default cargo)
#   OVERSEER_LOCAL_CI_LOG  the log file (default $TMPDIR/overseer-local-ci-<pr>.log)
set -eu

gh=${OVERSEER_GH:-gh}
cargo=${OVERSEER_CARGO:-cargo}

usage() {
    echo "usage: scripts/local-ci.sh [--no-post] [--repo owner/name] <pr>"
}

die() {
    echo "local-ci: $*" >&2
    exit 1
}

post=1
repo=
while [ $# -gt 0 ]; do
    case $1 in
    --no-post) post=0; shift ;;
    --repo) [ $# -ge 2 ] || die "--repo needs owner/name"; repo=$2; shift 2 ;;
    -h | --help) usage; exit 0 ;;
    -*) usage >&2; exit 2 ;;
    *) break ;;
    esac
done
[ $# -eq 1 ] || { usage >&2; exit 2; }
pr=$1
case $pr in
"" | *[!0-9]*) die "not a PR number: $pr" ;;
esac

root=$(git rev-parse --show-toplevel 2>/dev/null) || die "run this from a checkout of the repository"
. "$(dirname "$0")/target-dir.sh"
target=$(target_dir "$root")
[ -n "$repo" ] || repo=$("$gh" repo view --json nameWithOwner --jq .nameWithOwner)
sha=$("$gh" pr view "$pr" --repo "$repo" --json headRefOid --jq .headRefOid)
[ -n "$sha" ] || die "no head commit for #$pr"
tmpdir=${TMPDIR:-/tmp}
tmpdir=${tmpdir%/}
log=${OVERSEER_LOCAL_CI_LOG:-$tmpdir/overseer-local-ci-$pr.log}

git -C "$root" fetch -q origin "pull/$pr/head"
[ "$(git -C "$root" rev-parse FETCH_HEAD)" = "$sha" ] ||
    die "origin's pull/$pr/head is not $sha; the PR moved, run this again"
tmp=$(mktemp -d "$tmpdir/overseer-local-ci.XXXXXX")
dir="$tmp/checkout"
cleanup() {
    git -C "$root" worktree remove --force "$dir" 2>/dev/null || true
    rm -rf "$tmp"
}
trap cleanup EXIT
trap 'exit 130' INT TERM
git -C "$root" worktree add -q --detach "$dir" "$sha"

echo "checking #$pr at $(git -C "$dir" log -1 --format='%h %s')"
: >"$log"
result=success
failed=
for step in "fmt --check" \
    "clippy --workspace -- -D warnings" \
    "test --workspace"; do
    echo "== cargo $step" >>"$log"
    # shellcheck disable=SC2086 # split the step into its arguments
    if ! (cd "$dir" && CARGO_TARGET_DIR=$target "$cargo" $step) >>"$log" 2>&1; then
        result=failure
        failed="cargo $step"
        break
    fi
done

if [ $result = success ]; then
    desc="fmt, clippy and tests passed on this Mac"
else
    desc="failed: $failed"
fi
if [ $post = 1 ]; then
    "$gh" api -X POST "repos/$repo/statuses/$sha" -f state=$result \
        -f context=local-ci -f description="$desc" >/dev/null
fi
echo "#$pr $sha: $result ($desc)"
echo "log: $log"
[ $result = success ]
