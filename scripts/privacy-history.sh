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
#   paths.txt          every path a commit adds or changes, each `/` written as a
#                      space, so that a directory name is not read as an absolute
#                      path (the scanner joins words across any separator)
#   added.txt          every line a commit adds, without the file headers
#   blob-<id>.bin      every file a commit adds or changes that is not plain UTF-8
#                      text, or is a PDF, whole: the scanner decides what it is
#                      (`git log --find-object=<id>` names its commit)
#
# Attributes are ignored: one can hide a file from diffs, or show a binary as text.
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

# `remerge` shows nothing of a merge of three or more.
if [ -n "$(git rev-list --min-parents=3 "$range")" ]; then
  echo "$0: a merge with more than two parents is in the range, and cannot be read" >&2
  exit 1
fi

no_attributes=$(git hash-object -t tree /dev/null)
history() {
  git -c core.quotePath=false --attr-source="$no_attributes" log --no-color --no-ext-diff --no-textconv \
    --diff-merges=remerge --diff-filter=d "$@" "$range"
}

# A NUL would make the scanner read a text file as a binary one.
text() {
  LC_ALL=C tr '\0' '\n'
}

git log --format=%B "$range" | text > "$out/commits.txt"
git log --format='%an%n%ae%n%cn%n%ce' "$range" | text | LC_ALL=C sort -u > "$out/people.txt"
history --format= --name-only | text | LC_ALL=C tr / ' ' | LC_ALL=C sort -u > "$out/paths.txt"
# Only lines inside a hunk: a `+++ b/...` file header is not something the commit added.
history --format= --patch | text | LC_ALL=C awk '/^diff /{h=0} /^@@ /{h=1} h && /^\+/{print substr($0, 2)}' > "$out/added.txt"

# What the patch above does not show whole: git leaves a binary out, and may take a
# compressed file for text. A PDF or a bzip2 file can be all ASCII.
plain_text() { # <file>
  case $(LC_ALL=C head -c 5 "$1" | LC_ALL=C tr '\0' '?') in %PDF- | BZh*) return 1 ;; esac
  [ "$(LC_ALL=C tr -d '\0' < "$1" | wc -c)" -eq "$(wc -c < "$1")" ] || return 1
  iconv -f UTF-8 -t UTF-8 "$1" > /dev/null 2>&1
}

# By id, so that no path has to be read back. Mode 160000 is a submodule's commit.
history --format= --raw --no-abbrev --no-renames |
  awk '/^:/ && $2 != "160000" { print $4 }' | sort -u |
  while read -r blob; do
    file="$out/blob-$blob.bin"
    git cat-file blob "$blob" > "$file"
    if plain_text "$file"; then rm "$file"; fi
  done
