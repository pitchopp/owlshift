#!/bin/sh
# Commits a release's Homebrew formula as Formula/owlshift.rb on main
# (OWL-549), once formula-verify.sh has verified the release and rendered it.
# `.github/workflows/formula.yml` runs it with REMOTE an SSH URL whose
# deploy key may push past main's ruleset (OWL-21); the key and the trust in
# GitHub's host keys are the workflow's, this script only runs git.
#
# One commit on top of main's head as fetched, built with git's plumbing so
# that no other file changes, pushed with no force: a push that is not a
# fast-forward is refused. It writes nothing when main's formula is already
# this one, or is of a newer version, so an older release published late or
# a run re-run later never takes the tap back. The commit's author, its
# committer and its sign-off are the Actions bot, as CONTRIBUTING.md's
# sign-off rule asks of every commit. When main moved between the fetch and
# the push, git refuses the push; the script fetches main again, decides
# again and tries once more. Any other refusal fails at once.
#
#   sh scripts/release/formula-commit.sh VERSION FORMULA REMOTE

set -eu

if [ "$#" -ne 3 ]; then
    echo "usage: formula-commit.sh VERSION FORMULA REMOTE" >&2
    exit 2
fi
version=$1
formula=$2
remote=$3
path=Formula/owlshift.rb
bot='github-actions[bot]'
bot_email='41898282+github-actions[bot]@users.noreply.github.com'

# git's own words are matched below; nothing of the caller's repository or
# terminal reaches it.
LC_ALL=C
GIT_TERMINAL_PROMPT=0
export LC_ALL GIT_TERMINAL_PROMPT
unset GIT_DIR GIT_WORK_TREE GIT_INDEX_FILE GIT_OBJECT_DIRECTORY

fail() {
    printf 'formula-commit: error: %s\n' "$*" >&2
    exit 1
}

# A line GitHub Actions shows on the run's summary, plain text elsewhere.
notice() {
    printf '::notice::%s\n' "$*"
}

# Whether version $1 is older than version $2, both <major>.<minor>.<patch>.
older() {
    awk -v a="$1" -v b="$2" 'BEGIN {
        split(a, x, "."); split(b, y, ".")
        for (i = 1; i <= 3; i++) {
            if (x[i] + 0 < y[i] + 0) exit 0
            if (x[i] + 0 > y[i] + 0) exit 1
        }
        exit 1
    }'
}

work=$(mktemp -d "${TMPDIR:-/tmp}/owlshift-formula.XXXXXX")
trap 'rm -rf "$work"' EXIT
repo=$work/repo
tab=$(printf '\t')
git init -q --bare "$repo"
g() {
    git -C "$repo" -c commit.gpgsign=false "$@"
}

printf 'Update the Homebrew formula to %s\n\nRendered by .github/workflows/formula.yml from the signed SHA256SUMS of\nrelease v%s.\n\nSigned-off-by: %s <%s>\n' \
    "$version" "$version" "$bot" "$bot_email" > "$work/message"

# Returns 0 once main holds this formula or a newer one, 3 when the push was
# refused as not a fast-forward: main moved since it was fetched.
attempt() {
    g fetch -q --depth 1 "$remote" "+refs/heads/main:refs/remotes/origin/main" \
        > "$work/output" 2>&1 || fail "could not fetch main: $(cat "$work/output")"
    head=$(g rev-parse --verify 'refs/remotes/origin/main^{commit}')
    if [ -n "$(g ls-tree --name-only "$head" -- "$path")" ]; then
        g cat-file blob "$head:$path" > "$work/main.rb"
        if cmp -s "$formula" "$work/main.rb"; then
            notice "main's formula is already the one of $version"
            return 0
        fi
        current=$(awk -F '"' '/^  version "/ { print $2; exit }' "$work/main.rb")
        if [ -n "$current" ] && older "$version" "$current"; then
            notice "main's formula is of $current, newer than $version: left as it is"
            return 0
        fi
    fi
    blob=$(g hash-object -w --no-filters "$formula")
    index=$work/index
    rm -f "$index"
    GIT_INDEX_FILE=$index g read-tree "$head"
    GIT_INDEX_FILE=$index g update-index --add --cacheinfo "100644,$blob,$path"
    tree=$(GIT_INDEX_FILE=$index g write-tree)
    rm -f "$index"
    commit=$(GIT_AUTHOR_NAME=$bot GIT_AUTHOR_EMAIL=$bot_email \
        GIT_COMMITTER_NAME=$bot GIT_COMMITTER_EMAIL=$bot_email \
        g commit-tree "$tree" -p "$head" -F "$work/message")
    if g push --porcelain "$remote" "$commit:refs/heads/main" > "$work/output" 2>&1; then
        echo "committed $path for $version on main: $commit"
        return 0
    fi
    # --porcelain: one line per ref, `!<TAB>from:to<TAB>[rejected] (reason)`
    # when git refused it as not a fast-forward, `[remote rejected]` when the
    # remote refused it (a rule, a hook).
    if grep -q "^!$tab.*$tab\[rejected\] " "$work/output"; then
        return 3
    fi
    fail "main refused the commit: $(cat "$work/output")"
}

status=0
attempt || status=$?
if [ "$status" -eq 3 ]; then
    echo "main moved while committing: fetching it again"
    status=0
    attempt || status=$?
fi
if [ "$status" -ne 0 ]; then
    fail "main moved twice while committing: $(cat "$work/output")"
fi
