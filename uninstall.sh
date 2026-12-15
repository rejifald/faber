#!/usr/bin/env bash
#
# Remove faber from this Mac. The user-facing entry point for
# deploy/uninstall.sh, which wraps `sudo faber uninstall`: it shows its plan and
# asks before changing anything, and keeps your runner image. Every argument is
# passed through.
#
# Run it from Terminal.app: macOS refuses to delete faber's accounts from a
# terminal inside another app.
#
#   ./uninstall.sh             plan, confirm, then remove everything
#   ./uninstall.sh --dry-run   print the plan, change nothing
#
# Without a checkout, `sudo faber uninstall` does the same.
set -euo pipefail
exec "$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/deploy/uninstall.sh" "$@"
