# Release helpers from main 3976c6ad, used as the baseline for windows-mode release.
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
release_thread() {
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
