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
#   results.jsonl the session results of this run (CTX_EXECUTION's): kind, threads, done, status, cost, turns
#   run.json     {engine, exit, cycles, started, ended, base, head, left, port, threads,
#                thread_keys, requested, gaps, assigned, undone}: left is the work the engine left
#                with no progress, or null; threads the number of the case's pointers; thread_keys
#                the thread keys the server names for them, whatever the engine, by which the
#                summary joins the cases of one thread (evals/units.jq); requested those keys again
#                for a replay, which must finish them, and none for windows; gaps the records whose
#                write the server refused for a link the case holds no file for, which the scorer
#                names in the run's reasons; assigned the threads the
#                replay's workers were given; undone the requested threads no worker finished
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

# The ctx the eval reads results by. From 0.4.18 on, the server refuses a write only for a
# structural finding the case's starting tree did not already hold
# (src/server/write/validation.rs), so a case trimmed to the records it is about takes the
# engine's correct write though its own records link to records the case leaves out. Released as
# ctx-x86_64-unknown-linux-musl.tar.gz, sha256
# 661bd0553c675a10cbb4b89fbf031ac8ccdd16b1945d29b954c39a323731067e, which holds the binary of
# sha256 8f5305ceb6c6c345eb84c4d84f69d9669215607bde18aa4df9267e9e3bdddb2f
# (https://github.com/sjawhar/ctx-memory/releases/tag/v0.4.18, SHA256SUMS).
CTX_VERSION_MIN=0.4.18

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

# The tree: the case's, as one commit of a repository of its own, which the bare clone the server
# pushes to is made from below.
cp -R "$case_dir/tree" "$scratch/source"

# The ctx the image gives the run must be the one the eval reads results by: from 0.4.18 on, the
# server refuses a write only for a structural finding the case's starting tree did not already
# hold (src/server/write/validation.rs), so a case trimmed to the records it is about, whose
# records link to records it leaves out, takes the engine's correct write. An older server refuses
# that write for the fixture's shape rather than the engine's work, so the run has no verdict.
ctx_version="$(ctx --version 2>/dev/null | awk '{print $NF}')"
case "$ctx_version" in
'' | *[!0-9.]*) fail_setup "cannot read the ctx version: '$ctx_version'" ;;
esac
[ "$(printf '%s\n%s\n' "$CTX_VERSION_MIN" "$ctx_version" | sort -V | head -n 1)" = "$CTX_VERSION_MIN" ] ||
    fail_setup "the image's ctx is $ctx_version, older than the $CTX_VERSION_MIN this eval reads results by"

# A case is copied, and `cp -R` keeps a symlink a symlink, so a link through one would reach
# outside the copy: the case directory itself, or any path the link names. A case holds its own
# records and windows and no link out of the copy, so one is a case built wrong and no verdict.
# The copy's own top is read too: a `tree` or `data` that is itself a link would otherwise be
# copied as one and written through. Each path found is named under the copy's own name, and no
# path of the scratch directory reaches a pattern, so a name holding `|` or `[` reads as any other.
# A find that fails, such as one without -printf, has listed nothing: no verdict either, rather
# than a copy read as holding no symlink.
refuse_symlinks() {
    [ ! -L "$1" ] || fail_setup "the case's $2 is a symlink"
    found="$(find "$1" -mindepth 1 -type l -printf "$2/%P\n")" ||
        fail_setup "cannot list the symlinks of the case's $2"
    [ -z "$found" ] ||
        fail_setup "the case's $2 holds the symlink(s): $(printf '%s\n' "$found" | paste -sd, - | sed 's/,/, /g')"
}
refuse_symlinks "$scratch/source" tree
# A `.git` anywhere in the tree copy, a directory or a gitfile (`gitdir: <path>`), is a repository
# or a pointer to one, which the git commands below would follow: they would commit to that
# repository and run its hooks, outside the copy. A case's tree is its records and no repository,
# so one is a case built wrong, refused before any git command runs.
found="$(find "$scratch/source" -mindepth 1 -name .git -printf "tree/%P\n")" ||
    fail_setup 'cannot list the case'"'"'s tree'
[ -z "$found" ] || fail_setup "the case's tree holds .git: $(printf '%s\n' "$found" | paste -sd, - | sed 's/,/, /g')"

git -C "$scratch/source" init -q -b main
git -C "$scratch/source" config user.name 'ctx eval'
git -C "$scratch/source" config user.email eval@example.org
git -C "$scratch/source" add -A
git -C "$scratch/source" commit -qm 'Eval case tree' || fail_setup 'cannot commit the case tree'

# The data directory: the case's windows and whatever else its data/ holds, each window with the
# record delta the fetch would have written beside it.
cp -R "$case_dir/data" "$scratch/data"
refuse_symlinks "$scratch/data" data
# The runner's own state is no case's input: its sessions' files under agent-sessions/ and the
# marker and page record the windows engine moves are what this script reads as the run's work,
# so a case whose data held one would start with work done, and a run that did nothing could pass.
held=''
for name in agent-sessions marker.json marker-page.json; do
    [ ! -e "$scratch/data/$name" ] || held="$held${held:+, }data/$name"
done
[ -z "$held" ] || fail_setup "the case's data holds the runner's own state: $held"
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
    # The run starts from windows that hold the case's work: ctx pending, as the runner first
    # reads it, lists a message of each of the case's threads. A thread a whole answer lists none
    # of is past the marker already, so a run that did nothing would leave no window pending for
    # it. Only a whole answer is read so: one that leaves later windows for the next answer, or
    # lists a window by one page of it, stops at [ingest] page_messages or its byte limit, short
    # of a thread whose window is pending all the same.
    pending_answer="$(ctx pending --json --threads 2>/dev/null)" ||
        fail_setup 'ctx pending failed, so the windows the run starts from are unknown'
    unlisted="$(printf '%s' "$pending_answer" | jq -r --argjson keys "$thread_keys" '
        if .data.later_windows == 0 and ([.data.windows[]? | select(type == "object" and .page != null)] | length) == 0 then
            [.data.threads[]?.thread_key | strings] as $listed
            | [$keys[] | select(. as $key | $listed | index($key) | not)] | join(", ")
        else "" end')" ||
        fail_setup 'cannot read the threads ctx pending lists'
    [ -z "$unlisted" ] ||
        fail_setup "ctx pending lists no message of the case's thread(s) $unlisted before the first cycle"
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

# This run's sessions' results, those named for its CTX_EXECUTION as run-cycle.sh names them:
# the run's own name, alone or followed by `.` (a later task attempt, a thread round's or a pass's
# session) or by `-retry`. Another session's result is no work of this run.
set --
for result in "$scratch"/data/agent-sessions/*.result.json; do
    session="${result##*/}"
    case "${session%.result.json}" in
    "$run" | "$run".* | "$run"-retry) [ ! -f "$result" ] || set -- "$@" "$result" ;;
    esac
done
if [ "$#" -gt 0 ]; then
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
# The records whose write the server refused for a `gap`, a link of the written record to a record
# no file holds (src/server/write/validation.rs). It is the fixture's own limit: a case trimmed to
# the records it is about leaves out the records they link to, so a correct write that adds such a
# link is refused. Each line of the log that is JSON says what it refused and for which record;
# anything else in it, such as the runner's own words, is no refusal. The scorer reads these as
# the run's reasons, and the summary counts the runs that had one (evals/score.jq).
gaps="$(jq -Rnc '[inputs | fromjson?
    | select(.result? == "refused" and (((.refusals // []) | index("gap")) != null))
    | (.path // "(unnamed)") | strings] | unique' "$out/server.log" 2>/dev/null)" || gaps=''
[ -n "$gaps" ] || gaps='[]'
jq -nc --arg engine "$engine" --argjson exit "$status" --argjson cycles "$cycles" \
    --argjson started "$started" --argjson ended "$ended" --arg base "$base" --arg head "$head" \
    --arg left "$left" --argjson port "$port" --argjson work "$work" --argjson given "$threads_given" \
    --argjson requested "$requested" --argjson thread_keys "$thread_keys" --argjson gaps "$gaps" \
    '{engine: $engine, exit: $exit, cycles: $cycles, started: $started, ended: $ended, base: $base,
      head: $head, left: (if $left == "" then null else $left end), port: $port,
      threads: $given, thread_keys: $thread_keys, requested: $requested, gaps: $gaps,
      assigned: $work.assigned, undone: $work.undone}' \
    >"$out/run.json"
