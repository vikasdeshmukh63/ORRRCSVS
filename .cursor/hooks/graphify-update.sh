#!/usr/bin/env bash
# After an agent turn, refresh graphify-out for code changes (AST only, no LLM).
# Docs/images still need a manual `/graphify --update` (or full rebuild).
set -euo pipefail

# Consume hook stdin (JSON) so the pipe does not block.
cat >/dev/null || true

# Resolve repo root from this script: .cursor/hooks -> repo
ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
cd "$ROOT" || exit 0

[[ -f graphify-out/graph.json ]] || exit 0
[[ "${GRAPHIFY_SKIP_HOOK:-0}" = "1" ]] && exit 0

# Avoid overlapping rebuilds if several agent stops fire close together.
LOCK="$ROOT/graphify-out/.graphify_update.lock"
mkdir -p "$ROOT/graphify-out"
if command -v mkdir >/dev/null 2>&1; then
  if ! mkdir "$LOCK" 2>/dev/null; then
    exit 0
  fi
fi

(
  trap 'rmdir "$LOCK" 2>/dev/null || true' EXIT
  export PYTHONHASHSEED=0
  mkdir -p "$ROOT/graphify-out"
  LOG="$ROOT/graphify-out/hook-update.log"
  {
    echo "==== $(date -Iseconds 2>/dev/null || date) graphify update ===="
    if [[ -f "$ROOT/graphify-out/.graphify_python" ]]; then
      PY="$(tr -d '\r' < "$ROOT/graphify-out/.graphify_python")"
    else
      PY="$(command -v python || true)"
    fi
    [[ -n "$PY" ]] || exit 0
    GDIR="$(dirname "$PY")"
    if [[ -x "$GDIR/graphify.exe" ]]; then
      "$GDIR/graphify.exe" update .
    elif [[ -x "$GDIR/graphify" ]]; then
      "$GDIR/graphify" update .
    else
      "$PY" -m graphify update .
    fi
  } >>"$LOG" 2>&1
) &

exit 0