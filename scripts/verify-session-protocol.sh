#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
SPEC="$ROOT_DIR/specs/SessionProtocol.tla"
CFG="$ROOT_DIR/specs/SessionProtocol.cfg"
LIVENESS_CFG="$ROOT_DIR/specs/SessionProtocolLiveness.cfg"
JAR_DIR="$ROOT_DIR/.cache"
JAR="$JAR_DIR/tla2tools-1.8.0.jar"
JAR_URL="https://github.com/tlaplus/tlaplus/releases/download/v1.8.0/tla2tools.jar"
JAR_SHA256="660e7b331afbf57249801377f8352d12d953c838bf94e1dedd6b4c42bc6766c8"

if ! command -v java >/dev/null 2>&1; then
  echo "ERROR: java is required to run TLC (install OpenJDK 17+)." >&2
  exit 2
fi

if [[ ! -f "$JAR" ]]; then
  mkdir -p "$JAR_DIR"
  echo "Downloading pinned tla2tools.jar v1.8.0..." >&2
  curl -fsSL -o "$JAR" "$JAR_URL"
fi

ACTUAL_SHA="$(shasum -a 256 "$JAR" | awk '{print $1}')"
if [[ "$ACTUAL_SHA" != "$JAR_SHA256" ]]; then
  echo "ERROR: SHA256 mismatch for $JAR (expected $JAR_SHA256, got $ACTUAL_SHA)" >&2
  exit 2
fi

run_single_invariant() {
  local inv="$1"
  local tmp_dir
  tmp_dir="$(mktemp -d /tmp/nvsh-tlc.XXXXXX)"
  local tmp_spec="$tmp_dir/SessionProtocol.tla"
  local tmp_cfg="$tmp_dir/check.cfg"
  cp "$SPEC" "$tmp_spec"
  cat >"$tmp_cfg" <<EOF
SPECIFICATION Spec
CONSTANTS
    Sessions = {1, 2}
    MaxCmdId = 2
    MaxQueueLen = 2
INVARIANTS
    TypeOK
    $inv
EOF

  echo "=== Invariant: $inv ==="
  local rc=0
  (
    cd "$tmp_dir"
    java -XX:+UseParallelGC -cp "$JAR" tlc2.TLC \
      -workers auto -cleanup -deadlock -noGenerateSpecTE \
      -metadir "$tmp_dir/meta" \
      -config "$tmp_cfg" "$tmp_spec"
  ) || rc=$?

  rm -rf "$tmp_dir"
  if [[ "$rc" -eq 0 ]]; then
    echo "RESULT [$inv]: PASS"
    return 0
  else
    echo "RESULT [$inv]: FAIL (exit $rc)"
    return 1
  fi
}

run_liveness() {
  local prop="${1:-}"
  local tmp_dir
  tmp_dir="$(mktemp -d /tmp/nvsh-tlc-live.XXXXXX)"
  local tmp_spec="$tmp_dir/SessionProtocol.tla"
  local tmp_cfg="$tmp_dir/liveness.cfg"
  cp "$SPEC" "$tmp_spec"
  if [[ -n "$prop" ]]; then
    cat >"$tmp_cfg" <<EOF
SPECIFICATION LivenessSpec
CONSTANTS
    Sessions = {1, 2}
    MaxCmdId = 1
    MaxQueueLen = 2
PROPERTIES
    $prop
EOF
    echo "=== Liveness Property: $prop ==="
  else
    cp "$LIVENESS_CFG" "$tmp_cfg"
    echo "=== Liveness Properties (SessionProtocolLiveness.cfg) ==="
  fi

  local rc=0
  (
    cd "$tmp_dir"
    java -XX:+UseParallelGC -cp "$JAR" tlc2.TLC \
      -workers auto -cleanup -deadlock -noGenerateSpecTE -lncheck final \
      -metadir "$tmp_dir/meta" \
      -config "$tmp_cfg" "$tmp_spec"
  ) || rc=$?

  rm -rf "$tmp_dir"
  local label="${prop:-Liveness}"
  if [[ "$rc" -eq 0 ]]; then
    echo "RESULT [$label]: PASS"
    return 0
  else
    echo "RESULT [$label]: FAIL (exit $rc)"
    return 1
  fi
}

if [[ "${1:-}" == "--invariant" && -n "${2:-}" ]]; then
  run_single_invariant "$2"
  exit $?
fi

if [[ "${1:-}" == "--liveness" ]]; then
  run_liveness "${2:-}"
  exit $?
fi

if [[ "${1:-}" == "--combined" ]]; then
  tmp_dir="$(mktemp -d /tmp/nvsh-tlc.XXXXXX)"
  cp "$SPEC" "$tmp_dir/SessionProtocol.tla"
  rc=0
  (
    cd "$tmp_dir"
    java -XX:+UseParallelGC -cp "$JAR" tlc2.TLC \
      -workers auto -cleanup -deadlock -noGenerateSpecTE \
      -metadir "$tmp_dir/meta" \
      -config "$CFG" "$tmp_dir/SessionProtocol.tla"
  ) || rc=$?
  rm -rf "$tmp_dir"
  exit "$rc"
fi

INVARIANTS=(
  "PassthroughTargetsLiveRunningSession"
  "EscapeStateCleanInNvimMode"
  "PassthroughMatchesActiveFocus"
  "ActiveSessionExists"
)

FAILED=0
for inv in "${INVARIANTS[@]}"; do
  if ! run_single_invariant "$inv"; then
    FAILED=1
  fi
  echo ""
done

if ! run_liveness; then
  FAILED=1
fi
echo ""

if [[ "$FAILED" -ne 0 ]]; then
  echo "SUMMARY: One or more safety/liveness checks FAILED."
  exit 1
fi
echo "SUMMARY: All safety invariants and liveness properties PASSED."
