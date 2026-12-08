#!/usr/bin/env bash
# scripts/check.sh in the flake's dev shell, for this fork's machines. Some
# hosts (T3 Code's FHS sandbox) export NIX_LDFLAGS and friends that point the
# linker at the system's /usr/lib, whose glibc is older than the dev shell's,
# so linking the tests fails. This clears them first. Arguments go to check.sh.
# It also runs the fork's script tests (scripts/test-sync-report.sh).
# Judge the result by the exit code: rustfmt reports with "Diff in", not "error".
set -euo pipefail
cd "$(dirname "$0")/.."

scripts/test-sync-report.sh

unset NIX_LDFLAGS NIX_CFLAGS_LINK NIX_CFLAGS_COMPILE PKG_CONFIG_PATH
exec nix develop -c scripts/check.sh "$@"
