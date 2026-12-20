# shellcheck shell=sh disable=SC2154
# The ingest runner's disposition ledger and marker, which run-cycle.sh sources from the directory
# lib beside it after its checks, for both of its modes: the marker read before a session and
# checked after it, a cycle's window-result lines, the ledger lines the runner writes and the
# completeness it reads back, and the moves that take the marker past the windows the ledger
# covers; and job_ctx, which bounds each ctx call the runner makes around its sessions by the
# job's timeout. Its jq programs include runner_lib's contract.jq for the disposition vocabulary. The
# settings and state it reads beyond its own (runner_lib, CTX_DATA_DIR, AGENT_USER, pending,
# session_dir, nonce) are the entrypoint's, set before it calls these functions, and so is
# ledger_dir for a caller that does not set it with prepare_disposition_ledger; a check of this
# file alone cannot see them, so it leaves SC2154 out.

# Runs `ctx "$@"`, and when the job has a timeout (CTX_JOB_TIMEOUT_SECONDS, counted from
# job_started_at) ends it with `timeout --foreground` once the job is 30 seconds from that timeout.
# The client sends a read, a guarded write or an advance to a named window again for up to 15
# minutes while no server copy answers, as during a restart: longer than the job keeps for its work
# after a session (JOB_RESERVE_SECONDS). So the runner, not the platform, ends such a call: it fails
# with status 124, its caller prints its failure line, and the runner exits in time for
# `ctx lease run` to give its lease up. A call made with no time left fails at once, with 124.
# `--foreground` keeps the call in the runner's process group, which `ctx lease run` kills.
job_ctx() {
	if [ -z "${CTX_JOB_TIMEOUT_SECONDS-}" ]; then
		ctx "$@"
		return
	fi
	job_end_seconds=30
	job_ctx_left=$((job_started_at + CTX_JOB_TIMEOUT_SECONDS - job_end_seconds - $(date +%s)))
	if [ "$job_ctx_left" -le 0 ]; then
		echo "run-cycle: ctx $* not started: the job is $job_end_seconds s or less from its timeout" >&2
		return 124
	fi
	job_ctx_status=0
	timeout --foreground "$job_ctx_left" ctx "$@" || job_ctx_status=$?
	if [ "$job_ctx_status" -eq 124 ]; then
		echo "run-cycle: ctx $* ended after $job_ctx_left s, $job_end_seconds s before the job's timeout" >&2
	fi
	return "$job_ctx_status"
}

# No session moves the marker or records a page: after a cycle's session the runner moves the
# marker itself, only past what the disposition ledger covers (pass_listed_windows), and a
# maintenance pass handles no window at all. A session has no shell and no tool that moves the
# marker, and this is the check behind that rule: `ctx marker show` prints the marker with the page
# recorded of the window after it, and is read right before each session (read_marker_before)
# and again once it has ended (check_session_marker for a cycle's session). A session that changed
# either fails the job, and marker_moved keeps it from a fresh session. The wait for the server
# reads the marker before this, and reads nothing else.
marker_before=
read_marker_before() {
	if marker_before="$(job_ctx marker show --json)"; then
		:
	else
		marker_status=$?
		printf '%s\n' "$marker_before" >&2
		if [ -n "$pass" ]; then
			echo "run-cycle: ctx marker show failed before the $pass pass (exit $marker_status)" >&2
		else
			echo "run-cycle: ctx marker show failed before the session (exit $marker_status)" >&2
		fi
		exit "$marker_status"
	fi
}

# Reads the marker and its page again once a cycle's session has ended ($1 says
# when, as read_marker_window takes it), and fails the job if either is not where
# read_marker_before found it: a session that moved the marker passed messages no ledger line
# covers. A read that fails stops the job with its own status, and an answer that is not JSON
# with status 1.
marker_moved=
check_session_marker() {
	if marker_after="$(job_ctx marker show --json)"; then
		:
	else
		marker_status=$?
		printf '%s\n' "$marker_after" >&2
		echo "run-cycle: ctx marker show failed $1 (exit $marker_status)" >&2
		exit "$marker_status"
	fi
	if ! marker_now="$(printf '%s' "$marker_after" | jq -cS '.data | objects')" || [ -z "$marker_now" ]; then
		echo "run-cycle: could not read the marker ctx marker show answered $1" >&2
		exit 1
	fi
	if [ "$marker_now" != "$(printf '%s' "$marker_before" | jq -cS '.data | objects')" ]; then
		echo "run-cycle: the session moved the marker, which only the runner moves" >&2
		[ "$status" -ne 0 ] || status=1
		marker_moved=1
	fi
}

# The disposition ledger, `$ledger_dir/<window id>.jsonl` on the share (docs/deployment.md, "The
# disposition ledger"), says what came of each message a cycle's session was handed: the record
# that holds what it carries, or the reason none does. It is the runner's, root's and closed to
# every session, and the marker moves only past a window each of whose listed messages has a line
# in it. A line holds pointers, a record path, a fixed word and names, never anything a message
# said.

# Each `window-result <compact JSON>` line of every model message in the capture $1 of a session
# that stopped as $2 says (judge_session's "stop"), in order, as one line of compact JSON each:
# {"text": <the line after `window-result `>, "saved": [<record path>…], "final": <true or
# false>}. A message's lines are read as last_answer_line reads them (answer_lines_def), but only
# those outside every closed source-text wrapper with nonce $3 (contract.jq's unwrapped_lines):
# a line inside one is text the session quoted from a message, never its own report. "saved"
# lists, sorted, each path a write the server took (accepted_changes_def) named after the session's
# previous such line and before this one: for the first such line of a message, the writes that
# returned after the previous message that held one and before this message ended; for a later
# line of the same message, none, since no write returns between two lines of one message. So a
# line counts only the writes made since the session's last report, not a record it wrote for an
# earlier window. "final" is true only for the last line of the last message of a session that
# finished, when that line is the message's last.
window_result_lines() {
	jq -Rnc -L "$runner_lib" --arg stop "$2" --arg nonce "$3" 'include "contract";'"$(answer_lines_def)""$(accepted_changes_def)"'
		reduce (inputs | fromjson? | objects) as $event ({saved: {}, messages: []};
			if $event.type == "tool_execution_end" then
				.saved += ([$event | accepted_changes | {key: .path, value: true}] | from_entries)
			elif $event.type == "message_end" and ($event.message | type) == "object"
				and $event.message.role == "assistant" then
				($event.message | answer_lines(split("\n")[]) | last) as $last_line
				| ($event.message | answer_lines(unwrapped_lines($nonce))) as $lines
				| [$lines | to_entries[] | select(.value | startswith("window-result "))] as $found
				| .messages += [{last: (($lines | length) - 1), closing: (($lines | last) == $last_line),
					found: $found, saved: (if ($found | length) > 0 then .saved | keys else [] end)}]
				| if ($found | length) > 0 then .saved = {} else . end
			else . end)
		| .messages | (length - 1) as $last
		| to_entries[] | .key as $index | .value as $message
		| $message.found | to_entries[] | .key as $nth | .value
		| {text: (.value | ltrimstr("window-result ")), saved: (if $nth == 0 then $message.saved else [] end),
			final: ($stop == "finished" and $index == $last and $message.closing and .key == $message.last)}' "$1"
}

# The dispositions the session whose capture is $1.events.json reported for pending answer $2, as
# one line of compact JSON, {"windows":[{"window":<id>,"dispositions":[{"record":<path> or
# "reason":<word>,"pointers":[<pointer>…],"line":<n>}]}]}, from its window-result lines
# (window_result_lines, with stop word $3 and nonce $4), in order. A session writes one as soon as
# a window's writes land, and its final answer ends with one. What is kept: the windows the
# pending answer lists, the pointers of each disposition that it lists for its window
# (`listed_pointers`), and a disposition that names either one of contract.jq's worker_reasons or
# a path of a record path's shape (contract.jq's record_path), in a window of a window id's shape
# (window_id). The last line of a final answer counts such a path as it always has, and
# drop_missing_records checks it; any other line counts it only when a write of that record that
# the server took returned since the session's previous line ("saved"): a record an earlier
# session wrote, or this session wrote for another window, exists whatever this window's write
# did, so drop_missing_records alone cannot tell that the write landed before the time limit. The
# entries that name one window, from all the lines, are read as that window's one list of
# dispositions, in order, and a pointer may be named in more than one of them; first_dispositions
# keeps only its first, once drop_missing_records has left out what names no record, and "line",
# the place of the line a disposition came from, lets it tell a line that repeats an earlier one.
# A line that is not one JSON value gives nothing, and no line answers {"windows":[]}.
window_result() {
	{
		printf '%s\n' "$2"
		window_result_lines "$1.events.json" "$3" "$4"
	} | jq -cs -L "$runner_lib" '
		include "contract";
		.[0] as $pending
		| ([$pending.data.windows[]? | objects
			| select(.window | window_id)
			| {key: .window, value: [.listed_pointers[]? | strings]}] | from_entries) as $listed
		| {windows: [[.[1:] | to_entries[] | .key as $line | .value as $read
			| [$read.text | try fromjson catch null] | (if length == 1 then .[0] else null end) | objects
			| .windows[]? | objects
			| .window as $window
			| select(($window | type) == "string" and ($listed | has($window)))
			| $listed[$window] as $allowed
			| {window: $window, dispositions: [.dispositions[]? | objects
				| (if (.record | record_path) and (has("reason") | not)
						and ($read.final == true or (.record | IN($read.saved[]?))) then {record}
					elif (.reason | worker_reason) and (has("record") | not) then {reason}
					else empty end)
					+ {pointers: [.pointers[]? | strings | select(IN($allowed[]))], line: $line}
				| select(.pointers | length > 0)]}]
			| group_by(.window)[]
			| {window: .[0].window, dispositions: map(.dispositions[])}]}' 2>/dev/null ||
		printf '%s\n' '{"windows":[]}'
}

# The record paths of JSON list $1 that the server does not hold, as a JSON list: `ctx record show
# <path>` is asked once for each distinct path, in sorted order, and one that does not exit 0 names
# no record. Each kind of result filters its own entries against this list.
missing_records() {
	missing='[]'
	for record in $(printf '%s' "$1" | jq -r '[.[] | strings] | unique[]'); do
		if ! job_ctx record show "$record" --json >/dev/null 2>&1; then
			missing="$(printf '%s' "$missing" | jq -c --arg record "$record" '. + [$record]')"
		fi
	done
	printf '%s\n' "$missing"
}

# Result $1, in window_result's shape, without each disposition whose record the server does not
# hold (missing_records), so the messages it was given for have no disposition yet.
drop_missing_records() {
	missing="$(missing_records "$(printf '%s' "$1" | jq -c '[.windows[].dispositions[].record]')")"
	printf '%s\n' "$1" "$missing" | jq -cs '
		.[1] as $missing | .[0] | .windows |= map(.dispositions |= map(select((.record // "") | IN($missing[]) | not)))'
}

# Result $1, in window_result's shape, with each pointer only in the first of its window's
# dispositions that names it: each later naming is left out, with one line on standard error,
# `run-cycle: window <id>: pointer named twice: <pointer>`, unless it gives the same record or
# reason from a later line than the first, as a final answer does that repeats a line the session
# wrote once the window's writes landed; such a repetition is left out with no line. It runs
# after drop_missing_records, so a first naming whose record the server does not hold leaves the
# pointer to a later one. What it answers holds no "line".
first_dispositions() {
	kept_windows="$(printf '%s' "$1" | jq -c '
		def first_dispositions:
			.window as $window
			| reduce .dispositions[] as $disposition ({seen: {}, dispositions: [], repeated: []};
				($disposition | {record, reason}) as $gives
				| (reduce $disposition.pointers[] as $pointer ({seen: .seen, pointers: [], repeated: .repeated};
					if .seen | has($pointer) then
						if .seen[$pointer].gives == $gives and .seen[$pointer].line != $disposition.line then .
						else .repeated += [{window: $window, pointer: $pointer}] end
					else .seen[$pointer] = {gives: $gives, line: $disposition.line} | .pointers += [$pointer] end)) as $named
				| .seen = $named.seen | .repeated = $named.repeated
				| if ($named.pointers | length) > 0 then
					.dispositions += [$disposition + {pointers: $named.pointers} | del(.line)]
					else . end)
			| {window: $window, dispositions, repeated};
		[.windows[] | first_dispositions] as $windows
		| {windows: [$windows[] | {window, dispositions}], repeated: [$windows[].repeated[]]}')" ||
		kept_windows='{"windows":[],"repeated":[]}'
	printf '%s' "$kept_windows" |
		jq -r '.repeated[] | "run-cycle: window \(.window): pointer named twice: \(.pointer)"' >&2
	printf '%s' "$kept_windows" | jq -c '{windows}'
}

# Sets ledger_dir to the disposition ledger, $CTX_DATA_DIR/dispositions, and makes it ready for
# write_dispositions. The ledger is root's: the runner writes it after each session, and a session
# that could write a line in it could pass a window it never read. A line also says what a session
# made of a message, the record it found it in among them, and the runner, as root, is its only
# reader: the directory is root's 0700, and an older one an earlier release made 0755 is closed to
# all but its owner here too. It is made here the first time, as root, and a ledger the session's
# user can write is refused.
prepare_disposition_ledger() {
	ledger_dir="$CTX_DATA_DIR/dispositions"
	if [ ! -d "$ledger_dir" ] && ! mkdir -m 0700 "$ledger_dir"; then
		refuse "could not make the disposition ledger $ledger_dir"
	fi
	if ! chmod go-rwx "$ledger_dir"; then
		refuse "could not close the disposition ledger $ledger_dir"
	fi
	if as_agent_user /usr/bin/test -w "$ledger_dir"; then
		refuse "$AGENT_USER can write $ledger_dir, the disposition ledger"
	fi
}

# Appends to the ledger the lines of result $3 (window_result's shape, less what
# drop_missing_records and first_dispositions left out), one for each pointer of each
# disposition, as session $2 reported them in mode $1: `windows` for a cycle's session, `threads`
# for a windows-mode release (threads.sh), with each window's lines in one write to its own file. A
# pointer that already has a complete line keeps it and gets no second; an incomplete line does
# not cover it. Refuses before writing when the session's user can write the directory.
write_dispositions() {
	if as_agent_user /usr/bin/test -w "$ledger_dir"; then
		refuse "$AGENT_USER can write $ledger_dir, the disposition ledger"
	fi
	written_at="$(date -u +%Y-%m-%dT%H:%M:%SZ)"
	for window in $(printf '%s' "$3" | jq -r '.windows[].window'); do
		unwritten=null
		if [ "$1" = threads ]; then
			wanted="$(printf '%s' "$3" | jq -c --arg window "$window" '[.windows[] | select(.window==$window) | .dispositions[].pointers[]] | unique')" || return 1
			unwritten="$(undisposed "$window" "$wanted" pointers)" || return 1
		fi
		lines="$(printf '%s\n' "$3" "$unwritten" | jq -cs --arg window "$window" --arg at "$written_at" \
			--arg mode "$1" --arg session "$2" '
			.[1] as $unwritten | .[0] | .windows[] | select(.window == $window) | .dispositions[] as $disposition
			| $disposition.pointers[]
			| select($unwritten==null or IN($unwritten[]))
			| {pointer: ., window: $window, at: $at}
				+ (if $disposition.record then {disposition: "record", record: $disposition.record}
					else {disposition: "none", reason: $disposition.reason} end)
				+ {mode: $mode, session: $session}')" || return 1
		[ -n "$lines" ] || continue
		(umask 077 && printf '%s\n' "$lines" >>"$ledger_dir/$window.jsonl") || return 1
	done
}

# How many pointers of JSON list $2 have no complete disposition in window $1's ledger, or those
# pointers themselves when $3 is "pointers": a complete line is in the shapes window_result keeps
# (contract.jq's record_path, worker_reasons and window_id), or has a reason the runner writes for
# a released thread, or wrote for the earlier thread mode's declined handoff (ledger_reason). A
# window id of another shape has no ledger file.
undisposed() {
	ledger_file=/dev/null
	if jq -en -L "$runner_lib" --arg window "$1" 'include "contract"; $window | window_id' \
		>/dev/null 2>&1 && [ -f "$ledger_dir/$1.jsonl" ]; then
		ledger_file="$ledger_dir/$1.jsonl"
	fi
	printf '%s' "$2" | jq -Rnr -L "$runner_lib" --arg window "$1" --slurpfile wanted /dev/stdin --arg output "${3-count}" '
		include "contract";
		$wanted[0] as $wanted
		| def nonempty: type == "string" and length > 0;
		def complete:
			try (type == "object" and (.pointer | nonempty) and .window == $window
				and (.at | type == "string" and test("^[0-9]{4}-[0-9]{2}-[0-9]{2}T[0-9]{2}:[0-9]{2}:[0-9]{2}Z$") and (fromdateiso8601 | type == "number"))
				and (.mode | IN("windows", "threads")) and (.session | nonempty)
				and (if .disposition == "record" then .record | record_path
				elif .disposition == "none" then .reason | ledger_reason
				else false end)) catch false;
		(reduce inputs as $line ({};
			(try ($line | fromjson) catch null) as $entry
			| if ($entry | complete) then .[$entry.pointer] = true
				else ("run-cycle: window \($window): ignoring incomplete disposition at line \(input_line_number)\n" | stderr | empty), . end)) as $held
		| [$wanted[] | select($held[.] | not)] | if $output=="pointers" then . else length end' "$ledger_file"
}

# Each validated window of pending answer $1, as one line of compact JSON, {window, listed,
# missing}: its listed pointers, and those of them with no complete ledger line (undisposed), all
# of them when the ledger cannot be read.
window_gaps() {
	printf '%s' "$1" | jq -c '.data.windows[]? | objects
		| {window: (.window | strings), pointers: (.listed_pointers | arrays)}' |
		while IFS= read -r entry; do
			window="$(printf '%s' "$entry" | jq -r '.window')"
			pointers="$(printf '%s' "$entry" | jq -c '.pointers')"
			missing="$(undisposed "$window" "$pointers" pointers)" || missing="$pointers"
			printf '%s' "$entry" | jq -c --argjson missing "$missing" \
				'{window, listed: .pointers, missing: $missing}'
		done
}

# The windows of pending answer $1 the marker may pass, as a JSON list of ids: each whose listed
# messages all have a ledger line (window_gaps).
passable_windows() {
	printf '%s' "$1" | jq -c '.data.windows[] | {window,listed_pointers}' |
		while IFS= read -r candidate; do
			candidate_window="$(printf '%s' "$candidate" | jq -r .window)"
			if ledger_complete "$candidate_window" "$(printf '%s' "$candidate" | jq -c .listed_pointers)"; then
				printf '%s\n' "$candidate" | jq -c .window
			fi
		done | jq -sc .
}

# The moves that take the marker as far as pending answer $1 lets it, with $2 the windows it may
# pass, one a line: `advance <window>` or `page <window> <ends_at>`. It takes the longest run of
# the answer's windows, oldest first, without crossing a non-final page. For that page, the
# moves are an advance past the window before it, when there is one, and the page's record;
# otherwise they are an advance past the last window.
marker_action() {
	printf '%s\n' "$1" "$2" | jq -rs '
		.[1] as $passable | .[0]
		| (reduce (.data.windows[]? | objects) as $window ({run: [], open: true};
			if .open and ($window.window | IN($passable[])) then
				.run += [$window] | .open = (($window.page | type) != "object" or $window.page.last != false)
			else .open = false end)
		| .run) as $run
		| ($run | last) as $last
		| if $last == null then empty
		elif ($last.page | type) == "object" and $last.page.last == false then
			(if ($run | length) > 1 then "advance \($run[-2].window)" else empty end),
			(if ($last.page.ends_at | type) == "string" then "page \($last.window) \($last.page.ends_at)" else empty end)
		else "advance \($last.window)" end'
}

# Makes the moves $1 lists (marker_action), in order, as root: `ctx marker advance` and
# `ctx marker page`, which the server makes under its lease, as it made a session's. A move that
# fails stops the moves after it, says so in one line, and answers its status.
move_marker() {
	while read -r verb window ends_at; do
		case "$verb" in
		advance) set -- marker advance "$window" ;;
		page) set -- marker page "$window" "$ends_at" ;;
		*) continue ;;
		esac
		if moved="$(job_ctx --json "$@")"; then
			echo "run-cycle: ran ctx $*"
		else
			move_status=$?
			printf '%s\n' "$moved" >&2
			echo "run-cycle: ctx $* failed (exit $move_status); the marker waits there" >&2
			return "$move_status"
		fi
	done <<EOF
$1
EOF
}

# One line for each window of pending answer $1 a listed message of which has no ledger line:
# `run-cycle: window <id>: <n> of its <m> listed messages have no disposition; the marker waits
# before it`. The marker passes no such window, nor any after it.
waiting_windows() {
	window_gaps "$1" | jq -r 'select((.missing | length) > 0)
		| "run-cycle: window \(.window): \(.missing | length) of its \(.listed | length) listed messages have no disposition; the marker waits before it"'
}

# One backlog line on stderr for pending answer $1; a missing clock or unreadable end is unknown.
# The words after "run-cycle: backlog: " are read by deployment alerts.
report_backlog() {
	backlog_now="$(date +%s)" || backlog_now=
	case "$backlog_now" in
	'' | *[!0-9]*) echo "run-cycle: backlog: unknown: the pending answer gives no readable window_end" >&2; return 0 ;;
	esac
	if backlog_line="$(printf '%s' "$1" | jq -r --argjson now "$backlog_now" '
		.data.windows as $windows | (.data.later_windows // 0) as $later
		| ([$windows[] | select(.listed_pointers | length > 0)] | first) as $oldest
		| if $oldest == null then
			if $later > 0 then
				"run-cycle: backlog: unknown: \($windows|length) listed window(s) hold no new message and \($later) later window(s) were not read"
			else "run-cycle: backlog: no message waits; 0 s old" end
		  else
			(try ($oldest.window_end | sub("\\.[0-9]+Z$"; "Z") | fromdateiso8601) catch null) as $end
			| if $end == null then "run-cycle: backlog: unknown: the pending answer gives no readable window_end"
			  else
				([$windows[].listed_pointers | length] | add // 0) as $count
				| "run-cycle: backlog: oldest waiting message in window \($oldest.window); \($count) listed message(s) in \($windows|length) window(s), \($later) later window(s); \([$now - $end, 0] | max) s old"
			  end
		  end' 2>/dev/null)"; then
		printf '%s\n' "$backlog_line" >&2
	else
		echo "run-cycle: backlog: unknown: the pending answer gives no readable window_end" >&2
	fi
	return 0
}

# What the runner does once a cycle's session, the one in session_dir, has ended ($1 says when, as
# read_marker_window takes it, and $2 how it stopped, judge_session's "stop"). The session must
# have left the marker where it was. The runner then writes the ledger lines of what the session
# reported in its window-result lines (window_result), under that session's name, when it
# finished or its time limit stopped it, and of nothing when it ended any other way: a refusal or
# a model error leaves its windows to the fresh session, and a termination to the next cycle. It
# logs each of the session's messages whose source-text wrappers do not balance. For a session
# its time limit stopped, it says in one line on standard output how many messages it gave a
# disposition and in how many windows, `run-cycle: kept <m> disposition(s) in <n> window(s) from
# a session stopped at its limit`, 0 among them. It then moves the marker past each window the
# ledger now covers, checks the windows it passed as the session's user, and keeps in
# windows_waiting one line for each window it could not pass.
windows_waiting=
pass_listed_windows() {
	check_session_marker "$1"
	[ -z "$marker_moved" ] || return 0
	result='{"windows":[]}'
	case "$2" in
	finished | time-limit)
		result="$(window_result "$session_dir" "$pending" "$2" "$nonce")" || result='{"windows":[]}'
		report_unbalanced_wrappers "$session_dir"
		result="$(drop_missing_records "$result")" || result='{"windows":[]}'
		result="$(first_dispositions "$result")" || result='{"windows":[]}'
		;;
	esac
	if ! write_dispositions windows "${session_dir##*/}" "$result"; then
		echo "run-cycle: could not write the disposition ledger under $ledger_dir" >&2
		[ "$status" -ne 0 ] || status=1
	elif [ "$2" = time-limit ]; then
		printf '%s' "$result" | jq -r '[.windows[] | select(any(.dispositions[]; .pointers | length > 0))] as $kept
			| "run-cycle: kept \([$kept[].dispositions[].pointers[]] | length) disposition(s) in \($kept | length) window(s) from a session stopped at its limit"'
	fi
	moves="$(marker_action "$pending" "$(passable_windows "$pending")")" || moves=
	move_marker "$moves" || {
		move_status=$?
		[ "$status" -ne 0 ] || status="$move_status"
	}
	check_passed_windows "$1"
	# Read by the entrypoint's end of the cycle.
	# shellcheck disable=SC2034
	windows_waiting="$(waiting_windows "$pending")"
}

ledger_complete() {
	[ "$(undisposed "$1" "$2")" -eq 0 ]
}
