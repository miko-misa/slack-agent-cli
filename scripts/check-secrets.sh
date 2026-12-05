#!/bin/sh
# Fail if something that looks like a Slack credential is in the working tree,
# the index, or the history (contents, file names, messages, author fields).
# Prints locations only, and masks them in case a name contains a credential.
# Exit status: 0 clean, 1 found, 2 the check itself could not run.
set -u
export LC_ALL=C

pattern='(xox[a-z]-|xapp-)[0-9A-Za-z%-]{10,}|hooks\.slack\.com/(services|workflows|triggers)/[0-9A-Za-z]'
# Masks from the start of a match to the end of the line.
mask='s#(xox[a-z]-|xapp-|hooks\.slack\.com/).*#[masked]#'
found=0

fail() {
    echo "check-secrets: $1" >&2
    exit 2
}

report() { # $1: where, $2: newline-separated locations
    [ -n "$2" ] || return 0
    found=1
    printf '%s\n' "$2" | sort -u | sed -E -e "$mask" -e "s#^#possible Slack credential in $1: #" >&2
}

root=$(git rev-parse --show-toplevel 2>/dev/null) || fail "not inside a Git working tree"
cd "$root" 2>/dev/null || fail "cannot enter the repository root"
shallow=$(git rev-parse --is-shallow-repository 2>/dev/null) || fail "cannot inspect the repository"
[ "$shallow" = false ] || fail "full history is required"

# Do not let the user's Git configuration hide the first commit or alter diffs.
history() {
    git -c log.showRoot=true log --all -m --no-ext-diff --no-textconv "$@" 2>/dev/null
}

# grep exits 1 when nothing matches; anything above that is a real failure.
out=$(git grep --untracked -a -l -E -e "$pattern" 2>/dev/null) || [ $? -eq 1 ] || fail "cannot search the working tree"
report "file" "$out"
out=$(git grep --cached -a -l -E -e "$pattern" 2>/dev/null) || [ $? -eq 1 ] || fail "cannot search the index"
report "staged file" "$out"

names=$(git ls-files --cached --others --exclude-standard 2>/dev/null) || fail "cannot list files"
old_names=$(history --name-only --format=) || fail "cannot list files in history"
out=$(printf '%s\n%s\n' "$names" "$old_names" | grep -E -e "$pattern") || [ $? -eq 1 ] || fail "cannot search file names"
report "file name" "$out"

out=$(history --text --format=%H -G"$pattern") || fail "cannot search history"
report "commit" "$out"
for field in grep author committer; do
    out=$(history --no-patch --format=%H -E --"$field"="$pattern") || fail "cannot search commit metadata"
    report "commit metadata" "$out"
done

[ "$found" -eq 0 ] || exit 1
echo "check-secrets: no Slack credentials found"
