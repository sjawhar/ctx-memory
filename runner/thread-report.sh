#!/bin/sh
set -eu

fail() { echo "thread-report: $*" >&2; exit 1; }
[ "$#" -ge 1 ] && [ "$#" -le 2 ] || fail 'usage: thread-report.sh <sessions_dir | job log> [<execution>]'
dir="$1"
execution="${2-}"
# With an execution, its sessions' results in every task attempt of it, as the runner's
# contract.jq names them (session_name), and no other execution's. Only the files that begin with
# the execution's name are read, so the report does not grow with the other executions a
# long-lived share holds; session_name drops another execution whose name begins the same way. The
# library is the directory lib beside this script, as beside run-cycle.sh.
case "$0" in
*/*) library="${0%/*}/lib" ;;
*) library=lib ;;
esac
if [ -n "$execution" ]; then
    case "$execution" in
    [!A-Za-z0-9]* | *[!A-Za-z0-9_-]*) fail "not an execution name: '$execution'" ;;
    esac
fi
# A file is a job log, as thread mode writes it: each thread's `message_end` lines, one a model
# call, with its cost and its duration_ms, and one cost-0 line for a thread that made no call,
# whose stopReason, `skipped` or `filtered`, says why. Other lines, and `message_end` lines that
# name no thread (a windows or pass session's turns), are left out. A thread's row sums its
# lines; its turns are its model calls, so a skipped or filtered line counts none, and an `error`
# line counts one. Its outcome is `skipped` or `filtered` when every line of it says so, and
# `called` otherwise. With an execution, only the lines of its sessions (`<execution>.t<K>`, in
# any task attempt) count.
if [ -f "$dir" ]; then
    lines="$(jq -Rnc -L "$library" --arg execution "$execution" 'include "contract";
        [inputs | fromjson? | objects
            | select(.type == "message_end" and (.thread | type) == "string" and (.session | type) == "string")
            | select($execution == "" or (.session | session_name($execution)))]' "$dir")" ||
        fail "could not read $dir"
    [ "$lines" != '[]' ] || fail "no message_end lines of a thread in $dir for '$execution'"
    missing="$(printf '%s' "$lines" | jq -r '[.[] | select((.cost | type) != "number") | .thread] | unique | .[]')"
    if [ -n "$missing" ]; then
        printf '%s\n' "$missing" | while IFS= read -r key; do echo "thread-report: no cost for thread $key" >&2; done
        exit 1
    fi
    printf '%s' "$lines" | jq -e 'all(.[]; (.duration_ms | type) == "number" and .duration_ms >= 0)' >/dev/null ||
        fail "a message_end line in $dir has no duration_ms"
    printf '%s' "$lines" | jq -r '
        def turn: .message.stopReason | IN("skipped", "filtered") | not;
        (reduce .[] as $line ({order: [], by: {}};
            (if .by[$line.thread] == null then .order += [$line.thread] else . end)
            | .by[$line.thread] += [$line])) as $threads
        | ["thread_key","session","outcome","cost_usd","wall_seconds","turns"],
          ($threads.order[] as $key | $threads.by[$key] as $own
            | ($own | map(.message.stopReason) | unique) as $stops
            | [$key, $own[0].session,
               (if $stops == ["skipped"] then "skipped" elif $stops == ["filtered"] then "filtered" else "called" end),
               ($own | map(.cost) | add), ($own | map(.duration_ms) | add / 1000), ($own | map(select(turn)) | length)]),
          ["total","","",(map(.cost) | add),(map(.duration_ms) | add / 1000),(map(select(turn)) | length)]
        | @tsv'
    exit 0
fi
results='[]'
if [ -n "$execution" ]; then
    set -- "$dir/$execution"*.result.json
    if [ -f "$1" ]; then
        results="$(jq -sc -L "$library" --arg execution "$execution" 'include "contract";
            map(select(.session | session_name($execution)))' "$@")" || fail 'could not read session results'
    fi
else
    # Every result in the directory, however many a long-lived share holds: find lists them and
    # xargs hands them to cat in as many calls as the command line takes, in byte order (sort
    # under LC_ALL=C), the order the shell's glob gives them. A result cat cannot read fails the
    # report (xargs then exits non-zero), as one jq cannot parse does.
    contents="$(mktemp)" || fail 'could not make a scratch file'
    trap 'rm -f "$contents"' EXIT
    if ! find "$dir" -mindepth 1 -maxdepth 1 -name '*.result.json' ! -name '.*' -print0 |
        LC_ALL=C sort -z | xargs -0r cat -- >"$contents"; then
        fail 'could not read session results'
    fi
    results="$(jq -sc . "$contents")" || fail 'could not read session results'
fi
# A maintenance pass's chunk sessions leave results beside the thread workers' (kind chunk, with
# records rather than threads); a report of threads leaves them out.
results="$(printf '%s' "$results" | jq -c 'map(select(.kind != "chunk"))')" || fail 'could not read session results'
[ "$results" != '[]' ] || fail "no session results in $dir for '$execution'"
results="$(printf '%s' "$results" | jq -c 'if all(.[]; (.threads|type)=="array" and (.started|type)=="number" and (.ended|type)=="number" and .ended>=.started and (.turns|type)=="number" and ((.cost|type)=="number" or .cost==null)) then . else error("invalid session results") end')" || fail 'could not read session results'
missing="$(printf '%s' "$results" | jq -r '.[]|select(.cost==null)|if (.threads|length)>0 then .threads[] else "<no threads in session \(.session)>" end')"
if [ -n "$missing" ]; then
    printf '%s\n' "$missing" | while IFS= read -r key; do echo "thread-report: no cost for thread $key" >&2; done
    exit 1
fi
printf '%s' "$results" | jq -er 'any(.[];.threads|length>0)' >/dev/null || fail 'no threads in session results'
printf '%s' "$results" | jq -r '
    def outcome($s;$key):
        ($s.done//[]|map(select(.thread==$key))|first) as $done
        | if $s.kind=="cross" then "cross"
          elif $s.kind=="review" then "review"
          elif $done==null then "not-done"
          elif any($done.dispositions[]?;has("record")) then "written"
          else "none" end;
    ["thread_key","session","outcome","cost_usd","wall_seconds","turns"],
    (.[] as $s | ($s.threads|length) as $n | $s.threads[] as $key
        | [$key,$s.session,outcome($s;$key),($s.cost/$n),(($s.ended-$s.started)/$n),($s.turns/$n)]),
    ["total","","",([.[].cost]|add),([.[]|.ended-.started]|add),([.[].turns]|add)]
    | @tsv'
