# What a session read, from its omp events, one event a line on standard input, read with -R so a
# line that is no JSON is passed over. `reads($session; $hashes)` gives one row per ctx read: a
# bash call of one ctx read command, or a call of a ctx read tool. A row's arguments keep only
# fixed shapes, so it holds no free text: a search query is its sha256 prefix from $hashes
# ({"<query>": "<sha256 hex>"}), or (withheld) when $hashes lacks it, and its word count.
# jq has no hash function, so thread-trial.sh hashes the queries `queries` prints.
include "contract";

# The sessions whose reads the trial reports, of execution $execution in any task attempt: a
# round's worker (`.r<R>w<N>`), review (`.r<R>v<N>`), cross-thread chunk (`.r<R>x…`) and cite gate
# (`.r<R>g`, `.r<R>gr`). Of the names session_name takes, they are those that hold `.r`: an
# execution's name holds no `.`, and no other suffix holds `.r`. The runner's own directory for
# each call, `<execution>` or `<execution>.a<N>`, holds only its `.started` stamp (run-cycle.sh)
# and is no session, though session_name takes its name; a thread trial's runs start no windows
# session and no pass's chunk.
def read_session($execution):
  session_name($execution) and contains(".r");

# A pointer as ctx takes one: a scheme, a colon and no space, at most 2,048 bytes in all, ctx's own
# limit (MAX_POINTER_BYTES in src/source/mod.rs). The resolve tool counts 2,048 characters, which
# every pointer ctx takes fits, since a character is at least one byte.
def pointer: type == "string" and utf8bytelength <= 2048 and test("^[a-z][a-z0-9+.-]*:[^[:space:]]+$");
def unquote:
  if (startswith("\"") and endswith("\"")) or (startswith("'") and endswith("'"))
  then .[1:-1] else . end;
def words: [scan("'[^']*'|\"[^\"]*\"|[^[:space:]]+") | unquote];
# The flags of ctx's read commands and the parameters of its read tools: any other word shaped
# like a flag may be a value, so it is withheld.
def known_flag:
  IN("--", "--json", "--memory", "--content-net", "--replay", "--thread", "--newest", "--record",
     "--limit", "--verbatim", "--linked", "--overdue", "--owner", "--threads", "--waiting-on",
     "--max-subjects", "--seconds", "--pointers", "--path", "--query", "--entity", "--part",
     "--sha256", "--named");
# 64 hex digits, all digits or all letters too, are a sha256: kept only right after `--sha256` on
# a call that returned a part of the answer it names, and withheld anywhere else, where they may
# be a secret a message held.
def sha256_shaped: test("^[0-9a-f]{64}$");
def safe_arg:
  if sha256_shaped then "(withheld)"
  elif known_flag or test("^[0-9]+$") or pointer or record_path then .
  else "(withheld)" end;
# A person's name is kept only after `--owner` or `--waiting-on`, and a sha256 only after
# `--sha256` when it is `$part_sha256`, the sha256 of the part the call returned (null for none):
# anywhere else they may be a message's words, and a refused part call's value is the session's own.
def safe_args($part_sha256):
  . as $words
  | [range(0; length) as $i
     | $words[$i] as $word
     | if $i > 0 and $words[$i-1] == "--sha256" and $part_sha256 != null and $word == $part_sha256
       then $word
       elif $word | sha256_shaped then "(withheld)"
       elif $i > 0 and ($words[$i-1] | IN("--owner", "--waiting-on"))
          and ($word | test("^[A-Za-z][A-Za-z .'-]{0,63}$"))
       then $word
       else ($word | safe_arg) end];
def query_word($i):
  (.[:$i] | index("--")) != null
  or ($i > 0 and .[$i - 1] == "--query")
  or ((.[$i] | startswith("-") | not) and ($i == 0 or (.[$i - 1] | IN("--limit", "--memory") | not)));
def search_args($hashes):
  . as $words
  | [range(0; length) as $i
     | $words[$i] as $word
     | if ($words | query_word($i)) | not then ($word | safe_arg)
       else
         (($hashes // {})[$word] // null) as $hash
         | ($word | [splits("[[:space:]]+") | select(length > 0)] | length) as $count
         | if ($hash | type == "string" and test("^[0-9a-f]{64}$"))
           then "q:sha256:\($hash[:12]) words:\($count)"
           else "q:(withheld) words:\($count)" end
       end];
# A call's single `ctx` command: its subcommand (the first word that is no flag, with `show`
# after `record`) and its other words, global flags such as `--json` before it included. A shell
# operator, an unquoted substitution or a second line makes it no single ctx call: no row.
def parse_call:
  ((.command? | strings) // "") as $text
  | if ($text | test("^[ \\t]*ctx([ \\t]|$)") | not)
      or ($text | gsub("'[^']*'"; "''") | test("[;|&<>`$\\n\\r]")) then null
    else
      ($text | sub("^[ \\t]*ctx"; "") | words) as $all
      | (first(range(0; $all | length) | select($all[.] | startswith("-") | not)) // null) as $at
      | if $at == null then null else
          ($all[$at] == "record" and ($all[$at + 1] // "") == "show") as $show
          | (if $show then "record show" else $all[$at] end) as $command
          | if ($command | IN("resolve", "thread", "search", "open", "record show", "context") | not)
            then null
            else {command: $command,
                  words: ($all[:$at] + $all[(if $show then $at + 2 else $at + 1 end):])} end
        end
    end;
# A ctx read tool's call: its subcommand (`resolve --thread` when `thread` is true), and each
# parameter as `--<name>` and its value, once per element of a list; a true flag is the flag
# alone. These words are the row's, not the argv the tool runs.
def tool_call($tool):
  {ctx_rules: "rules", ctx_record_show: "record show", ctx_resolve: "resolve", ctx_open: "open",
   ctx_pending: "pending", ctx_search: "search", ctx_dossier: "dossier"}[$tool] as $command
  | if $command == null or type != "object" then null else
      {command: (if $command == "resolve" and .thread == true then "resolve --thread" else $command end), tool: true,
       words: [to_entries[] | ("--" + (.key | gsub("_"; "-"))) as $flag
         | .value | if . == true then $flag
           elif type == "array" then .[] | strings, numbers | $flag, tostring
           elif type == "string" or type == "number" then $flag, tostring
           else empty end]}
    end;
# A review session reads the records it reviews and the sources they cite from files the runner
# wrote for it (runner/lib/review.sh's `review_inputs`): `<session>.inputs/records/<n>.json`,
# ctx's `record show --json` answer, and `cited/<m>.json`, ctx's `--json resolve` answer. omp's
# `read` of one by its plain path (absolute, with no empty, `.` or `..` part, and under the
# session's own inputs directory when the trial names it) is a row: a record show or a resolve,
# its `input` the file. A plain path of another session's inputs is `foreign`, and a read with
# more than its path, or a path with a selector after the file (`:raw:1-1`, `?q=…`), only a part
# of the file. Any other read that names `.inputs`, or that climbs out of the session's directory
# with `..`, is `unmapped`: the trial cannot tie it to a file. A read of any other file gives no
# row: the index and the prompt files hold no source.
def climbs_out: split("/") | any(.[]; . == "..");
def plain_path: startswith("/") and (split("/")[1:] | all(.[]; . != "" and . != "." and . != ".."));
def input_read($session; $input_files):
  if type != "object" or (.path | type) != "string" then null else
    .path as $path
    | (($input_files | objects | .dir | strings) // null) as $dir
    | ([$path | capture("(^|/)agent-sessions/(?<owner>[^/]+)\\.inputs/(?<file>(?<kind>cited|records)/[0-9]+\\.json)(?<rest>.*)$")] | first) as $file
    | if $file != null
         and ($path | .[0:(length - ($file.rest | length))] | plain_path)
         and ($file.owner != $session or $dir == null or ($path | startswith($dir + "/")))
      then
        {command: (if $file.kind == "cited" then "resolve" else "record show" end), words: [],
         input: $file.file, foreign: ($file.owner != $session),
         whole: ($file.rest == "" and keys == ["path"])}
      elif $file == null and ($path | plain_path) then null
      elif ($path | contains(".inputs")) or ($path | climbs_out) then
        {command: "read", words: [], input: "(unmapped)", unmapped: true}
      else null end
  end;
# A grep, find or glob of a session's inputs reads a part of them this program cannot see: one
# whose arguments name an inputs directory, a grep or find whose path climbs out of the session's
# directory with `..` or holds a wildcard (`*`, `?`, `[`), either of which can reach every
# session's inputs beside that directory, and a grep of a directory above the session's own
# inputs. A find or glob above them lists names only, and gives no row; so does a glob of a
# wildcard path, which reads no file.
def input_search($tool; $input_files):
  [.. | strings] as $words
  | [.path?, (if $tool == "grep" then empty else .pattern? end) | strings] as $paths
  | (($input_files | objects | .dir | strings) // null) as $dir
  | if any($words[]; contains(".inputs"))
       or (($tool | IN("grep", "find")) and any($paths[]; climbs_out or test("[*?\\[]")))
    then {command: $tool, words: [], input: "(search)", searched: true}
    elif $tool == "grep" and any($words[]; . as $word | ($dir // "") | startswith(($word | rtrimstr("/")) + "/"))
    then {command: $tool, words: [], input: "(search)", searched: true}
    else null end;
def call_facts($session; $input_files):
  .toolName as $tool
  | if ($tool | type) != "string" then null
    elif $tool == "bash" then .args | parse_call
    elif $tool == "read" then .args | input_read($session; $input_files)
    elif $tool | IN("grep", "find", "glob") then .args | input_search($tool; $input_files)
    else .args | tool_call($tool) end;
# An end event omp wrote in a shape this program does not expect reads as no answer, never as an
# error: a failure here would end the session's rows where it happened, and reading it as an
# answer would credit a read that may not have happened. So only a whole end is read: its result
# is an object, its content a list of objects with a text item that is not empty, its isError a
# boolean, and its details and their meta objects or absent. Any other end is `malformed` below.
def readable_end:
  (.result | type) == "object"
  and (.result.content | type) == "array"
  and all(.result.content[]; type == "object")
  and any(.result.content[]; .type == "text" and (.text | type) == "string" and .text != "")
  and (.isError | type) == "boolean"
  and (.result.details | type | IN("null", "object"))
  and (.result.details.meta | type | IN("null", "object"))
  and (.result.details.tooLong | type | IN("null", "boolean"))
  and (.result.details.exitCode | type | IN("null", "number"))
  # The read tool and omp both set isError from the command's exit (runner/ctx-record.ts), so an
  # answer whose two disagree is no answer either of them wrote. Their one exception says so:
  # a refusal of an answer over the read limit is an error at exit 0, with tooLong.
  and (.result.details.tooLong == true
       or .result.details.exitCode == null
       or .isError == (.result.details.exitCode != 0));
def details: (.result? | objects | .details? | objects) // {};
def answer: [.result? | objects | .content[]? | objects | select(.type == "text") | .text | strings] | join("\n");
# Whether omp cut the answer: its details record the cut (`meta.truncation` for a head, tail or
# middle cut, `meta.limits.columnTruncated` for a line cut at a column; output-meta.ts at the
# pinned release), or a line of its own says so. `summarize_events` (runner/lib/sessions.sh)
# marks the same notices `truncated` in the job log.
def omp_cut:
  any(details.meta | objects;
      .truncation != null or ((.limits | objects | .columnTruncated) // null) != null)
  or (answer | split("\n")
      | any(.[]; startswith("[") and endswith("]")
          and (contains("Some lines truncated to ") or contains(" elided") or contains("for full output")
            or contains("(partial, ") or contains("from its middle was not saved")
            or contains("Full output was not saved") or test("^\\[Line [0-9]+ is .*exceeds .* limit"))));
# How a call ended; `cut` when omp cut its answer, whatever ctx's exit (the answer stays readable
# whole through the artifact omp names).
def outcome:
  details as $details
  | if $details.tooLong == true then "too-long"
    elif omp_cut then "cut"
    elif .isError == true then
      (if ($details.exitCode | type) == "number" then "exit-\($details.exitCode)" else "error" end)
    else "ok" end;
# The pointers a resolve's JSON results returned: records[].pointer of each result with no error,
# never `input`, which every result echoes (src/resolve.rs).
def returned_pointers: [.[] | objects | select(.error == null) | .records[]? | objects | .pointer | select(pointer)] | unique;
# Each pointer whose result failed, under its error. ctx's own errors are kept; any other, a
# source's, may quote what the source said, so it is withheld.
def failed_pointers:
  [.[] | objects | select(.error != null)
   | {pointer: ((.pointer // .input) | if pointer then . else "(withheld)" end),
      error: (.error | if IN("not found", "invalid or unregistered pointer") then . else "(withheld)" end)}];
# The JSON object on the first line of `.`, an answer: ctx writes its JSON answer on one line, and
# omp may add a notice after it, so the first line is parsed. Null when that line is no JSON object.
def answer_object: [split("\n")[0] | try fromjson catch null | objects] | first;
# The results of `.`, an answer's object (answer_object) or null. Null when it has no results.
def results_of: [objects | .data | objects | .results | arrays] | first;
# The results of `.`, a resolve's JSON answer. Null when `.` is no JSON answer with results.
def resolve_results: answer_object | results_of;
# ctx_resolve returns an answer over the read limit to one pointer in parts (runner/ctx-record.ts):
# each part's answer is the JSON {pointer, sha256, part, parts, minutes_left, stop_at_minutes, text},
# and the texts of parts 1 to `parts`, joined in that order, are ctx's answer. `.` is an answer's
# object (answer_object) or null; null when it is no such part.
def part_of:
  [objects
   | select(keys == ["minutes_left", "part", "parts", "pointer", "sha256", "stop_at_minutes", "text"]
       and (.sha256 | type == "string" and sha256_shaped)
       and (.part | type == "number" and . == floor and . >= 1)
       and (.parts | type == "number" and . == floor and . >= 1)
       and (.minutes_left | type | IN("number", "null"))
       and (.stop_at_minutes | type | IN("number", "null"))
       and .part <= .parts and (.text | type) == "string")]
  | first;
# A resolve's pointers come from the JSON results of an answer omp did not cut, its first line.
# ctx exits 1 when a pointer names no message and still answers every pointer, and the session
# sees that whole answer, so such a resolve is `partial`: the records of its results with no error
# are read, and each failed pointer is listed under its error. An answer to a call that asked for
# JSON (a read tool, or `--json`) that is no JSON is `unparsed` and reads nothing. A part of a
# ctx_resolve answer (`part_of`) is `part` and reads nothing itself; `reads` keeps its text, and
# the call that completes the answer reads it (`joined_row`). A text answer of a
# resolve of pointers that exited 0 reads each pointer argument its text holds, since ctx prints
# each pointer it answers; one that leaves any of them unnamed is no answer to what was asked: it
# is `unnamed`, so its session is UNKNOWN, and it still credits the pointers it names. A text
# thread answer reads the whole thread only for one pointer, without `--newest`, without a
# `  not found` line and when it holds that pointer; otherwise its result is `threads`, `newest`,
# `not-found` or `unnamed`, and the session is UNKNOWN. JSON thread reads use their records instead.
def command_row($call; $end; $session; $hashes):
  $call.facts as $facts
  | ($facts.command | startswith("resolve")) as $resolve
  | (if $end == null then "unfinished"
     elif ($end | readable_end | not) then "malformed"
     else ($end | outcome) end) as $outcome
  | (if $outcome == "malformed" or $end == null then "" else ($end | answer) end) as $answer
  | ($facts.words | index("--thread") != null) as $is_thread
  | (($facts.tool // false) or ($facts.words | index("--json") != null)) as $asked_json
  | [$facts.words[] | select(pointer)] as $pointer_words
  | ($pointer_words | unique) as $arguments
  # ctx's text answer prints each message's pointer (src/record.rs), so a text answer reads only
  # the pointer arguments it holds, and names a thread only when it holds the pointer it asked.
  | [$arguments[] | . as $argument | select($answer | contains($argument))] as $named
  | (if $resolve and $asked_json then $answer | answer_object else null end) as $object
  | (if $resolve and ($facts.tool // false) and ($is_thread | not)
       and ($outcome == "ok" or ($outcome | startswith("exit-")))
     then $object | part_of else null end) as $part
  | ($object | results_of) as $results
  | (if ($resolve | not) then $outcome
     elif $part != null then "part"
     elif ($outcome | startswith("exit-")) and $results != null then "partial"
     elif $outcome == "ok" and $asked_json and $results == null then "unparsed"
     elif $outcome == "ok" and $is_thread and ($asked_json | not) then
       if ($pointer_words | length) > 1 then "threads"
       elif any($facts.words[]; . == "--newest" or startswith("--newest=")) then "newest"
       elif ($answer | split("\n") | index("  not found") != null) then "not-found"
       elif ($named | length) == 0 then "unnamed"
       else "ok" end
     elif $outcome == "ok" and ($asked_json | not)
       and (($named | length) == 0 or ($named | length) < ($arguments | length)) then "unnamed"
     else $outcome end) as $result
  | ($result | IN("ok", "partial")) as $read
  | {session: $session, call: $call.id, command: $facts.command,
     args: (if $facts.command == "search" then $facts.words | search_args($hashes) else $facts.words | safe_args($part.sha256) end),
     result: $result,
     pointers: (if ($resolve | not) or (($read or $result == "unnamed") | not) then []
       elif $results != null then ($results | returned_pointers)
       elif $is_thread or $asked_json then []
       else $named end),
     failed: (if $read and $results != null then $results | failed_pointers else [] end),
     thread: (if $resolve and $is_thread and ($asked_json | not) and $result == "ok"
       then $named[0] // null else null end),
     paths: (if ($facts.command == "search" or $facts.command == "open") and ($result | IN("ok", "cut"))
       then [$answer | scan("[A-Za-z0-9_][A-Za-z0-9_./-]{0,250}[.]md") | select(record_path)] | unique
       else [] end)}
  + (if $part != null then {joining: (($part | {sha256, part, parts, text}) + {outcome: $outcome})} else {} end);
# The row of the call that completed an answer read in parts: it reads `$answer`, the texts of its
# parts joined, as the row of a whole JSON answer that ended `$outcome` reads that answer.
def joined_row($answer; $outcome):
  ($answer | resolve_results) as $results
  | (if ($outcome | startswith("exit-")) then (if $results != null then "partial" else $outcome end)
     elif $results == null then "unparsed" else "ok" end) as $result
  | ($result | IN("ok", "partial")) as $read
  | .result = $result
  | .pointers = (if $read then $results | returned_pointers else [] end)
  | .failed = (if $read then $results | failed_pointers else [] end);
# A read of an input file (`input_read`): a whole read of the session's own cited answer reads
# the records of its results with no error, as a whole resolve answer does, and a whole read of
# its own record answer shows the record the runner's index maps it to. How the answer ended comes
# first, as for any read, so an answer omp cut is `cut` whatever it read, as the job log marks it;
# otherwise a search of the inputs is `searched`, a read the trial cannot tie to a file (spelled
# other than by its plain path, or climbing out with `..`) or a file the index does not name
# `unmapped`, another session's file `foreign`, a part of a file `selected`, and a cited answer
# that is no JSON `unparsed`: none reads anything, and each makes the session UNKNOWN.
def input_row($call; $end; $session; $input_files):
  $call.facts as $facts
  | ($facts.input | startswith("cited/")) as $cited
  | (if $end == null then "unfinished"
     elif ($end | readable_end | not) then "malformed"
     else ($end | outcome) end) as $outcome
  | (($input_files | objects | .index | objects) // {}) as $index
  | ([($index | if $cited then .cited else .records end | objects | to_entries[])
      | select(.value == $facts.input) | .key] | first) as $key
  | (if $cited and $outcome == "ok"
     then $end | answer | resolve_results
     else null end) as $results
  | (if $outcome != "ok" then $outcome
     elif $facts.searched == true then "searched"
     elif $facts.unmapped == true then "unmapped"
     elif $facts.foreign then "foreign"
     elif ($facts.whole | not) then "selected"
     elif $key == null then "unmapped"
     elif $cited and $results == null then "unparsed"
     else "ok" end) as $result
  | {session: $session, call: $call.id, command: $facts.command, input: $facts.input,
     args: (if $facts.searched == true or $facts.unmapped == true then []
       else ["--input", $facts.input] + (if ($cited | not) and ($key | record_path) then [$key] else [] end) end),
     result: $result,
     pointers: (if $result == "ok" and $results != null then $results | returned_pointers else [] end),
     failed: (if $result == "ok" and $results != null then $results | failed_pointers else [] end),
     thread: null, paths: []};
def row($call; $end; $session; $hashes; $input_files):
  if $call.facts.input != null then input_row($call; $end; $session; $input_files)
  else command_row($call; $end; $session; $hashes) end;
# Keeps the text of `$row`'s part of an answer read in parts by the answer's sha256 and count of
# parts, so parts of two answers never join, and sets `.lines` to the row to print: once every part
# of the answer is read, in any order, the row of the call that read the last of them reads the
# answer they join into.
def collect_part($row):
  ($row | del(.joining)) as $line
  | $row.joining as $part
  | "\($part.sha256)/\($part.parts)" as $key
  | .parts[$key] = ((.parts[$key] // [range(0; $part.parts) | null]) | .[$part.part - 1] = $part.text)
  | .parts[$key] as $texts
  | if all($texts[]; type == "string") then
      .lines = [$line | joined_row($texts | join(""); $part.outcome)] | del(.parts[$key])
    else .lines = [$line] end;
# One row per call, paired by toolCallId when its end arrives; a call with no end is unfinished.
# $input_files names the session's input files: {dir, index}, the directory the runner wrote them
# to and its index.json, or null for none. (A parameter named `$inputs` would hide jq's `inputs`.)
def reads($session; $hashes; $input_files):
  foreach ((inputs | fromjson? | objects), null) as $event ({calls: {}, lines: [], parts: {}};
    .lines = []
    | if $event == null then
        .lines = [.calls[] | row(.; null; $session; $hashes; $input_files)] | .calls = {}
      elif $event.type == "tool_execution_start" then
        ($event | call_facts($session; $input_files)) as $facts
        | if $facts == null then . else
            .calls[$event.toolCallId | tostring] = {id: $event.toolCallId, facts: $facts} end
      elif $event.type == "tool_execution_end" then
        ($event.toolCallId | tostring) as $id
        | if .calls[$id] == null then . else
            row(.calls[$id]; $event; $session; $hashes; $input_files) as $row
            | del(.calls[$id])
            | if $row.joining == null then .lines = [$row] else collect_part($row) end
          end
      else . end;
    .lines[]);
def reads($session; $hashes): reads($session; $hashes; null);
# Each search query of the session, as typed, one JSON string a line.
def queries:
  inputs | fromjson? | objects | select(.type == "tool_execution_start") | call_facts(""; null)
  | select(. != null and .command == "search") | .words as $words
  | range(0; $words | length) as $i | select($words | query_word($i)) | $words[$i];
