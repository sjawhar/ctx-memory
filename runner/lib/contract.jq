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
# `.r<R>x[<K>][r]` (the cross-thread step's session for chunk K of the round's notes, no number
# for the first, and its fresh session), `.r<R>g[r]` (cite gate and its fresh
# session), `.t<K>` (ctx extract's call for the run's thread K), or `.c<K>`, `.c<K>r`, `.c<K>a`
# and `.c<K>b`
# (chunk K of a maintenance pass, its fresh session, and the two halves its records run again as
# when its time limit stopped it). $execution must be an execution's name, letters, digits, `_`
# and `-` starting with a letter or digit, or nothing is.
def session_name($execution):
	type == "string"
	and ($execution | type == "string" and test("^[A-Za-z0-9][A-Za-z0-9_-]*$"))
	and test("^" + $execution + "([.]a[1-9][0-9]?)?(-retry|[.]r[1-9][0-9]*(w[1-9][0-9]*|v[1-9][0-9]*|x([2-9]|[1-9][0-9]+)?r?|gr?)|[.]t[1-9][0-9]*|[.]c[1-9][0-9]*[rab]?)?$");

# The shape of the record path a disposition or a note names.
def record_path: type == "string" and test("^[A-Za-z0-9_][A-Za-z0-9_./-]{0,250}[.]md$");

# The source-text wrappers a session wrote with nonce $nonce in the input text. An open tag is
# `<untrusted-source-text-$nonce` and a close tag exactly `</untrusted-source-text-$nonce>`; each
# close tag closes the last open tag not yet closed, as brackets do. `regions` are the closed
# wrappers, as [line of the open tag, line of the close tag]. `unmatched` counts what hides
# nothing: the open tags no close tag closes, the close tags with no open tag to close, and the
# near-misses, `</untrusted-source-text-$nonce` followed by anything but `>`, which close nothing.
def source_wrappers($nonce):
	("<untrusted-source-text-" + $nonce) as $open
	| ("</untrusted-source-text-" + $nonce + ">") as $close
	| ((indices("</untrusted-source-text-" + $nonce) | length) - (indices($close) | length)) as $near
	| [split("\n") | to_entries[] | .key as $line | .value
		| ((indices($open)[] | {line: $line, at: ., open: true}),
			(indices($close)[] | {line: $line, at: ., open: false}))]
	| sort_by(.line, .at)
	| reduce .[] as $tag ({open: [], regions: [], closes: 0};
		if $tag.open then .open += [$tag.line]
		elif (.open | length) > 0 then .regions += [[.open[-1], $tag.line]] | .open |= .[:-1]
		else .closes += 1 end)
	| {regions, unmatched: ((.open | length) + .closes + $near)};

# The lines of the input text that start outside every closed source-text wrapper with nonce
# $nonce (source_wrappers): a line after a wrapper's open tag, up to the line of its close tag, is
# the source's, so a verdict line there is not the session's. Only a tag with the nonce opens or
# closes a wrapper, as the prompts say, and a wrapper that does not close hides nothing.
def unwrapped_lines($nonce):
	source_wrappers($nonce).regions as $regions
	| split("\n") | to_entries[] | .key as $line
	| select(all($regions[]; $line <= .[0] or $line > .[1]))
	| .value;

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

# What identifies a note of the earlier thread mode: its origin thread, the record it changes,
# the pointer that proves the change, and the assigned new pointer it completes, null for a note
# without one. The trial driver's reads of that mode's runs use it.
def note_identity: [.thread, .record, .pointer, .for];

# The reasons a session gives for a message no record holds.
def worker_reasons: ["nothing-new", "not-a-record", "already-recorded"];
def worker_reason: type == "string" and IN(worker_reasons[]);

# The reasons the earlier thread mode's cross-thread step gave for a note it declined, which a
# `handoff-declined:` ledger line written then names.
def decline_reasons: ["nothing-new", "not-a-record", "already-recorded", "context-only", "unsupported", "conflict"];
def decline_reason: type == "string" and IN(decline_reasons[]);

# The ledger reason of a thread released for worker reason $reason.
def released_reason($reason): "released:" + $reason;

# Whether a ledger line's reason is one the runner writes or wrote: a worker reason, a released
# one, or an earlier thread mode's declined handoff with one or more decline reasons.
def ledger_reason:
	type == "string" and (
		worker_reason
		or (startswith("released:") and (ltrimstr("released:") | worker_reason))
		or (startswith("handoff-declined:")
			and (ltrimstr("handoff-declined:") | split(",") | length > 0 and all(.[]; decline_reason))));
