# shellcheck shell=sh disable=SC2034,SC2154
# What each trial session read, from the rows reads.jq gives: the hashes that keep a search query
# out of the reports, which session must hold a resolve row, and the reports themselves
# (reads.tsv, c3-reads.tsv and the UNKNOWN classification). thread-trial.sh sources this file
# beside reads.jq and keeps the session enumeration and the extraction of its own.

# {"<query>": "<sha256 hex>"} for the queries file $1 holds, one JSON string a line, written to
# file $2 as reads.jq's reads takes it: jq has no hash function. The file, not an argument, keeps
# the queries out of the command line other users read in /proc.
hash_queries() {
	while IFS= read -r query_json; do
		query_hash="$(printf '%s\n' "$query_json" | jq -j . | sha256sum | cut -c1-64)"
		printf '{%s:"%s"}\n' "$query_json" "$query_hash"
	done <"$1" | jq -sc 'add // {}' >"$2"
}

# Whether session $1, of kind $2, must hold a resolve row: a worker, a review and a cross chunk
# each resolve the pointer of what they write, so no resolve row means their reads are not known.
# A cite gate (`.r<N>g`) judges the notes a chunk left uncited and may correctly resolve nothing.
# Every session is read either way, for the resolves it did run, its record shows and its threads.
read_session_resolves() {
	case "$2" in
	worker | review) printf 'true\n' ;;
	*)
		case "${1##*.}" in
		r[1-9]*w[1-9]* | r[1-9]*v[1-9]* | r[1-9]*x | r[1-9]*x[1-9]* | r[1-9]*xr | r[1-9]*x[1-9]*r)
			printf 'true\n' ;;
		*) printf 'false\n' ;;
		esac ;;
	esac
}

# Whether any event file of a session holds an event at all: a session whose capture was lost, or
# whose capture holds nothing, read nothing this trial can see, which is never the same as
# reading nothing. Its event files are the arguments.
session_has_events() {
	for events_file do
		case "$events_file" in
		*.gz) [ -z "$(gzip -dc -- "$events_file" 2>/dev/null | head -c 1)" ] || return 0 ;;
		*) [ ! -s "$events_file" ] || return 0 ;;
		esac
	done
	return 1
}

# The read reports of the trial, from $scratch/reads.jsonl, $scratch/read-sessions.jsonl and
# $scratch/read-failures.jsonl, which the extraction wrote: reads.tsv, c3-reads.tsv when the trial
# was given a settling map, and reads_unknown, which write_summary prints. Each report is printed
# as it is complete, as the trial's other reports are.
write_read_reports() {
	# A row's thread is the pointer the session asked with; `ctx thread --json` names its thread's
	# key, as the settling map reads it, so the row can be compared with settling.tsv's thread_key. A
	# thread whose key ctx does not give is left out of the row and makes its session UNKNOWN below.
	jq -r 'select(.thread != null) | .thread' "$scratch/reads.jsonl" | sort -u >"$scratch/read-threads"
	: >"$scratch/read-thread-keys.jsonl"
	while IFS= read -r pointer; do
		if ctx thread --json "$pointer" >"$scratch/read-thread-answer" 2>/dev/null; then
			jq -c --arg pointer "$pointer" '.data.threads[0].thread_key | strings | {($pointer): .}' \
				"$scratch/read-thread-answer" >>"$scratch/read-thread-keys.jsonl" 2>/dev/null || :
		fi
	done <"$scratch/read-threads"
	jq -c --slurpfile keys "$scratch/read-thread-keys.jsonl" '(($keys | add) // {}) as $key
	    | if .thread == null then . elif $key[.thread] != null then .thread = $key[.thread]
	      else .thread = null | .thread_unmapped = true end' "$scratch/reads.jsonl" >"$scratch/reads-keyed.jsonl"
	mv "$scratch/reads-keyed.jsonl" "$scratch/reads.jsonl"
	printf 'run\tsession\tkind\tcall\tcommand\targs\tresult\tpointers\tfailed\tthread\tpaths\n' >"$scratch/reads.tsv"
	jq -r 'def list: if length == 0 then "-" elif length > 50 then .[:50] + ["(+\(length - 50))"] | join(",") else join(",") end;
	    [.run, .session, .kind, (.call|tostring), .command, (.args|list), .result, (.pointers|list),
	     (.failed | map("\(.pointer) (\(.error))") | list), (.thread // "-"), (.paths|list)]
	    | @tsv' "$scratch/reads.jsonl" >>"$scratch/reads.tsv"
	mv "$scratch/reads.tsv" "$out/reads.tsv"
	print_block reads.tsv
	if [ -f "$scratch/map" ]; then
		printf 'run\trecord\tpointer\tread_by\tthread_read_by\tshown_by\tfound_by\treviewed_by\n' >"$scratch/c3-reads.tsv"
		jq -rn --slurpfile reads "$scratch/reads.jsonl" --slurpfile reviews "$scratch/reviews.jsonl" \
			--rawfile map "$scratch/map" --rawfile settling "$out/settling.tsv" '
	        def list: unique | if length == 0 then "-" else join(",") end;
	        ([$settling | split("\n")[1:][] | select(length > 0) | split("\t")]) as $settling_rows
	        | ($settling_rows | map({key: .[1], value: .[4]}) | from_entries) as $keys
	        | [$settling_rows[] | select(.[2] == "y" and .[5] == "y") | .[1]] as $whole_thread
	        | ($map | split("\n")) as $map_rows
	        | ["A", "B", "C"][] as $run
	        | [$reads[] | select(.run == $run)] as $rows
	        | $map_rows[] | select(length > 0) | split("\t") as [$record, $pointer]
	        | [$run, $record, $pointer,
	           ([$rows[] | select(any(.pointers[]; . == $pointer)) | .session] | list),
	           ([$rows[] | select(.result == "ok" and .thread != null and .thread == $keys[$pointer]
	               and (.pointers | length) == 0 and any($whole_thread[]; . == $pointer)) | .session] | list),
	           ([$rows[] | select(.command == "record show" and (.result | IN("ok", "cut")) and any(.args[]; . == $record))] as $shows
	            | [$shows[] | select(.result == "ok") | .session] as $whole
	            | [$shows[] | .session | if IN($whole[]) then . else . + "(cut)" end] | list),
	           ([$rows[] | select((.command == "search" or .command == "open") and any(.paths[]; . == $record)) | .session] | list),
	           ([$reviews[] | select(.run == $run and .valid and .record == $record) | .session] | list)]
	        | @tsv' >>"$scratch/c3-reads.tsv"
		mv "$scratch/c3-reads.tsv" "$out/c3-reads.tsv"
		print_block c3-reads.tsv
	fi
	# A `part` row is a part of a long answer (reads.jq): it reads nothing, and the call that
	# completes the answer reads it, so it leaves what its session read known.
	jq -nc --slurpfile sessions "$scratch/read-sessions.jsonl" --slurpfile reads "$scratch/reads.jsonl" \
		--slurpfile failures "$scratch/read-failures.jsonl" '
	    $sessions[] | .resolve_required as $resolve_required | .has_events as $has_events
	    | .run as $run | .session as $session
	    | [$reads[] | select(.run == $run and .session == $session)] as $rows
	    | [$rows[] | select(.command | startswith("resolve"))] as $resolves
	    | [$resolves[] | .result | select(IN("ok", "partial", "part") | not)] as $unread
	    | [$rows[] | select(.input != null and .result != "ok") | .result] as $inputs_unread
	    | if ($has_events | not) then {run: $run, session: $session, why: "has no events"}
	      elif any($failures[]; .run == $run and .session == $session) then {run: $run, session: $session, why: "has events the reads program could not read"}
	      elif ($resolves | length) == 0 and $resolve_required then {run: $run, session: $session, why: "has no resolve row"}
	      elif ($inputs_unread | length) > 0 then {run: $run, session: $session, why: "has an input read that ended \($inputs_unread | unique | join(", "))"}
	      elif ($unread | length) > 0 then {run: $run, session: $session, why: "has a resolve that ended \($unread | unique | join(", "))"}
	      elif any($rows[]; .result == "malformed") then {run: $run, session: $session, why: "has a read that ended malformed"}
	      elif any($rows[]; .command == "record show" and .result == "cut") then {run: $run, session: $session, why: "has a cut record show"}
	      elif any($rows[]; .thread_unmapped == true) then {run: $run, session: $session, why: "has a thread read whose key ctx thread did not give"}
	      else empty end' | jq -sc 'unique' >"$scratch/reads-unknown.json"
	reads_unknown="$(jq -c '. as $all | reduce ("A", "B", "C") as $run ({}; .[$run] = ([$all[] | select(.run == $run) | .session] | unique))' "$scratch/reads-unknown.json")"
	jq -r '.[] | "thread-trial: reads: \(.session) \(.why); what it read is UNKNOWN"' "$scratch/reads-unknown.json" >&2
}
