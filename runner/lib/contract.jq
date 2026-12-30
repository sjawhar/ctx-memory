# The disposition vocabulary of the runner, defined once and included by every program that reads
# or writes it: the shapes of a record path, of a window id, of a window id as the server mints
# one and of a thread key, the reasons a session may give for a message no record holds, how a
# ledger line spells the reason of a released thread or of a declined handoff, the names a run
# gives its sessions, which the ledger, the thread state, the session results, the job log and the
# prompts carry, and how thread mode's `ctx extract` lines are read. The strings here are the ones
# on disk, in the disposition ledger and the thread state, so a change here changes what the
# ledger holds and what counts as a complete line in it: what the runner keeps of a session's
# result line is never what it then ignores in the ledger as incomplete.

# Whether the input is the name of a session of execution $execution, in any task attempt of it:
# the execution's name, then `.a<N>` for a later attempt N from 1 to 99 (run-cycle.sh's run_name),
# then nothing (a cycle's session, or the runner's own requests), `-retry` (its fresh session),
# `.t<K>` (ctx extract's call for the run's thread K), or `.c<K>`, `.c<K>r`, `.c<K>a` and `.c<K>b`
# (chunk K of a maintenance pass, its fresh session, and the two halves its records run again as
# when its time limit stopped it). $execution must be an execution's name, letters, digits, `_`
# and `-` starting with a letter or digit, or nothing is.
def session_name($execution):
	type == "string"
	and ($execution | type == "string" and test("^[A-Za-z0-9][A-Za-z0-9_-]*$"))
	and test("^" + $execution + "([.]a[1-9][0-9]?)?(-retry|[.]t[1-9][0-9]*|[.]c[1-9][0-9]*[rab]?)?$");

# The `message_end` lines of execution $execution's `ctx extract` calls, from an array of a job
# log's JSON objects: one a model call, and one cost-0 line for a thread that made none, each
# naming its thread and its session, a name session_name takes for the execution. Every other
# line, and a line that names no such session, is left out.
def extract_lines($execution):
	map(select(.type == "message_end" and (.thread | type) == "string" and (.session | session_name($execution))));

# Whether a `message_end` line is a model call: every line but a skipped or filtered thread's
# cost-0 line, so an `error` line is one.
def model_call: .message.stopReason | IN("skipped", "filtered") | not;

# The sum of the costs of an array of `message_end` lines, and of their seconds: null, never a
# zero, when a line has no cost or no duration_ms.
def cost_sum: if all(.[]; (.cost | type) == "number") then map(.cost) | add // 0 else null end;
def seconds_sum:
	if all(.[]; (.duration_ms | type) == "number" and .duration_ms >= 0)
	then (map(.duration_ms) | add // 0) / 1000 else null end;

# The shape of the record path a disposition or a note names.
def record_path: type == "string" and test("^[A-Za-z0-9_][A-Za-z0-9_./-]{0,250}[.]md$");

# Whether a line of the thread trial's settling map is `<record path><TAB><pointer>`, with, when
# $joined is true, an optional field `joined`, as trial/c3-private.txt's lines may have, and
# then an optional last field `expect=<status>[,<status>]...`, the statuses its record may end in.
def settling_line($joined):
	split("\t")
	| (.[2:] | if $joined and .[0] == "joined" then .[1:] else . end) as $rest
	| length >= 2
	and (.[0] | record_path)
	and (.[1] | test("^[a-z][a-z0-9+.-]*:[^[:space:]]{1,2000}$"))
	and ($rest == [] or (($rest | length) == 1 and ($rest[0] | test("^expect=[a-z_]+(,[a-z_]+)*$"))));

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

# The shape of a window id, which names the window's ledger file `<window id>.jsonl`.
def window_id: type == "string" and test("^[0-9A-Za-z-]{1,64}$");

# The shape of a window id as the server mints one: a `%Y%m%dT%H%M%SZ` timestamp, `-` and four
# hexadecimal digits. Thread mode takes a thread's coverage from `ctx extract` only in this shape.
# `\A` and `\z` anchor it to the whole string: jq's `$` also matches before a trailing newline.
def minted_window_id: type == "string" and test("\\A[0-9]{8}T[0-9]{6}Z-[0-9A-Fa-f]{4}\\z");

# The window thread $key's ledger entry covers once its `ctx extract` ended, from an array of
# that extract's JSON lines: the `covered_through` of the thread's one `extract_end` line, when it
# is a window id as the server mints one; null when the thread printed no such line or more than
# one, or one whose `covered_through` has another shape (null for a held thread or a unit that
# covers no window). Thread mode's runner moves the marker by it (threads.sh, extract_thread), and
# the trial counts a thread done when it is a window.
def extract_covered($key):
	[.[] | select(.type == "extract_end" and .thread == $key)]
	| if length == 1 and (.[0].covered_through | minted_window_id) then .[0].covered_through else null end;

# The readings a run gives its threads, from an array of its JSON lines: thread mode prints an
# `extract_again` line where it starts to read the held threads of a page once more, so a thread
# has at most one `extract_end` line in each reading, and extract_covered judges each alone.
def readings:
	reduce .[] as $line ([[]]; if $line.type == "extract_again" then . + [[]] else .[-1] += [$line] end);

# The shape of a thread key that thread mode passes to `ctx extract`, one argument a key, and the
# one `ctx extract` takes: a scheme of a lowercase letter, then lowercase letters, digits, `+`,
# `.` or `-`; `:`; then 1 to 2,000 characters, none of them white space or a control character.
# `\A` and `\z` anchor it to the whole string: jq's `$` also matches before a trailing newline.
# The cases `tests/support/thread_keys.rs` lists hold it and `ctx extract`'s key check to the same
# answers.
def thread_key: type == "string" and test("\\A[a-z][a-z0-9+.-]*:[^[:space:]\\p{Cc}]{1,2000}\\z");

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
