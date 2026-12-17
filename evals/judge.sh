#!/usr/bin/env bash
# The eval's judge (evals/README.md, "The judge"):
#   evals/judge.sh --judge <judge.json> [--judge-sha256 <hex>] --check
#   evals/judge.sh --judge <judge.json> [--judge-sha256 <hex>] --cache <dir> [--jobs <n>] [--ledger <file>] <items.jsonl >verdicts.jsonl
# One pinned model reads a record's whole text and a claim, and answers whether the record asserts
# the claim, denies it, or leaves it absent.
#
# judge.json sets every setting: {model, max_tokens, temperature, prompt, prompt_sha256,
# price_per_mtok: {input, output}, min_agreement}; a relative prompt path is the repository's. A
# prompt whose sha256 is not prompt_sha256 is refused, so a prompt change is a judge change a
# reviewer sees. With --judge-sha256, judge.json itself must have that sha256: scripts/eval gives
# the one it pinned on every call, so an edit while an eval runs is refused, not used. min_agreement
# is the share of a calibration set's items whose verdict must agree with their label, asserts
# against the rest, for scripts/eval to trust the judge. --check prints the settings, compact, once
# they and the prompt are as they must be.
#
# Each input line is an object holding the record's `text` and the `claim`, and any other fields.
# Each output line, in input order, is that object without `text`, with `verdict` (asserts,
# denies or absent, or null when the judge gave no usable answer), `reason` (the judge's sentence
# on one line, or why there is no verdict), `cost` (dollars, or null when an answered call carried
# no cost), `calls` and `cached`. Each call's cost is also appended to --ledger as it ends,
# `{"id", "cost", "calls": 1}`, so a watcher counts it before the batch finishes; each call has its
# own id, and the ledger holds one entry for it.
#
# A call POSTs the prompt as its system prompt, and the record's text and the claim as the user
# turn's one message, the JSON object {"record", "claim"}: data a quote or a tag in the record
# cannot end early, since JSON escapes it, and that the prompt says holds no instruction. It goes
# to $CTX_MODEL_BASE_URL/v1/messages with the key in ANTHROPIC_API_KEY, which reaches curl on its
# standard input, never in its arguments. An HTTP error, an incomplete transfer, or an answer
# that is not exactly one JSON object {verdict, reason}, is asked once more; after that the item
# has no verdict. A call's cost is the final response's x-litellm-response-cost header, else the
# answer's usage tokens at judge.json's prices; an answered call with neither has no cost (null),
# which stops an eval, as a turn with no cost does. A request that got no answer and no cost
# header costs 0: the API bills answers. A call whose answer this script could not read, and a
# call a stop ended in flight, have no cost (null) either: either may have been billed. A verdict
# is cached in --cache by the sha256 of the model endpoint, judge.json, the prompt, the text and
# the claim. A lock makes concurrent callers of one key share its verdict. Up to --jobs (4) calls
# run at a time. A TERM, INT or HUP stops the batch: every call in flight, and the jq reading its
# answer, ends before the work directory goes.
set -euo pipefail

repo="$(CDPATH='' cd -- "$(dirname -- "$0")/.." && pwd)"

die() { echo "eval: $*" >&2; exit 2; }
usage() { sed -n '3,4p' "$0" | sed 's/^# \{0,1\}//' >&2; exit 2; }

judge_file='' judge_pin='' cache='' jobs=4 check='' ledger=''
while [ "$#" -gt 0 ]; do
    if [ "$1" = --check ]; then check=1; shift; continue; fi
    [ "$#" -ge 2 ] || usage
    case "$1" in
    --judge) judge_file="$2" ;;
    --judge-sha256) judge_pin="$2" ;;
    --cache) cache="$2" ;;
    --jobs) jobs="$2" ;;
    --ledger) ledger="$2" ;;
    *) usage ;;
    esac
    shift 2
done
if [ -z "$judge_file" ] || { [ -z "$check" ] && [ -z "$cache" ]; }; then usage; fi
[[ $jobs =~ ^[1-9][0-9]*$ ]] || die "--jobs must be a positive number: '$jobs'"

# The settings, read once: the sha256 checked and every read after it are of the same bytes,
# whatever happens to the file meanwhile. With --judge-sha256, the bytes must be the ones the eval
# pinned when it began, so an edit while it runs is a judge change it refuses, not one it uses.
[ -f "$judge_file" ] || die "cannot read the judge settings $judge_file"
judge_text="$(cat -- "$judge_file" && printf x)" || die "cannot read the judge settings $judge_file"
judge_text="${judge_text%x}"
if [ -n "$judge_pin" ]; then
    sum="$(printf '%s' "$judge_text" | sha256sum)"
    sum="${sum%% *}"
    [ "$sum" = "$judge_pin" ] ||
        die "the judge settings $judge_file have sha256 $sum, not the $judge_pin the eval pinned: a judge change while it runs is refused"
fi
parsed="$(jq -er '
    select(type == "object"
        and keys == ["max_tokens", "min_agreement", "model", "price_per_mtok", "prompt", "prompt_sha256", "temperature"]
        and (.model | type == "string" and test("^[^[:space:]]+$"))
        and (.max_tokens | type == "number" and . >= 1 and . == floor)
        and (.temperature | type == "number")
        and (.prompt | type == "string" and length > 0 and (test("[\n\r]") | not))
        and (.prompt_sha256 | type == "string" and test("^[0-9a-f]{64}$"))
        and (.price_per_mtok | type == "object" and keys == ["input", "output"]
             and all(.[]; type == "number" and . >= 0))
        and (.min_agreement | type == "number" and . >= 0 and . <= 1))
    | tojson, .prompt, .prompt_sha256' <<<"$judge_text" 2>/dev/null)" ||
    die "$judge_file is not the judge's settings, each one set: {model, max_tokens, temperature, prompt, prompt_sha256, price_per_mtok: {input, output}, min_agreement}"
mapfile -t parsed <<<"$parsed"
settings="${parsed[0]}" prompt="${parsed[1]}" pinned="${parsed[2]}"
case "$prompt" in /*) ;; *) prompt="$repo/$prompt" ;; esac
# The prompt, read once as judge.json is: the sha256 checked, every cache key and every request
# hold the same bytes, whatever happens to the file meanwhile.
[ -f "$prompt" ] || die "cannot read the judge prompt $prompt"
prompt_text="$(cat -- "$prompt" && printf x)" || die "cannot read the judge prompt $prompt"
prompt_text="${prompt_text%x}"
sum="$(printf '%s' "$prompt_text" | sha256sum)"
sum="${sum%% *}"
[ "$sum" = "$pinned" ] ||
    die "the judge prompt $prompt has sha256 $sum, not the $pinned that $judge_file pins: a prompt change is a judge change, so pin its sha256 there and run the calibration set again"
# The prompt holds the instructions alone: the record and the claim are never put in it.
[[ $prompt_text != *'{{record}}'* && $prompt_text != *'{{claim}}'* ]] ||
    die "the judge prompt $prompt holds {{record}} or {{claim}}: it is the system prompt, and the record and the claim go in the user turn as data"
if [ -n "$check" ]; then
    printf '%s\n' "$settings"
    exit 0
fi

base="${CTX_MODEL_BASE_URL:-}"
[ -n "$base" ] || die 'CTX_MODEL_BASE_URL is required: the judge sends its calls there'
[ -n "${ANTHROPIC_API_KEY:-}" ] || die 'ANTHROPIC_API_KEY is required: the key the judge gives its calls'
base="${base%/}"
mkdir -p -- "$cache" || die "cannot make the judge's cache $cache"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT

# The processes below this one: the batch's jobs, each call in flight and the jq reading it. They
# are read from this process down, each one's children from the kernel's list of them
# (/proc/<pid>/task/<tid>/children), so a stop takes as long as the batch is wide, however many
# processes the host runs: a scan of every process (ps -e) took longer than a call's answer on a
# crowded host, and the call then ended before the stop could. A kernel that keeps no such list is
# read by that one scan. A process that ends meanwhile lists no children. The listing's own
# subshell is among them, ended by the time the list is read; kill skips it.
descendants() {
    local -a queue=("$$") more
    local pid task table
    if [ ! -e "/proc/$$/task/$$/children" ]; then
        table="$(ps -e -o pid= -o ppid=)" || return 0
        awk -v root="$$" '{parent[$1] = $2} END {
            do {
                grown = 0
                for (p in parent) if (!(p in seen) && (parent[p] == root || parent[p] in seen)) {seen[p] = 1; grown = 1}
            } while (grown)
            for (p in seen) print p
        }' <<<"$table"
        return 0
    fi
    while [ "${#queue[@]}" -gt 0 ]; do
        pid="${queue[0]}"
        queue=("${queue[@]:1}")
        for task in /proc/"$pid"/task/*/children; do
            # The list ends with no line break, so read reports an end it reached: its words are
            # the list all the same. A list gone with its process reads as none.
            more=()
            { read -r -a more <"$task"; } 2>/dev/null || :
            for pid in "${more[@]}"; do
                printf '%s\n' "$pid"
                queue+=("$pid")
            done
        done
    done
}

# A stop: the batch's processes are frozen, so none starts a call or is left without its parent,
# then killed, and waited for; each call they had in flight whose cost has no ledger entry yet goes
# to --ledger with no cost, since it may have been billed (a call frozen after its entry and before
# its marker went is counted already); then the work directory is removed (the EXIT trap).
stop_batch() {
    trap '' TERM INT HUP
    local pid frozen=' ' grown=1 waited=0 flight call
    while [ -n "$grown" ]; do
        grown=''
        for pid in $(descendants); do
            [[ $frozen == *" $pid "* ]] && continue
            if kill -STOP "$pid" 2>/dev/null; then frozen+="$pid " grown=1; fi
        done
    done
    # The jobs leave the shell's job table first, so their deaths print no "Killed" job lines.
    disown -a
    for pid in $frozen; do kill -KILL "$pid" 2>/dev/null || :; done
    for pid in $frozen; do
        while [ -e "/proc/$pid" ] && ! grep -q '^State:[[:space:]]*Z' "/proc/$pid/status" 2>/dev/null && [ "$waited" -lt 100 ]; do
            sleep 0.1
            waited=$((waited + 1))
        done
    done
    for flight in "$work"/flight-*; do
        [ -e "$flight" ] && [ -n "$ledger" ] || continue
        call="${flight##*/flight-}"
        grep -Fq "\"id\":\"$call\"" "$ledger" 2>/dev/null && continue
        printf '{"id":"%s","cost":null,"calls":1}\n' "$call" >>"$ledger"
    done
    exit 143
}
trap stop_batch TERM INT HUP

jq -c 'if type == "object" and (.text | type) == "string" and (.claim | type) == "string" then .
    else error("an item to judge is an object with a text and a claim") end' >"$work/items.jsonl" ||
    die 'cannot read the items to judge'
mapfile -t items <"$work/items.jsonl"
n="${#items[@]}"
[ "$n" -gt 0 ] || exit 0
# Each item's cache key: the endpoint, judge.json, the prompt, the text and the claim.
keys=()
while IFS= read -r -d '' canonical; do
    sum="$(printf '%s' "$canonical" | sha256sum)"
    keys+=("${sum%% *}")
done < <(jq -j --arg base "$base" --arg judge "$judge_text" --arg prompt "$prompt_text" \
    '[$base, $judge, $prompt, .text, .claim] | tojson + "\u0000"' "$work/items.jsonl")
[ "${#keys[@]}" -eq "$n" ] || die 'cannot key the items to judge'

# One call of request $1, its answer into $2.*: prints {ok, verdict, reason, cost} or
# {ok, cost, why}.
attempt() {
    local code status=0
    : >"$2.headers"
    : >"$2.body"
    : >"$2.error"
    code="$(printf 'x-api-key: %s\n' "$ANTHROPIC_API_KEY" |
        curl -sS --max-time 180 -H @- -H 'anthropic-version: 2023-06-01' -H 'content-type: application/json' \
            --data-binary @"$1" -D "$2.headers" -o "$2.body" -w '%{http_code}' "$base/v1/messages" 2>"$2.error")" || status=$?
    [[ $code =~ ^[0-9]{3}$ ]] || code=000
    jq -nc --arg code "$code" --argjson status "$status" --arg base "$base" --argjson settings "$settings" \
        --rawfile headers "$2.headers" --rawfile body "$2.body" --rawfile error "$2.error" '
        def oneline: gsub("[\r\n]+"; " ") | .[0:300];
        def dollars:
            if test("^[+]?([0-9]+([.][0-9]*)?|[.][0-9]+)([eE][-+]?[0-9]+)?$")
            then sub("^[+]"; "") | sub("^[.]"; "0.") | sub("[.](?=[eE]|$)"; ".0")
                 | try tonumber catch null
            else null end
            | if type == "number" and isfinite and . >= 0 then . else null end;
        ($code | test("^2")) as $answered
        | ($headers | gsub("\r\n"; "\n") | [splits("\n\n") | select(test("^HTTP/[0-9.]+ "))] | last // "") as $headers
        | ([$headers | splits("\n") | select(ascii_downcase | startswith("x-litellm-response-cost:"))
            | sub("^[^:]*:[ \t]*"; "") | sub("[ \t]+$"; "")] | last // "" | dollars) as $billed
        | ([$body | try fromjson catch null] | if length == 1 then .[0] else null end) as $b
        | (if ($b | type) == "object" and ($b.usage | type) == "object"
              and all($b.usage.input_tokens, $b.usage.output_tokens;
                  type == "number" and isfinite and . >= 0 and . == floor)
           then ($b.usage.input_tokens * $settings.price_per_mtok.input
                 + $b.usage.output_tokens * $settings.price_per_mtok.output) / 1000000
                | if isfinite then . else null end
           else null end) as $priced
        | (if $billed != null then $billed elif $priced != null then $priced elif $answered then null else 0 end) as $cost
        | (if $answered and ($b | type) == "object" and ($b.content | type) == "array"
           then [$b.content[] | objects | select(.type == "text") | .text | strings] | join("")
           else null end) as $text
        | (if $text == null then null
           else [$text | sub("^[[:space:]]+"; "") | sub("[[:space:]]+$"; "") | try fromjson catch null]
                | if length == 1 then .[0] else null end end) as $v
        | if $status != 0 then
             {ok: false, cost: $cost, why: "an incomplete response from \($base) (curl \($status)): \($error | oneline)"}
          elif ($v | type) == "object" and ($v | keys) == ["reason", "verdict"]
             and ($v.verdict | IN("asserts", "denies", "absent"))
             and ($v.reason | type) == "string" and ($v.reason | test("[^[:space:]]"))
          then {ok: true, verdict: $v.verdict, reason: ($v.reason | gsub("[[:space:]]+"; " ") | sub("^ "; "") | sub(" $"; "")), cost: $cost}
          elif $answered then {ok: false, cost: $cost, why: "an answer that is not one JSON object {verdict, reason}: \($text // $body | oneline)"}
          elif $code == "000" then {ok: false, cost: $cost, why: "no answer from \($base): \($error | oneline)"}
          else {ok: false, cost: $cost, why: "HTTP \($code): \($body | oneline)"} end'
}

# Judges the item whose cache key is $1 into $work/result-$1.json:
# {key, verdict, reason, cost, calls, cached}. A stop is this script's to carry out (stop_batch),
# so the job and what it runs leave TERM, INT and HUP to it: none ends before what it started.
judge_one() {
    local key="$1" try line kept lock_fd call
    trap '' TERM INT HUP
    exec {lock_fd}>"$cache/.$key.lock"
    flock "$lock_fd"
    if [ -f "$cache/$key.json" ]; then
        jq -c --arg key "$key" '{key: $key, verdict, reason, cost: 0, calls: 0, cached: true}' \
            "$cache/$key.json" >"$work/result-$key.json"
        return 0
    fi
    # The instructions are the system prompt; the record and the claim are data, one JSON object
    # of two strings in the user turn.
    jq -nc --slurpfile item "$work/item-$key.json" --arg prompt "$prompt_text" --argjson settings "$settings" '
        $item[0] as $i
        | {model: $settings.model, max_tokens: $settings.max_tokens, temperature: $settings.temperature,
           system: $prompt,
           messages: [{role: "user", content: ({record: $i.text, claim: $i.claim} | tojson)}]}' \
        >"$work/request-$key.json"
    : >"$work/attempts-$key.jsonl"
    for try in 1 2; do
        # The call's id, unique in this ledger: this batch's process, the item and the try. Its
        # marker says it is in flight until its entry is in the ledger.
        call="$$-$key-$try"
        : >"$work/flight-$call"
        # An answer this script could not read may still have been billed: its cost is unknown.
        line="$(attempt "$work/request-$key.json" "$work/answer-$key-$try")" ||
            line='{"ok":false,"cost":null,"why":"cannot read the judge'"'"'s answer"}'
        printf '%s\n' "$line" >>"$work/attempts-$key.jsonl"
        # The call's cost reaches the ledger as it ends, one short line in one append.
        [ -z "$ledger" ] || jq -c --arg id "$call" '{id: $id, cost, calls: 1}' <<<"$line" >>"$ledger"
        rm -f -- "$work/flight-$call"
        case "$line" in '{"ok":true,'*) break ;; esac
        # A gateway that refused or dropped the request gets a moment before it is asked again.
        [ "$try" -eq 2 ] || [[ $line == *'"why":"an answer that'* ]] || sleep 2
    done
    jq -sc --arg key "$key" '
        (map(.cost) | if any(. == null) then null else add end) as $cost
        | last as $last
        | {key: $key, verdict: (if $last.ok then $last.verdict else null end),
           reason: (if $last.ok then $last.reason else $last.why end), cost: $cost, calls: length,
           cached: false}' "$work/attempts-$key.jsonl" >"$work/result-$key.json"
    case "$line" in
    '{"ok":true,'*)
        kept="$cache/.$key.$BASHPID"
        printf '%s\n' "$line" >"$kept" && mv -f "$kept" "$cache/$key.json"
        ;;
    esac
}

declare -A first=()
: >"$work/order.jsonl"
active=0
for ((i = 0; i < n; i++)); do
    key="${keys[i]}"
    if [ -n "${first[$key]:-}" ]; then
        printf '{"key":"%s","fresh":false}\n' "$key" >>"$work/order.jsonl"
        continue
    fi
    first[$key]=1
    printf '{"key":"%s","fresh":true}\n' "$key" >>"$work/order.jsonl"
    printf '%s\n' "${items[i]}" >"$work/item-$key.json"
    judge_one "$key" &
    active=$((active + 1))
    if [ "$active" -ge "$jobs" ]; then
        wait -n || :
        active=$((active - 1))
    fi
done
wait
cat "$work"/result-*.json >"$work/results.jsonl" || die 'cannot read the judge'"'"'s verdicts'
# An item judged before in this batch repeats that verdict, at no cost, as one from the cache.
jq -nc --slurpfile results "$work/results.jsonl" --slurpfile order "$work/order.jsonl" '
    ($results | map({key, value: .}) | from_entries) as $by_key
    | [inputs] | to_entries[]
    | $order[.key] as $o
    | ($by_key[$o.key] // error("the judge has no verdict line for an item")) as $r
    | .value | del(.text)
      + if $o.fresh then $r | del(.key)
        else {verdict: $r.verdict, reason: $r.reason, cost: 0, calls: 0, cached: ($r.verdict != null)} end' \
    "$work/items.jsonl" || die 'cannot write the judge'"'"'s verdicts'
