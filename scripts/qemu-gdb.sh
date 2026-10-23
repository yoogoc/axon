#!/bin/sh
set -eu
cd "$(dirname "$0")/.."
# Prefer rustup's proxy over shell-specific cargo wrappers (mise, etc.).
export PATH="$HOME/.cargo/bin:/opt/homebrew/bin:$PATH"
exec cargo +nightly-2026-10-01 xtask run --gdb
