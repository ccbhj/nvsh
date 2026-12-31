#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
BLOCKS_SCRIPT="$ROOT_DIR/scripts/verify-buffer-blocks.sh"

RUN_BLOCKS=1
RUN_PROPTEST=1
PROPTEST_ARGS=()

while [[ $# -gt 0 ]]; do
  case "$1" in
    --blocks-only)
      RUN_BLOCKS=1
      RUN_PROPTEST=0
      shift
      ;;
    --proptest-only)
      RUN_BLOCKS=0
      RUN_PROPTEST=1
      shift
      ;;
    --help|-h)
      cat <<'EOF'
Usage: verify-buffer-and-parsers.sh [--blocks-only | --proptest-only] [-- <cargo-test-args>...]

Runs:
  1. scripts/verify-buffer-blocks.sh (TLA+/TLC BufferBlocks model check, when present)
  2. cargo test --test property_invariants (proptest generated-input invariants on real Rust code)

Environment:
  PROPTEST_CASES=<N>   Override generated case count per property (default: 256 / 64 for async complete_prompt)
EOF
      exit 0
      ;;
    --)
      PROPTEST_ARGS+=("$@")
      break
      ;;
    *)
      PROPTEST_ARGS+=("$1")
      shift
      ;;
  esac
done

FAILED=0

if [[ "$RUN_BLOCKS" -eq 1 ]]; then
  echo "=== Buffer Blocks TLA+ Verification ==="
  if [[ -x "$BLOCKS_SCRIPT" ]]; then
    if "$BLOCKS_SCRIPT"; then
      echo "RESULT [buffer-blocks]: PASS"
    else
      rc=$?
      echo "RESULT [buffer-blocks]: FAIL (exit $rc)"
      FAILED=1
    fi
  elif [[ -f "$BLOCKS_SCRIPT" ]]; then
    if bash "$BLOCKS_SCRIPT"; then
      echo "RESULT [buffer-blocks]: PASS"
    else
      rc=$?
      echo "RESULT [buffer-blocks]: FAIL (exit $rc)"
      FAILED=1
    fi
  else
    if [[ "$RUN_PROPTEST" -eq 0 ]]; then
      echo "ERROR: $BLOCKS_SCRIPT not found (--blocks-only requested)." >&2
      exit 2
    fi
    echo "SKIP [buffer-blocks]: $BLOCKS_SCRIPT not present."
  fi
  echo ""
fi

if [[ "$RUN_PROPTEST" -eq 1 ]]; then
  echo "=== Rust Parsers, Compositor, Renderer, History, and Prompt LSP Property Verification ==="
  rc=0
  (
    cd "$ROOT_DIR"
    if [[ ${#PROPTEST_ARGS[@]} -gt 0 ]]; then
      cargo test --test property_invariants "${PROPTEST_ARGS[@]}"
    else
      cargo test --test property_invariants
    fi
  ) || rc=$?
  if [[ "$rc" -eq 0 ]]; then
    echo "RESULT [property-invariants]: PASS"
  else
    echo "RESULT [property-invariants]: FAIL (exit $rc)"
    FAILED=1
  fi
  echo ""
fi

if [[ "$FAILED" -ne 0 ]]; then
  echo "SUMMARY: One or more checks FAILED."
  exit 1
fi
echo "SUMMARY: All executed checks PASSED."
