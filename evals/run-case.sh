#!/bin/sh
# One run of one eval case (evals/README.md): a copy of the case's tree and windows, a local
# `ctx serve` of that copy, the ingest runner over it, and the facts the scorer reads.
# scripts/eval runs it as root in the image under test (evals/Dockerfile), or on a machine that
# has the runner installed (--installed); the runner and ctx are the ones on PATH.
#
#   run-case.sh --case <dir> --out <dir> --engine replay|windows --run <name> [--port <n>]
#
# The case directory holds tree/, data/ (data/windows/ and what else the data directory holds),
# threads.txt and expect.txt; it is only read. Into --out it writes:
#   run.log      the runner's standard output and error, every cycle's: the job log, with one
#                message_end line, carrying the turn's cost, for each model turn
#   server.log   the ctx server's output
#   diff.tsv     `git diff --name-status` from the case tree's commit to the end state
#   end.jsonl    one line for each path expect.txt names and each path the run changed:
#                {path, exists, changed, added, frontmatter, cites, text}, from `ctx record show
#                --json` of the end state; added is a path the diff shows as created (status A); a
#                path the end state lacks has exists false; a markdown record ctx cannot read
#                there exits 3
#   results.jsonl the runner's session results (kind, threads, done, status, cost, turns)
#   run.json     {engine, exit, cycles, started, ended, base, head, left, port, threads,
#                thread_keys, requested, stubs, assigned, undone}: left is the work the engine left
#                with no progress, or null; threads the number of the case's pointers; thread_keys
#                the thread keys the server names for them, whatever the engine, by which the
#                summary joins the cases of one thread (evals/units.jq); requested those keys again
#                for a replay, which must finish them, and none for windows; stubs the fixture's
#                stubs, which the scorer ignores and a run writes to only outside the fixture;
#                assigned the threads the replay's workers were given; undone the requested threads
#                no worker finished
# It exits 0 once those files are written, whatever the runner did (run.json's exit and left say
# that), and 3 when it could not set the run up, read the state it decides by or read its end
# state, which is no verdict on the engine. A case whose own windows hold no message of a pointer
# its threads.txt names is built wrong, and exits 3 too.
#
# The engine is the runner's own. `replay` runs `run-cycle.sh replay <threads.txt>`, the thread
# ingest over the case's threads, and then `run-cycle.sh review` while a review waits, at most
# three times, as the thread trial drained its reviews. `windows` runs `run-cycle.sh` with no
# argument, the windows ingest over every pending window, again while a window is pending and the
# last cycle moved the marker, at most five cycles. Work the engine leaves is run.json's `left`:
# a cycle that left work and made no progress is the engine's, so the run fails with that reason;
# work still waiting when the cycles ran out while each one progressed is the harness's limit, no
# verdict on the engine, so the script exits 3. A state it cannot read exits 3 too.
set -eu
umask 022

fail_setup() { echo "eval-run: $*" >&2; exit 3; }

case_dir='' out='' engine='' run='' port=8181
while [ "$#" -gt 0 ]; do
    [ "$#" -ge 2 ] || fail_setup "usage: run-case.sh --case <dir> --out <dir> --engine replay|windows --run <name> [--port <n>]"
    case "$1" in
    --case) case_dir="$2" ;;
    --out) out="$2" ;;
    --engine) engine="$2" ;;
    --run) run="$2" ;;
    --port) port="$2" ;;
    *) fail_setup "unknown argument $1" ;;
    esac
    shift 2
done
[ -d "$case_dir/tree" ] && [ -d "$case_dir/data/windows" ] && [ -f "$case_dir/threads.txt" ] &&
    [ -f "$case_dir/expect.txt" ] || fail_setup "cannot read the case $case_dir"
[ -d "$out" ] || fail_setup "cannot write to $out"
case "$engine" in replay | windows) ;; *) fail_setup "--engine must be replay or windows: '$engine'" ;; esac
case "$port" in '' | *[!0-9]*) fail_setup "--port must be a number: '$port'" ;; esac
case_dir="$(CDPATH='' cd -- "$case_dir" && pwd)"
out="$(CDPATH='' cd -- "$out" && pwd)"

# The scratch is root's and 0755, so the session's user can read the data directory in it and
# write nothing there (run-cycle.sh checks both); its run-time files go under data/agent-sessions,
# which the runner makes and hands over itself.
scratch="$(mktemp -d)"
chmod 0755 "$scratch"
server_pid=''
cleanup() {
    if [ -n "$server_pid" ]; then
        kill "$server_pid" 2>/dev/null || :
        wait "$server_pid" 2>/dev/null || :
    fi
    rm -rf "$scratch"
}
trap cleanup EXIT
trap 'exit 1' HUP INT TERM

# The tree: the case's, as one commit of a repository of its own. The bare clone the server pushes
# to is made below, once the fixture's stubs are in.
cp -R "$case_dir/tree" "$scratch/source"
git -C "$scratch/source" init -q -b main
git -C "$scratch/source" config user.name 'ctx eval'
git -C "$scratch/source" config user.email eval@example.org
git -C "$scratch/source" add -A
git -C "$scratch/source" commit -qm 'Eval case tree' || fail_setup 'cannot commit the case tree'

# The data directory: the case's windows and whatever else its data/ holds, each window with the
# record delta the fetch would have written beside it.
cp -R "$case_dir/data" "$scratch/data"
# Every ctx call but the runner's reads this copy and no server: an empty CTX_SERVER also sets
# aside a server a user config names.
local_ctx() {
    env -u CTX_SERVER_AUDIENCE -u CTX_MEMORY -u CTX_MEMORY_REMOTE CTX_SERVER='' \
        CTX_DATA_DIR="$scratch/data" CTX_STATE_DIR="$scratch/local-state" ctx "$@"
}
for dir in "$scratch"/data/windows/*; do
    [ -d "$dir" ] || continue
    local_ctx --memory "$scratch/source" delta --window "${dir##*/}" --write >/dev/null ||
        fail_setup "cannot write the delta of window ${dir##*/}"
done
chmod -R a+rX,go-w "$scratch/data"

# The fixture's stubs. A case's tree holds the records the case is about and no more, so a link of
# one of them to a record the fixture leaves out has no file. `ctx serve` refuses a write to a
# record whose own link has no file, a `gap` finding (src/server/write/validation.rs), so a correct
# append would be refused for the fixture's shape rather than the engine's work. The harness writes
# a stub at each such link, in the served copy alone: the case directory is only read. Each stub
# says it stands for a record held outside the case; run.json's `stubs` names them, and the scorer
# counts a write to one as a write outside the fixture (evals/score.jq).
stub_body='---
type: note
status: held
---

# Held outside this case'"'"'s fixture

The eval harness wrote this stub, in the copy it serves, so the link to this record resolves. The
record it stands for is held outside this case: its text is no part of the case, and a run that
writes here has written outside the fixture.
'
: >"$scratch/stubs"
# `ctx sweep` answers 1 where it found anything to report, a stale record among them, so what it
# wrote decides, not its exit status: an answer it could not write is no verdict.
sweep_gaps() {
    local_ctx --json --memory "$scratch/source" sweep >"$scratch/sweep.json" 2>/dev/null || :
    jq -r '[.data.gaps[]?.target | strings] | unique[]' "$scratch/sweep.json" 2>/dev/null ||
        fail_setup "ctx sweep could not read the case tree$1"
}
gap_targets="$(sweep_gaps '')"
while IFS= read -r target; do
    [ -n "$target" ] || continue
    # A stub is written under the tree's root, so a target that is absolute or climbs out of it,
    # and one whose path the harness could not name, has no stub and no verdict.
    case "/$target" in
    //* | */../* | */./* | *"$(printf '\t')"* | *' '*) fail_setup "the case links to '$target', which the harness cannot stub" ;;
    esac
    stub="$target"
    case "$stub" in *.md) ;; *) stub="$stub.md" ;; esac
    mkdir -p "$scratch/source/${stub%/*}" 2>/dev/null || :
    printf '%s' "$stub_body" >"$scratch/source/$stub" || fail_setup "cannot write the stub $stub"
    printf '%s\n' "$stub" >>"$scratch/stubs"
done <<EOF
$gap_targets
EOF
if [ -s "$scratch/stubs" ]; then
    git -C "$scratch/source" add -A
    git -C "$scratch/source" commit -qm 'Eval fixture stubs' || fail_setup 'cannot commit the fixture stubs'
    # Every link resolves now, or the write the gap refuses is still refused: a target no stub
    # filled, such as one written relative to its own record, is no verdict.
    unfilled="$(sweep_gaps ' with its stubs' | paste -sd, - | sed 's/,/, /g')"
    [ -z "$unfilled" ] || fail_setup "the harness could not stub the link(s): $unfilled"
fi
stubs="$(jq -Rsc 'split("\n") | map(select(length > 0))' <"$scratch/stubs")" ||
    fail_setup 'cannot read the fixture'"'"'s stubs'

# The bare clone, which is where the server pushes each write.
git clone -q --bare "$scratch/source" "$scratch/tree.git"
base="$(git --git-dir="$scratch/tree.git" rev-parse refs/heads/main)"

# The server, on loopback, as the trial served its copies (runner/thread-trial.sh, start_server).
env -u CTX_SERVER_AUDIENCE CTX_SERVER='' CTX_DATA_DIR="$scratch/data" CTX_MEMORY_REMOTE="$scratch/tree.git" \
    CTX_MEMORY="$scratch/served" CTX_STATE_DIR="$scratch/server-state" \
    ctx serve --index-wait 600 --local-listen "127.0.0.1:$port" --local-caller 'ctx eval <eval@example.org>' \
    >"$out/server.log" 2>&1 &
server_pid=$!
ready=0 waited=0
while [ "$waited" -lt 900 ]; do
    kill -0 "$server_pid" 2>/dev/null || fail_setup "the ctx server exited; see server.log"
    if grep -Fxq "local-listen 127.0.0.1:$port" "$out/server.log" &&
        env -u CTX_SERVER_AUDIENCE CTX_SERVER="http://127.0.0.1:$port" ctx protocol >/dev/null 2>&1; then
        ready=1
        break
    fi
    waited=$((waited + 1))
    sleep 1
done
[ "$ready" -eq 1 ] || fail_setup "the ctx server did not answer in 900 s; see server.log"

export CTX_SERVER="http://127.0.0.1:$port" CTX_DATA_DIR="$scratch/data" CTX_EXECUTION="$run"
unset CTX_SERVER_AUDIENCE CTX_MEMORY CTX_MEMORY_REMOTE CTX_LEASE_BUCKET
# An image under test may name its own provider file; one that names none reads the provider file
# evals/Dockerfile writes.
[ -n "${CTX_MODELS_FILE:-}" ] || export CTX_MODELS_FILE=/etc/ctx-memory/eval-models.yml
: >"$out/run.log"
started="$(date +%s)"
status=0 cycles=0
threads="$scratch/threads.txt"
grep -v '^[[:space:]]*$' "$case_dir/threads.txt" | grep -v '^#' >"$threads" || :
chmod 0644 "$threads"
# Each runner call gets a task attempt of its own (CLOUD_RUN_TASK_ATTEMPT), so its sessions are
# named apart from the earlier calls' and still count as this run's.
runner() {
    cycle_status=0
    CLOUD_RUN_TASK_ATTEMPT="$cycles" run-cycle.sh "$@" >>"$out/run.log" 2>&1 || cycle_status=$?
    cycles=$((cycles + 1))
    [ "$cycle_status" -eq 0 ] || status="$cycle_status"
}
# The reviews waiting in the thread state, read as the runner reads it (runner/lib/threads.sh,
# load_thread_state): an absent or null reviews list is none, and one that is not an array is a
# state it cannot read.
reviews_waiting() {
    state="$scratch/data/agent-sessions/thread-state.json"
    if [ -f "$state" ]; then
        jq -e '(.reviews // []) | arrays | length' "$state" || fail_setup "cannot read the thread state's reviews"
    else
        echo 0
    fi
}
marker_state() {
    cat "$scratch/data/marker.json" "$scratch/data/marker-page.json" 2>/dev/null | sha256sum
}
pending_windows() {
    pending_answer="$(ctx pending --json 2>/dev/null)" || fail_setup 'ctx pending failed, so the windows left are unknown'
    printf '%s' "$pending_answer" | jq -e '.data.windows | arrays | length' ||
        fail_setup 'cannot read the windows ctx pending lists'
}
# The thread keys the server names for the case's pointers, as run-cycle.sh's replay reads them
# (runner/lib/threads.sh, read_replay_threads), whatever the engine: the summary joins by them the
# cases that read one thread, though they list different messages of it (evals/units.jq). ctx names
# a key for every pointer it answers for, so a `ctx thread` that fails or names none, under either
# engine, is no verdict: the case's units could not be known. A pointer whose thread the case's
# windows do not hold is keyed as itself, with no stored message, which is a case built wrong: it
# would be joined by that pointer alone, and its end state scored though the engine saw nothing, so
# it is no verdict either. The keys are the threads a replay must finish; the windows engine
# finishes no thread of its own, so it only records them.
set -- thread --json
while IFS= read -r pointer; do set -- "$@" "$pointer"; done <"$threads"
thread_answer="$(ctx "$@" 2>/dev/null)" ||
    fail_setup 'ctx thread failed, so the thread keys of the case'"'"'s pointers are unknown'
unstored="$(printf '%s' "$thread_answer" |
    jq -r '[.data.threads[]? | select((.stored_messages | numbers) == 0) | .input | strings] | join(", ")' 2>/dev/null)" ||
    fail_setup 'cannot read the threads ctx thread names for the case'"'"'s pointers'
[ -z "$unstored" ] ||
    fail_setup "the case's data holds no message of the thread(s) of: $unstored"
thread_keys="$(printf '%s' "$thread_answer" |
    jq -ce '[.data.threads[]?.thread_key | strings] | unique | select(length > 0)' 2>/dev/null)" ||
    fail_setup 'ctx thread names no thread for the case'"'"'s pointers'
requested='[]'
[ "$engine" != replay ] || requested="$thread_keys"
left=''
case "$engine" in
replay)
    CTX_INGEST_MODE=threads runner replay "$threads"
    waiting="$(reviews_waiting)"
    while [ "$waiting" -gt 0 ]; do
        if [ "$cycles" -gt 3 ]; then
            fail_setup "$waiting review(s) still wait after three drains, each of which drained some; the harness's limit, not the engine's verdict"
        fi
        CTX_INGEST_MODE=threads runner review
        before_drain="$waiting"
        waiting="$(reviews_waiting)"
        if [ "$waiting" -ge "$before_drain" ]; then
            left="$waiting review(s) still wait after a review drain that drained none"
            break
        fi
    done
    ;;
windows)
    while :; do
        before="$(marker_state)"
        CTX_INGEST_MODE=windows runner
        pending="$(pending_windows)"
        [ "$pending" -gt 0 ] || break
        if [ "$(marker_state)" = "$before" ]; then
            left="$pending window(s) still pending after a cycle that moved no marker"
            break
        fi
        if [ "$cycles" -ge 5 ]; then
            fail_setup "$pending window(s) still pending after five cycles, each of which moved the marker; the harness's limit, not the engine's verdict"
        fi
    done
    ;;
esac
ended="$(date +%s)"

# The end state: the bare clone's main, read from a checkout of its own with the image's ctx.
kill "$server_pid" 2>/dev/null || :
wait "$server_pid" 2>/dev/null || :
server_pid=''
head="$(git --git-dir="$scratch/tree.git" rev-parse refs/heads/main)" || fail_setup 'cannot read the end state'
git --git-dir="$scratch/tree.git" diff --name-status --no-renames -z "$base" "$head" >"$scratch/diff" ||
    fail_setup 'cannot diff the end state'
jq -Rrs '
    split("\u0000")[:-1] as $parts
    | range(0; $parts | length; 2) as $n
    | $parts[$n + 1] as $path
    | if ($path | test("[\t\r\n]")) then error("a changed path holds a tab or line break")
      else "\($parts[$n])\t\($path)" end' "$scratch/diff" >"$out/diff.tsv" ||
    fail_setup 'cannot read the changed paths'
git clone -q "$scratch/tree.git" "$scratch/end"
{
    cut -f1 "$case_dir/expect.txt" | grep -v '^#' | grep -v '[*]' || :
    cut -f2 "$out/diff.tsv"
} | grep -v '^[[:space:]]*$' | sort -u >"$scratch/paths"
: >"$out/end.jsonl"
while IFS= read -r path; do
    # The diff's status of the path: none where the run left it as it was, A where it created it.
    # The path reaches awk through its environment, as -v would read a backslash in it as an escape.
    diff_status="$(path="$path" awk -F '\t' '$2 == ENVIRON["path"] {print $1; exit}' "$out/diff.tsv")"
    changed=false added=false exists=false
    [ -z "$diff_status" ] || changed=true
    [ "$diff_status" != A ] || added=true
    [ ! -f "$scratch/end/$path" ] || exists=true
    if [ "$exists" = true ] && [ "${path%.md}" != "$path" ]; then
        # A markdown record the end state holds and ctx cannot read has no verdict: an empty one in
        # its place would meet every expectation of an absent field. ctx answers a frontmatter block
        # it cannot parse with an empty frontmatter, so a record whose text opens one and whose
        # answer holds no field is one it could not read.
        show="$(CTX_SERVER='' CTX_STATE_DIR="$scratch/end-state" ctx --memory "$scratch/end" record show --json -- "$path" 2>/dev/null)" ||
            fail_setup "ctx record show could not read $path in the end state"
        printf '%s' "$show" | jq -e '(.data.frontmatter | objects | length > 0) or ((.data.text | strings | test("^---\r?\n")) | not)' >/dev/null ||
            fail_setup "ctx record show could not read the frontmatter of $path in the end state"
        printf '%s' "$show" | jq -ce --arg path "$path" --argjson changed "$changed" --argjson added "$added" '
            (.data.frontmatter | objects) as $frontmatter | (.data.cites | arrays) as $cites
            | (.data.text | strings) as $text
            | {path: $path, exists: true, changed: $changed, added: $added,
               frontmatter: $frontmatter, cites: $cites, text: $text}' >>"$out/end.jsonl" ||
            fail_setup "ctx record show's answer for $path in the end state has no frontmatter, cites or text"
    else
        # A file that is no markdown record, such as ctx.toml, and a path the end state lacks have
        # no frontmatter, cites or text.
        jq -nc --arg path "$path" --argjson exists "$exists" --argjson changed "$changed" --argjson added "$added" \
            '{path: $path, exists: $exists, changed: $changed, added: $added, frontmatter: {}, cites: [], text: ""}' >>"$out/end.jsonl"
    fi
done <"$scratch/paths"

set -- "$scratch"/data/agent-sessions/*.result.json
if [ -f "$1" ]; then
    jq -c '{session, kind, threads, done, status, cost, turns}' "$@" >"$out/results.jsonl" ||
        fail_setup 'cannot read the sessions'"'"' results'
else
    : >"$out/results.jsonl"
fi
# The threads the replay's worker sessions finished, as the thread trial counted them (a
# cross-thread or review session is no thread's), against the threads the case requested: a
# replay that took none of them, or left one undone, assigned or not, did not do the work its end
# state is scored for. A
# worker result without its threads and done lists, which every session result holds
# (runner/lib/sessions.sh, write_session_result), cannot be read, rather than count as no threads.
threads_given="$(grep -cv '^[[:space:]]*$' "$threads" || :)"
work="$(jq -sc --argjson requested "$requested" '
    map(select(.kind != "cross" and .kind != "review")) as $workers
    | ([$workers[].threads[]] | unique) as $assigned
    | ([$workers[].done[].thread] | unique) as $done
    | {assigned: ($assigned | length), undone: ($requested - $done)}' "$out/results.jsonl")" ||
    fail_setup 'cannot read the sessions'"'"' results'
jq -nc --arg engine "$engine" --argjson exit "$status" --argjson cycles "$cycles" \
    --argjson started "$started" --argjson ended "$ended" --arg base "$base" --arg head "$head" \
    --arg left "$left" --argjson port "$port" --argjson work "$work" --argjson given "$threads_given" \
    --argjson requested "$requested" --argjson thread_keys "$thread_keys" --argjson stubs "$stubs" \
    '{engine: $engine, exit: $exit, cycles: $cycles, started: $started, ended: $ended, base: $base,
      head: $head, left: (if $left == "" then null else $left end), port: $port,
      threads: $given, thread_keys: $thread_keys, requested: $requested, stubs: $stubs,
      assigned: $work.assigned, undone: $work.undone}' \
    >"$out/run.json"
