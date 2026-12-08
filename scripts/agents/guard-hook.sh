#!/bin/sh
# Claude Code's PreToolUse hook for this repository (.claude/settings.json).
# Runs the guard (xtask/src/agents/guard.rs) and fails closed: if the guard
# cannot run, the tool call is blocked (exit 2), so a broken build never
# switches the guard off.
#
# It prefers the copy setup.ps1 and run.ps1 build into agent-runs/bin, so a
# branch that breaks xtask cannot lock a session out (.claude/settings.json
# calls that copy directly when it is there, and blocks when neither it nor
# this script is in the checkout). Only in a person's session, when Rust is
# not installed at all, does it let the call through, with a warning:
# CLAUDE.md's first step is then installing it. A loop agent
# (VICTORY_AGENT=1) is always blocked then.

root="${CLAUDE_PROJECT_DIR:-$(git rev-parse --show-toplevel 2>/dev/null)}"
cd "$root" 2>/dev/null || { echo "guard: repository root not found; blocked to be safe" >&2; exit 2; }
input=$(cat)
bin="agent-runs/bin/xtask-guard.exe"
# The hook's environment may not have Rust's folder on PATH.
PATH="$HOME/.cargo/bin:$PATH"

if [ -x "$bin" ]; then
    printf '%s' "$input" | "$bin" agents guard
    status=$?
elif command -v cargo >/dev/null 2>&1; then
    printf '%s' "$input" | cargo -q xtask agents guard
    status=$?
else
    # A loop agent never runs unguarded.
    if [ "$VICTORY_AGENT" = "1" ]; then
        echo "guard: no guard binary and no Rust; blocked to be safe (run scripts/agents/setup.ps1)" >&2
        exit 2
    fi
    echo "guard: Rust is not installed, so the guard cannot run; install it first (see CLAUDE.md)" >&2
    exit 0
fi

[ "$status" -eq 0 ] && exit 0
[ "$status" -eq 2 ] || echo "guard: could not run (exit $status); blocked to be safe. Run scripts/agents/setup.ps1 to rebuild it" >&2
exit 2
