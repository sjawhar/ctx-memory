#!/bin/sh
set -eu

fail() { echo "thread-report: $*" >&2; exit 1; }
[ "$#" -ge 1 ] && [ "$#" -le 2 ] || fail 'usage: thread-report.sh <sessions_dir> [<execution>]'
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
    set -- "$dir/$execution"*.result.json
else
    set -- "$dir"/*.result.json
fi
results='[]'
if [ -f "$1" ]; then
    results="$(jq -sc -L "$library" --arg execution "$execution" 'include "contract";
        map(select($execution == "" or (.session | session_name($execution))))' "$@")" || fail 'could not read session results'
fi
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
          elif $done==null then "not-done"
          elif any($done.dispositions[]?;has("record")) then "written"
          else "none" end;
    ["thread_key","session","outcome","cost_usd","wall_seconds","turns"],
    (.[] as $s | ($s.threads|length) as $n | $s.threads[] as $key
        | [$key,$s.session,outcome($s;$key),($s.cost/$n),(($s.ended-$s.started)/$n),($s.turns/$n)]),
    ["total","","",([.[].cost]|add),([.[]|.ended-.started]|add),([.[].turns]|add)]
    | @tsv'
