# shellcheck shell=sh disable=SC1091,SC2034,SC2153
# The thread runner as run-cycle.sh sets it up for run_threads, read_replay_threads and
# release_thread, and for the ledger functions they call: its settings, its library, and
# stand-ins for the steps only a deployment can take. The caller's environment names the library,
# RUNNER_LIB; a release in windows mode and prepare_disposition_ledger also read CTX_DATA_DIR, the
# share, which must exist. A test whose ctx is not the one on PATH defines its own job_ctx after
# this text, and a test that runs another mode sets CTX_INGEST_MODE after it.
set -eu
runner_lib="$RUNNER_LIB"
CTX_INGEST_MODE=threads
CTX_EXTRACT_WORKERS=4
CTX_CYCLE_MAX_WINDOWS=
CTX_JOB_TIMEOUT_SECONDS=
AGENT_USER=ctx-agent
run_name=runner-test
replay_mode=false
replay_file=
. "$runner_lib/ledger.sh"
. "$runner_lib/threads.sh"
# The session's user can write nothing the runner made (as_agent_user runs a command as that
# user), and a file the runner gives to root stays the test's.
as_agent_user() { return 1; }
chown() { :; }
# The entrypoint checks the pending answer's shape; these tests give it whole.
validate_pending() { :; }
refuse() {
	echo "run-cycle: refusing to start the session: $*" >&2
	exit 1
}
