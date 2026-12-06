# The disposition vocabulary of the runner, defined once and included by every program that reads
# or writes it: what identifies a note, the reasons a session may give for a message no record
# holds, and how a ledger line spells the reason of a released thread or of a declined handoff.
# The strings here are the ones on disk, in the disposition ledger and the thread state, so a
# change here changes what the ledger holds and what counts as a complete line in it.

# The shape of the record path a disposition or a note names.
def record_path: type == "string" and test("^[A-Za-z0-9_][A-Za-z0-9_./-]{0,250}[.]md$");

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
