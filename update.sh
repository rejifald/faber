#!/usr/bin/env bash
#
# Update a set-up Mac to a build of this checkout's origin/main, from source.
# The user-facing entry point for deploy/update-from-source.sh: every argument
# is passed through, and that script's header says what each one does.
#
# A Mac that follows releases updates itself instead (guide/operating.md,
# "Updating"). Run this from Terminal.app as yourself, never as root: it asks
# for your sudo password once, after its checks pass.
#
#   ./update.sh            build, check, drain, install, verify
#   ./update.sh --check    build and check only, stopping before sudo
set -euo pipefail
exec "$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/deploy/update-from-source.sh" "$@"
