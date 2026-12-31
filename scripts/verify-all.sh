#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT_DIR"

suites=(
  "verify-session-protocol|./scripts/verify-session-protocol.sh"
  "verify-pty-leader|./scripts/verify-pty-leader.sh"
  "verify-prompt-lsp|./scripts/verify-prompt-lsp.sh"
  "verify-buffer-and-parsers|./scripts/verify-buffer-and-parsers.sh"
)

results=()
overall_rc=0

for entry in "${suites[@]}"; do
  name="${entry%%|*}"
  cmd="${entry#*|}"
  echo "============================================================"
  echo "==> Running ${name}: ${cmd}"
  echo "============================================================"
  set +e
  "$cmd"
  rc=$?
  set -e
  if [[ "$rc" -eq 0 ]]; then
    results+=("${name}: PASS")
  else
    results+=("${name}: FAIL (exit ${rc})")
    overall_rc=1
  fi
  echo
done

echo "============================================================"
echo "==> Summary"
echo "============================================================"
for line in "${results[@]}"; do
  echo "  - ${line}"
done

exit "$overall_rc"
