# shellcheck shell=sh disable=SC2016,SC2034,SC2329
# The runner library a caller sources reads the settings and calls the stand-ins this file
# defines, and the sed program that reads run-cycle.sh's library lines is single-quoted on
# purpose, so a check of this file alone sees neither; it leaves SC2034, SC2329 and SC2016 out.
#
# The fixture and stand-ins of the windows-mode release baseline. capture.sh runs main's runner on
# them once; tests/agent_cycle/release_baseline.rs runs this checkout's runner on them each time.
# Each side calls release_run with its runner and the commands its run-cycle.sh runs for
# `release`, under set -eu, with RELEASE_FIXTURE naming this directory. Both sides then get the
# same data directory, the same pending answer, the same clock and the same stand-ins for what
# needs root or a server.
#
# The fixture: window 20261030T120000Z-0000 lists two new messages of thread echo:thread-a and one
# of echo:thread-b (input/pending.json). The ledger file of that window already holds a complete
# line for echo:thread-b's message and an incomplete one, with no session, for echo:thread-a/1
# (input/20261030T120000Z-0000.jsonl). The thread state has entries in handled, failed, notes,
# reviews and review_waiting, a note of echo:thread-a for echo:thread-a/2 among them
# (input/thread-state.json). The release names echo:thread-a.

# The thread the release names, its reason, the execution's name that the ledger lines carry, and
# the second every `date` call reads, 2026-11-01T09:00:00Z.
RELEASE_KEY=echo:thread-a
RELEASE_REASON=nothing-new
RELEASE_RUN_NAME=example-release
RELEASE_EPOCH=1793523600

# Makes the data directory $RELEASE_ROOT/data as the release finds it: the thread state and the
# window's ledger file from input/, each 0600, as the runner writes them, and the ledger directory
# 0755, as an earlier release left it, so the release must close it.
release_setup() {
	mkdir "$RELEASE_ROOT/data" "$RELEASE_ROOT/data/agent-sessions" "$RELEASE_ROOT/data/dispositions" &&
		cp "$RELEASE_FIXTURE/input/thread-state.json" "$RELEASE_ROOT/data/agent-sessions/thread-state.json" &&
		cp "$RELEASE_FIXTURE/input/20261030T120000Z-0000.jsonl" "$RELEASE_ROOT/data/dispositions/20261030T120000Z-0000.jsonl" &&
		chmod 0600 "$RELEASE_ROOT/data/agent-sessions/thread-state.json" \
			"$RELEASE_ROOT/data/dispositions/20261030T120000Z-0000.jsonl" &&
		chmod 0755 "$RELEASE_ROOT/data/agent-sessions" "$RELEASE_ROOT/data/dispositions"
}

# Defines what the runner in directory $1 defines before its run-cycle.sh runs a release:
# runner_lib, each library file run-cycle.sh sources, in its order, run-cycle.sh's own refuse and
# validate_pending, and its settings for the data directory, the session's user and the
# execution's name. The stand-ins follow. as_agent_user, which needs root, says the session's user
# can write nothing. chown keeps the test's own files. Every `date` call reads RELEASE_EPOCH. ctx
# answers `pending --threads --json` with input/pending.json and fails every other call, and it
# notes each call in $RELEASE_ROOT/ctx-calls.
release_entrypoint() {
	runner_lib="$1/lib"
	release_libraries="$(sed -n 's|^\. "\$runner_lib/\([a-z.-]*\)"$|\1|p' "$1/run-cycle.sh")"
	if [ -z "$release_libraries" ]; then
		echo "release.sh: $1/run-cycle.sh sources no library" >&2
		return 1
	fi
	for release_library in $release_libraries; do
		# shellcheck source=/dev/null
		. "$runner_lib/$release_library"
	done
	for release_function in refuse validate_pending; do
		release_text="$(sed -n "/^$release_function() {\$/,/^}\$/p" "$1/run-cycle.sh")"
		if [ -z "$release_text" ]; then
			echo "release.sh: $1/run-cycle.sh defines no $release_function" >&2
			return 1
		fi
		eval "$release_text"
	done
	CTX_DATA_DIR="$RELEASE_ROOT/data"
	AGENT_USER=ctx-agent
	run_name="$RELEASE_RUN_NAME"
	unset CTX_JOB_TIMEOUT_SECONDS CTX_CYCLE_MAX_WINDOWS
	as_agent_user() { return 1; }
	chown() { :; }
	date() { command date -u -d "@$RELEASE_EPOCH" "$@"; }
	ctx() {
		printf '%s\n' "$*" >>"$RELEASE_ROOT/ctx-calls"
		if [ "$*" = "pending --threads --json" ]; then
			cat "$RELEASE_FIXTURE/input/pending.json"
		else
			echo "release.sh: the stand-in ctx has no answer for: ctx $*" >&2
			return 2
		fi
	}
}

# Writes what the release left to $RELEASE_ROOT/out: a copy of the data directory, the calls it
# made to ctx, and, in `tree`, every path of the data directory with its mode, sorted by path.
release_outputs() {
	cp -R "$RELEASE_ROOT/data" "$RELEASE_ROOT/out/data" &&
		{ [ ! -f "$RELEASE_ROOT/ctx-calls" ] || cp "$RELEASE_ROOT/ctx-calls" "$RELEASE_ROOT/out/ctx-calls"; } &&
		(cd "$RELEASE_ROOT/data" && find . -mindepth 1 -printf '%P %M\n') >"$RELEASE_ROOT/tree" &&
		LC_ALL=C sort "$RELEASE_ROOT/tree" >"$RELEASE_ROOT/out/tree"
}

# Runs the release commands $2 with the runner in directory $1, in a subshell under set -eu as
# run-cycle.sh runs them, in a fresh data directory under the existing directory $3. It writes what
# they left to $3/out: release_outputs' files and the commands' standard output, standard error
# and exit status. The caller runs under set -eu.
release_run() {
	RELEASE_ROOT="$3"
	umask 022
	release_setup
	mkdir "$RELEASE_ROOT/out"
	set +e
	(
		set -eu
		release_entrypoint "$1"
		eval "$2"
	) >"$RELEASE_ROOT/out/stdout" 2>"$RELEASE_ROOT/out/stderr"
	printf '%s\n' "$?" >"$RELEASE_ROOT/out/status"
	set -e
	release_outputs
}
