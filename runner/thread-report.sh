#!/bin/sh
set -eu

fail() { echo "thread-report: $*" >&2; exit 1; }
[ "$#" -eq 2 ] || fail 'usage: thread-report.sh <job log> <execution>'
log="$1"
execution="$2"
case "$execution" in
[!A-Za-z0-9]* | *[!A-Za-z0-9_-]*) fail "not an execution name: '$execution'" ;;
esac
[ -f "$log" ] || fail "cannot read $log"
# The library is the directory lib beside this script, as beside run-cycle.sh.
case "$0" in
*/*) library="${0%/*}/lib" ;;
*) library=lib ;;
esac
# Each thread of execution $execution's `ctx extract` calls in the job log, by the `message_end`
# lines contract.jq's extract_lines reads: the sums of its lines' cost and duration_ms, its turns,
# the lines that are model calls (model_call), and its outcome, `skipped` or `filtered` when every
# line of it says so and `called` otherwise. A line with no cost or no duration_ms fails the
# report, naming its thread, and so does a log with no thread's line.
lines="$(jq -Rnc -L "$library" --arg execution "$execution" 'include "contract"; [inputs | fromjson? | objects] | extract_lines($execution)' "$log")" ||
    fail "could not read $log"
[ "$lines" != '[]' ] || fail "no message_end lines of a thread in $log for '$execution'"
missing="$(printf '%s' "$lines" | jq -r -L "$library" 'include "contract";
    group_by(.thread)[]
    | (select(cost_sum == null) | "no cost for thread \(.[0].thread)"),
      (select(seconds_sum == null) | "no duration_ms for thread \(.[0].thread)")')"
if [ -n "$missing" ]; then
    printf '%s\n' "$missing" | while IFS= read -r why; do echo "thread-report: $why" >&2; done
    exit 1
fi
printf '%s' "$lines" | jq -r -L "$library" 'include "contract";
    (reduce .[] as $line ({order: [], by: {}};
        (if .by[$line.thread] == null then .order += [$line.thread] else . end)
        | .by[$line.thread] += [$line])) as $threads
    | ["thread_key","session","outcome","cost_usd","wall_seconds","turns"],
      ($threads.order[] as $key | $threads.by[$key] as $own
        | ($own | map(.message.stopReason) | unique) as $stops
        | [$key, $own[0].session,
           (if $stops == ["skipped"] then "skipped" elif $stops == ["filtered"] then "filtered" else "called" end),
           ($own | cost_sum), ($own | seconds_sum), ($own | map(select(model_call)) | length)]),
      ["total","","",cost_sum,seconds_sum,(map(select(model_call)) | length)]
    | @tsv'
