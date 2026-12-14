# The disposition vocabulary of the runner, defined once and included by every program that reads
# or writes it: what identifies a note, the shapes of a record path and of a window id, the reasons
# a session may give for a message no record holds, how a ledger line spells the reason of a
# released thread or of a declined handoff, and the names a run gives its sessions, which the
# ledger, the thread state, the session results, the job log and the prompts carry. The strings
# here are the ones on disk, in the disposition ledger and the thread state, so a change here
# changes what the ledger holds and what counts as a complete line in it: what the runner keeps of
# a session's result line is never what it then ignores in the ledger as incomplete.

# Whether the input is the name of a session of execution $execution, in any task attempt of it:
# the execution's name, then `.a<N>` for a later attempt N from 1 to 99 (run-cycle.sh's run_name),
# then nothing (a cycle's session, or the runner's own requests), `-retry` (its fresh session),
# `.r<R>w<K>` (thread worker K of round R), `.r<R>v<K>` (review session K of round R),
# `.r<R>x[r]` (cross-thread step and its fresh session), `.r<R>g[r]` (cite gate and its fresh
# session), or `.c<K>`, `.c<K>r`, `.c<K>a` and `.c<K>b`
# (chunk K of a maintenance pass, its fresh session, and the two halves its records run again as
# when its time limit stopped it). $execution must be an execution's name, letters, digits, `_`
# and `-` starting with a letter or digit, or nothing is.
def session_name($execution):
	type == "string"
	and ($execution | type == "string" and test("^[A-Za-z0-9][A-Za-z0-9_-]*$"))
	and test("^" + $execution + "([.]a[1-9][0-9]?)?(-retry|[.]r[1-9][0-9]*(w[1-9][0-9]*|v[1-9][0-9]*|[xg]r?)|[.]c[1-9][0-9]*[rab]?)?$");

# The shape of the record path a disposition or a note names.
def record_path: type == "string" and test("^[A-Za-z0-9_][A-Za-z0-9_./-]{0,250}[.]md$");

# The lines of the input text that start outside every region a session wrapped as source text
# with nonce $nonce, from `<untrusted-source-text-$nonce …>` to `</untrusted-source-text-$nonce>`:
# a line inside one is the source's, so a verdict line there is not the session's. Only a tag
# with the nonce opens or closes a region, as the prompts say; a region left open runs to the end.
def unwrapped_lines($nonce):
	("<untrusted-source-text-" + $nonce) as $open
	| ("</untrusted-source-text-" + $nonce + ">") as $close
	| reduce split("\n")[] as $line ({depth: 0, lines: []};
		(if .depth == 0 then .lines += [$line] else . end)
		| .depth = reduce ([($line | indices($open)[] | {at: ., step: 1}),
				($line | indices($close)[] | {at: ., step: -1})] | sort_by(.at)[]) as $tag
			(.depth; [0, . + $tag.step] | max))
	| .lines[];

# The verdicts a worker's record-review line may give; a line with any other judges nothing.
def worker_review_verdicts: ["closed", "updated", "unchanged", "noted"];
def review_verdicts: ["confirmed", "changed"];
def review_reasons($verdict):
	if $verdict == "confirmed" then ["current", "unsettled", "conflict"]
	elif $verdict == "changed" then ["settled", "superseded", "held", "unconfirmed", "new-evidence"]
	else [] end;
def closed_status($type; $status):
	if $type == "commitment" then $status | IN("completed", "closed", "superseded")
	elif $type == "question" then $status | IN("answered", "closed", "superseded")
	elif $type == "decision" then $status | IN("superseded", "closed")
	elif $type == "meeting" then $status == "cancelled"
	elif $type == "metric" then $status == "superseded"
	else $status | IN("superseded", "closed") end;

# The shape of a window id, which names the window's ledger file `<window id>.jsonl`.
def window_id: type == "string" and test("^[0-9A-Za-z-]{1,64}$");

# What identifies a note: its origin thread, the record it changes, the pointer that proves the
# change, and the assigned new pointer it completes, null for a note without one.
def note_identity: [.thread, .record, .pointer, .for];

# The reasons a session gives for a message no record holds.
def worker_reasons: ["nothing-new", "not-a-record", "already-recorded"];
def worker_reason: type == "string" and IN(worker_reasons[]);

# The reasons the cross-thread step gives for a note it declines.
def decline_reasons: ["nothing-new", "not-a-record", "already-recorded", "unsupported", "conflict"];
def decline_reason: type == "string" and IN(decline_reasons[]);

# The ledger reason of a thread released for worker reason $reason.
def released_reason($reason): "released:" + $reason;

# The ledger reason of a handed-on pointer whose every note the cross-thread step declined, for
# the decline reasons in list $reasons.
def declined_reason($reasons): "handoff-declined:" + ($reasons | unique | join(","));

# Whether a ledger line's reason is one the runner writes: a worker reason, a released one, or a
# declined handoff's with one or more decline reasons.
def ledger_reason:
	type == "string" and (
		worker_reason
		or (startswith("released:") and (ltrimstr("released:") | worker_reason))
		or (startswith("handoff-declined:")
			and (ltrimstr("handoff-declined:") | split(",") | length > 0 and all(.[]; decline_reason))));
