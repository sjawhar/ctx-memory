# shellcheck shell=sh disable=SC2154
# Thread mode runs ctx extract over the pending thread keys. Only the server writes the thread
# ledger; the runner reads each entry and passes a window only when every listed message's thread
# covers it. The entrypoint supplies pending, run_name, runner_lib, and the worker limit.

# Read a fresh pending page, retaining the window cap and the backlog line.
read_thread_pending() {
	set -- pending --threads --json
	[ -z "${CTX_CYCLE_MAX_WINDOWS-}" ] || set -- "$@" --limit "$CTX_CYCLE_MAX_WINDOWS"
	if pending="$(job_ctx "$@")"; then
		validate_pending "$pending" || return 1
		report_backlog "$pending"
	else
		printf '%s\n' "$pending" >&2
		return 1
	fi
}

# Resolve the named pointers to thread keys for a replay. A replay never moves the marker.
read_replay_threads() {
	case "$1" in /*) ;; *) refuse "replay needs an absolute pointers file: $1" ;; esac
	[ -f "$1" ] && [ ! -L "$1" ] || refuse "replay needs a regular pointers file: $1"
	replay_pointers="$(jq -Rsc '
		split("\n") | if last=="" then .[:-1] else . end
		| if length>0 and length<=1000 and all(.[];test("^[a-z][a-z0-9+.-]*:[^[:space:]]{1,2000}$"))
			then unique else error("replay file must hold 1 to 1000 pointer-shaped lines") end' "$1")" ||
		refuse "replay file must hold 1 to 1000 pointer-shaped lines"
	replay_entries='[]'
	replay_offset=0
	while [ "$replay_offset" -lt "$(printf '%s' "$replay_pointers" | jq length)" ]; do
		set -- thread --json
		for replay_pointer in $(printf '%s' "$replay_pointers" | jq -r --argjson offset "$replay_offset" '.[$offset:$offset+50][]'); do
			set -- "$@" "$replay_pointer"
		done
		replay_answer="$(job_ctx "$@")" || return 1
		replay_entries="$(printf '%s\n' "$replay_entries" "$replay_answer" | jq -cs '.[0]+.[1].data.threads|unique_by(.thread_key)')" || return 1
		replay_offset=$((replay_offset + 50))
	done
	pending="$(printf '%s' "$replay_entries" | jq -c '{data:{windows:[],threads:map(.+{new_pointers:[],windows:[]})}}')" || return 1
	replay_mode=true
}

# Windows-mode release keeps the disposition ledger and thread state used by its long-read
# recovery. Thread mode releases through the server's thread ledger instead.
release_thread() {
	if [ "${CTX_INGEST_MODE:-windows}" = threads ]; then
		job_ctx extract release "$1" --reason "$2"
	else
		load_thread_state
		release_window_thread "$1" "$2"
	fi
}

thread_dispositions() {
	printf '%s\n' "$1" "$2" "${thread_state:-"{}"}" | jq -cs '
		.[1] as $result | .[2] as $state | .[0]
		| {windows:[.data.windows[] as $w | {window:$w.window,dispositions:[
			$result.done[] | .thread as $key | .dispositions[] | select(has("handed_on")|not) | . as $d
			| .pointers |= map(. as $p | select(IN($w.listed_pointers[]))
				| select(($d|has("record")) or all($state.notes[]?; .thread!=$key or .for!=$p)))
			| select(.pointers|length>0)]}]}'
}

load_thread_state() {
	thread_state_file="$CTX_DATA_DIR/agent-sessions/thread-state.json"
	if [ -L "$thread_state_file" ] || { [ -e "$thread_state_file" ] && [ ! -f "$thread_state_file" ]; }; then
		refuse "$thread_state_file must be a regular file"
	fi
	if as_agent_user /usr/bin/test -w "$thread_state_file"; then
		refuse "$AGENT_USER can rewrite $thread_state_file"
	fi
	thread_state='{"version":1,"handled":{},"failed":{},"notes":[],"reviews":[],"review_waiting":[]}'
	if [ -f "$thread_state_file" ]; then
		thread_state="$(jq -ce 'select(.version==1 and (.handled|type)=="object" and (.failed|type)=="object") | .notes //= [] | .reviews //= [] | .review_waiting //= [] | select((.notes|type)=="array" and (.reviews|type)=="array" and (.review_waiting|type)=="array")' "$thread_state_file")" ||
			refuse "could not read $thread_state_file"
	fi
}

save_thread_state() {
	state_tmp="$(mktemp "$thread_state_file.XXXXXX")" || return 1
	if ! { printf '%s\n' "$thread_state" >"$state_tmp" && chown 0:0 "$state_tmp" &&
		chmod 0600 "$state_tmp" && mv -f "$state_tmp" "$thread_state_file"; }; then
		rm -f "$state_tmp"
		return 1
	fi
}

release_window_thread() {
	jq -en -L "$runner_lib" --arg reason "$2" 'include "contract"; $reason | worker_reason' >/dev/null ||
		refuse "invalid release reason: $2"
	read_thread_pending
	released="$(printf '%s' "$pending" | jq -c --arg key "$1" '.data.threads[]|select(.thread_key==$key)')"
	[ -n "$released" ] || refuse "the pending answer does not list thread $1"
	released_at="$(date -u +%Y-%m-%dT%H:%M:%SZ)"
	thread_state="$(printf '%s\n' "$thread_state" "$released" | jq -cs -L "$runner_lib" --arg reason "$2" --arg at "$released_at" '
		include "contract";
		.[1] as $t | .[0] | .handled[$t.thread_key]={pointers:$t.new_pointers,windows:$t.windows,delivered:($t.delivered//[]),outcome:released_reason($reason),at:$at}
		| del(.failed[$t.thread_key]) | .notes|=map(select(.thread!=$t.thread_key))')"
	released_result="$(printf '%s' "$released" | jq -c -L "$runner_lib" --arg reason "$2" '
		include "contract";
		{done:[{thread:.thread_key,dispositions:[{reason:released_reason($reason),pointers:.new_pointers}]}]}')"
	write_dispositions threads "$run_name" "$(thread_dispositions "$pending" "$released_result")"
	save_thread_state
	echo "run-cycle: released thread $1 as $2; the next cycle may pass its window"
}

# One extract invocation streams its output to the job log and retains it long enough to print
# the alert's refused line for each model refusal. The directory and FIFO belong to this worker.
extract_thread() (
	extract_dir="$(mktemp -d "${TMPDIR:-/tmp}/ctx-extract.XXXXXX")" || return 1
	if ! mkfifo "$extract_dir/out"; then rmdir "$extract_dir"; return 1; fi
	tee "$extract_dir/lines" <"$extract_dir/out" &
	extract_tee=$!
	extract_status=0
	if [ "${replay_mode:-false}" = true ]; then
		job_ctx extract --replay --session "$run_name" --first "$2" "$1" >"$extract_dir/out" || extract_status=$?
	else
		job_ctx extract --session "$run_name" --first "$2" "$1" >"$extract_dir/out" || extract_status=$?
	fi
	wait "$extract_tee" || extract_status=1
	jq -Rr 'fromjson? | select(.type == "message_end" and
		(.message.stopReason == "refusal" or .message.stopDetails.type == "refusal")) |
		.session | select(type == "string") | "run-cycle: the session was stopped by a model refusal: \(.)"' \
		"$extract_dir/lines" || extract_status=1
	rm -f "$extract_dir/out" "$extract_dir/lines"
	rmdir "$extract_dir" || extract_status=1
	return "$extract_status"
)

# Read one entry for each pending thread through the server. A failed or malformed read has no
# coverage and cannot move the marker. The unit is the server's existing ledger read.
thread_coverage() {
	coverage='{}'
	for coverage_key in $(printf '%s' "$pending" | jq -r '.data.threads[].thread_key'); do
		entry='{"covered":"","outcome":""}'
		if coverage_answer="$(job_ctx --json thread --unit "$coverage_key")"; then
			entry="$(printf '%s' "$coverage_answer" | jq -ce '
				.data.ledger | objects |
				select((.covered_through | type) == "string" and (.outcome | type) == "string") |
				{covered:.covered_through,outcome}' 2>/dev/null)" || entry='{"covered":"","outcome":""}'
		else
			echo "run-cycle: could not read the ledger for $coverage_key; its windows wait" >&2
		fi
		coverage="$(printf '%s' "$coverage" | jq -c --arg key "$coverage_key" --argjson entry "$entry" '. + {($key):$entry}')" || return 1
	done
	printf '%s\n' "$coverage"
}

# The windows the ledger covers: every listed pointer must belong to a listed thread in that
# window, and each such thread's entry must cover the window. Empty windows need no entry.
thread_passable_windows() {
	printf '%s\n' "$pending" "$1" | jq -cs '
		.[0].data as $data | .[1] as $coverage |
		[$data.windows[] as $window |
		 select(all($window.listed_pointers[]; . as $pointer |
			any($data.threads[]; (.new_pointers | index($pointer)) != null and
				(.windows | index($window.window)) != null))) |
		 select(all($data.threads[] | select(.windows | index($window.window));
			($coverage[.thread_key].covered // "") >= $window.window)) | $window.window]'
}

# Extract each not-yet-attempted thread, at most the configured number at once. A covered
# release needs no extraction; other covered threads still give ctx extract's cost-0 line.
run_threads() {
	attempted='[]'
	extract_number=1
	run_status=0
	while :; do
		if ! printf '%s' "$pending" | jq -e '
			(.data.windows | type == "array") and (.data.threads | type == "array") and
			all(.data.windows[]; (.window | type == "string") and (.listed_pointers | type == "array")) and
			all(.data.threads[]; (.thread_key | type == "string" and test("^[a-z][a-z0-9+.-]*:[^[:space:]]{1,2000}$")) and
				(.new_pointers | type == "array") and (.windows | type == "array"))' >/dev/null; then
			echo 'run-cycle: ctx pending gave an invalid thread view; the marker stays' >&2
			return 1
		fi
		coverage="$(thread_coverage)" || return 1
		keys="$(printf '%s\n' "$pending" "$coverage" "$attempted" | jq -rsc --argjson replay "${replay_mode:-false}" '
			.[0].data.threads as $threads | .[1] as $coverage | .[2] as $attempted |
			[$threads[] | select(.thread_key as $key | ($attempted | index($key)) == null) |
			 select($replay or (.thread_key as $key |
				($coverage[$key].outcome != "released") or
				any(.windows[]; . > ($coverage[$key].covered // ""))))] |
			 unique_by(.thread_key) | sort_by([(.windows | min // ""), .thread_key]) |
			 .[].thread_key')" || return 1
		pids=
		running=0
		for extract_key in $keys; do
			extract_thread "$extract_key" "$extract_number" &
			pids="$pids $!"
			running=$((running + 1))
			extract_number=$((extract_number + 1))
			attempted="$(printf '%s' "$attempted" | jq -c --arg key "$extract_key" '. + [$key]')" || return 1
			if [ "$running" -ge "${CTX_EXTRACT_WORKERS:-4}" ]; then
				for extract_pid in $pids; do wait "$extract_pid" || run_status=1; done
				pids=
				running=0
			fi
		done
		for extract_pid in $pids; do wait "$extract_pid" || run_status=1; done
		[ "${replay_mode:-false}" != true ] || break
		coverage="$(thread_coverage)" || return 1
		passable="$(thread_passable_windows "$coverage")" || return 1
		moves="$(marker_action "$pending" "$passable")" || return 1
		[ -n "$moves" ] || break
		move_marker "$moves" || return 1
		read_thread_pending || return 1
	done
	[ "$run_status" -eq 0 ]
}
