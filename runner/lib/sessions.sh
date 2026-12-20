# shellcheck shell=sh disable=SC2154
# The ingest runner's session lifecycle, which run-cycle.sh sources from the directory lib beside
# it after its checks: starting an omp session as the session's user, following its event stream
# into the job log, waiting for it, judging how it ended, the jq definitions that read its
# capture (its model's answer lines and the writes the server took), sealing its transcript back
# to root, and passing a termination signal to every session still running. It reads the settings
# the entrypoint checked (AGENT_USER, agent_group, runner_root, CTX_MODEL, CTX_DATA_DIR, and the
# run's nonce and thread round for report_unbalanced_wrappers) and keeps the sessions it started
# in running_sessions, running_summaries and opened_sessions. A check of this file alone cannot see
# the entrypoint's assignments, so it leaves SC2154 out.

# Gives transcript directory $1 back to root, closed to writes, and moves into it the capture of
# its session's stdout that run_session left beside it, $1.events.json: omp's full event stream,
# which the job log holds only in summary. The capture becomes events.jsonl in the directory, or
# events.<n>.jsonl when an earlier attempt of the same execution left one there. It is moved, not
# written, and only once the directory is root's, so nothing the session left at that name is
# written through. A capture that cannot be moved stays beside the directory, root's, and fails
# the seal like a directory that cannot be sealed; a later run moves it (below).
seal_session() {
	if ! { chown -R 0:0 "$1" && chmod -R go-w "$1"; }; then
		return 1
	fi
	[ -e "$1.events.json" ] || return 0
	kept="$1/events.jsonl"
	kept_count=1
	while [ -e "$kept" ] || [ -L "$kept" ]; do
		kept="$1/events.$kept_count.jsonl"
		kept_count=$((kept_count + 1))
	done
	if ! mv -- "$1.events.json" "$kept"; then
		echo "run-cycle: could not move $1.events.json into $1; it stays beside it" >&2
		return 1
	fi
}

# Whether transcript directory $1 belongs to a session that may still run: its root-owned start
# stamp is younger than the windows-mode time limit, the entrypoint's SESSION_MINUTES.
session_is_live() {
	# shellcheck disable=SC2153
	[ -f "$1/.started" ] && [ ! -L "$1/.started" ] &&
		[ -n "$(find "$1/.started" -maxdepth 0 -type f -user 0 -mmin "-$SESSION_MINUTES" -print)" ]
}

# The termination trap, which start_session installs before it starts the first session. It
# records that the run must stop, also when no session runs, and every later session start checks
# that record: no thread worker, cross-thread session or fresh session of a cycle or pass starts
# after the signal, and a thread run starts no further context read or round. It also marks every
# session still running terminated and then passes it the signal; a session it cannot mark is
# sent the signal all the same, with a line that says so. A session whose omp has exited
# already (start_session's $dir.ended) keeps the end it had, and is judged on it. Before the first
# session no trap is set, and the signal ends the script itself. A signal that comes while it runs
# changes nothing: it stops every session it lists, and any other was stopped when the run was
# first told to stop. Given an argument, it stops only the sessions the argument lists, one
# "<pid> <directory>" a line as running_sessions lists them: start_session gives it a session the
# trap passed over.
terminate_sessions() {
	# Read by the run's later steps in the entrypoint and threads.sh.
	# shellcheck disable=SC2034
	run_terminated=1
	[ -z "${terminating_sessions-}" ] || return 0
	terminating_sessions=1
	while read -r terminating_pid terminating_dir; do
		[ -n "$terminating_pid" ] || continue
		[ ! -e "$terminating_dir.ended" ] || continue
		# A failed redirection of `:` would end the runner; one of `true` fails only that command.
		# start_session writes the mark of a session that starts after the signal the same way.
		true 2>/dev/null >"$terminating_dir.terminated" ||
			echo "run-cycle: could not mark $terminating_dir terminated; it is sent the signal all the same" >&2
		kill -TERM "$terminating_pid" 2>/dev/null || :
	done <<EOF
${1-${running_sessions-}}
EOF
	terminating_sessions=
}

seal_opened_sessions() {
	terminate_sessions
	[ -z "${running_sessions-}" ] || wait_sessions
	seal_failed=0
	while IFS= read -r opened_dir; do
		[ -n "$opened_dir" ] || continue
		if ! seal_session "$opened_dir"; then
			echo "run-cycle: could not seal $opened_dir" >&2
			seal_failed=1
		fi
	done <<EOF
${opened_sessions-}
EOF
	[ "$seal_failed" -eq 0 ]
}

# The class of a model turn that ended in an error, as a jq definition: `error_class` reads a message
# omp wrote and answers one word of a fixed list, so the job log can say why the model stopped
# without holding the error's prose, which can quote the request. A status omp recorded decides
# first: 529 overloaded, 429 rate_limited, 408 and 504 timeout, another 5xx server_error, another
# 4xx other (a request the provider rejected, which fails the same way again). Without one, the
# first class whose words the error message holds, in this order: overloaded (overloaded, 529,
# capacity), rate_limited (rate limit, too many requests, 429), timeout (timed out, timeout,
# deadline exceeded, stream stall), connection (a reset, refused or closed socket or connection, a
# network failure, a stream that ended early), server_error (a 5xx code, a server, internal or API
# error, an unavailable service, a bad gateway); else other. summarize_events and the retry's
# `run-cycle:` line both use it.
error_class_def() {
	# The text is a jq program, whose $names are jq's, not the shell's.
	# shellcheck disable=SC2016
	printf '%s\n' '
		def error_class:
			(.errorStatus | if type == "number" then . else null end) as $status
			| (.errorMessage | if type == "string" then . else "" end) as $text
			| if $status == 529 then "overloaded"
			elif $status == 429 then "rate_limited"
			elif $status == 408 or $status == 504 then "timeout"
			elif $status != null and $status >= 500 and $status < 600 then "server_error"
			elif $status != null and $status >= 400 and $status < 500 then "other"
			elif ($text | test("overloaded|\\b529\\b|capacity"; "i")) then "overloaded"
			elif ($text | test("rate.?limit|too many requests|\\b429\\b"; "i")) then "rate_limited"
			elif ($text | test("timed? ?out|timeout|deadline exceeded|stream stall"; "i")) then "timeout"
			elif ($text | test("econnreset|econnrefused|epipe|socket|connection|network|fetch failed|other side closed|hang up|stream ended before|terminated"; "i")) then "connection"
			elif ($text | test("\\b5[0-9][0-9]\\b|server.?error|internal.?error|api_error|service.?unavailable|bad gateway"; "i")) then "server_error"
			else "other" end;'
}

# The job log's lines, from omp's event stream on standard input: one line of JSON for each event
# it reports, written as that event arrives (docs/deployment.md, "What the job log holds").
#   - A tool call, when it ends: "type":"tool_call", the tool, the ctx subcommand and the record
#     paths or, for ctx_resolve, the pointers it names, how it ended ("result": ok, refused with the
#     kinds of the findings that
#     refused it, stale for a write the record guard refused because a record changed since it
#     was read, too-long with its "bytes" for an answer a read tool refused as longer than it
#     returns, exit-<code>, timeout, denied, error, or unfinished for a call still open when the
#     stream ends), for a part of a ctx_resolve answer returned in parts which part it is, how
#     many the answer has and the answer's sha256 ("part", "parts" and "sha256"), "truncated":
#     true when omp cut its result and said so in one of its own notice lines, and how long it
#     took. A stale write changed nothing and the session writes it again, so it is no failure:
#     its line is INFO, as an ok call's is.
#   - A model turn, when the model's message ends: "type":"message_end", as omp names the event, so
#     a log query or alert that read omp's own events still matches, with the stop reason, the
#     error's status and id, the error's class for a turn that ended in an error other than a
#     refusal (error_class_def), the type and category of the provider's stop details (a refusal's
#     among them), the number of tool calls it asked for and its token use.
# No line holds a record's text, a quote, a search query, an error's or a refusal's prose, or
# anything a message or a tool's output said. Only fields of a fixed shape are copied: a record path
# where a command takes one (the record tools' paths, ctx_record_show's, and the arguments of
# `ctx record show` and `ctx cite verify` when the whole command is that one simple command of plain
# words; anything more, an operator, a comment, a heredoc or a quoted piece of a word, withholds
# them all) and only in a record path's shape (contract.jq's record_path, the shape the ledger
# keeps), a ctx_resolve call's pointers only in a pointer's shape of at most 300 characters, a
# read's path only under CTX_DATA_DIR or skill://, a refused write by the kinds of its
# findings in the server's own vocabulary (a finding's detail can quote the record; an unknown kind
# reads "other"), the sha256 of an answer read in parts as 64 hex digits, names, numbers and the
# boolean of a cut result. A line lists at most 50 paths, 50
# pointers and 50 kinds, counting the rest, so it stays under about 17 KB, far under the about
# 100 KB at which Cloud Logging stops reading a line as JSON. An event the program cannot read is
# passed over.
summarize_events() {
	jq -nRc --unbuffered -L "$runner_lib" --arg session "${1-${CTX_SESSION-}}" --arg data "${CTX_DATA_DIR-}" \
		'include "contract"; '"$(error_class_def)"'
		def name_shaped: type == "string" and test("^[A-Za-z][A-Za-z0-9_-]{0,63}$");
		def shown: if record_path then . else "(withheld)" end;
		# The shape of a pointer as `ctx resolve` takes one: a scheme, a colon, and no space, at most
		# 300 characters, so 50 of them keep a line within the size below. Anything else a session
		# passed as a pointer is withheld, so no message text reaches the log.
		def pointer_shown: if type == "string" and test("^[a-z][a-z0-9+.-]*:[^[:space:]]{1,300}$")
			then . else "(withheld)" end;
		def listed($name; $limit): length as $all
			| {($name): .[:$limit]} + (if $all > $limit then {($name + "_omitted"): ($all - $limit)} else {} end);
		def read_path: if . == null then null
			elif type == "string" and test("^[A-Za-z0-9_./:@+,=~-]{1,300}$")
				and (startswith("skill://") or (($data | rtrimstr("/")) as $root | $root != "" and startswith($root + "/")))
			then . else "(withheld)" end;
		def unquoted: if test("^\u0027[^\u0027]*\u0027$") or test("^\"[^\"]*\"$") then .[1:-1] else . end;
		def simple_arguments: test("\\A([ \t]+(--?[a-z][a-z-]*|[A-Za-z0-9_./-]+|\u0027[A-Za-z0-9_./-]+\u0027|\"[A-Za-z0-9_./-]+\"))*[ \t]*\\z");
		def positional: [splits("[ \t]+") | select(length > 0) | select(startswith("-") | not) | unquoted];
		def shell_call:
			((.command? | strings) // "") as $command
			| (($command | capture("\\A[ \t]*ctx[ \t]+(?<verb>[a-z][a-z-]{0,31})(?<rest>(\\s[\\s\\S]*)?)\\z")) // null) as $parsed
			| if $parsed == null then {}
			else
				(if $parsed.verb == "record" or $parsed.verb == "cite" or $parsed.verb == "marker" then
					(($parsed.rest | capture("\\A[ \t]+(?<object>[a-z][a-z-]{0,31})(?<rest>(\\s[\\s\\S]*)?)\\z")) // null)
				else null end) as $sub
				| (if $sub != null then "\($parsed.verb) \($sub.object)" else $parsed.verb end) as $name
				| (if $sub != null then $sub.rest else $parsed.rest end) as $rest
				| {command: $name}
					+ (if ($name == "record show" or $name == "cite verify") and ($rest | simple_arguments | not) then
						{paths: ["(withheld)"]}
					elif $name == "record show" then
						($rest | positional) as $args
						| {paths: (if ($args | length) == 1 then [$args[0] | shown] elif $args == [] then [] else ["(withheld)"] end)}
					elif $name == "cite verify" then [$rest | positional | .[] | shown] | listed("paths"; 50)
					else {} end)
			end;
		def call_facts($tool):
			if $tool == "bash" then shell_call
			elif $tool == "ctx_record_put" then {command: "record put"} + ([.records[]? | .path? | shown] | listed("paths"; 50))
			elif $tool == "ctx_record_rm" then {command: "record rm"} + ([.path?, (.deletes[]? | .path?), (.records[]? | .path?) | shown] | listed("paths"; 50))
			elif $tool == "ctx_record_show" then {command: "record show", paths: [.path? | shown]}
			elif $tool == "ctx_resolve" then {command: "resolve"} + ([.pointers[]? | pointer_shown] | listed("pointers"; 50))
			elif $tool | IN("ctx_rules", "ctx_open", "ctx_pending", "ctx_search", "ctx_dossier") then
				{command: ($tool | ltrimstr("ctx_"))}
			elif $tool == "read" or $tool == "grep" or $tool == "glob" then {path: (.path? | read_path)}
			else {} end;
		def known_kinds: ["quote", "unchecked", "not-a-record", "credential", "gap", "ambiguous", "schema",
			"frontmatter-invalid", "untiered", "unquoted", "negative", "rules-missing", "rules-wrong-type",
			"rules-oversize", "orphan", "empty-body"];
		# A finding line of the CLI report is "  <kind> — <detail>", or "  <path>: <kind> — <detail>" in
		# a batch, where the path can hold ": " and " — " itself: the kind is the first word shaped as
		# a kind that starts the line or follows a ": ", and is followed by " — ". jq reads raw
		# input in pieces and turns a character split across two of them into U+FFFD replacement
		# characters (jq 1.7.1 and 1.8.1 alike), so a run of those stands for the dash.
		def finding_kind:
			select(startswith("  ")) | .[2:] | gsub("\ufffd+"; "—")
			| capture("^(?:.*?: )??(?<kind>[a-z][a-z0-9-]{0,63}) — ").kind
			| . as $kind | if any(known_kinds[]; . == $kind) then $kind else "other" end;
		# The record tool runs `ctx --json record put`, whose answer to a write the server did not
		# make is the JSON envelope of the CLI, on one line, first: the stale_record error of the
		# record guard as {"error":{"message":"stale_record: …"}}, the findings of a refused write
		# as {"data":{"findings":[{"kind":…},…]}}. omp may put "Error: " before the text of the
		# tool, and the tool puts the standard error of ctx after it, such as the line ctx writes
		# each time the server defers the write; only the first line is read as the answer.
		def envelope: ltrimstr("Error: ") | split("\n")[0] | (try fromjson catch null) | objects;
		def stale_answer: ltrimstr("Error: ") as $text
			| ($text | startswith("stale_record: "))
				or any($text | envelope | .error | objects | .message | strings; startswith("stale_record: "));
		def envelope_findings: [envelope | .data | objects | .findings | arrays | .[] | objects];
		def result_text: [.result.content[]? | select(.type? == "text") | .text | strings] | join("\n");
		# omp marks a result it cut with a line of its own, "[…]", that says lines were truncated to
		# a column, that a middle was elided, where to read the full output, that a line was shown
		# only in part or exceeds its limit, or that some output was not saved
		# (packages/tui/src/tools/output-meta.ts at the pinned release). A page notice, "[Showing
		# lines 1-300 of …]", cuts nothing: it says how to read on. `omp_cut` in
		# runner/lib/reads.jq recognizes the same notices for the trial read reports.
		def cut: result_text | split("\n")
			| any(.[]; startswith("[") and endswith("]")
				and (contains("Some lines truncated to ") or contains(" elided") or contains("for full output")
					or contains("(partial, ") or test("^\\[Line [0-9]+ is .*exceeds .* limit")
					or contains("from its middle was not saved") or contains("Full output was not saved")));
		def outcome:
			if .isError != true then {result: "ok"}
			elif .result.details.tooLong? == true then
				{result: "too-long", bytes: (.result.details.bytes | if type == "number" then . else null end)}
			else
				result_text as $text
				| (.toolName == "ctx_record_put" or .toolName == "ctx_record_rm") as $record_tool
				| ($text | envelope_findings) as $findings
				| if $record_tool and ($text | stale_answer) then {result: "stale"}
				elif $record_tool and ($findings | length) > 0 then
					{result: "refused"} + ([$findings[] | .kind
						| . as $kind | if type == "string" and any(known_kinds[]; . == $kind) then $kind else "other" end]
						| listed("refusals"; 50))
				elif $record_tool and ($text | test("(^|\n)(Error: )?refused ")) then
					{result: "refused"} + ([$text | split("\n")[] | finding_kind] | listed("refusals"; 50))
				# ctx gave up waiting for the server, reqwest saying so in the error ctx itself
				# printed, the error.message of its envelope: the request may still have run,
				# which no exit code tells apart from a record that is not there. Text a read
				# quotes from a source can hold the same words, so nothing else is read for them.
				elif (.toolName | type == "string" and startswith("ctx_"))
					and any($text | envelope | .error | objects | .message | strings; contains("operation timed out")) then
					{result: "timeout"}
				elif (.result.details.exitCode? | type) == "number" then {result: "exit-\(.result.details.exitCode)"}
				elif .result.details.timedOut? == true then {result: "timeout"}
				elif ($text | startswith("Tool \"")) and ($text | contains("requires approval")) then {result: "denied"}
				else {result: "error"}
					+ (($text | capture("the server answered (?<status>[0-9]{3})") | {status: (.status | tonumber)}) // {})
				end
			end;
		# ctx_resolve returns an answer over the read limit to one pointer in parts
		# (runner/ctx-record.ts), and its details say which part this call returned, how many the
		# answer has and the sha256 of the whole answer: the line keeps the two numbers, and the
		# sha256 when it is 64 hex digits, so two versions read in parts can be told apart.
		def part_of_answer: (.result.details? | objects | select((.part | type) == "number" and (.parts | type) == "number")
			| {part, parts} + (if (.sha256 | type) == "string" and (.sha256 | test("^[0-9a-f]{64}$")) then {sha256} else {} end)) // {};
		def tool_line($call; $outcome; $time):
			{type: "tool_call", severity: (if $outcome.result | IN("ok", "stale") then "INFO" else "WARNING" end),
				session: $session, tool: ($call.tool | if name_shaped then . else "(other)" end)}
			+ $call.facts + $outcome
			+ {duration_ms: (if ($call.started | type) == "number" then (($time - $call.started) * 1000 | floor) else null end)}
			| if any(.refusals[]?; . == "credential") then .paths |= map("(withheld)") else . end;
		def turn_line($message):
			{type: "message_end",
				severity: (if $message.stopReason == "stop" or $message.stopReason == "toolUse" then "INFO" else "WARNING" end),
				session: $session,
				message: ({role: "assistant", stopReason: ($message.stopReason | if name_shaped then . else null end)}
					+ ($message | {errorStatus, errorId} | with_entries(select(.value | type == "number")))
					+ (if $message.stopReason == "error"
						and ((($message.stopDetails | objects | .type) // null) != "refusal") then
						{errorClass: ($message | error_class)}
					else {} end)
					+ (if ($message.stopDetails | type) == "object" then
						{stopDetails: ($message.stopDetails | {type, category} | with_entries(select(.value != null))
							| map_values(if name_shaped then . else "(withheld)" end))}
					else {} end)),
				tool_calls: ([$message.content[]? | select(.type? == "toolCall")] | length)}
			+ (if ($message.usage | type) == "object" then
				{usage: ($message.usage | {input, output, cacheRead, cacheWrite} | with_entries(select(.value | type == "number")))}
				+ (($message.usage.cost.total? | numbers | {cost: .}) // {})
			else {} end);
		foreach ((inputs | fromjson? | objects), null) as $event ({calls: {}, lines: []};
			. as $state
			| try (
				now as $time
				| .lines = []
				| if $event == null then
					.lines = [.calls[] | tool_line(.; {result: "unfinished"}; $time)] | .calls = {}
				elif $event.type == "tool_execution_start" then
					.calls[$event.toolCallId | tostring] =
						{tool: $event.toolName, facts: ($event.args | call_facts($event.toolName)), started: $time}
				elif $event.type == "tool_execution_end" then
					($event.toolCallId | tostring) as $id
					| (.calls[$id] // {tool: $event.toolName, facts: {}, started: null}) as $call
					| .lines = [tool_line($call; ($event | outcome) + ($event | part_of_answer) + (if $event | cut then {truncated: true} else {} end); $time)]
					| del(.calls[$id])
				elif $event.type == "message_end" and $event.message.role? == "assistant" then
					.lines = [turn_line($event.message)]
				else . end)
			catch ($state | .lines = []);
			.lines[])'
}

# --approval-mode write with policy.yml: the session starts no program, and a call that needs
# more than the write tier fails, since a headless session cannot approve one. --tools loads no
# shell and no tool that runs code, reaches the network, spawns a subagent or writes a file: every
# read of the graph runs through a ctx tool, and the server checks every write against the whole
# tree, so no ctx command is left for a shell. omp's own state under HOME (agent.db, whose stored
# keys may be `!commands` it runs) is the session's user's, and omp's approval rules cannot keep a
# write tool to a directory (tools/approval.ts:366-408 at the pinned release), so the session gets
# no write tool at all.
# --trusted-extension loads runner/ctx-record.ts from root's CTX_RUNNER_ROOT, and no other
# extension: its two record tools hand records to `ctx record put` on standard input, or a path
# and the records that unlink it to `ctx record rm`, with no shell, and they are the cycle's only
# writes; its seven read tools run one `ctx --json` read each, with no shell, and return the
# answer whole or refuse it as too long, except that ctx_resolve returns such an answer to one
# pointer in parts.
# --no-lsp: without it, the first write or edit that checks a file reads a language-server
# config (lsp.json, .omp/lsp.yml, …) from the session's directory and its home, files the session
# can write, and starts the program it names, outside every approval rule (lsp/writethrough.ts:435,
# lsp/config.ts:441-483, tools/write.ts:684-699 at the pinned release). The flag sets the session's
# enableLsp off (main.ts:1978-1979), which that path checks before it reads any config; the
# lsp.enabled setting stops it too at the pinned release, and the flag holds whatever a settings
# layer says.
# --model: the deployment's CTX_MODEL, one model of the provider in CTX_MODELS_FILE, which omp
# splits at the first slash and sends as the request's model as that file lists it.
# Starts session $1, a transcript directory, with time limit $2 in minutes and prompt $3, in the
# background; $4 is the minutes a session of its kind needs after its last read to write its
# records and finish, under which ctx_resolve's parts tell it to stop reading (none when empty);
# a session whose own limit is shortened gets half that limit when that is fewer.
# Its capture is $1.events.json, and its limit is kept in $1.minutes for
# judge_session; wait_sessions leaves its exit status in $1.status. Sessions keep separate
# captures and statuses; the caller starts its whole group before waiting.
# The session's own requests and commits carry its name, the directory's, in CTX_SESSION, which
# only its process gets: the runner's own requests keep the execution's name.
# An execution name can be used again, so an earlier run of this session's name can have left its
# control files: the end stamp, termination marker and status beside the directory and the start
# stamp in it. They are removed before the session starts, or a termination signal would pass
# over the session as one that had ended (terminate_sessions) and judge_session would read the
# earlier run's end; that run's transcript and captures stay, as evidence.
# A termination signal stops the session whenever it comes. The trap is in place before the
# session starts. A session that starts after the run was told to stop is marked terminated
# before it starts. A signal that came after that and before the session was in
# running_sessions passed over it, so start_session stops it once it is there. A child the shell
# has just forked runs the shell's trap until it resets its traps, and a signal that comes then
# is lost. So omp starts only when the run had not been told to stop when the session started,
# the session is not marked terminated (terminate_sessions marks before it signals) and the
# subshell has kept no signal. The subshell passes omp a signal that came before it had noted
# omp's process. Once the subshell has noted that omp exited, it signals nothing: omp's process
# ID may be another's by then.
start_session() {
	start_dir="$1"
	start_minutes="$2"
	start_prompt="$3"
	start_stop_minutes="${4-}"
	if [ -n "$start_stop_minutes" ]; then
		start_stop_minutes="$(jq -n --argjson stop "$start_stop_minutes" --argjson limit "$start_minutes" '[$stop, $limit / 2] | min')" || return 1
	fi
	# The name goes to ctx as CTX_SESSION, which ctx sends as the session's id only when it is at
	# most 128 characters (src/session_id.rs). The runner's names fit (run-cycle.sh); one that does
	# not starts nothing, rather than a session whose requests and commits name no session.
	start_name="${start_dir##*/}"
	if [ "${#start_name}" -gt 128 ]; then
		echo "run-cycle: the session name $start_name is ${#start_name} characters, more than the 128 a session id holds; it was not started" >&2
		return 1
	fi
	mkdir -p "$start_dir"
	if [ -e "$start_dir.events.json" ]; then
		seal_session "$start_dir" || return 1
	fi
	rm -f "$start_dir.ended" "$start_dir.terminated" "$start_dir.status"
	rm -f "$start_dir/.started"
	: >"$start_dir/.started"
	chmod 0644 "$start_dir/.started"
	# Every session runs as the same user, those of other runs and passes too, and a session's
	# transcript holds its verdicts. So omp keeps none (--no-session): the capture, root's 0600 from
	# creation, is the session's only transcript, and only root reads it. The directory stays the
	# session's, empty, so a live session's directory never looks sealed.
	chown "$AGENT_USER" "$start_dir"
	opened_sessions="${opened_sessions-}
$start_dir"
	event_log="$start_dir.events.json"
	(umask 077 && : >"$event_log") || return 1
	printf '%s\n' "$start_minutes" >"$start_dir.minutes"
	chmod 0644 "$start_dir.minutes"
	set -- setpriv --reuid="$AGENT_USER" --regid="$agent_group" --init-groups --no-new-privs \
		omp -p \
		--mode json \
		--no-title \
		--approval-mode write \
		--config "$runner_root/policy.yml" \
		--tools read,grep,glob,todo,ctx_record_put,ctx_record_rm,ctx_rules,ctx_record_show,ctx_resolve,ctx_open,ctx_pending,ctx_search,ctx_dossier \
		--trusted-extension "$runner_root/ctx-record.ts" \
		--no-lsp \
		--model "$CTX_MODEL" \
		--max-time "${start_minutes}m" \
		--no-session \
		"$start_prompt"

	trap terminate_sessions TERM INT HUP
	trap seal_opened_sessions EXIT
	[ -z "${run_terminated-}" ] || true 2>/dev/null >"$start_dir.terminated" ||
		echo "run-cycle: could not mark $start_dir terminated before it started" >&2
	(
		session_child=
		session_signalled=
		trap 'if [ -n "$session_child" ]; then kill -TERM "$session_child" 2>/dev/null || :; else session_signalled=1; fi' TERM INT HUP
		export CTX_SESSION="${start_dir##*/}"
		# The second (since the epoch) at which --max-time stops the session, read before omp starts,
		# so a little early, and the minutes before it under which the session stops reading parts:
		# ctx_resolve says both in each part of a long answer, and the session stops reading parts in
		# time to give its result line (runner/ctx-record.ts,
		# skills/ctx-memory-ingest/references/long-reads.md).
		CTX_SESSION_ENDS_AT=$(($(date +%s) + start_minutes * 60))
		CTX_SESSION_STOP_AT_MINUTES="$start_stop_minutes"
		export CTX_SESSION_ENDS_AT CTX_SESSION_STOP_AT_MINUTES
		# A session marked before it started is sent no signal (below), a signal after the mark can
		# be lost (above), and so can a signal kept before the fork, which this subshell passes on
		# right after it. So omp starts only when the run had not been told to stop when the session
		# started, as this process's copy of run_terminated says whatever became of the mark, and
		# there is neither a mark nor a signal kept before the fork.
		{ [ -z "${run_terminated-}" ] && [ -z "$session_signalled" ] && [ ! -e "$start_dir.terminated" ] || exit 143; exec "$@"; } &
		session_child=$!
		[ -z "$session_signalled" ] || kill -TERM "$session_child" 2>/dev/null || :
		child_status=0
		wait "$session_child" || child_status=$?
		while kill -0 "$session_child" 2>/dev/null; do
			wait "$session_child" || child_status=$?
		done
		session_child=
		date +%s >"$start_dir.ended"
		chmod 0644 "$start_dir.ended"
		exit "$child_status"
	) >"$event_log" &
	session_pid=$!
	# tail follows the capture from its first line, and once the session is gone it reads what the
	# session wrote last and stops (--pid). The share is a network filesystem, where tail polls the
	# file rather than being told it grew, so it looks every tenth of a second. omp writes the
	# capture itself, so a summary that stops or falls behind costs job-log lines, never an event
	# of the capture, and never holds up the session.
	tail -n +1 -s 0.1 -f --pid="$session_pid" "$event_log" | summarize_events "${start_dir##*/}" &
	running_summaries="${running_summaries-}
$!"
	running_sessions="${running_sessions-}
$session_pid $start_dir"
	# A signal that came before the line above passed over the session; it stops it now.
	if [ -n "${run_terminated-}" ] && [ ! -e "$start_dir.terminated" ]; then
		terminate_sessions "$session_pid $start_dir"
	fi
}

# Waits for session process $1, whose transcript directory is $2, again after each signal that
# interrupts the wait while it still runs, and leaves its exit status in $2.status.
wait_session_process() {
	session_status=0
	wait "$1" || session_status=$?
	while kill -0 "$1" 2>/dev/null; do
		session_status=0
		wait "$1" || session_status=$?
	done
	printf '%s\n' "$session_status" >"$2.status"
	chmod 0644 "$2.status"
}

wait_sessions() {
	while read -r running_pid waiting_dir; do
		[ -n "$running_pid" ] || continue
		wait_session_process "$running_pid" "$waiting_dir"
	done <<EOF
${running_sessions-}
EOF
	while IFS= read -r summary_pid; do
		[ -n "$summary_pid" ] || continue
		wait "$summary_pid" || :
		while kill -0 "$summary_pid" 2>/dev/null; do
			wait "$summary_pid" || :
		done
	done <<EOF
${running_summaries-}
EOF
	running_sessions=
	running_summaries=
}

# Waits for the one running session whose transcript directory is $1, as wait_sessions waits for
# each, leaves its exit status in $1.status, and takes it off running_sessions, so a later
# wait_sessions waits only for the others and for the summaries.
wait_session() {
	waiting_others=
	while read -r running_pid waiting_dir; do
		[ -n "$running_pid" ] || continue
		if [ "$waiting_dir" != "$1" ]; then
			waiting_others="$waiting_others$running_pid $waiting_dir
"
			continue
		fi
		wait_session_process "$running_pid" "$waiting_dir"
	done <<EOF
${running_sessions-}
EOF
	running_sessions="$waiting_others"
}

# Runs session $1 with time limit $2, prompt $3 and stop threshold $4 (start_session) and waits for
# it; answers its exit status.
run_session() {
	start_session "$1" "$2" "$3" "${4-}" && wait_sessions || return "$?"
	return "$(cat "$1.status")"
}

# Whether the session whose captured stdout is in $1 was stopped by a model refusal rather than by
# anything this deployment can fix. A refusal is the model's own stop, an event omp writes to its
# stdout: a stopDetails object whose type is "refusal". The object names its category and
# explanation before its type, so the pattern reaches the type across them; it holds the real
# quotes and brace of the event, which a window's text does not — that reaches a tool result
# JSON-escaped (`\"`). The refusals seen in production are Anthropic's reasoning_extraction
# classifier, which has no fallback model; a refusal omp records some other way reads here as no
# refusal, and the cycle then fails as it would have without this check.
session_refused() {
	grep -qE '"stopDetails":\{.*"type":"refusal"' "$1"
}

# A deployment's alert counts this line's words; changing them is an alert contract change.
report_refused_session() {
	if [ "$2" -ne 0 ] && session_refused "$1.events.json"; then
		echo "run-cycle: the session was stopped by a model refusal: ${1##*/}"
	fi
	return 0
}

# The last message the model sent in the session whose captured stdout is in $1, as one line of
# JSON, or `null` when it sent none. omp writes each message to its stdout once it is complete, as
# a message_end event, and the model's messages are the ones whose role is "assistant"; the
# message_start before each carries a placeholder stop reason, not the turn's. A window's text
# reaches the capture only as a string inside an event, never as an event of its own. A line that
# is not JSON is passed over rather than end the read.
last_model_message() {
	jq -Rnc 'reduce (inputs | fromjson? | select(.type? == "message_end" and .message.role? == "assistant") | .message) as $message (null; $message)' "$1"
}

# The jq definition of a model message's answer lines, which last_answer_line and the
# window-result reader (ledger.sh's window_result_lines) put before their programs, so the two cut
# a message into lines one way. answer_lines(f) is the input message's text, as
# last_model_message prints a message, joined, cut into lines by f, each with Markdown emphasis
# and backticks taken off both ends, with blank lines left out: f is split("\n")[] for every
# line, or contract.jq's unwrapped_lines($nonce) to pass over the source text a session quoted.
answer_lines_def() {
	# The text is a jq program, whose $names are jq's, not the shell's.
	# shellcheck disable=SC2016
	printf '%s\n' '
		def answer_lines(f):
			[.content[]? | objects | select(.type == "text") | .text | strings] | join("")
			| [f | sub("^[[:space:]*_`]+"; "") | sub("[[:space:]*_`]+$"; "") | select(length > 0)];'
}

# The last line that is not blank of the final answer in model message $1, as last_model_message
# prints one, with Markdown emphasis and backticks taken off both ends (answer_lines_def).
last_answer_line() {
	printf '%s' "$1" | jq -r "$(answer_lines_def)"' answer_lines(split("\n")[]) | last // empty'
}

# The jq definition of the writes the server took, which the window-result reader (ledger.sh's
# window_result_lines) and thread mode's record_changes put before their programs:
# accepted_changes is, for one event of the capture, each change of a ctx_record_put or
# ctx_record_rm call that is not an error, as runner/ctx-record.ts returns ctx's answer in
# details.changes: {path, changed}, with a string path and a boolean changed, the shape of the
# server's answer, so an entry of another shape is no evidence. changed is false for a write whose
# record already held its text, which the server still took. omp writes these events from the
# tool's result, so the model cannot write one, and a call its time limit aborted is an error with
# no change evidence.
accepted_changes_def() {
	printf '%s\n' '
		def accepted_changes:
			select(.type == "tool_execution_end" and (.toolName | IN("ctx_record_put", "ctx_record_rm"))
				and .isError == false)
			| .result | objects | .details | objects | .changes | arrays | .[] | objects
			| select((.path | type) == "string" and (.changed | type) == "boolean");'
}

# Logs one line for each model message in the capture of session $1 whose source-text wrappers
# with the run's nonce do not balance (contract.jq's source_wrappers): the result-line readers read
# every line such a message has outside a closed wrapper, so a session that broke its wrapper shows
# here, not as a line hidden or read. In thread mode the line names its round.
report_unbalanced_wrappers() {
	jq -Rnr -L "$runner_lib" --arg nonce "$nonce" '
		include "contract";
		inputs | fromjson? | select(.type=="message_end" and .message.role=="assistant") |
		[.message.content[]? | select(.type=="text") | .text | strings] | join("\n") |
		source_wrappers($nonce).unmatched | select(. > 0)' "$1.events.json" |
		while IFS= read -r unbalanced_tags; do
			echo "run-cycle: ${round:+round $round: }${1##*/}: a message's source-text wrapper tags do not balance ($unbalanced_tags tag(s) unmatched); only a closed wrapper hides its lines" >&2
		done
}

# How session $1 ended, as one line of JSON on standard output, {"status": <n>, "stop": <word>,
# "stop_reason": <text>}, with one line on standard error that says why when it did not finish
# its work. "status" is the exit status the session counts as: omp's ($1.status, wait_sessions'),
# or non-zero when the session did not finish. "stop" says how it stopped: "finished" for a
# session that finished its work, "terminated" for one the runner stopped on a termination signal
# (terminate_sessions marked it $1.terminated), "time-limit" for one its time limit stopped, and
# "model" for any other end, a model refusal or error, an empty or missing answer, or omp's own
# failure. "stop_reason" is the stop reason of the model's last message, "" when there is none.
# $2 is the line a maintenance pass's last message must end with, and empty for any other session.
#
# omp's status alone does not say whether the session finished: when the time limit (--max-time)
# passes while a tool runs, the pinned omp aborts the tool, ends the session without the model's
# final answer and exits 0 (agent-loop.ts:1906-1909, print-mode.ts:608-614,698-699 at the pinned
# release), and it exits 0 as well when the model keeps answering with nothing past omp's retries
# (session/turn-recovery.ts:1695-1748). So the session finished only when the model's last
# message is a final answer: stop reason "stop", no tool call, and output omp itself counts as an
# answer rather than an empty stop (session/messages.ts:615-668): text, or a reasoning signature,
# that is not blank by JavaScript's String.trim(), whose whitespace set the class in `filled`
# spells out so jq and jaq agree on it, U+FEFF among it; or an image, redacted reasoning or a
# server tool's block. A maintenance pass finished only when that message also ends with the
# pass's completion line; the line may carry Markdown emphasis. The time limit is named by the two
# ways omp records it: a last message that still asks for a tool (omp's own test for a run that
# ended mid-tool-use, agent-session.ts:6561-6570) in a session omp reports as a success, or one
# aborted with "Deadline exceeded" while the model answered, where omp exits 1; its line names the
# session's own limit, as start_session kept it in $1.minutes. A status file that holds no number
# counts as a failure, status 1.
judge_session() {
	judged_status="$(cat "$1.status" 2>/dev/null)" || judged_status=
	case "$judged_status" in
	"" | *[!0-9]*) judged_status=1 ;;
	esac
	judged_stop=model
	judged_reason=
	if [ -e "$1.terminated" ]; then
		judged_stop=terminated
		[ "$judged_status" -ne 0 ] || judged_status=1
	else
		judged_message="$(last_model_message "$1.events.json")" || judged_message=null
		judged_reason="$(printf '%s' "$judged_message" | jq -r '.stopReason // ""')" || judged_reason=
		judged_error="$(printf '%s' "$judged_message" | jq -r '.errorMessage // ""')" || judged_error=
		judged_calls="$(printf '%s' "$judged_message" | jq '[.content[]? | select(.type? == "toolCall")] | length')" || judged_calls=0
		if { [ "$judged_status" -eq 0 ] && [ "$judged_calls" -gt 0 ]; } ||
			{ [ "$judged_reason" = aborted ] && [ "$judged_error" = "Deadline exceeded" ]; }; then
			judged_limit="$(cat "$1.minutes" 2>/dev/null)" || judged_limit=
			case "$judged_limit" in
			"" | *[!0-9]*) judged_limit="its time limit" ;;
			*) judged_limit="its $judged_limit-minute time limit" ;;
			esac
			echo "run-cycle: the session stopped at $judged_limit before it finished" >&2
			judged_stop=time-limit
			[ "$judged_status" -ne 0 ] || judged_status=1
		elif [ "$judged_status" -ne 0 ]; then
			# Any other non-zero status is omp's own failure, which its status already reports.
			:
		elif [ -z "$judged_reason" ]; then
			echo "run-cycle: the session exited 0 but did not finish: the model sent no message" >&2
			judged_status=1
		elif [ "$judged_reason" != stop ]; then
			echo "run-cycle: the session exited 0 but did not finish: the model's last turn stopped with '$judged_reason', not a final answer" >&2
			judged_status=1
		elif [ "$(printf '%s' "$judged_message" | jq '
			def filled: type == "string" and test("[^\u0009-\u000D\u0020\u00A0\u1680\u2000-\u200A\u2028\u2029\u202F\u205F\u3000\uFEFF]");
			any(.content[]?;
				(.type? == "text" and (.text | filled))
				or (.type? == "thinking" and (.thinkingSignature | filled))
				or .type? == "image" or .type? == "redactedThinking" or .type? == "anthropicServerTool")')" != true ]; then
			echo "run-cycle: the session exited 0 but did not finish: the model's last message is empty" >&2
			judged_status=1
		else
			judged_stop=finished
			if [ -n "$2" ] && [ "$(last_answer_line "$judged_message")" != "$2" ]; then
				echo "run-cycle: the $pass maintenance pass ended without its completion report: its last message does not end with '$2'" >&2
				judged_status=1
			fi
		fi
	fi
	jq -nc --argjson status "$judged_status" --arg stop "$judged_stop" --arg reason "$judged_reason" \
		'{status: $status, stop: $stop, stop_reason: $reason}'
}

# The class and HTTP status of the model error that ended the session whose capture is $1, in
# fields of a fixed shape (error_class_def) and never the error's prose: its last model message.
model_error_fields() {
	{ last_model_message "$1" || echo null; } | jq -r "$(error_class_def)"'
		"errorClass \(error_class)"
		+ (if (.errorStatus | type) == "number" then ", errorStatus \(.errorStatus | floor)" else "" end)' ||
		echo "errorClass other"
}

# Writes $1.result.json, the result of session $1 that thread-report.sh reads: its name, kind $2
# (worker, review, cross or chunk), its start and end times, status $3 (judge_session's), its cost
# and its model turns, and the fields of JSON object $4, which the mode that ran it builds from its
# own assignment and result: `threads` and `done` for each kind (threads.sh's thread_session_fields),
# and `records` for a pass's chunk (passes.sh). A review's result names its verdicts and the worker
# it reviewed, so it is root's 0600 from creation; root reads every result.
write_session_result() {
	result_end="$(cat "$1.ended")"
	result_start="$(stat -c %Y "$1/.started")"
	result_mode=0644
	[ "$2" != review ] || result_mode=0600
	(
		[ "$2" != review ] || umask 077
		{ printf '%s\n' "$4"; cat "$1.events.json"; } | jq -Rnc --arg session "${1##*/}" --arg kind "$2" \
			--argjson started "$result_start" --argjson ended "$result_end" --argjson status "$3" '
			(input|fromjson) as $fields
			| [inputs|fromjson?|select(.type=="message_end" and .message.role=="assistant")|.message] as $turns
			| {session:$session,kind:$kind} + $fields
			+ {started:$started,ended:$ended,status:$status,
				cost:(if ($turns|length)>0 and all($turns[]; (.usage.cost.total|type)=="number")
					then [$turns[].usage.cost.total]|add else null end),turns:($turns|length)}' >"$1.result.json"
	)
	chown 0:0 "$1.result.json"
	chmod "$result_mode" "$1.result.json"
}
