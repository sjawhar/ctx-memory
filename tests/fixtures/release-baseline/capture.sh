#!/bin/sh
# shellcheck source-path=SCRIPTDIR
# Captures the baseline that tests/agent_cycle/release_baseline.rs compares this checkout's
# windows-mode release with: what main's runner, at commit 3976c6ad, left after
# `run-cycle.sh release echo:thread-a nothing-new` on release.sh's fixture, at release.sh's clock.
# Production runs windows mode, and this release is its recovery path. At that commit, `release`
# forces thread mode, run-cycle.sh makes the disposition ledger (its lines 850-859), and then it
# runs `load_thread_state; release_thread <key> <reason>`. This script takes that commit's runner
# from git, and runs its library and those lines of its run-cycle.sh with release.sh's stand-ins
# for root and the server.
#
# To recapture, from a clone that holds the commit: remove captured/ beside this script, then run
# this script. It writes captured/ and changes nothing else. Given a directory that does not exist
# yet as its one argument, it writes there instead of captured/; the test
# captured_is_what_mains_runner_leaves, in tests/agent_cycle/release_baseline.rs, runs it so, to
# check that captured/ is still what main's runner leaves.
set -eu
MAIN_COMMIT=3976c6ad
RELEASE_FIXTURE="$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd)"
if [ "$#" -gt 1 ]; then
	echo "usage: capture.sh [output directory]" >&2
	exit 2
fi
output="${1:-$RELEASE_FIXTURE/captured}"
if [ -e "$output" ]; then
	echo "capture.sh: $output exists; remove it to recapture" >&2
	exit 1
fi
work="$(mktemp -d)"
# git archive run in a subdirectory archives only that subdirectory, so it runs at the top.
repository="$(git -C "$RELEASE_FIXTURE" rev-parse --show-toplevel)"
git -C "$repository" archive -o "$work/runner.tar" "$MAIN_COMMIT" runner
tar -x -C "$work" -f "$work/runner.tar"
[ -f "$work/runner/run-cycle.sh" ] || { echo "capture.sh: $MAIN_COMMIT's archive holds no runner/run-cycle.sh" >&2; exit 1; }
ledger_block="$(sed -n '850,859p' "$work/runner/run-cycle.sh")"
# The pattern is the block's literal text, so its quotes keep it from expanding.
# shellcheck disable=SC2016
case "$ledger_block" in
'ledger_dir="$CTX_DATA_DIR/dispositions"'*'refuse "$AGENT_USER can write $ledger_dir, the disposition ledger"'*fi) ;;
*)
	echo "capture.sh: lines 850-859 of run-cycle.sh at $MAIN_COMMIT are not its disposition-ledger block" >&2
	exit 1
	;;
esac
mkdir "$work/root"
# shellcheck source=release.sh
. "$RELEASE_FIXTURE/release.sh"
# shellcheck disable=SC2016
release_run "$work/runner" 'CTX_INGEST_MODE=threads
eval "$ledger_block"
load_thread_state
release_thread "$RELEASE_KEY" "$RELEASE_REASON"' "$work/root"
if [ "$(cat "$work/root/out/status")" != 0 ]; then
	echo "capture.sh: main's release failed; its output is in $work/root/out" >&2
	exit 1
fi
mv -- "$work/root/out" "$output"
rm -rf -- "$work"
echo "capture.sh: wrote $output from $MAIN_COMMIT"
