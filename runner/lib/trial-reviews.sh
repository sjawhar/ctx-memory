# shellcheck shell=sh disable=SC2154
# The thread trial's review reporting, which runner/thread-trial.sh sources from its trial library
# (/usr/local/lib/ctx-trial in the probe image, runner/lib in a checkout) after sessions.sh: each
# run's model turns, rate limits and input tokens a minute, each review session's verdicts beside
# its worker's, each review round's capacity and notes, and what judged each C3 record in run B.
# The scratch and output directories, the trial library and the functions run_results and
# record_at are the trial's; run-cycle.sh never sources this file.

# Each model turn of session $2, of kind $3, in run $1, from the session's events on standard input,
# one JSON line a turn: its time, its input tokens apart from its cache reads, and whether it ended
# in a rate limit as the runner counts one (error_class), with the answer's status and text.
session_turns() {
	jq -Rnc --arg run "$1" --arg session "$2" --arg kind "$3" "$(error_class_def)"'
		inputs | fromjson? | objects | select(.type? == "message_end" and .message.role? == "assistant") | .message
		| {run:$run,session:$session,kind:$kind,
		   time:(.timestamp | if type == "number" then . else null end),
		   usage:(.usage | type == "object"),
		   uncached:((.usage.input? // 0) + (.usage.cacheWrite? // 0)),
		   cache_read:(.usage.cacheRead? // 0),
		   rate_limited:(.stopReason == "error" and ((.stopDetails | objects | .type) // null) != "refusal"
		       and error_class == "rate_limited"),
		   errorStatus:(.errorStatus // null),errorMessage:(.errorMessage // null)}'
}

# Run $1's turns as one JSON object, from the turns the trial read ($scratch/turns.jsonl) and run
# $1's session results $2. A session's input a minute is over its own minutes, from its first turn
# to its last; uncached is `input` + `cacheWrite`, what the provider counts toward its
# input-tokens-a-minute limit. A 429's minute is the 60 seconds up to it, over every session of the
# run. A session with a result whose events were not read makes its kind's counts null (UNKNOWN)
# and the 429 list incomplete, never a lower count; a 429's minute sums are null too while such a
# session's interval (its result's started and ended, in seconds) overlaps that minute, or when the
# session has none.
run_turns() {
	turns_unread="$(printf '%s' "$2" | jq -c --arg run "$1" --rawfile read "$scratch/turns-read" '
		([$read | split("\n")[] | select(length > 0) | split("\t") | select(.[0] == $run) | .[1]]) as $seen
		| [.[] | select(.session | IN($seen[]) | not) | {session, kind: (.kind // "-"), started, ended}] | unique')"
	printf '%s' "$turns_unread" | jq -r --arg run "$1" '.[] | "thread-trial: run \($run): \(.session) has no readable events; its turns are UNKNOWN"' >&2
	jq -sc --arg run "$1" --argjson unread "$turns_unread" '
		def minute: .time / 60000 | floor;
		def median: sort | if length == 0 then null elif length % 2 == 1 then .[length / 2 | floor]
			else (.[length / 2 - 1] + .[length / 2]) / 2 end;
		def spread: {median: median, max: max};
		def unknown_kinds: reduce ($unread[].kind) as $kind (.; .[$kind] = null);
		def by_kind(f): group_by(.kind) | map({key: .[0].kind, value: f}) | from_entries | unknown_kinds;
		def unread_during($at): any($unread[]; (.started | type) != "number" or (.ended | type) != "number"
			or (.started * 1000 <= $at and (.ended + 1) * 1000 > $at - 60000));
		map(select(.run == $run)) as $turns
		| [$turns[] | select(.usage and .time != null)] as $used
		| ([$used | group_by(.session)[]
			| {kind: .[0].kind, minutes: ((map(minute) | max) - (map(minute) | min) + 1),
			   uncached: (map(.uncached) | add), cache_read: (map(.cache_read) | add)}
			| {kind, uncached_per_minute: (.uncached / .minutes | round),
			   cache_read_per_minute: (.cache_read / .minutes | round)}]) as $sessions
		| {turns_unread: [$unread[].session],
		   model_turns: ($turns | by_kind(length)),
		   rate_limited: ($turns | by_kind(map(select(.rate_limited)) | length)),
		   rate_limit_answers_complete: ($unread | length == 0),
		   rate_limit_answers: [$turns[] | select(.rate_limited) | .time as $at
			   | (if $at == null or unread_during($at) then {uncached_per_minute: null, total_per_minute: null}
				  else [$used[] | select(.time > $at - 60000 and .time <= $at)]
				  | {uncached_per_minute: (map(.uncached) | add // 0), total_per_minute: (map(.uncached + .cache_read) | add // 0)} end) as $sums
			   | {session, kind, time: (if $at == null then null else $at / 1000 | floor | todate end),
				  errorStatus, errorMessage} + $sums],
		   input_per_minute: ($sessions | by_kind({
			   uncached_per_minute: (map(.uncached_per_minute) | spread),
			   cache_read_per_minute: (map(.cache_read_per_minute) | spread)}))}' "$scratch/turns.jsonl"
}

# Each review session's verdicts in runs A, B and C, as $scratch/review-verdicts.tsv: from its
# result (a record it left missing has verdict none), beside its worker's record-review line
# ($scratch/reviews.jsonl); cited_after says, for a changed verdict, whether the record at the
# run's head cites all its evidence.
review_verdict_rows() {
	printf 'run\tsession\tworker\trecord\tworker_verdict\tverdict\treason\tevidence\tcited_after\n' >"$scratch/review-verdicts.tsv"
	: >"$scratch/review-verdicts.jsonl"
	for verdicts_run in A B C; do
		verdicts_results="$(run_results "$verdicts_run")"
		printf '%s' "$verdicts_results" | jq -c --arg run "$verdicts_run" --slurpfile reviews "$scratch/reviews.jsonl" '
			.[] | select(.kind == "review") | . as $result
			| ([$result.verdicts[]? | {record, verdict, reason, evidence: [.evidence[]? | strings]}]
			   + [$result.missing[]? | {record: (if type == "string" then . else .record end), verdict: "none", reason: "-", evidence: []}])[]
			| . as $verdict
			| {run: $run, session: $result.session, worker: ($result.worker // "-"), record: $verdict.record,
			   worker_verdict: ([$reviews[] | select(.valid and .run == $run and .session == $result.worker and .record == $verdict.record)
				   | "\(.verdict):\(.reason)"] | if length == 0 then "-" else join(";") end),
			   verdict: $verdict.verdict, reason: $verdict.reason, evidence: $verdict.evidence}' >>"$scratch/review-verdicts.jsonl"
	done
	while IFS= read -r verdicts_row; do
		verdicts_cites=null
		if [ "$(printf '%s' "$verdicts_row" | jq -r .verdict)" = changed ]; then
			verdicts_cites="$(record_at "$scratch/tree.git" "$(cat "$scratch/head-$(printf '%s' "$verdicts_row" | jq -r .run)")" \
				"$(printf '%s' "$verdicts_row" | jq -r .record)" | jq -c .cites)"
		fi
		printf '%s' "$verdicts_row" | jq -r --argjson cites "$verdicts_cites" \
			'[.run, .session, .worker, .record, .worker_verdict, .verdict, .reason,
			  (.evidence | if length == 0 then "-" else join(",") end),
			  (if $cites == null then "-" elif (.evidence | length) > 0 and all(.evidence[]; IN($cites[])) then "y" else "n" end)] | @tsv' >>"$scratch/review-verdicts.tsv"
	done <"$scratch/review-verdicts.jsonl"
}

# Each review round's capacity, from every <run>.r<R>.review-round.json, as
# $scratch/review-capacity.tsv in run, call and round order, and each note's acknowledgement, from
# every <run>.r<R>.notes.json, as $scratch/notes.tsv. Prints, as one JSON list, the round files
# whose review phase found its isolation check failing.
review_round_rows() {
	: >"$scratch/review-capacity.rows"
	printf 'run\tcall\tround\tdemand_records\tdemand_sessions\twaves\tsessions_run\twave_minutes\twaiting_after\trate_limited\tisolation\n' >"$scratch/review-capacity.tsv"
	printf 'run\tround_file\tthread\trecord\tpointer\tfor\tchange\tack\treason\tsession\n' >"$scratch/notes.tsv"
	rounds_failed='[]'
	for rounds_file in "$scratch"/runner-data/agent-sessions/trial-*.r*.review-round.json "$scratch"/runner-data/agent-sessions/trial-*.r*.notes.json; do
		[ -f "$rounds_file" ] || continue
		rounds_name="${rounds_file##*/}"
		rounds_run="${rounds_name#trial-}" rounds_run="${rounds_run%%[.]*}"
		case "$rounds_run" in A | B | C) ;; *) continue ;; esac
		case "$rounds_name" in
		*.review-round.json)
			# A round file's call is the task attempt its name carries (`.a<N>`, none for attempt 0).
			rounds_call="$(printf '%s' "$rounds_name" | sed -n 's/^trial-[ABC][.]a\([0-9]*\)[.]r.*/\1/p')" rounds_call="${rounds_call:-0}"
			rounds_round="$(printf '%s' "$rounds_name" | sed -n 's/.*[.]r\([0-9]*\)[.][a-z-]*[.]json$/\1/p')"
			jq -r --arg run "$rounds_run" --arg call "$rounds_call" --arg round "$rounds_round" '[$run, $call, $round, .demand_records, .demand_sessions,
				.waves, .sessions_run, ([.wave_minutes[]? | tostring] | if length == 0 then "-" else join(",") end), .waiting_after,
				.rate_limited, .isolation] | map(. // "-" | tostring) | @tsv' "$rounds_file" >>"$scratch/review-capacity.rows"
			if [ "$(jq -r .isolation "$rounds_file")" = failed ]; then
				rounds_failed="$(printf '%s' "$rounds_failed" | jq -c --arg name "$rounds_name" '. + [$name]')"
			fi
			;;
		*)
			jq -r --arg run "$rounds_run" --arg name "$rounds_name" '.[]? | [$run, $name, .thread, .record, .pointer, .for, .change, .ack,
				.reason, .session] | map(. // "-" | tostring) | @tsv' "$rounds_file" >>"$scratch/notes.tsv"
			;;
		esac
	done
	sort -t "$(printf '\t')" -k1,1 -k2,2n -k3,3n "$scratch/review-capacity.rows" >>"$scratch/review-capacity.tsv"
	printf '%s\n' "$rounds_failed"
}

# What judged each record in run B, as $scratch/c3-judging.json: the threads a worker session that
# finished normally (result status 0, judge_session's `finished`) was given, the cross and gate
# sessions (.r<R>x…, .r<R>g) that finished normally, the notes and failures of B's thread state as
# B ended ($scratch/final-state-B), and each note and review gate item of B's per-round notes
# files (<run>[.a<N>].r<R>.notes.json) with its acknowledgement, the session it was last handed to
# and its round's order ([N, R], N 0 for the first task attempt). Also the reviews run B dropped,
# as $scratch/reviews-dropped-B (reviews_dropped_b).
run_b_judging() {
	for judging_notes in "$scratch"/runner-data/agent-sessions/trial-B.*notes.json; do
		[ -f "$judging_notes" ] || continue
		jq -c --arg file "${judging_notes##*/}" '
			($file | capture("^trial-B([.]a(?<attempt>[0-9]+))?[.]r(?<round>[0-9]+)[.]notes[.]json$")) as $name
			| map(. + {order: [($name.attempt // "0" | tonumber), ($name.round | tonumber)]})' "$judging_notes"
	done | jq -cs 'add // []' >"$scratch/notes-handed-B"
	run_results B | jq -c --slurpfile state "$scratch/final-state-B" --slurpfile handed "$scratch/notes-handed-B" '
		{finished_threads: ([.[] | select(.kind != "cross" and .kind != "review" and .status == 0) | .threads[]?] | unique),
		 finished_cross: [.[] | select(.status == 0) | .session | select(test("[.]r[0-9]+(x[^.]*|g)$"))],
		 notes: $state[0].notes, failed: $state[0].failed, handed: $handed[0]}' >"$scratch/c3-judging.json"
	reviews_dropped_b >"$scratch/reviews-dropped-B"
}

# The records whose review run B dropped, as a JSON list: named by one of B's review maps
# (<run>.r<R>v<K>.review.json, which the runner writes for each review chunk before it builds the
# chunk's inputs, whether a session then runs or not, and which stay on the scratch), no longer
# listed in B's thread state as B ended, and with no B verdict other than none. The runner takes a
# record off its waiting reviews only for a verdict or after its attempts, so this is a review it
# gave up on: two sessions without a verdict, or two chunks whose inputs could not be built.
reviews_dropped_b() {
	for dropped_map in "$scratch"/runner-data/agent-sessions/trial-B*.r*v*.review.json; do
		if [ -f "$dropped_map" ]; then cat "$dropped_map"; fi
	done | jq -cs --slurpfile waiting "$scratch/reviews-waiting-B" --rawfile verdicts "$out/review-verdicts.tsv" '
		[$verdicts | split("\n")[1:][] | split("\t") | select(.[0] == "B" and (.[5] // "none") != "none") | .[3]] as $judged
		| [.[].records[]? | strings] | unique
		| map(select(IN($waiting[0][]) or IN($judged[]) | not))'
}

# Record $1's review_waiting_B: y while B's thread state still listed a review of it when B ended;
# abandoned when run B dropped its review (reviews_dropped_b); else n.
record_review_waiting() {
	if jq -e --arg record "$1" 'index($record) != null' "$scratch/reviews-waiting-B" >/dev/null; then
		echo y
	elif jq -e --arg record "$1" 'index($record) != null' "$scratch/reviews-dropped-B" >/dev/null; then
		echo abandoned
	else
		echo n
	fi
}

# Record $1's unjudged_B and settling_note_left_B, tab-separated, for its settling pointers $2 (a
# JSON list), from run_b_judging's file. unjudged_B is y when a note for the record naming one of
# its settling pointers still waited as B ended, or when the gate never judged a reviewer's change
# to it: one of the record's review gate items (thread `review:<session>`, which only the cite gate
# judges) in the latest round of B that had any ended with ack none in that round's notes file,
# and no B review gave the record a verdict other than none in a later round
# ($out/review-verdicts.tsv), as one does when the runner queues the review again; else n when a
# session of B acknowledged a settling note of the record (applied or declined in a notes file:
# the runner acknowledges a note only from a session that finished); else y when no finished
# worker was given a settling thread (the thread_key of a settling pointer or, for reach `cited`,
# a replayed thread of the record); else n. settling_note_left_B is, for each thread of those
# waiting notes, once, its failure sessions that finished normally as cross or gate sessions and
# that a notes file shows were handed one of them; summed; - for none.
record_judging() {
	jq -rn -L "$trial_lib" --arg record "$1" --argjson pointers "$2" --slurpfile judging "$scratch/c3-judging.json" \
		--rawfile settling "$out/settling.tsv" --rawfile threads "$scratch/threads" \
		--slurpfile record_threads "$scratch/record-threads.jsonl" --rawfile verdicts "$out/review-verdicts.tsv" '
		include "contract";
		$judging[0] as $b
		| ($threads | split("\n") | map(select(length > 0))) as $trial
		| ([$settling | split("\n")[1:][] | select(length > 0) | split("\t") | select(.[0] == $record)
			| if .[8] == "cited" then
				($record_threads[] | select(.record == $record) | .answer.data.threads[]?.thread_key | select(IN($trial[])))
			  elif .[4] != "-" then .[4] else empty end] | unique) as $settling_threads
		| [$b.notes[] | select(.ack == null and .record == $record and (.pointer | IN($pointers[])))] as $waiting
		| any($b.handed[]; .record == $record and (.pointer | IN($pointers[])) and (.ack | IN("applied", "declined"))) as $acknowledged
		| [$b.handed[] | select((.thread | strings | startswith("review:")) and .record == $record)] as $gate_items
		| ($gate_items | map(.order) | max) as $last_gate
		| [$verdicts | split("\n")[1:][] | split("\t") | select(.[0] == "B" and .[3] == $record and (.[5] // "none") != "none")
			| .[1] | capture("^trial-B([.]a(?<attempt>[0-9]+))?[.]r(?<round>[0-9]+)v") | [(.attempt // "0" | tonumber), (.round | tonumber)]] as $verdict_rounds
		| (any($gate_items[]; .order == $last_gate and .ack == "none")
			and (any($verdict_rounds[]; . > $last_gate) | not)) as $gate_lost
		| ([$waiting | group_by(.thread)[] | . as $thread_notes
			| ([$b.handed[] | . as $row | select(any($thread_notes[]; note_identity == ($row | note_identity)))
				| .session | strings] | unique) as $holders
			| ($b.failed[$thread_notes[0].thread // ""] | objects | .sessions // [])[]
			| select(IN($b.finished_cross[]) and IN($holders[]))] | length) as $left
		| [(if ($waiting | length) > 0 or $gate_lost then "y"
		    elif $acknowledged then "n"
		    elif any($settling_threads[]; IN($b.finished_threads[])) then "n" else "y" end),
		   (if $left > 0 then $left else "-" end)] | @tsv'
}
