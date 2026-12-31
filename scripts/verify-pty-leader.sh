#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
SPEC="$ROOT_DIR/specs/PtyLeaderProtocol.tla"
CFG="$ROOT_DIR/specs/PtyLeaderProtocol.cfg"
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
  tmp_dir="$(mktemp -d /tmp/nvsh-pty-tlc.XXXXXX)"
  local tmp_spec="$tmp_dir/PtyLeaderProtocol.tla"
  local tmp_cfg="$tmp_dir/check.cfg"
  cp "$SPEC" "$tmp_spec"
  cat >"$tmp_cfg" <<EOF
SPECIFICATION Spec
CONSTANTS
    MaxChildren = 3
    MaxTableCap = 2
    PgModes = {"NewFg", "NewBg", "JoinFg", "InheritFg"}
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

if [[ "${1:-}" == "--invariant" && -n "${2:-}" ]]; then
  run_single_invariant "$2"
  exit $?
fi

if [[ "${1:-}" == "--combined" ]]; then
  tmp_dir="$(mktemp -d /tmp/nvsh-pty-tlc.XXXXXX)"
  cp "$SPEC" "$tmp_dir/PtyLeaderProtocol.tla"
  rc=0
  (
    cd "$tmp_dir"
    java -XX:+UseParallelGC -cp "$JAR" tlc2.TLC \
      -workers auto -cleanup -deadlock -noGenerateSpecTE \
      -metadir "$tmp_dir/meta" \
      -config "$CFG" "$tmp_dir/PtyLeaderProtocol.tla"
  ) || rc=$?
  rm -rf "$tmp_dir"
  exit "$rc"
fi

INVARIANTS=(
  "ForegroundPgidAlwaysLive"
  "EverySpawnedChildTrackedUntilReaped"
  "NoDoneFdLeakAfterTeardown"
  "ReapedChildDeliversStatus"
  "NoLeaderDoneFdLeak"
  "ExecFailureNeverTrackedOrZombie"
  "NoSpuriousKillAfterNormalExit"
)

FAILED=0
for inv in "${INVARIANTS[@]}"; do
  if ! run_single_invariant "$inv"; then
    FAILED=1
  fi
  echo ""
done

if [[ "$FAILED" -ne 0 ]]; then
  echo "SUMMARY: One or more invariants FAILED."
  exit 1
fi
echo "SUMMARY: All invariants PASSED."
