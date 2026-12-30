# shellcheck shell=sh disable=SC2154
# Thread mode runs ctx extract over the pending thread keys. Only the server writes the thread
# ledger; the runner takes the window each thread's entry covers from its extract's extract_end
# line, or reads the entry when that line is missing or names none, and passes a window only when
# every listed message's thread covers it. The entrypoint supplies pending, run_name, runner_lib,
# and the worker limit.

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
		while IFS= read -r replay_pointer; do
			[ -z "$replay_pointer" ] || set -- "$@" "$replay_pointer"
		done <<EOF
$(printf '%s' "$replay_pointers" | jq -r --argjson offset "$replay_offset" '.[$offset:$offset+50][]')
EOF
		replay_answer="$(job_ctx "$@")" || return 1
		replay_entries="$(printf '%s\n' "$replay_entries" "$replay_answer" | jq -cs '.[0]+.[1].data.threads|unique_by(.thread_key)')" || return 1
		replay_offset=$((replay_offset + 50))
	done
	pending="$(printf '%s' "$replay_entries" | jq -c '{data:{windows:[],threads:map(.+{new_pointers:[],windows:[]})}}')" || return 1
	replay_mode=true
}

# Releases thread $1 for worker reason $2, the way the run's mode does it. Thread mode releases it
# through the server's thread ledger (`ctx extract release`). Windows mode, whose recovery for a
# message too long to read ends here, makes the disposition ledger ready (ledger.sh's
# prepare_disposition_ledger), then writes a ledger line for each of the thread's new messages,
# which the next windows cycle's marker reads, and the thread's state.
release_thread() {
	if [ "${CTX_INGEST_MODE:-windows}" = threads ]; then
		job_ctx extract release "$1" --reason "$2"
	else
		prepare_disposition_ledger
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
# the alert's refused line for each model refusal. It writes to file $3 the window the thread's
# ledger entry covers once it ended, by contract.jq's `extract_covered`, the one coverage rule
# the trial also counts done threads by: the `covered_through` of the thread's one `extract_end`
# line, when it has the shape of a window id as the server mints one. When it gives none (null
# for a held thread or a unit that covers no window, no such line from an extract that failed or
# was stopped first, or more than one), it writes the entry the server holds, which a replay does
# not read. No other line gives coverage: the `message_end` lines carry none, and the human
# `ctx extract:` lines carry text the model chose. The directory and FIFO belong to this worker.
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
	# A deployment's alert counts this line's words; changing them is an alert contract change.
	jq -Rr 'fromjson? | select(.type == "message_end" and
		(.message.stopReason == "refusal" or .message.stopDetails.type == "refusal")) |
		.session | select(type == "string") | "run-cycle: the session was stopped by a model refusal: \(.)"' \
		"$extract_dir/lines" || extract_status=1
	extract_covered="$(jq -nRr -L "$runner_lib" --arg key "$1" '
		include "contract";
		[inputs | fromjson? | objects] | extract_covered($key) // empty' "$extract_dir/lines")" || extract_covered=
	if [ -z "$extract_covered" ] && [ "${replay_mode:-false}" != true ]; then
		extract_covered="$(entry_covered "$1")" || extract_covered=
	fi
	printf '%s\n' "$extract_covered" >"$3" || extract_status=1
	rm -f "$extract_dir/out" "$extract_dir/lines"
	rmdir "$extract_dir" || extract_status=1
	return "$extract_status"
)

# The window thread $1's ledger entry covers, as the server holds it, or nothing for a thread
# with no entry or a read that failed, which therefore covers no window.
entry_covered() {
	if entry_answer="$(job_ctx --json thread --unit "$1")"; then
		printf '%s' "$entry_answer" | jq -r '.data.ledger | objects | .covered_through | strings' 2>/dev/null || :
	else
		echo "run-cycle: could not read the ledger for $1; its windows wait" >&2
	fi
}

# Extracts each key of the list $1, one a line, at most $2 at once: each slot is a token in a FIFO,
# open on descriptor 9 for the group below, and a worker hands its token back as it ends, so the
# next key starts at once. It adds each thread's covered window to the JSON object coverage, and
# leaves in pool_failed, one a line, each key whose extract failed or held its thread. A thread
# whose extract the job's time ended (job_ctx's 124) sets run_status to 1 instead: no time is left
# to read it again. Keys are read a line at a time, never split or expanded as patterns.
extract_pool() {
	pool_failed=
	pool_dir="$(mktemp -d "${TMPDIR:-/tmp}/ctx-pool.XXXXXX")" || return 1
	if ! mkfifo "$pool_dir/slots"; then rmdir "$pool_dir"; return 1; fi
	{
		rm -f "$pool_dir/slots"
		pool_slot=0
		while [ "$pool_slot" -lt "$2" ]; do
			printf '.\n' >&9
			pool_slot=$((pool_slot + 1))
		done
		: >"$pool_dir/started"
		while IFS= read -r pool_key; do
			[ -n "$pool_key" ] || continue
			IFS= read -r _ <&9
			(
				pool_status=0
				extract_thread "$pool_key" "$extract_number" "$pool_dir/$extract_number" </dev/null || pool_status=$?
				printf '.\n' >&9
				exit "$pool_status"
			) &
			printf '%s\t%s\t%s\n' "$!" "$extract_number" "$pool_key" >>"$pool_dir/started"
			extract_number=$((extract_number + 1))
		done <<EOF
$1
EOF
		while IFS="$(printf '\t')" read -r pool_pid _ pool_key; do
			pool_status=0
			wait "$pool_pid" || pool_status=$?
			case "$pool_status" in
			0) ;;
			124) run_status=1 ;;
			*) pool_failed="$pool_failed$pool_key
" ;;
			esac
		done <"$pool_dir/started"
	} 9<>"$pool_dir/slots"
	while IFS="$(printf '\t')" read -r _ pool_number pool_key; do
		pool_covered="$(cat "$pool_dir/$pool_number" 2>/dev/null)" || pool_covered=
		rm -f "$pool_dir/$pool_number"
		coverage="$(printf '%s' "$coverage" | jq -c --arg key "$pool_key" --arg covered "$pool_covered" '. + {($key):$covered}')" || return 1
	done <"$pool_dir/started"
	rm -f "$pool_dir/started"
	rmdir "$pool_dir"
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
			($coverage[.thread_key] // "") >= $window.window)) | $window.window]'
}

# Extracts each pending thread, oldest pending window first, and moves the marker past the windows
# the extracts' entries cover, page by page. Once the marker can move no further, each thread held or
# failed so far is read once more, one at a time, so that no covered window waits for it: most holds
# are a record another worker changed twice while the thread was read, or an answer the next call gets
# right, and a thread that fails the first time alone does not fail the run. The `extract_again` line parts the readings
# for who reads the job log. `ctx extract` itself skips a thread whose entry already names its present
# versions. A key that is not a thread key is named and never extracted, so only its own windows wait. A marker move after which `ctx pending` answers the
# same first window and page stops the run, which would otherwise move the marker again and
# again until the job's time runs out.
run_threads() {
	attempted='[]'
	coverage='{}'
	extract_number=1
	run_status=0
	held_keys=
	while :; do
		if ! printf '%s' "$pending" | jq -e '
			(.data.windows | type == "array") and (.data.threads | type == "array") and
			all(.data.windows[]; (.window | type == "string") and (.listed_pointers | type == "array")) and
			all(.data.threads[]; (.thread_key | type == "string") and
				(.new_pointers | type == "array") and (.windows | type == "array"))' >/dev/null; then
			echo 'run-cycle: ctx pending gave an invalid thread view; the marker stays' >&2
			return 1
		fi
		bad_keys="$(printf '%s\n' "$pending" "$attempted" | jq -rs -L "$runner_lib" '
			include "contract";
			.[1] as $attempted | .[0].data.threads[].thread_key |
			select((thread_key | not) and (. as $key | $attempted | index($key) | not)) |
			"run-cycle: thread key \(tojson) is not a thread key; its windows wait"')" || return 1
		if [ -n "$bad_keys" ]; then
			printf '%s\n' "$bad_keys" >&2
			run_status=1
		fi
		keys="$(printf '%s\n' "$pending" "$attempted" | jq -rs -L "$runner_lib" '
			include "contract";
			.[0].data.threads as $threads | .[1] as $attempted |
			[$threads[] | select(.thread_key as $key | ($attempted | index($key)) == null)] |
			unique_by(.thread_key) | sort_by([(.windows | min // ""), .thread_key]) |
			.[].thread_key | select(thread_key)')" || return 1
		attempted="$(printf '%s\n' "$pending" "$attempted" | jq -cs '.[1] + [.[0].data.threads[].thread_key] | unique')" || return 1
		if [ -n "$keys" ]; then
			extract_pool "$keys" "${CTX_EXTRACT_WORKERS:-4}" || return 1
			held_keys="$held_keys$pool_failed"
		fi
		moves=
		if [ "${replay_mode:-false}" != true ]; then
			passable="$(thread_passable_windows "$coverage")" || return 1
			moves="$(marker_action "$pending" "$passable")" || return 1
		fi
		if [ -z "$moves" ]; then
			[ -n "$held_keys" ] || break
			printf '%s' "$held_keys" | jq -Rnc '{type: "extract_again", threads: ([inputs] | length)}' || return 1
			extract_pool "$held_keys" 1 || return 1
			held_keys=
			[ -z "$pool_failed" ] || run_status=1
			continue
		fi
		moved_from="$pending"
		move_marker "$moves" || return 1
		read_thread_pending || return 1
		stuck_window="$(printf '%s\n' "$moved_from" "$pending" | jq -rs '
			(.[0].data.windows[0] | {window, page}) as $before |
			if (.[1].data.windows[0] | {window, page}) == $before then $before.window else empty end')" || return 1
		if [ -n "$stuck_window" ]; then
			echo "run-cycle: ctx pending answered the same page after the marker moved: its first window is still $stuck_window; the run stops" >&2
			return 1
		fi
	done
	[ "$run_status" -eq 0 ]
}
