#!/usr/bin/env bash
# A throwaway repository in, what its commits publish out.
set -euo pipefail
script=$(cd "$(dirname "$0")" && pwd)/privacy-history.sh

# Run from a git hook, git's own variables would aim every command below at the
# repository the hook runs for.
while IFS= read -r var; do unset "$var"; done < <(git rev-parse --local-env-vars)
export GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_NOSYSTEM=1
export GIT_AUTHOR_NAME="Ada Author" GIT_AUTHOR_EMAIL=ada@example.com
export GIT_COMMITTER_NAME="Cy Committer" GIT_COMMITTER_EMAIL=cy@example.com

dir=$(mktemp -d)
trap 'rm -rf "$dir"' EXIT
cd "$dir"
git init -q -b main repo
cd repo
[ "$(git rev-parse --absolute-git-dir)" = "$(pwd -P)/.git" ] || { echo "not the fixture"; exit 1; }

commit() { git add -A && git commit -q -m "$1"; }

printf 'old line\n' > kept.txt
printf 'gone line\n' > gone.txt
commit "base commit"
base=$(git rev-parse HEAD)

git switch -q -c topic
printf 'passing line\n' > passing-name.txt
printf 'bin\0passing\n' > picture.bin
printf 'hidden line\n' > hidden.dat
printf 'hidden.dat -diff\n' > .gitattributes
printf 'null file\n' > 'a name with spaces.txt'
printf 'odd\0name\n' > $'tab\tand "quote".bin'
mkdir -p src/home && printf 'panel line\n' > src/home/panel.txt
printf '%%PDF-1.4\nascii only\n' > paper.pdf
printf '\377\376w\0i\0d\0e\0\n\0' > wide.txt
printf 'wide.txt diff\n' >> .gitattributes
rm gone.txt
commit "first commit"
rm passing-name.txt picture.bin paper.pdf wide.txt
git mv kept.txt renamed.txt
commit "second commit"

git switch -q main
printf 'main line\n' > main.txt
commit "main commit"
main=$(git rev-parse HEAD)
git switch -q topic
git merge -q --no-edit -m "merge commit" main

git config color.ui always
"$script" "$main" topic "$dir/out"
"$script" "$base" topic "$dir/out-all"
cd "$dir/out"

fail() { echo "$1"; exit 1; }
has() { grep -qF -- "$2" "$1" || fail "$1: '$2' is missing"; }
lacks() { ! grep -qF -- "$2" "$1" || fail "$1: '$2' is there"; }

# What a commit added stays, though a later one took it out.
has added.txt "passing line"
has paths.txt "passing-name.txt"
has paths.txt "a name with spaces.txt"
has paths.txt "renamed.txt"

# A directory named like a home is a relative path, not one in someone's home.
has added.txt "panel line"
has paths.txt "src home panel.txt"
lacks added.txt "/home/"
lacks paths.txt "/home/"
for message in "first commit" "second commit" "merge commit"; do has commits.txt "$message"; done
for who in "Ada Author" ada@example.com "Cy Committer" cy@example.com; do has people.txt "$who"; done

# What was there before, what a commit takes out, and what the merge brings in
# from the base branch are not this branch's.
for file in added.txt paths.txt; do
  lacks "$file" "gone"
  lacks "$file" "main"
done
lacks added.txt "old line"
lacks commits.txt "base commit"

# An attribute hides nothing. What is not plain text comes whole, whatever its name
# is, and so does a PDF, though this one is.
has added.txt "hidden line"
[ "$(find . -name 'blob-*.bin' | wc -l)" -eq 4 ] || fail "expected four whole files"
for blob in "$(printf 'bin\0passing\n' | git hash-object --stdin)" \
  "$(printf 'odd\0name\n' | git hash-object --stdin)" \
  "$(printf '%%PDF-1.4\nascii only\n' | git hash-object --stdin)" \
  "$(printf '\377\376w\0i\0d\0e\0\n\0' | git hash-object --stdin)"; do
  [ "$(git hash-object "blob-$blob.bin")" = "$blob" ] || fail "blob-$blob.bin is missing"
done

# From the older base, the base branch's own commit counts once.
has "$dir/out-all/added.txt" "main line"
[ "$(grep -cF "main line" "$dir/out-all/added.txt")" -eq 1 ] || fail "the merge repeats main's lines"

# A merge of three cannot be read, so it is refused.
cd "$dir/repo"
for side in a b; do
  git switch -q -c "side-$side" main
  printf '%s\n' "$side" > "side-$side.txt"
  commit "side $side"
done
git switch -q topic
git merge -q --no-edit -m "three at once" side-a side-b
! "$script" "$main" topic "$dir/out-three" 2> /dev/null || fail "a merge of three passed"

echo "privacy-history: all cases pass"
