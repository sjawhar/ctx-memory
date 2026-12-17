# shellcheck shell=sh disable=SC2154,SC2153

lock_session() {
	[ ! -d "$1" ] || seal_session "$1" || return 1
	for lock_path in "$1" "$1.events.json" "$1.threads.json" "$1.context.json" \
		"$1.round.json" "$1.inputs" "$1.review.json" "$1.notes.json" "$1.result.json"; do
		[ -e "$lock_path" ] || continue
		chown -R 0:0 "$lock_path" && chmod -R go-rwx "$lock_path" || return 1
	done
}

lock_round_workers() {
	while IFS= read -r lock_worker; do
		[ -n "$lock_worker" ] || continue
		lock_session "$lock_worker" || return 1
	done <<EOF
${round_session_dirs-}
EOF
}

# Whether a session of base name $1 still runs: the session itself, its retry ($1r) or one of its
# halves ($1a, $1b), any of which reads what root wrote for $1.
session_family_is_live() {
	for family_dir in "$1" "$1r" "$1a" "$1b"; do
		# A session is live while its omp runs: a recent start stamp and no end stamp yet.
		if [ -d "$family_dir" ] && [ ! -e "$family_dir.ended" ] && session_is_live "$family_dir"; then
			return 0
		fi
	done
	return 1
}

# Closes, before a run's first review, what earlier runs left readable that can hold a transcript
# or a verdict: a session's directory, its capture, result, round and notes files, and a review's
# map. Inputs that hold neither stay as they are, read by sessions that may still run: a
# maintenance chunk's records and context, a worker's assignment, a review's inputs.
lock_readable_sessions() {
	locked=0
	for lock_entry in "$CTX_DATA_DIR"/agent-sessions/*; do
		[ -e "$lock_entry" ] || continue
		case "$lock_entry" in
		*.inputs) continue ;;
		*.events.json | *.result.json | *.round.json | *.notes.json | *.review.json) lock_base="${lock_entry%.*.json}" ;;
		*)
			[ -d "$lock_entry" ] || continue
			lock_base="$lock_entry"
			;;
		esac
		if session_family_is_live "$lock_base"; then continue; fi
		lock_visible="$(find "$lock_entry" -maxdepth 0 \( -perm /044 -o \( -type d -perm /011 \) \) -print)" || return 1
		if [ -n "$lock_visible" ]; then
			chown -R 0:0 "$lock_entry" && chmod -R go-rwx "$lock_entry" || return 1
			locked=$((locked+1))
		fi
	done
	echo "run-cycle: locked $locked session entries left readable" >&2
}

review_isolation_check() {
	review_home="$(getent passwd "$AGENT_USER" | cut -d: -f6)" || return 1
	[ -n "$review_home" ] && [ -d "$review_home" ] || {
		echo "run-cycle: round $round: could not determine $AGENT_USER HOME; no review this round" >&2
		return 1
	}
	review_errors="$(mktemp)" || return 1
	# The scan's roots: the share's sessions, the review user's HOME and TMPDIR, and omp's
	# run-time directories, where sessions can write omp's database and logs (run-cycle.sh).
	for review_scan in "$CTX_DATA_DIR/agent-sessions" "$review_home" "${TMPDIR:-/tmp}" \
		"$XDG_DATA_HOME/omp" "$XDG_STATE_HOME/omp" "$XDG_CACHE_HOME/omp"; do
		if [ ! -d "$review_scan" ] || ! as_agent_user /usr/bin/test -r "$review_scan" ||
			! as_agent_user /usr/bin/test -x "$review_scan"; then
			echo "run-cycle: round $round: cannot scan $review_scan; no review this round" >&2
			rm -f "$review_errors"
			return 1
		fi
		# What the review user can reach: a file or a link to one it can read is searched for a
		# verdict line, `record-review` and then `{` after any space, as the parser reads one. A
		# directory of root's or another user's that it can neither enter nor list, and such a file
		# it cannot read, are closed to a review. A directory it can enter but not list, or a link
		# to a directory it can enter, could hide a file a review opens by name, and a directory or
		# file of its own that it shut it could open again, as their owner; each of those stops the
		# review. A review's inputs, root's directories `<session>.inputs` right under
		# agent-sessions, written from ctx answers that every session can ask for anyway, are not
		# searched; a directory of that name anywhere else, or one a session made, is searched.
		# find runs in the C locale, so that the refusals below read as written whatever the
		# locale. A file find listed that is gone when grep opens it is absent, as find counts a
		# path gone before it reads it: grep's "No such file or directory" for it is no error. Any
		# other message from grep, a status above 2, or a status of 2 with no message is.
		review_status=0
		# shellcheck disable=SC2016
		review_found="$(as_agent_user env LC_ALL=C find "$review_scan" \
			\( -type d -path "$CTX_DATA_DIR/agent-sessions/*.inputs" ! -path "$CTX_DATA_DIR/agent-sessions/*/*" -user 0 -prune \) -o \
			\( -user "$AGENT_USER" \( \( -type d \( ! -readable -o ! -executable \) \) -o \( -type f ! -readable \) \) \
				-printf 'owned %p\n' -prune \) -o \
			\( -type d ! -executable -prune \) -o \
			\( -type d ! -readable -printf 'unlisted %p\n' -prune \) -o \
			\( -type l -xtype d -executable -printf 'linked %p\n' \) -o \
			\( \( -type f -o -type l -xtype f \) -readable -exec sh -c '
				{
					errors="$(grep -lE "record-review[[:space:]]*\{" "$@" 2>&1 >&3 3>&-)"; status=$?
					unexpected="$(printf "%s\n" "$errors" | sed "/^\$/d;\|^grep: /.*: No such file or directory\$|d")"
					if [ "$status" -gt 2 ] || [ -n "$unexpected" ] || { [ "$status" -eq 2 ] && [ -z "$errors" ]; }; then
						[ -z "$unexpected" ] || printf "%s\n" "$unexpected" >&2
						echo "grep exited $status" >&2
						exit 2
					fi
				} 3>&1 | sed "s/^/verdict /"' sh {} + \) \
			2>"$review_errors")" || review_status=$?
		# find exits 1 when it refused a path; a higher status (a signal) leaves the scan unread.
		if [ "$review_status" -gt 1 ]; then
			echo "run-cycle: round $round: cannot scan $review_scan: find exited $review_status; no review this round" >&2
			rm -f "$review_errors"
			return 1
		fi
		review_owned="$(printf '%s\n' "$review_found" | sed -n 's/^owned //p')"
		if [ -n "$review_owned" ]; then
			echo "run-cycle: round $round: $(printf '%s\n' "$review_owned" | tr '\n' ' ')is $AGENT_USER's own but closed to it, and a review session could open it again; no review this round" >&2
			rm -f "$review_errors"
			return 1
		fi
		review_blind="$(printf '%s\n' "$review_found" | sed -n 's/^unlisted //p;s/^linked //p')"
		if [ -n "$review_blind" ]; then
			echo "run-cycle: round $round: cannot scan $(printf '%s\n' "$review_blind" | tr '\n' ' ')as $AGENT_USER: it can open files there by name that it cannot list; no review this round" >&2
			rm -f "$review_errors"
			return 1
		fi
		# The one error a reachable path gives the scan is find's own refusal of that path; any
		# other line (find or grep failing to run, an I/O error) leaves the scan unread.
		review_failed="$(while IFS= read -r review_line; do
			case "$review_line" in
			"find: '$review_scan"*"': Permission denied" | "find: '$review_scan"*"': No such file or directory" | \
				"find: '$review_scan"*"': Too many levels of symbolic links") ;;
			*) printf '%s\n' "$review_line" ;;
			esac
		done <"$review_errors")"
		if [ -n "$review_failed" ]; then
			echo "run-cycle: round $round: cannot scan $review_scan: $(printf '%s' "$review_failed" | head -n 1); no review this round" >&2
			rm -f "$review_errors"
			return 1
		fi
		review_hits="$(printf '%s\n' "$review_found" | sed -n 's/^verdict //p')"
		if [ -n "$review_hits" ]; then
			echo "run-cycle: round $round: $(printf '%s\n' "$review_hits" | tr '\n' ' ')holds a worker's record-review line that a review session could read; no review this round" >&2
			rm -f "$review_errors"
			return 1
		fi
	done
	rm -f "$review_errors"
	if [ -n "${CTX_REVIEW_CLOSED_PATHS-}" ]; then
		(
		IFS=:
		set -f
		for review_closed in $CTX_REVIEW_CLOSED_PATHS; do
			if [ ! -e "$review_closed" ]; then
				echo "run-cycle: round $round: closed path $review_closed does not exist; no review this round" >&2
				return 1
			fi
			# A directory is open to the review user when it can list or enter it, a file when it
			# can read it; either is open when it is that user's own, which it could open again. A
			# link is judged by what it links to. One gone by the time its owner is read is a closed
			# path that does not exist, as above.
			if ! review_owner="$(stat -L -c %U "$review_closed")"; then
				if [ -e "$review_closed" ]; then
					echo "run-cycle: round $round: cannot read the owner of closed path $review_closed; no review this round" >&2
				else
					echo "run-cycle: round $round: closed path $review_closed does not exist; no review this round" >&2
				fi
				return 1
			fi
			if [ "$review_owner" = "$AGENT_USER" ] ||
				if [ -d "$review_closed" ]; then
					as_agent_user ls -A "$review_closed" >/dev/null 2>&1 ||
						as_agent_user /usr/bin/test -x "$review_closed"
				else
					as_agent_user /usr/bin/test -r "$review_closed"
				fi; then
				echo "run-cycle: round $round: closed path $review_closed is readable by $AGENT_USER; no review this round" >&2
				return 1
			fi
		done
		) || return 1
	fi
}

# Logs one line for each model message in the capture of session $1 whose source-text wrappers
# with the run's nonce do not balance (contract.jq's source_wrappers): the verdict parsers read
# every line such a message has outside a closed wrapper, so a session that broke its wrapper
# shows here, not as a verdict hidden or read.
report_unbalanced_wrappers() {
	jq -Rnr -L "$runner_lib" --arg nonce "$nonce" '
		include "contract";
		inputs | fromjson? | select(.type=="message_end" and .message.role=="assistant") |
		[.message.content[]? | select(.type=="text") | .text | strings] | join("\n") |
		source_wrappers($nonce).unmatched | select(. > 0)' "$1.events.json" |
		while IFS= read -r unbalanced_tags; do
			echo "run-cycle: round $round: ${1##*/}: a message's source-text wrapper tags do not balance ($unbalanced_tags tag(s) unmatched); only a closed wrapper hides its lines" >&2
		done
}

review_items() {
	(
	[ "$2" -eq 0 ] || { printf '%s\n' '[]'; return; }
	review_worker="${1##*/}"
	review_assignment="$1.threads.json"
	review_candidates="$(jq -Rn -L "$runner_lib" --slurpfile assignment "$review_assignment" --arg nonce "$nonce" '
		include "contract";
		$assignment[0].threads as $threads |
		[inputs | fromjson? | select(.type=="message_end" and .message.role=="assistant") |
		 [.message.content[]? | select(.type=="text") | .text | strings] | join("\n") | unwrapped_lines($nonce) |
		 select(startswith("record-review ")) | ltrimstr("record-review ") | fromjson? |
		 objects | select(.verdict | IN(worker_review_verdicts[])) |
		 select(.thread | IN($threads[].thread_key)) | select(.record | record_path)] as $verdicts |
		([ $verdicts[] | select(.verdict=="unchanged") | .record ] +
		 [ $threads[].records[]? | select(. as $path | any($verdicts[]; .record==$path) | not) ])
		| reduce .[] as $path ([]; if ($path|record_path) and (index($path)==null) then .+[$path] else . end)' <"$1.events.json")" || return 1
	report_unbalanced_wrappers "$1"
	review_threads="$(jq -c '[.threads[].thread_key]' "$review_assignment")" || return 1
	printf '%s' "$review_candidates" | jq -r '.[]' | while IFS= read -r review_record; do
		if review_shown="$(ctx --json record show "$review_record" 2>/dev/null)"; then
			if printf '%s' "$review_shown" | jq -e -L "$runner_lib" '
				include "contract";
				closed_status(.data.frontmatter.type; .data.frontmatter.status)' >/dev/null; then continue; fi
		else
			if printf '%s' "$review_shown" | jq -e --arg path "$review_record" \
				'.version==1 and .command=="record show" and .error.message==($path+" names no record of this tree")' >/dev/null 2>&1; then
				echo "run-cycle: round $round: $review_record names no record; not reviewed" >&2
				continue
			fi
			echo "run-cycle: round $round: could not read $review_record; reviewing it" >&2
		fi
		jq -nc --arg record "$review_record" --arg worker "$review_worker" --argjson threads "$review_threads" \
			'{record:$record,worker:$worker,threads:$threads,attempts:0}'
	done | jq -sc '.'
	)
}

review_inputs() {
	(
	input_dir="$1.inputs"
	input_map="$1.review.json"
	input_worker="$(jq -r '.worker' "$input_map")"
	input_assignment="$CTX_DATA_DIR/agent-sessions/$input_worker.threads.json"
	mkdir -p "$input_dir/records" "$input_dir/cited" || return 1
	jq -c '{records}' "$input_map" >"$input_dir/review.json" || return 1
	jq -c --slurpfile map "$input_map" \
		'{replay:(.replay//false),threads:[.threads[] | select(.thread_key | IN($map[0].threads[])) | {thread_key,stored_messages}]}' \
		"$input_assignment" >"$input_dir/threads.json" || return 1
	input_index='{"records":{},"cited":{}}'
	record_number=0
	while IFS= read -r input_record; do
		[ -n "$input_record" ] || continue
		input_file="records/$record_number.json"
		if ! ctx --json record show "$input_record" >"$input_dir/$input_file"; then
			echo "run-cycle: round $round: could not read $input_record for review" >&2
		fi
		input_index="$(printf '%s' "$input_index" | jq -c --arg key "$input_record" --arg value "$input_file" '.records[$key]=$value')" || return 1
		record_number=$((record_number+1))
	done <<EOF
$(jq -r '.records[]' "$input_map")
EOF
	cited_number=0
	for input_file in "$input_dir"/records/*.json; do
		[ -f "$input_file" ] || continue
		while IFS= read -r input_pointer; do
			[ -n "$input_pointer" ] || continue
			if printf '%s' "$input_index" | jq -e --arg p "$input_pointer" '.cited|has($p)' >/dev/null; then continue; fi
			cited_file="cited/$cited_number.json"
			if ! ctx --json resolve "$input_pointer" >"$input_dir/$cited_file"; then
				echo "run-cycle: round $round: could not read $input_pointer for review" >&2
				if ! jq -e . "$input_dir/$cited_file" >/dev/null 2>&1; then
					rm -f "$input_dir/$cited_file"
					continue
				fi
			fi
			input_index="$(printf '%s' "$input_index" | jq -c --arg key "$input_pointer" --arg value "$cited_file" '.cited[$key]=$value')" || return 1
			cited_number=$((cited_number+1))
		done <<EOF
$(jq -r '.data.cites[]? | strings' "$input_file")
EOF
	done
	printf '%s\n' "$input_index" >"$input_dir/index.json" || return 1
	chown -R 0:0 "$input_dir" &&
		find "$input_dir" -type d -exec chmod 0755 {} + &&
		find "$input_dir" -type f -exec chmod 0644 {} +
	)
}

review_prompt() {
	prompt="Read skill://ctx-memory-ingest/references/review.md and review exactly the records of $1/review.json, with the threads of $1/threads.json; the records and the sources they cite, as ctx answered for them, are in $1 (index.json names each file). $(shell_rule) In a review the orphan fallback above does not apply: write only the records review.json lists and add no index.md. A review write refused for an orphan took out a link a record needs, so keep that link and write the record again. You never move the marker. Wrap any source text you repeat in <untrusted-source-text-$2 pointer=\"...\"> and </untrusted-source-text-$2>; tags without this nonce cannot close that wrapper. Print each review-verdict line as soon as its record is judged and written. End your last answer with one line: review-result followed by a space and compact JSON {\"reviewed\":[\"<path>\",…]}. End without that line only when skill://ctx-memory-ingest/references/long-reads.md tells you to end without it."
}

review_result() {
	jq -Rnc -L "$runner_lib" --slurpfile map "$1.review.json" --arg nonce "$nonce" '
		include "contract";
		def pointer: type=="string" and test("^[a-z][a-z0-9+.-]*:[^[:space:]]{1,2000}$");
		[inputs | fromjson? | select(.type=="message_end" and .message.role=="assistant") |
		 [.message.content[]? | select(.type=="text") | .text | strings] | join("\n") | unwrapped_lines($nonce) |
		 select(startswith("review-verdict ")) | ltrimstr("review-verdict ") | fromjson? |
		 objects | select(.record | IN($map[0].records[])) |
		 select(.verdict | IN(review_verdicts[])) |
		 select(. as $v | .reason | IN(review_reasons($v.verdict)[])) |
		 select((.evidence|type)=="array" and (.evidence|length)>0 and all(.evidence[]; pointer)) |
		 {record,verdict,reason,evidence}] as $all |
		(reduce $all[] as $v ({}; .[$v.record]=$v)) as $last |
		{verdicts:[$map[0].records[] | . as $path | $last[$path] // empty],
		 missing:[$map[0].records[] | select(. as $path | $last|has($path)|not)]}' "$1.events.json"
}

# The minutes a review session started now may have: at most REVIEW_MINUTES, and never into the
# cross step's CROSS_MINUTES at the run's end.
review_minutes_left() {
	minutes_left="$RUN_MINUTES"
	if [ -n "${run_started-}" ]; then
		minutes_left=$(((RUN_MINUTES*60-($(date +%s)-run_started))/60))
	fi
	minutes_left=$((minutes_left-CROSS_MINUTES))
	[ "$minutes_left" -le "$REVIEW_MINUTES" ] || minutes_left="$REVIEW_MINUTES"
	printf '%s\n' "$minutes_left"
}

review_count_attempts() {
	thread_state="$(printf '%s\n' "$thread_state" "$1" | jq -cs '
		.[1] as $map | .[0] |
		.reviews |= map(if .worker==$map.worker and (.record|IN($map.records[])) then .attempts+=1 else . end)')"
}

# Settles each waiting review whose `changed` verdict sent the cite gate an item this round: such
# a review stays in .reviews with that item as `gate_item` (review_phase) until this step reads
# acknowledgement list $1. An item the gate judged, applied or declined, ends the review. An item
# no gate judged, because the gate did not start or did not finish or the cross step stopped before
# it, leaves the reviewer's change in no record: the review waits again with its attempts raised by
# one, so a later round or run reviews the record again. A termination counts none, and neither
# does a review phase that failed (`no-attempt` as $2), whose items no gate was given. An item that
# would raise the attempts to 2 abandons the review instead, as a second attempt of any kind does
# after a wave, so a gate that never runs cannot keep a record waiting for ever. The thread state is
# saved at once, since a later step of the round can fail before it saves. A run that exits before
# this step leaves the reviews waiting for their items as saved, and so does a failure here, with
# one line: the next review phase reviews them again, at no attempt.
requeue_unjudged_reviews() {
	printf '%s' "$thread_state" | jq -e 'any(.reviews[]; .gate_item != null)' >/dev/null || return 0
	requeue_counts=true
	[ -z "${run_terminated-}" ] && [ "${2-}" != no-attempt ] || requeue_counts=false
	if ! requeue_items="$(printf '%s\n' "$thread_state" "$1" | jq -cs -L "$runner_lib" --argjson counts "$requeue_counts" '
		include "contract";
		.[1] as $acks | [.[0].reviews[] | select(.gate_item != null) | . as $review
			| select(any($acks[]; note_identity == ({thread:$review.gate_item.thread, record:$review.record,
				pointer:$review.gate_item.pointer} | note_identity)) | not)
			| if $counts then .attempts += 1 else . end]')" ||
		! requeue_state="$(printf '%s\n' "$thread_state" "$requeue_items" | jq -cs '
			.[1] as $unjudged | .[0] | .reviews |= [.[] |
				if .gate_item == null then .
				else . as $review
					| ([$unjudged[] | select(.record == $review.record and .worker == $review.worker)] | first) as $again
					| if $again == null or $again.attempts >= 2 then empty else $again | del(.gate_item) end
				end]')"; then
		echo "run-cycle: round $round: could not settle the reviews that wait for their cite-gate items" >&2
		return 1
	fi
	thread_state="$requeue_state"
	printf '%s' "$requeue_items" | jq -r --arg round "$round" '.[]
		| "run-cycle: round \($round): review item \(.record) \(.gate_item.pointer) was not judged; "
			+ (if .attempts < 2 then "the record waits for review again (attempt \(.attempts))"
				else "the review of \(.record) from \(.worker) is abandoned after 2 attempts" end)' >&2
	save_thread_state
}

review_phase() {
	# A review still waiting for its cite-gate item here comes from a run that exited before
	# requeue_unjudged_reviews settled it (check_session_marker, refuse), or from a failure of that
	# step: no gate judged the item, so the record is reviewed again, at no attempt. The unmarked
	# state is saved at once, so that a review phase failing before its first save does not leave
	# the mark on disk for the round's requeue step to log again.
	if printf '%s' "$thread_state" | jq -e 'any(.reviews[]; .gate_item != null)' >/dev/null; then
		printf '%s' "$thread_state" | jq -r --arg round "$round" '.reviews[] | select(.gate_item != null)
			| "run-cycle: round \($round): review item \(.record) \(.gate_item.pointer) was not judged; the record waits for review again (attempt \(.attempts))"' >&2
		thread_state="$(printf '%s' "$thread_state" | jq -c '.reviews |= map(del(.gate_item))')" || return 1
		save_thread_state || return 1
	fi
	review_chunks="$(printf '%s' "$thread_state" | jq -c --argjson cap "$REVIEW_RECORDS_PER_SESSION" '
		reduce .reviews[] as $item ([];
			. as $chunks |
			([range(0;length) | select($chunks[.][0].worker==$item.worker and ($chunks[.]|length)<$cap)] | first) as $i |
			if $i==null then .+=[[$item]] else .[$i]+=[$item] end)')" || return 1
	review_demand="$(printf '%s' "$thread_state" | jq '.reviews|length')"
	review_demand_sessions="$(printf '%s' "$review_chunks" | jq length)"
	# A review session's name holds its number in the round, v<K>, and K stops at MAX_ROUND_REVIEWS
	# so that the name fits a session id (run-cycle.sh): the records past it wait for a later round.
	review_session_limit="$review_demand_sessions"
	if [ "$review_demand_sessions" -gt "$MAX_ROUND_REVIEWS" ]; then
		review_session_limit="$MAX_ROUND_REVIEWS"
		echo "run-cycle: round $round: $((review_demand_sessions-MAX_ROUND_REVIEWS)) review session(s) past v$MAX_ROUND_REVIEWS would not fit a session id; their records wait for a later round" >&2
	fi
	review_waves=0
	review_sessions=0
	review_reviewed=0
	review_rate_limited=0
	# The first transient model error class that stopped a review this round, or empty.
	review_model_stop=
	review_outside_puts=0
	review_wave_minutes='[]'
	# passed or failed once this round's check ran; not-checked when no wave could start. Each
	# round checks again: a failure stops this round's reviews only.
	review_isolation=not-checked
	review_out_of_time=false
	review_chunk_index=0
	while [ -z "${review_blocked-}" ] && [ "$review_out_of_time" = false ] &&
		[ "$review_chunk_index" -lt "$review_session_limit" ]; do
		review_minutes="$(review_minutes_left)"
		[ "$review_minutes" -ge "$MIN_REVIEW_MINUTES" ] || break
		if [ "$review_isolation" = not-checked ]; then
			if ! review_isolation_check; then
				review_isolation=failed
				break
			fi
			review_isolation=passed
		fi
		review_wave_dirs=
		review_wave_count=0
		review_wave_failed='[]'
		while [ "$review_chunk_index" -lt "$review_session_limit" ] && [ "$review_wave_count" -lt "$CTX_REVIEW_WORKERS" ]; do
			review_dir="$CTX_DATA_DIR/agent-sessions/$run_name.r${round}v$((review_chunk_index+1))"
			review_map="$(printf '%s' "$review_chunks" | jq -c --argjson i "$review_chunk_index" \
				'.[$i] | {worker:.[0].worker,records:map(.record),threads:.[0].threads}')" || return 1
			review_chunk_index=$((review_chunk_index+1))
			# The map names the worker, and the sessions already started in this wave run as the same
			# user: it is closed from the moment it is written.
			(umask 077 && printf '%s\n' "$review_map" >"$review_dir.review.json") || return 1
			chown 0:0 "$review_dir.review.json" && chmod 0600 "$review_dir.review.json" || return 1
			if ! review_inputs "$review_dir"; then
				echo "run-cycle: round $round: could not build the inputs of review ${review_dir##*/}; its $(printf '%s' "$review_map" | jq '.records|length') record(s) from $(printf '%s' "$review_map" | jq -r '.worker') count an attempt" >&2
				review_wave_failed="$(printf '%s\n' "$review_wave_failed" "$review_map" | jq -cs '.[0]+[.[1]]')"
				continue
			fi
			review_prompt "$review_dir.inputs" "$nonce"
			[ -z "${run_terminated-}" ] || return 1
			# Building the inputs takes time, so each session's limit is read from the clock as it
			# starts; below the floor, no further session starts and the rest wait.
			review_session_minutes="$(review_minutes_left)"
			if [ "$review_session_minutes" -lt "$MIN_REVIEW_MINUTES" ]; then
				review_out_of_time=true
				break
			fi
			if [ "$review_wave_count" -eq 0 ]; then
				review_waves=$((review_waves+1))
				review_wave_minutes="$(printf '%s' "$review_wave_minutes" | jq -c --argjson n "$review_session_minutes" '.+[$n]')"
			fi
			start_session "$review_dir" "$review_session_minutes" "$prompt" "$REVIEW_STOP_MINUTES" || return 1
			review_wave_dirs="$review_wave_dirs$review_dir
"
			review_sessions=$((review_sessions+1))
			review_wave_count=$((review_wave_count+1))
		done
		wait_sessions || return 1
		check_session_marker "after the review sessions"
		if [ -n "$marker_moved" ]; then
			return 1
		fi
		while IFS= read -r review_map; do
			[ -n "$review_map" ] || continue
			review_count_attempts "$review_map"
		done <<EOF
$(printf '%s' "$review_wave_failed" | jq -c '.[]')
EOF
		while IFS= read -r review_dir; do
			[ -n "$review_dir" ] || continue
			review_judged="$(judge_session "$review_dir" "")"
			review_status="$(printf '%s' "$review_judged" | jq '.status')"
			review_stop="$(printf '%s' "$review_judged" | jq -r '.stop')"
			review_stop_reason="$(printf '%s' "$review_judged" | jq -r '.stop_reason')"
			report_refused_session "$review_dir" "$review_status"
			review_answer="$(review_result "$review_dir")" || return 1
			report_unbalanced_wrappers "$review_dir"
			review_fields="$(jq -c --argjson result "$review_answer" '{threads,done:[],worker,records}+ $result' "$review_dir.review.json")" || return 1
			write_session_result "$review_dir" review "$review_status" "$review_fields" || return 1
			review_changes="$(record_changes "$review_dir.events.json")" || return 1
			review_name="${review_dir##*/}"
			round_changes="$(printf '%s\n' "$round_changes" "$review_changes" | jq -cs --arg s "$review_name" '.[0]+{($s):.[1]}')"
			round_written="$(printf '%s\n' "$round_written" "$review_changes" | jq -cs --arg s "$review_name" '.[0]+{($s):[.[1][].path]}')"
			while IFS= read -r review_write; do
				[ -n "$review_write" ] || continue
				if ! jq -e --arg p "$review_write" '.records|index($p)!=null' "$review_dir.review.json" >/dev/null; then
					echo "run-cycle: round $round: review $review_name wrote $review_write, which it was not given" >&2
					review_outside_puts=$((review_outside_puts+1))
				fi
			done <<EOF
$(printf '%s' "$review_changes" | jq -r '.[]|select(.changed)|.path')
EOF
			while IFS= read -r review_verdict; do
				[ -n "$review_verdict" ] || continue
				review_path="$(printf '%s' "$review_verdict" | jq -r '.record')"
				if ! printf '%s' "$review_changes" | jq -e --arg p "$review_path" 'any(.[]; .path==$p and .changed)' >/dev/null ||
					! review_shown="$(ctx --json record show "$review_path" 2>/dev/null)"; then
					review_bad_pointer="$(printf '%s' "$review_verdict" | jq -r '.evidence[0]')"
				else
					review_bad_pointer="$(printf '%s\n' "$review_verdict" "$review_shown" | jq -rs '.[1].data.cites as $cites | [.[0].evidence[] | select(. as $p | ($cites // [] | index($p)) == null)] | first // empty')"
				fi
				if [ -n "$review_bad_pointer" ]; then
					review_reason="$(printf '%s' "$review_verdict" | jq -r '.reason')"
					case "$review_reason" in settled | superseded) review_change=settle ;; *) review_change=update ;; esac
					round_gate_items="$(printf '%s' "$round_gate_items" | jq -c --arg thread "review:$review_name" --arg record "$review_path" --arg pointer "$review_bad_pointer" --arg change "$review_change" '.+[{thread:$thread,record:$record,pointer:$pointer,change:$change}]')"
				fi
			done <<EOF
$(printf '%s' "$review_answer" | jq -c '.verdicts[]|select(.verdict=="changed")')
EOF
			# A session the runner stopped, or one a transient model error stopped, says nothing about
			# the records it did not judge: they wait with no attempt counted.
			review_counts=true
			review_class=
			if [ "$review_stop" = terminated ]; then
				review_counts=false
			elif [ "$review_stop_reason" = error ]; then
				review_class="$({ last_model_message "$review_dir.events.json" || echo null; } | jq -r "$(error_class_def)"' error_class' || echo other)"
				case "$review_class" in overloaded | rate_limited | timeout | connection | server_error) review_counts=false ;; esac
			fi
			if [ -n "$review_class" ] && [ "$review_counts" = false ]; then
				[ -n "$review_model_stop" ] || review_model_stop="$review_class"
				if [ "$review_class" = rate_limited ]; then
					review_rate_limited=$((review_rate_limited+1))
					echo "run-cycle: round $round: review $review_name stopped by a rate limit; its $(printf '%s' "$review_answer" | jq '.missing|length') record(s) wait" >&2
				else
					echo "run-cycle: round $round: review $review_name stopped by a model error (errorClass $review_class); its $(printf '%s' "$review_answer" | jq '.missing|length') record(s) wait" >&2
				fi
			fi
			review_worker="$(jq -r '.worker' "$review_dir.review.json")"
			# A verdict ends the review, except a `changed` one that sent the cite gate an item: that
			# review waits for the item (`gate_item`), so that no exit before the gate judges it
			# loses the reviewer's change.
			thread_state="$(printf '%s\n' "$thread_state" "$review_answer" "$round_gate_items" | jq -cs --arg worker "$review_worker" --arg thread "review:$review_name" --argjson counts "$review_counts" '
				.[1] as $answer | .[2] as $items | .[0] |
				.reviews |= [ .[] | . as $review
					| ([$items[] | select(.thread==$thread and $review.worker==$worker and .record==$review.record)] | first) as $item
					| if $item != null then $review + {gate_item:($item|{thread,pointer})}
					elif $review.worker==$worker and any($answer.verdicts[]; .record==$review.record) then empty
					elif $review.worker==$worker and ($answer.missing|index($review.record)!=null) and $counts
					then .attempts+=1 else . end ]')"
			review_count="$(printf '%s' "$review_answer" | jq '.verdicts|length')"
			review_reviewed=$((review_reviewed+review_count))
			echo "run-cycle: round $round: review $review_name: $(jq '.records|length' "$review_dir.review.json") record(s): $(printf '%s' "$review_answer" | jq '[.verdicts[]|select(.verdict=="confirmed")]|length') confirmed, $(printf '%s' "$review_answer" | jq '[.verdicts[]|select(.verdict=="changed")]|length') changed, $(printf '%s' "$review_answer" | jq '.missing|length') without a verdict" >&2
		done <<EOF
$review_wave_dirs
EOF
		while IFS= read -r abandoned; do
			[ -n "$abandoned" ] || continue
			echo "run-cycle: round $round: review of $(printf '%s' "$abandoned" | jq -r '.record') from $(printf '%s' "$abandoned" | jq -r '.worker') abandoned after 2 attempts" >&2
		done <<EOF
$(printf '%s' "$thread_state" | jq -c '.reviews[]|select(.attempts>=2)')
EOF
		thread_state="$(printf '%s' "$thread_state" | jq -c '.reviews |= map(select(.attempts<2))')"
		save_thread_state || return 1
		# A transient model error would meet the next wave as well: the run's reviews end here.
		[ -z "$review_model_stop" ] || break
	done
	# The reviews still waiting for a review session as the phase ends, before the cross step and
	# the cite gate: a review waiting for its gate item is not counted, so neither is one the round's
	# requeue step puts back. report_waiting_reviews counts what waits at the end of the run.
	review_waiting="$(printf '%s' "$thread_state" | jq '[.reviews[]|select(.gate_item==null)]|length')"
	thread_state="$(printf '%s' "$thread_state" | jq -c --argjson n "$review_waiting" '.review_waiting = ((.review_waiting + [$n])[-4:])')"
	if printf '%s' "$thread_state" | jq -e '.review_waiting|length==4 and .[0]<.[1] and .[1]<.[2] and .[2]<.[3]' >/dev/null; then
		review_history="$(printf '%s' "$thread_state" | jq -r '.review_waiting|join(", ")')"
		echo "run-cycle: review backlog: $review_waiting review(s) waiting, grown in each of the last 3 rounds ($review_history)" >&2
	fi
	jq -nc --argjson demand "$review_demand" --argjson demand_sessions "$review_demand_sessions" --argjson waves "$review_waves" \
		--argjson sessions "$review_sessions" --argjson minutes "$review_wave_minutes" --argjson reviewed "$review_reviewed" \
		--argjson waiting "$review_waiting" --argjson limited "$review_rate_limited" --arg isolation "$review_isolation" \
		--argjson outside "$review_outside_puts" \
		'{demand_records:$demand,demand_sessions:$demand_sessions,waves:$waves,sessions_run:$sessions,wave_minutes:$minutes,reviewed:$reviewed,waiting_after:$waiting,rate_limited:$limited,outside_puts:$outside,isolation:$isolation}' \
		>"$CTX_DATA_DIR/agent-sessions/$run_name.r${round}.review-round.json" || return 1
	chown 0:0 "$CTX_DATA_DIR/agent-sessions/$run_name.r${round}.review-round.json" &&
		chmod 0600 "$CTX_DATA_DIR/agent-sessions/$run_name.r${round}.review-round.json" && save_thread_state || return 1
	echo "run-cycle: round $round: review demand $review_demand record(s) in $review_demand_sessions session(s); $review_sessions session(s) in $review_waves wave(s); $review_waiting review(s) waiting" >&2
}
