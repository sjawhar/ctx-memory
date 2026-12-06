# shellcheck shell=sh disable=SC2154
# The ingest runner's disposition ledger and marker, which run-cycle.sh sources from the directory
# lib beside it after its checks, for both of its modes: the marker read before a session and
# checked after it, a cycle's window-result line, the ledger lines the runner writes and the
# completeness it reads back, and the moves that take the marker past the windows the ledger
# covers. Its jq programs include runner_lib's contract.jq for the disposition vocabulary. The
# settings and state it reads beyond its own (runner_lib, ledger_dir, pending, session_dir) are
# the entrypoint's, set before it calls these functions, which a check of this file alone cannot
# see; so it leaves SC2154 out.

# No session moves the marker or records a page: after a cycle's session the runner moves the
# marker itself, only past what the disposition ledger covers (pass_listed_windows), and a
# maintenance pass handles no window at all. The policy admits neither command at the session's
# shell, and this is the check behind that rule: `ctx marker show` prints the marker with the page
# recorded of the window after it, and is read right before each session (read_marker_before) and
# again once it has ended (check_session_marker). A session that changed either fails the job,
# and marker_moved keeps it from a fresh session. The wait for the server reads the marker before
# this, and reads nothing else.
marker_before=
read_marker_before() {
	if marker_before="$(ctx marker show --json)"; then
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

# Reads the marker and its page again once a session has ended ($1 says when, as
# read_marker_window takes it), and fails the job if either is not where read_marker_before found
# it: a pass that moved either skipped messages no cycle comes back to, and a cycle's session
# that moved the marker passed messages no ledger line covers. A read that fails stops the job
# with its own status, and an answer that is not JSON with status 1.
marker_moved=
check_session_marker() {
	if marker_after="$(ctx marker show --json)"; then
		:
	else
		marker_status=$?
		printf '%s\n' "$marker_after" >&2
		if [ -n "$pass" ]; then
			echo "run-cycle: ctx marker show failed after the $pass pass (exit $marker_status)" >&2
		else
			echo "run-cycle: ctx marker show failed $1 (exit $marker_status)" >&2
		fi
		exit "$marker_status"
	fi
	if ! marker_now="$(printf '%s' "$marker_after" | jq -cS '.data | objects')" || [ -z "$marker_now" ]; then
		echo "run-cycle: could not read the marker ctx marker show answered $1" >&2
		exit 1
	fi
	if [ "$marker_now" != "$(printf '%s' "$marker_before" | jq -cS '.data | objects')" ]; then
		if [ -n "$pass" ]; then
			echo "run-cycle: the $pass maintenance pass moved the marker or recorded a page, which it must not do" >&2
		else
			echo "run-cycle: the session moved the marker, which only the runner moves" >&2
		fi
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

# The dispositions the session whose capture is $1.events.json reported for pending answer $2, as
# one line of compact JSON, {"windows":[{"window":<id>,"dispositions":[{"record":<path> or
# "reason":<word>,"pointers":[<pointer>…]}]}]}, read from the last line of its final answer,
# `window-result <compact JSON>` in that shape. What is kept: the windows the answer lists, the
# pointers of each disposition that the answer lists for its window (`listed_pointers`), and a
# disposition that names either a path of a record path's shape or one of the three reasons. The
# entries that name one window are read as that window's one list of dispositions, and a window
# that names one pointer twice, in one entry or across them, is dropped whole, since which of
# its dispositions holds is not known. A missing or malformed line answers {"windows":[]}.
window_result() {
	result_message="$(last_model_message "$1.events.json")" || result_message=null
	result_line="$(last_answer_line "$result_message")" || result_line=
	case "$result_line" in
	"window-result "*) ;;
	*)
		printf '%s\n' '{"windows":[]}'
		return 0
		;;
	esac
	{
		printf '%s\n' "$2"
		printf '%s\n' "${result_line#window-result }"
	} | jq -cs -L "$runner_lib" '
		include "contract";
		.[0] as $pending | .[1:]
		|
		([$pending.data.windows[]? | objects
			| select(.window | type == "string" and test("^[0-9A-Za-z-]{1,64}$"))
			| {key: .window, value: [.listed_pointers[]? | strings]}] | from_entries) as $listed
		| if length != 1 then {windows: []} else .[0] end
		| {windows: [[.windows[]? | objects
			| .window as $window
			| select(($window | type) == "string" and ($listed | has($window)))
			| $listed[$window] as $allowed
			| {window: $window, dispositions: [.dispositions[]? | objects
				| (if (.record | record_path) and (has("reason") | not) then {record}
					elif (.reason | worker_reason) and (has("record") | not) then {reason}
					else empty end)
					+ {pointers: [.pointers[]? | strings | select(IN($allowed[]))]}
				| select(.pointers | length > 0)]}]
			| group_by(.window)[]
			| {window: .[0].window, dispositions: map(.dispositions[])}
			| select([.dispositions[].pointers[]] as $named | ($named | length) == ($named | unique | length))]}' 2>/dev/null ||
		printf '%s\n' '{"windows":[]}'
}

# The record paths of JSON list $1 that the server does not hold, as a JSON list: `ctx record show
# <path>` is asked once for each distinct path, in sorted order, and one that does not exit 0 names
# no record. Each kind of result filters its own entries against this list.
missing_records() {
	missing='[]'
	for record in $(printf '%s' "$1" | jq -r '[.[] | strings] | unique[]'); do
		if ! ctx record show "$record" --json >/dev/null 2>&1; then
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

# Appends to the ledger the lines of result $3 (window_result's shape, less what
# drop_missing_records left out), one for each pointer of each disposition, as session $2
# reported them in mode $1, `windows` or `threads`, with each window's lines in one write to its
# own file. Retried thread workers keep the first complete line for each pointer; an incomplete
# line does not cover it. Refuses before writing when the session's user can write the directory.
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
		(umask 022 && printf '%s\n' "$lines" >>"$ledger_dir/$window.jsonl") || return 1
	done
}

# How many pointers of JSON list $2 have no complete disposition in window $1's ledger,
# or those pointers themselves when $3 is "pointers".
undisposed() {
	case "$1" in
	"" | *[!0-9A-Za-z-]*) ledger_file=/dev/null ;;
	*) ledger_file="$ledger_dir/$1.jsonl" ;;
	esac
	[ -f "$ledger_file" ] || ledger_file=/dev/null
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

# Each validated window of pending answer $1, with its listed and undisposed message counts.
window_gaps() {
	printf '%s' "$1" | jq -c '.data.windows[]? | objects
		| {window: (.window | strings), pointers: (.listed_pointers | arrays)}' |
		while IFS= read -r entry; do
			window="$(printf '%s' "$entry" | jq -r '.window')"
			pointers="$(printf '%s' "$entry" | jq -c '.pointers')"
			listed="$(printf '%s' "$pointers" | jq 'length')"
			missing="$(undisposed "$window" "$pointers")" || missing="$listed"
			printf '%s' "$entry" | jq -c --argjson listed "$listed" --argjson missing "$missing" \
				'{window, listed: $listed, missing: $missing}'
		done
}

# The windows of pending answer $1 the marker may pass, as a JSON list of ids: each whose listed
# messages all have a ledger line (window_gaps).
passable_windows() {
	printf '%s\n' "$1" "${thread_state:-"{}"}" "${2-null}" | jq -cs '
		.[1] as $state | .[2] as $completed | .[0] as $pending | $pending.data.windows[] | .window as $window
		| select(all($state.notes[]?; .ack != null or (.windows | index($window) | not)))
		| select($completed == null or all($pending.data.threads[]? | select(.windows | index($window)); .thread_key | IN($completed[])))
		| {window,listed_pointers}' |
		while IFS= read -r candidate; do
			candidate_window="$(printf '%s' "$candidate" | jq -r .window)"
			if ledger_complete "$candidate_window" "$(printf '%s' "$candidate" | jq -c .listed_pointers)"; then
				printf '%s\n' "$candidate" | jq -c .window
			fi
		done | jq -sc .
}

# The moves that take the marker as far as pending answer $1 lets it, with $2 the windows it may
# pass, one a line: `advance <window>` or `page <window> <ends_at>`. It takes the longest run of
# the answer's windows, oldest first, that the marker may all pass. When the last of them is listed
# as a page that is not its last, the moves are an advance past the window before it, when there is
# one, and that page's record; otherwise they are an advance past the last of them.
marker_action() {
	printf '%s\n' "$1" "$2" | jq -rs '
		.[1] as $passable | .[0]
		| (reduce (.data.windows[]? | objects) as $window ({run: [], open: true};
			if .open and ($window.window | IN($passable[])) then .run += [$window] else .open = false end)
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
		if moved="$(ctx --json "$@")"; then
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
	window_gaps "$1" | jq -r 'select((.missing | numbers) > 0)
		| "run-cycle: window \(.window): \(.missing) of its \(.listed) listed messages have no disposition; the marker waits before it"'
}

# What the runner does once a cycle's session, the one in session_dir, has ended ($1 says when, as
# read_marker_window takes it). The session must have left the marker where it was. The runner
# then writes the ledger lines of what the session reported in its window-result line, under that
# session's name, unless the session did not finish, moves the marker past each window the ledger
# now covers, checks the windows it passed as the session's user, and keeps in windows_waiting one
# line for each window it could not pass.
windows_waiting=
pass_listed_windows() {
	check_session_marker "$1"
	[ -z "$marker_moved" ] || return 0
	result='{"windows":[]}'
	if [ "$status" -eq 0 ]; then
		result="$(window_result "$session_dir" "$pending")" || result='{"windows":[]}'
		result="$(drop_missing_records "$result")" || result='{"windows":[]}'
	fi
	if ! write_dispositions windows "${session_dir##*/}" "$result"; then
		echo "run-cycle: could not write the disposition ledger under $ledger_dir" >&2
		[ "$status" -ne 0 ] || status=1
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
