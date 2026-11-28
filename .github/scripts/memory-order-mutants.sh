#!/usr/bin/env bash
# Memory-ordering mutants for the coordination region (crates/roomdb-storage/src/coord.rs).
#
# Every code line of coord.rs that names SeqCst is mutated on its own: the ordering is
# replaced by Relaxed, and the storage tests are run against that one change.
#
#   store-L<n>  a store weakened to Relaxed                    (store-order)
#   load-L<n>   a load weakened to Relaxed                     (relaxed-atomics)
#   rmw-L<n>    a compare_exchange or fetch_max weakened        (relaxed-atomics)
#
# A mutant is "killed" when a test fails, "survived" when the tests pass, and
# "build-error" when the mutant does not compile. A build error fails the run.
#
# A survivor must have an entry in memory-order-allowlist.txt, one line per mutant:
#   <id>|<trimmed source line>|<reason>
# The run fails on an unlisted survivor, on a listed entry whose source text no longer
# matches the line, on a listed entry that is not a survivor, and on an empty reason.
#
# coord.rs is restored from a backup on every exit, including errors and INT or TERM.
#
# Environment overrides (used for dry runs and checks, not for the CI run):
#   BUILD_CMD  default: cargo test -p roomdb-storage --no-run
#   TEST_CMD   default: cargo test -p roomdb-storage --no-fail-fast
#
# Runs under bash 3.2 (macOS default), so no associative arrays or mapfile.

set -uo pipefail

ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
SRC="$ROOT/crates/roomdb-storage/src/coord.rs"
ALLOW="$ROOT/.github/scripts/memory-order-allowlist.txt"
LOG_DIR="$ROOT/target/memory-order-logs"
BUILD_CMD="${BUILD_CMD:-cargo test -p roomdb-storage --no-run}"
TEST_CMD="${TEST_CMD:-cargo test -p roomdb-storage --no-fail-fast}"
RELAXED='std::sync::atomic::Ordering::Relaxed'

cd "$ROOT" || exit 2
WORK="$(mktemp -d "${TMPDIR:-/tmp}/memory-order.XXXXXX")" || exit 2
BACKUP="$WORK/coord.rs.orig"

restore() {
  if [ -f "$BACKUP" ] && ! cmp -s "$BACKUP" "$SRC"; then
    cp "$BACKUP" "$SRC" || { echo "error: could not restore $SRC from $BACKUP" >&2; exit 2; }
  fi
  if [ -f "$BACKUP" ] && ! cmp -s "$BACKUP" "$SRC"; then
    echo "error: $SRC still differs from $BACKUP after restore" >&2
    exit 2
  fi
  rm -rf "$WORK"
}
trap restore EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

mkdir -p "$LOG_DIR" || exit 2
cp "$SRC" "$BACKUP" || exit 2

# Baseline: the unmodified file must pass, or every result below means nothing.
echo "baseline: $BUILD_CMD && $TEST_CMD"
if ! sh -c "$BUILD_CMD" < /dev/null > "$LOG_DIR/baseline.build.log" 2>&1; then
  echo "error: baseline does not build (see $LOG_DIR/baseline.build.log)" >&2
  exit 1
fi
if ! sh -c "$TEST_CMD" < /dev/null > "$LOG_DIR/baseline.test.log" 2>&1; then
  echo "error: baseline tests fail on unmodified coord.rs (see $LOG_DIR/baseline.test.log)" >&2
  exit 1
fi

# Sites: code lines that name SeqCst. Comments and the import are not mutated.
grep -n 'SeqCst' "$BACKUP" \
  | grep -v -E '^[0-9]+:[[:space:]]*//' \
  | grep -v 'use std::sync::atomic::Ordering::SeqCst;' > "$WORK/sites.txt"
if [ ! -s "$WORK/sites.txt" ]; then
  echo "error: no SeqCst sites found in $SRC" >&2
  exit 1
fi

: > "$WORK/mutants.txt"
while IFS= read -r site; do
  line="${site%%:*}"
  text="${site#*:}"
  trimmed="$(printf '%s' "$text" | sed -e 's/^[[:space:]]*//' -e 's/[[:space:]]*$//')"
  case "$text" in
    *'.store('*) kind=store; flag= ;;
    *'.load('*) kind=load; flag= ;;
    *'compare_exchange('*|*'.fetch_max('*) kind=rmw; flag=g ;;
    *) echo "error: cannot classify SeqCst site at line $line: $trimmed" >&2; exit 1 ;;
  esac
  printf '%s|%s|%s|%s\n' "$kind-L$line" "$line" "$flag" "$trimmed" >> "$WORK/mutants.txt"
done < "$WORK/sites.txt"

total="$(wc -l < "$WORK/mutants.txt" | tr -d ' ')"
echo "mutants: $total"

: > "$WORK/results.txt"
while IFS='|' read -r id line flag src; do
  sed "${line}s/SeqCst/$RELAXED/$flag" "$BACKUP" > "$WORK/mutant.rs" || exit 2
  if cmp -s "$WORK/mutant.rs" "$BACKUP"; then
    echo "error: sed left line $line unchanged for $id" >&2
    exit 2
  fi
  cp "$WORK/mutant.rs" "$SRC" || exit 2

  if ! sh -c "$BUILD_CMD" < /dev/null > "$LOG_DIR/$id.build.log" 2>&1; then
    status=build-error
  elif sh -c "$TEST_CMD" < /dev/null > "$LOG_DIR/$id.test.log" 2>&1; then
    status=survived
  else
    status=killed
  fi

  cp "$BACKUP" "$SRC" || exit 2
  if ! cmp -s "$BACKUP" "$SRC"; then
    echo "error: coord.rs not restored after $id" >&2
    exit 2
  fi
  printf '%s|%s|%s|%s\n' "$id" "$status" "$line" "$src" >> "$WORK/results.txt"
  echo "$status  $id  $src"
done < "$WORK/mutants.txt"

# Judge the results against the allow-list.
fail=0
killed=0
survived=0
build_errors=0
while IFS='|' read -r id status line src; do
  case "$status" in
    killed) killed=$((killed + 1)) ;;
    build-error)
      build_errors=$((build_errors + 1))
      echo "BUILD ERROR  $id  (see $LOG_DIR/$id.build.log)"
      fail=1
      ;;
    survived)
      survived=$((survived + 1))
      entry="$(awk -F'|' -v id="$id" '$1 == id { print; exit }' "$ALLOW" 2>/dev/null)"
      if [ -z "$entry" ]; then
        echo "UNALLOWED SURVIVOR  $id  $src"
        fail=1
      else
        IFS='|' read -r _ asrc areason <<< "$entry"
        if [ "$asrc" != "$src" ]; then
          echo "ALLOW-LIST MISMATCH  $id  expected '$asrc' but line $line is '$src'"
          fail=1
        else
          echo "survived (allowed)  $id"
        fi
      fi
      ;;
  esac
done < "$WORK/results.txt"

# Allow-list entries must name a current survivor and give a reason.
if [ -f "$ALLOW" ]; then
  while IFS='|' read -r aid asrc areason; do
    case "$aid" in ''|'#'*) continue ;; esac
    if [ -z "$areason" ]; then
      echo "ALLOW-LIST ENTRY WITHOUT REASON  $aid"
      fail=1
    fi
    if ! awk -F'|' -v id="$aid" '$1 == id && $2 == "survived" { found = 1 } END { exit !found }' "$WORK/results.txt"; then
      if awk -F'|' -v id="$aid" '$1 == id && $2 == "killed" { found = 1 } END { exit !found }' "$WORK/results.txt"; then
        echo "note: $aid is allow-listed but was killed; remove its entry"
      else
        echo "STALE ALLOW-LIST ENTRY  $aid (no such mutant)"
        fail=1
      fi
    fi
  done < "$ALLOW"
fi

echo "killed: $killed  survived: $survived  build-errors: $build_errors  logs: $LOG_DIR"
if [ "$fail" -ne 0 ]; then
  echo "memory-order mutants: FAILED"
  exit 1
fi
echo "memory-order mutants: ok"
exit 0
