# What a session read, from its omp events, one event a line on standard input, read with -R so a
# line that is no JSON is passed over. `reads($session; $hashes)` gives one row per ctx read: a
# bash call of one ctx read command, or a call of a ctx read tool. A row's arguments keep only
# fixed shapes, so it holds no free text: a search query is its sha256 prefix from $hashes
# ({"<query>": "<sha256 hex>"}), or (withheld) when $hashes lacks it, and its word count.
# jq has no hash function, so thread-trial.sh hashes the queries `queries` prints.
include "contract";

def pointer: type == "string" and test("^[a-z][a-z0-9+.-]*:[^[:space:]]{1,2000}$");
def unquote:
  if (startswith("\"") and endswith("\"")) or (startswith("'") and endswith("'"))
  then .[1:-1] else . end;
def words: [scan("'[^']*'|\"[^\"]*\"|[^[:space:]]+") | unquote];
# The flags of ctx's read commands and the parameters of its read tools: any other word shaped
# like a flag may be a value, so it is withheld.
def known_flag:
  IN("--", "--json", "--memory", "--content-net", "--replay", "--thread", "--newest", "--record",
     "--limit", "--verbatim", "--linked", "--overdue", "--owner", "--threads", "--waiting-on",
     "--max-subjects", "--seconds", "--pointers", "--path", "--query", "--entity");
def safe_arg:
  if known_flag or test("^[0-9]+$") or pointer or record_path
  then . else "(withheld)" end;
def safe_args:
  . as $words
  | [range(0; length) as $i
     | $words[$i] as $word
     | if $i > 0 and ($words[$i-1] | IN("--owner", "--waiting-on"))
          and ($word | test("^[A-Za-z][A-Za-z .'-]{0,63}$"))
       then $word else ($word | safe_arg) end];
# Whether word $i of a search's words is its query: a word after `--`, the value of `--query` (a
# read tool's parameter), or any other word that is no flag and no flag's value.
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
def call_facts: .toolName as $tool | .args | if $tool == "bash" then parse_call else tool_call($tool) end;
# How a call ended; `cut` when omp cut a line of its answer (the answer stays readable whole
# through the artifact omp names).
def outcome:
  if .result.details.tooLong? == true then "too-long"
  elif .isError == true then
    if (.result.details.exitCode? | type) == "number" then "exit-\(.result.details.exitCode)" else "error" end
  elif .result.details.meta.limits.columnTruncated? != null then "cut"
  else "ok" end;
def answer: [.result.content[]? | select(.type == "text") | .text | strings] | join("\n");
# A resolve's pointers come from records[].pointer of a JSON answer that ended `ok` only. ctx
# writes its JSON answer on one line, and omp may add a notice after it, so the answer's first
# line is parsed. A text answer of a resolve of pointers reads its pointer arguments, and a text
# answer of a thread its thread; an answer to a call that asked for JSON (a read tool, or
# `--json`) that is not JSON reads neither.
def row($call; $end; $session; $hashes):
  $call.facts as $facts
  | (if $end == null then "unfinished" else ($end | outcome) end) as $result
  | (if $end == null then "" else ($end | answer) end) as $answer
  | ($facts.words | index("--thread") != null) as $is_thread
  | (($facts.tool // false) or ($facts.words | index("--json") != null)) as $asked_json
  | ([$facts.words[] | select(pointer)] | unique) as $arguments
  | ([$answer | split("\n")[0] | try fromjson catch null | objects] | first) as $json
  | ($facts.command | startswith("resolve")) as $resolve
  | {session: $session, call: $call.id, command: $facts.command,
     args: (if $facts.command == "search" then $facts.words | search_args($hashes) else $facts.words | safe_args end),
     result: $result,
     pointers: (if ($resolve | not) or $result != "ok" then []
       elif $json != null then [$json.data.results[]? | select(.error == null) | .records[]?.pointer | select(pointer)] | unique
       elif $is_thread or $asked_json then [] else $arguments end),
     thread: (if $resolve and $is_thread and $result == "ok" and ($json != null or ($asked_json | not))
       then $arguments[0] // null else null end),
     paths: (if ($facts.command == "search" or $facts.command == "open") and ($result | IN("ok", "cut"))
       then [$answer | scan("[A-Za-z0-9_][A-Za-z0-9_./-]{0,250}[.]md") | select(record_path)] | unique
       else [] end)};
# One row per call, paired by toolCallId when its end arrives; a call with no end is unfinished.
def reads($session; $hashes):
  foreach ((inputs | fromjson? | objects), null) as $event ({calls: {}, lines: []};
    .lines = []
    | if $event == null then
        .lines = [.calls[] | row(.; null; $session; $hashes)] | .calls = {}
      elif $event.type == "tool_execution_start" then
        ($event | call_facts) as $facts
        | if $facts == null then . else
            .calls[$event.toolCallId | tostring] = {id: $event.toolCallId, facts: $facts} end
      elif $event.type == "tool_execution_end" then
        ($event.toolCallId | tostring) as $id
        | if .calls[$id] == null then . else
            .lines = [row(.calls[$id]; $event; $session; $hashes)] | del(.calls[$id]) end
      else . end;
    .lines[]);
# Each search query of the session, as typed, one JSON string a line.
def queries:
  inputs | fromjson? | objects | select(.type == "tool_execution_start") | call_facts
  | select(. != null and .command == "search") | .words as $words
  | range(0; $words | length) as $i | select($words | query_word($i)) | $words[$i];
