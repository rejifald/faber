#!/usr/bin/env bash
# What the commits between two revisions publish, as files for the privacy scanner
# (examples/privacy_scan.rs). The tree gate reads only the last state, but a pushed
# branch publishes every commit on it, and keeps what a later one takes out.
#
# Usage: scripts/privacy-history.sh <base> <head> <directory>
#
# Writes into <directory>:
#   commits.txt        every commit message
#   people.txt         every author's and committer's name and address
#   paths.txt          every path a commit adds or changes
#   added.txt          every line a commit adds
#   binary-<n>-<commit>.bin   every file a commit adds or changes that git shows
#                      as binary, whole
#
# Added lines only: what a commit takes out was published before it. A merge
# counts for what it adds to its parents (`remerge`), so merging the base branch in
# does not scan the base branch again. The same two revisions give the same files,
# so a finding in CI's log is that line of the file written here.
set -euo pipefail

if [ $# -ne 3 ]; then
  echo "usage: $0 <base> <head> <directory>" >&2
  exit 2
fi
range="$1..$2"
out=$3
mkdir -p "$out"

history() {
  git -c core.quotePath=false log --no-ext-diff --no-textconv \
    --diff-merges=remerge --diff-filter=d "$@" "$range"
}

# A NUL would make the scanner read a text file as a binary one.
text() {
  LC_ALL=C tr '\0' '\n'
}

git log --format=%B "$range" | text > "$out/commits.txt"
git log --format='%an%n%ae%n%cn%n%ce' "$range" | text | LC_ALL=C sort -u > "$out/people.txt"
history --format= --name-only | text | LC_ALL=C sort -u > "$out/paths.txt"
history --format= --patch | text | LC_ALL=C sed -n 's/^+//p' > "$out/added.txt"

# `--numstat` counts no lines in a binary file, or in one .gitattributes hides from
# diffs: the patch above has neither.
n=0
commit=
history --format='commit %H' --numstat --no-renames |
  while IFS=$'\t' read -r added _ path; do
    case $added in
      "commit "*) commit=${added#commit } ;;
      -)
        n=$((n + 1))
        git cat-file blob "$commit:$path" > "$out/binary-$n-${commit:0:12}.bin"
        ;;
    esac
  done
