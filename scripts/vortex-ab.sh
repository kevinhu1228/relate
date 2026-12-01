#!/usr/bin/env bash
# The Vortex store-on versus store-off A/B harness (ADR-0734 point 8): build
# the release CLI once, generate a parquet-wide checkpoint of N nodes with one
# promoted key (cached under TMPDIR), then open it three times per arm and
# print the medians as one JSON line.
#
# usage: scripts/vortex-ab.sh [--nodes N] [--key-kind int|float|string]
#
# Peak RSS comes from /usr/bin/time -l (BSD time(1), macOS); the load average
# is read with sysctl before each of the six runs. Reporting only — the
# sqlite-gate rule: no reading fails the script, only a run it cannot read
# back (a failed open, a time(1) output whose fields never matched).
set -euo pipefail

ROOT=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
TIME_BIN=/usr/bin/time
RUNS=3
NODES=2000000
KEY_KIND=int
KEY=key

die() { printf 'vortex-ab: %s\n' "$*" >&2; exit 2; }

usage() {
	cat <<'EOF'
usage: scripts/vortex-ab.sh [--nodes N] [--key-kind int|float|string]

Build the release relate CLI with the vortex-store and parquet features,
generate (or reuse) a parquet-wide checkpoint of N :Item nodes carrying one
promoted key, open it three times with the Vortex property store off and
three times with it on, and print one JSON line of medians.

  --nodes N        node count of the checkpoint (default 2000000)
  --key-kind KIND  the promoted key's value kind: int, float or string
                   (default int)
  -h, --help       print this help

env:
  TMPDIR              the checkpoint cache lives at
                      $TMPDIR/relate-vortex-ab/checkpoint-<nodes>-<kind>
  CARGO_TARGET_DIR    cargo's build output; the CLI is read from
                      <CARGO_TARGET_DIR>/release/relate
EOF
}

while [ $# -gt 0 ]; do
	case "$1" in
		--nodes)
			[ $# -ge 2 ] || die "--nodes requires a value"
			NODES=$2
			shift 2
			;;
		--key-kind)
			[ $# -ge 2 ] || die "--key-kind requires a value"
			KEY_KIND=$2
			shift 2
			;;
		-h | --help)
			usage
			exit 0
			;;
		*) die "unknown argument '$1' (see --help)" ;;
	esac
done

case "$NODES" in
	'' | *[!0-9]*) die "node count must be a positive integer (got '$NODES')" ;;
esac
[ "$NODES" -gt 0 ] || die "node count must be a positive integer (got '$NODES')"

case "$KEY_KIND" in
	int) VALUE='i' ;;
	float) VALUE='toFloat(i)' ;;
	string) VALUE='toString(i)' ;;
	*) die "--key-kind must be int, float or string (got '$KEY_KIND')" ;;
esac

# The time(1) format probes on observed output, like scripts/load-perf.sh: a
# host whose time(1) has no -l peak-RSS line fails here by name, not at run 1
# as a misreported open failure.
probe=$(mktemp "${TMPDIR:-/tmp}/vortex-ab-time.XXXXXX")
trap 'rm -f "$probe"' EXIT
if ! "$TIME_BIN" -l true >/dev/null 2>"$probe" \
	|| ! grep -q 'maximum resident set size' "$probe"; then
	die "$TIME_BIN -l does not print peak RSS (BSD time(1), macOS)"
fi
rm -f "$probe"
trap - EXIT

TARGET_DIR=${CARGO_TARGET_DIR:-$ROOT/target}
case "$TARGET_DIR" in
	/*) ;;
	*) TARGET_DIR="$ROOT/$TARGET_DIR" ;;
esac
BIN=$TARGET_DIR/release/relate

printf 'vortex-ab: building the release CLI (vortex-store, parquet)\n' >&2
(
	cd "$ROOT"
	cargo build --release -p relate-cli --features vortex-store,parquet >&2
)
[ -x "$BIN" ] || die "no release CLI at $BIN"

CACHE_ROOT="${TMPDIR:-/tmp}/relate-vortex-ab"
CACHE=$CACHE_ROOT/checkpoint-$NODES-$KEY_KIND
STAMP="nodes=$NODES kind=$KEY_KIND key=$KEY"

# One node row per id, every row carrying the one promoted key: parquet-wide
# promotion (ADR-0534) derives the p_<key> column from exactly this shape.
STMT="UNWIND range(0, $((10#$NODES - 1))) AS i CREATE (:Item {$KEY: $VALUE})"

# The checkpoint's rows and parts are the promise the A/B rests on: a store
# over a truncated or non-parquet checkpoint would measure the wrong thing.
validate_checkpoint() { # $1 = the generated directory
	local manifest=$1/manifest.json
	[ -f "$manifest" ] || die "generation wrote no manifest at $manifest"
	python3 - "$manifest" "$NODES" <<'PY'
import json
import sys

manifest, nodes = sys.argv[1], int(sys.argv[2])
with open(manifest) as handle:
    store = json.load(handle)
parts = store.get("node_parts") or []
if not parts:
    sys.exit("vortex-ab: the checkpoint has no node parts")
rows = sum(part["rows"] for part in parts)
if rows != nodes:
    sys.exit(f"vortex-ab: the checkpoint has {rows} node rows, expected {nodes}")
if not all(str(part["path"]).endswith(".parquet") for part in parts):
    sys.exit("vortex-ab: a node part is not a parquet part")
PY
}

gen_tmp=
runs_dir=
cleanup() {
	[ -z "$gen_tmp" ] || rm -rf "$gen_tmp"
	[ -z "$runs_dir" ] || rm -rf "$runs_dir"
}
trap cleanup EXIT

need_generate=1
if [ -f "$CACHE/manifest.json" ] && [ "$(cat "$CACHE/stamp" 2>/dev/null)" = "$STAMP" ]; then
	need_generate=0
fi

if [ "$need_generate" -eq 1 ]; then
	mkdir -p "$CACHE_ROOT"
	gen_tmp="$CACHE_ROOT/.checkpoint-$NODES-$KEY_KIND.tmp.$$"
	rm -rf "$gen_tmp"
	printf 'vortex-ab: generating the %s-node %s-key checkpoint\n' "$NODES" "$KEY_KIND" >&2
	env -u RELATE_PREVIEW -u RELATE_VORTEX_PREMISE_KEY \
		"$BIN" query "$STMT" --database "$gen_tmp" --snapshot-format parquet >/dev/null
	validate_checkpoint "$gen_tmp"
	printf '%s\n' "$STAMP" >"$gen_tmp/stamp"
	rm -rf "$CACHE"
	mv "$gen_tmp" "$CACHE"
	gen_tmp=
fi

# One fresh copy per run: an open never sees a sibling run's lock files, and
# the cached checkpoint stays pristine.
RUNS_DIR=$(mktemp -d "${TMPDIR:-/tmp}/vortex-ab-runs.XXXXXX")
runs_dir=$RUNS_DIR

rss_off=()
rss_on=()
open_off=()
open_on=()
loads_json=

run_one() { # $1 = off|on, $2 = run number
	local mode=$1 run=$2 dir="$RUNS_DIR/$1-$2" out="$RUNS_DIR/$1-$2.time"
	cp -R "$CACHE" "$dir"
	local brace l1 l5 l15 tail
	read -r brace l1 l5 l15 tail <<<"$(sysctl -n vm.loadavg)"
	if [ "$mode" = on ]; then
		env -u RELATE_PREVIEW RELATE_VORTEX_PREMISE_KEY="$KEY" \
			"$TIME_BIN" -l "$BIN" query 'RETURN 1' --database "$dir" --read-only --vortex-store \
			>/dev/null 2>"$out" || { sed -n '1,20p' "$out" >&2; die "store-on run $run failed"; }
	else
		env -u RELATE_PREVIEW -u RELATE_VORTEX_PREMISE_KEY \
			"$TIME_BIN" -l "$BIN" query 'RETURN 1' --database "$dir" --read-only \
			>/dev/null 2>"$out" || { sed -n '1,20p' "$out" >&2; die "store-off run $run failed"; }
	fi
	local rss real
	rss=$(awk '/maximum resident set size/ { print $1 }' "$out")
	real=$(awk '$2 == "real" { print $1 }' "$out")
	[ -n "$rss" ] || die "run $mode/$run: time(1) printed no peak RSS"
	[ -n "$real" ] || die "run $mode/$run: time(1) printed no real time"
	case "$mode" in
		off) rss_off+=("$rss"); open_off+=("$real") ;;
		on) rss_on+=("$rss"); open_on+=("$real") ;;
	esac
	loads_json="${loads_json:+$loads_json,}{\"mode\":\"$mode\",\"run\":$run,\"loadavg\":[$l1,$l5,$l15]}"
}

for n in $(seq 1 "$RUNS"); do
	run_one off "$n"
	run_one on "$n"
done

median() { printf '%s\n' "$@" | sort -n | sed -n '2p'; }
mb() { awk -v bytes="$1" 'BEGIN { printf "%.1f", bytes / 1048576 }'; }
secs() { printf '%.3f' "$1"; }
pct() { # $1 = off, $2 = on
	awk -v off="$1" -v on="$2" 'BEGIN {
		if (off + 0 == 0) { printf "0.00"; exit }
		printf "%.2f", (on - off) * 100 / off
	}'
}

rss_off_med=$(median "${rss_off[@]}")
rss_on_med=$(median "${rss_on[@]}")
open_off_med=$(median "${open_off[@]}")
open_on_med=$(median "${open_on[@]}")

printf '{"rss_off_mb":%s,"rss_on_mb":%s,"rss_delta_pct":%s,"open_off_s":%s,"open_on_s":%s,"open_delta_pct":%s,"loads":[%s]}\n' \
	"$(mb "$rss_off_med")" "$(mb "$rss_on_med")" "$(pct "$rss_off_med" "$rss_on_med")" \
	"$(secs "$open_off_med")" "$(secs "$open_on_med")" "$(pct "$open_off_med" "$open_on_med")" \
	"$loads_json"
