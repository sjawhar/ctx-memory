#!/bin/sh
# One run of one eval case (evals/README.md): a copy of the case's tree and windows, a local
# `ctx serve` of that copy, the ingest runner over it, and the facts the scorer reads.
#
#   run-case.sh [--role all|server|runner|assemble] --case <dir> --out <dir>
#               --engine replay|windows --run <name> [--port <n>] [--data <dir>]
#               [--models-file <file>] [--server-out <dir>]
#
# The run has the halves a deployment runs apart (docs/deployment.md): a server that holds and
# serves the tree, with git and the ctx the eval reads results by, and a runner that talks to it
# over loopback and needs no git. --role says which this call is:
#   all       every half here, one after another, on one machine that has the runner, ctx and git
#             on PATH (scripts/eval --installed); the default
#   server    the server's half, in a container of the server image (scripts/eval --image): it
#             commits a copy of the case's tree, copies the case's data into --data with each
#             window's delta, serves the tree on 127.0.0.1:<port> to one --local-caller, names the
#             case's threads in <out>/threads.json, and writes <out>/.server-ready once the server
#             answers; once <out>/.runner-done exists it stops the server and reads the end state
#             into <out>/end/, for the paths <out>/.wanted lists (the paths expect.txt names, which
#             the eval gives it then) and the paths the run changed. Its --out is a directory of
#             its container's own filesystem, which it makes and nothing mounts; the eval copies it
#             out (docker cp) once the container has ended
#   runner    the runner's half, in a container of the image under test that shares the server
#             container's network namespace (scripts/eval --image): once the server answers at
#             http://127.0.0.1:<port> with no token, the engine against it over --data, and the
#             facts of its work in runner.json, in the run's directory
#   assemble  the facts the scorer reads, from the run directory's runner.json and results.jsonl
#             and the server half's threads.json, end/ and server.log, copied to --server-out, on
#             the eval's own machine once both containers have ended (scripts/eval --image)
# --data is the data directory both halves share (a docker volume), which `all` keeps in its own
# scratch. --models-file names the model provider file the runner reads when the image under test
# names none of its own (CTX_MODELS_FILE). --server-out is where the server half wrote, --out by
# default.
#
# The case directory holds tree/, data/ (data/windows/ and what else the data directory holds),
# threads.txt and, but for the server and runner halves of an --image run, which the eval gives a
# copy without it, expect.txt; it is only read. Into --out it writes, the server half's server.log,
# threads.json and end/ into its own --out (which the assembly reads them from):
#   run.log      the runner's standard output and error, every cycle's: the job log, with one
#                message_end line, carrying the turn's cost, for each model turn
#   server.log   the ctx server's output
#   results.jsonl the session results of this run (CTX_EXECUTION's): kind, threads, done, status, cost, turns
#   runner.json  {exit, cycles, started, ended, left, threads, thread_keys, requested, assigned,
#                undone}: the runner half's facts, of which run.json carries on exit, cycles,
#                started, ended and left
#   threads.json {threads, thread_keys, requested}: the server half's names of the case's threads,
#                read by its own ctx before the runner starts, which run.json carries on
#   end/         the server half's reads of the end state: base and head, diff.z (`git diff
#                --name-status -z` from the case tree's commit to the end state), paths.tsv (each
#                path read, `<n>\t<exists>\t<path>`) and show-<n>.json (`ctx record show --json`
#                of each markdown record the end state holds)
#   diff.tsv     the diff, a line a changed path
#   end.jsonl    one line for each path expect.txt names and each path the run changed:
#                {path, exists, changed, added, frontmatter, cites, text}, from the server's `ctx
#                record show --json` of the end state; added is a path the diff shows as created
#                (status A); a path the end state lacks has exists false; a markdown record ctx
#                cannot read there exits 3
#   run.json     {engine, exit, cycles, started, ended, base, head, left, port, threads,
#                thread_keys, requested, gaps, assigned, undone}: left is the work the engine left
#                with no progress, or null; threads the number of the case's pointers; thread_keys
#                the thread keys the server names for them, whatever the engine, by which the
#                summary joins the cases of one thread (evals/units.jq); requested those keys again
#                for a replay, which must finish them, and none for windows; gaps the records whose
#                write the server refused for a link the case holds no file for, which the scorer
#                names in the run's reasons; assigned the threads the replay's workers were given
#                and undone the requested threads no worker finished, from the session results
# It exits 0 once its files are written, whatever the runner did (run.json's exit and left say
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

# The ctx the eval reads results by, the server's. From 0.4.18 on, the server refuses a write only
# for a structural finding the case's starting tree did not already hold
# (src/server/write/validation.rs), so a case trimmed to the records it is about takes the
# engine's correct write though its own records link to records the case leaves out. Released as
# ctx-x86_64-unknown-linux-musl.tar.gz, sha256
# 661bd0553c675a10cbb4b89fbf031ac8ccdd16b1945d29b954c39a323731067e, which holds the binary of
# sha256 8f5305ceb6c6c345eb84c4d84f69d9669215607bde18aa4df9267e9e3bdddb2f
# (https://github.com/sjawhar/ctx-memory/releases/tag/v0.4.18, SHA256SUMS).
CTX_VERSION_MIN=0.4.18

fail_setup() { echo "eval-run: $*" >&2; exit 3; }

role=all case_dir='' out='' engine='' run='' port=8181 data='' models_file='' server_out=''
while [ "$#" -gt 0 ]; do
    [ "$#" -ge 2 ] || fail_setup "usage: run-case.sh [--role all|server|runner|assemble] --case <dir> --out <dir> --engine replay|windows --run <name> [--port <n>] [--data <dir>] [--models-file <file>] [--server-out <dir>]"
    case "$1" in
    --role) role="$2" ;;
    --case) case_dir="$2" ;;
    --out) out="$2" ;;
    --engine) engine="$2" ;;
    --run) run="$2" ;;
    --port) port="$2" ;;
    --data) data="$2" ;;
    --models-file) models_file="$2" ;;
    --server-out) server_out="$2" ;;
    *) fail_setup "unknown argument $1" ;;
    esac
    shift 2
done
case "$role" in all | server | runner | assemble) ;; *) fail_setup "--role must be all, server, runner or assemble: '$role'" ;; esac
[ -d "$case_dir/tree" ] && [ -d "$case_dir/data/windows" ] && [ -f "$case_dir/threads.txt" ] ||
    fail_setup "cannot read the case $case_dir"
# expect.txt is read where the paths it names are: by `all` and by the assembly. The server and
# runner halves of an --image run get a copy of the case without it.
case "$role" in
all | assemble) [ -f "$case_dir/expect.txt" ] || fail_setup "cannot read the case $case_dir" ;;
esac
# The server half's --out is a directory of its own container's filesystem, which nothing mounts.
[ "$role" != server ] || mkdir -p -- "$out" || fail_setup "cannot make $out"
[ -d "$out" ] || fail_setup "cannot write to $out"
case "$engine" in replay | windows) ;; *) fail_setup "--engine must be replay or windows: '$engine'" ;; esac
case "$port" in '' | *[!0-9]*) fail_setup "--port must be a number: '$port'" ;; esac
case "$role" in
server | runner)
    [ -n "$data" ] && [ -d "$data" ] || fail_setup "--role $role needs --data, the data directory the two halves share"
    data="$(CDPATH='' cd -- "$data" && pwd)"
    ;;
esac
case_dir="$(CDPATH='' cd -- "$case_dir" && pwd)"
out="$(CDPATH='' cd -- "$out" && pwd)"
[ -n "$server_out" ] || server_out="$out"
[ -d "$server_out" ] || fail_setup "cannot read the server half's directory $server_out"
server_out="$(CDPATH='' cd -- "$server_out" && pwd)"

# The scratch is root's and 0755, so the session's user can read the data directory in it and
# write nothing there (run-cycle.sh checks both); its run-time files go under data/agent-sessions,
# which the runner makes and hands over itself. A role's scratch is its own container's.
scratch="$(mktemp -d)"
chmod 0755 "$scratch"
[ -n "$data" ] || data="$scratch/data"
server_pid='' made=''
cleanup() {
    if [ -n "$server_pid" ]; then
        kill "$server_pid" 2>/dev/null || :
        wait "$server_pid" 2>/dev/null || :
    fi
    rm -rf "$scratch"
    [ -z "$made" ] || rm -rf "$made"
}
trap cleanup EXIT
trap 'exit 1' HUP INT TERM

# Every ctx call but the runner's reads this copy and no server: an empty CTX_SERVER also sets
# aside a server a user config names.
local_ctx() {
    env -u CTX_SERVER_AUDIENCE -u CTX_MEMORY -u CTX_MEMORY_REMOTE CTX_SERVER='' \
        CTX_DATA_DIR="$data" CTX_STATE_DIR="$scratch/local-state" ctx "$@"
}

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

# The server's half: the tree, as one commit of a repository of its own, which the bare clone the
# server pushes to is made from; the data directory; and the server.
server_setup() {
    # The ctx that serves the run must be the one the eval reads results by: from 0.4.18 on, the
    # server refuses a write only for a structural finding the case's starting tree did not
    # already hold (src/server/write/validation.rs), so a case trimmed to the records it is about,
    # whose records link to records it leaves out, takes the engine's correct write. An older
    # server refuses that write for the fixture's shape rather than the engine's work, so the run
    # has no verdict.
    ctx_version="$(ctx --version 2>/dev/null | awk '{print $NF}')"
    case "$ctx_version" in
    '' | *[!0-9.]*) fail_setup "cannot read the ctx version: '$ctx_version'" ;;
    esac
    [ "$(printf '%s\n%s\n' "$CTX_VERSION_MIN" "$ctx_version" | sort -V | head -n 1)" = "$CTX_VERSION_MIN" ] ||
        fail_setup "the image's ctx is $ctx_version, older than the $CTX_VERSION_MIN this eval reads results by"

    cp -R "$case_dir/tree" "$scratch/source"
    refuse_symlinks "$scratch/source" tree
    # A `.git` anywhere in the tree copy, a directory or a gitfile (`gitdir: <path>`), is a
    # repository or a pointer to one, which the git commands below would follow: they would commit
    # to that repository and run its hooks, outside the copy. A case's tree is its records and no
    # repository, so one is a case built wrong, refused before any git command runs.
    found="$(find "$scratch/source" -mindepth 1 -name .git -printf "tree/%P\n")" ||
        fail_setup 'cannot list the case'"'"'s tree'
    [ -z "$found" ] || fail_setup "the case's tree holds .git: $(printf '%s\n' "$found" | paste -sd, - | sed 's/,/, /g')"

    git -C "$scratch/source" init -q -b main
    git -C "$scratch/source" config user.name 'ctx eval'
    git -C "$scratch/source" config user.email eval@example.org
    git -C "$scratch/source" add -A
    git -C "$scratch/source" commit -qm 'Eval case tree' || fail_setup 'cannot commit the case tree'

    # The data directory: the case's windows and whatever else its data/ holds, each window with
    # the record delta the fetch would have written beside it. It is copied and checked here, then
    # copied into the data directory the runner reads.
    cp -R "$case_dir/data" "$scratch/case-data"
    refuse_symlinks "$scratch/case-data" data
    # The runner's own state is no case's input: its sessions' files under agent-sessions/ and the
    # marker and page record the windows engine moves are what this script reads as the run's
    # work, so a case whose data held one would start with work done, and a run that did nothing
    # could pass.
    held=''
    for name in agent-sessions marker.json marker-page.json; do
        [ ! -e "$scratch/case-data/$name" ] || held="$held${held:+, }data/$name"
    done
    [ -z "$held" ] || fail_setup "the case's data holds the runner's own state: $held"
    mkdir -p "$data"
    cp -R "$scratch/case-data/." "$data/"
    rm -rf "$scratch/case-data"
    for dir in "$data"/windows/*; do
        [ -d "$dir" ] || continue
        local_ctx --memory "$scratch/source" delta --window "${dir##*/}" --write >/dev/null ||
            fail_setup "cannot write the delta of window ${dir##*/}"
    done
    chmod -R a+rX,go-w "$data"

    # The bare clone, which is where the server pushes each write.
    git clone -q --bare "$scratch/source" "$scratch/tree.git"
    base="$(git --git-dir="$scratch/tree.git" rev-parse refs/heads/main)"
}

# The server, on loopback, as the trial served its copies (runner/thread-trial.sh, start_server):
# every request at that address is the one --local-caller, with no token asked, so the runner sets
# only CTX_SERVER. Nothing outside this machine, or this container's network namespace, reaches it.
start_server() {
    env -u CTX_SERVER_AUDIENCE CTX_SERVER='' CTX_DATA_DIR="$data" CTX_MEMORY_REMOTE="$scratch/tree.git" \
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
}

# The case's threads as the server names them, read by the server's own ctx before the runner
# starts and kept as ctx answered, in <out>/threads.json (the server image need hold no jq): the
# assembly reads the thread keys from it, so the run.json the scorer reads carries the server's,
# not the runner's, which the image under test writes. ctx names a key for every pointer it answers
# for, so a `ctx thread` that fails is no verdict: the case's units could not be known.
server_threads() {
    grep -v '^[[:space:]]*$' "$case_dir/threads.txt" | grep -v '^#' >"$scratch/server-threads.txt" || :
    set -- thread --json
    while IFS= read -r pointer; do set -- "$@" "$pointer"; done <"$scratch/server-threads.txt"
    env -u CTX_SERVER_AUDIENCE -u CTX_MEMORY -u CTX_MEMORY_REMOTE CTX_SERVER="http://127.0.0.1:$port" \
        CTX_STATE_DIR="$scratch/thread-state" ctx "$@" >"$out/threads.json" 2>/dev/null ||
        fail_setup 'ctx thread failed, so the thread keys of the case'"'"'s pointers are unknown'
}

# The end state: the bare clone's main, read from a checkout of its own with the server's ctx.
# The reads are kept as ctx and git gave them, under <out>/end/; the assembly reads them. The paths
# read are those the run changed and those expect.txt names: from the case's expect.txt where this
# half has it (`all`), and from <out>/.wanted where it is a server half, which the eval gives it
# only then, so the runner, which shares nothing of its filesystem, never reads them.
server_end() {
    kill "$server_pid" 2>/dev/null || :
    wait "$server_pid" 2>/dev/null || :
    server_pid=''
    head="$(git --git-dir="$scratch/tree.git" rev-parse refs/heads/main)" || fail_setup 'cannot read the end state'
    mkdir -p "$out/end"
    printf '%s\n' "$base" >"$out/end/base"
    printf '%s\n' "$head" >"$out/end/head"
    git --git-dir="$scratch/tree.git" diff --name-status --no-renames -z "$base" "$head" >"$out/end/diff.z" ||
        fail_setup 'cannot diff the end state'
    git clone -q "$scratch/tree.git" "$scratch/end"
    if [ "$role" = server ]; then
        [ -f "$out/.wanted" ] || fail_setup 'the eval gave the server half no paths to read'
        cp "$out/.wanted" "$scratch/wanted"
    else
        { cut -f1 "$case_dir/expect.txt" | grep -v '^#' | grep -v '[*]' || :; } >"$scratch/wanted"
    fi
    # A changed path that holds a line break reads as two here; the assembly refuses the run for
    # it, from diff.z, before it reads these.
    {
        cat "$scratch/wanted"
        git --git-dir="$scratch/tree.git" diff --name-only --no-renames -z "$base" "$head" | tr '\0' '\n'
    } | grep -v '^[[:space:]]*$' | sort -u >"$scratch/paths"
    : >"$out/end/paths.tsv"
    n=0
    while IFS= read -r path; do
        n=$((n + 1))
        exists=false
        [ ! -f "$scratch/end/$path" ] || exists=true
        if [ "$exists" = true ] && [ "${path%.md}" != "$path" ]; then
            CTX_SERVER='' CTX_STATE_DIR="$scratch/end-state" ctx --memory "$scratch/end" record show --json -- "$path" \
                >"$out/end/show-$n.json" 2>/dev/null ||
                fail_setup "ctx record show could not read $path in the end state"
        fi
        printf '%s\t%s\t%s\n' "$n" "$exists" "$path" >>"$out/end/paths.tsv"
    done <"$scratch/paths"
}

# The runner's half: the engine against the server at http://127.0.0.1:<port>, over the data
# directory, and the facts of its work in runner.json. The server must answer there first, with no
# token: the runner sets no CTX_SERVER_AUDIENCE, as every request at that address is the server's
# one --local-caller. A runner that cannot reach it has no verdict on the engine.
runner_half() {
    export CTX_SERVER="http://127.0.0.1:$port" CTX_DATA_DIR="$data" CTX_EXECUTION="$run"
    unset CTX_SERVER_AUDIENCE CTX_MEMORY CTX_MEMORY_REMOTE CTX_LEASE_BUCKET
    ctx protocol >/dev/null 2>&1 || fail_setup "the runner cannot reach the server at $CTX_SERVER with no token"
    # An image under test may name its own provider file; one that names none reads the one
    # --models-file names.
    [ -z "$models_file" ] || [ -n "${CTX_MODELS_FILE:-}" ] || export CTX_MODELS_FILE="$models_file"
    : >"$out/run.log"
    started="$(date +%s)"
    status=0 cycles=0
    threads="$scratch/threads.txt"
    grep -v '^[[:space:]]*$' "$case_dir/threads.txt" | grep -v '^#' >"$threads" || :
    chmod 0644 "$threads"
    # The thread keys the server names for the case's pointers, as run-cycle.sh's replay reads
    # them (runner/lib/threads.sh, read_replay_threads), whatever the engine: the summary joins by
    # them the cases that read one thread, though they list different messages of it
    # (evals/units.jq). ctx names a key for every pointer it answers for, so a `ctx thread` that
    # fails or names none, under either engine, is no verdict: the case's units could not be known.
    # A pointer whose thread the case's windows do not hold is keyed as itself, with no stored
    # message, which is a case built wrong: it would be joined by that pointer alone, and its end
    # state scored though the engine saw nothing, so it is no verdict either. The keys are the
    # threads a replay must finish; the windows engine finishes no thread of its own, so it only
    # records them.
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
        # reads it, lists a message of each of the case's threads. A thread a whole answer lists
        # none of is past the marker already, so a run that did nothing would leave no window
        # pending for it. Only a whole answer is read so: one that leaves later windows for the
        # next answer, or lists a window by one page of it, stops at [ingest] page_messages or its
        # byte limit, short of a thread whose window is pending all the same.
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

    # This run's sessions' results, those named for its CTX_EXECUTION as run-cycle.sh names them:
    # the run's own name, alone or followed by `.` (a later task attempt, a thread round's or a
    # pass's session) or by `-retry`. Another session's result is no work of this run.
    set --
    for result in "$data"/agent-sessions/*.result.json; do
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
    # replay that took none of them, or left one undone, assigned or not, did not do the work its
    # end state is scored for. A worker result without its threads and done lists, which every
    # session result holds (runner/lib/sessions.sh, write_session_result), cannot be read, rather
    # than count as no threads.
    threads_given="$(grep -cv '^[[:space:]]*$' "$threads" || :)"
    work="$(jq -sc --argjson requested "$requested" '
        map(select(.kind != "cross" and .kind != "review")) as $workers
        | ([$workers[].threads[]] | unique) as $assigned
        | ([$workers[].done[].thread] | unique) as $done
        | {assigned: ($assigned | length), undone: ($requested - $done)}' "$out/results.jsonl")" ||
        fail_setup 'cannot read the sessions'"'"' results'
    jq -nc --argjson exit "$status" --argjson cycles "$cycles" --argjson started "$started" \
        --argjson ended "$ended" --arg left "$left" --argjson work "$work" --argjson given "$threads_given" \
        --argjson requested "$requested" --argjson thread_keys "$thread_keys" \
        '{exit: $exit, cycles: $cycles, started: $started, ended: $ended,
          left: (if $left == "" then null else $left end), threads: $given, thread_keys: $thread_keys,
          requested: $requested, assigned: $work.assigned, undone: $work.undone}' \
        >"$out/runner.json"
}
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
    state="$data/agent-sessions/thread-state.json"
    if [ -f "$state" ]; then
        jq -e '(.reviews // []) | arrays | length' "$state" || fail_setup "cannot read the thread state's reviews"
    else
        echo 0
    fi
}
marker_state() {
    cat "$data/marker.json" "$data/marker-page.json" 2>/dev/null | sha256sum
}
pending_windows() {
    pending_answer="$(ctx pending --json 2>/dev/null)" || fail_setup 'ctx pending failed, so the windows left are unknown'
    printf '%s' "$pending_answer" | jq -e '.data.windows | arrays | length' ||
        fail_setup 'cannot read the windows ctx pending lists'
}

# The facts the scorer reads, from the runner half's runner.json and results.jsonl and the server
# half's names of the case's threads (<server-out>/threads.json), reads of the end state
# (<server-out>/end/) and log (server.log). The run's directory is the runner's too, which may have
# left anything at a name written or read here: a runner file that is not a regular file, a link to
# /proc/self/environ among them, leaves the run with no verdict rather than be read through, and
# each file is made in a directory of the assembly's own there, which no name the runner left can
# be, and renamed into place (mv -T): the rename replaces what the name held rather than write
# through it, and a directory at the name leaves the run with no verdict.
assemble() {
    for file in runner.json results.jsonl; do
        [ -f "$out/$file" ] && [ ! -L "$out/$file" ] || fail_setup "the runner half left no $file as a file"
    done
    made="$(mktemp -d "$out/.assemble.XXXXXX")" || fail_setup 'cannot write to the run directory'
    end="$server_out/end"
    [ -f "$end/paths.tsv" ] && [ -f "$end/diff.z" ] || fail_setup 'the server half left no reads of the end state'
    base="$(cat "$end/base")" || fail_setup 'cannot read the end state'
    head="$(cat "$end/head")" || fail_setup 'cannot read the end state'
    jq -Rrs '
        split("\u0000")[:-1] as $parts
        | range(0; $parts | length; 2) as $n
        | $parts[$n + 1] as $path
        | if ($path | test("[\t\r\n]")) then error("a changed path holds a tab or line break")
          else "\($parts[$n])\t\($path)" end' "$end/diff.z" >"$made/diff.tsv" ||
        fail_setup 'cannot read the changed paths'
    {
        cut -f1 "$case_dir/expect.txt" | grep -v '^#' | grep -v '[*]' || :
        cut -f2 "$made/diff.tsv"
    } | grep -v '^[[:space:]]*$' | sort -u >"$scratch/paths"
    : >"$made/end.jsonl"
    while IFS= read -r path; do
        # The diff's status of the path: none where the run left it as it was, A where it created
        # it. The path reaches awk through its environment, as -v would read a backslash in it as
        # an escape.
        diff_status="$(path="$path" awk -F '\t' '$2 == ENVIRON["path"] {print $1; exit}' "$made/diff.tsv")"
        changed=false added=false
        [ -z "$diff_status" ] || changed=true
        [ "$diff_status" != A ] || added=true
        read_as="$(path="$path" awk -F '\t' '$3 == ENVIRON["path"] {print $1 " " $2; exit}' "$end/paths.tsv")"
        [ -n "$read_as" ] || fail_setup "the server half did not read $path in the end state"
        n="${read_as% *}" exists="${read_as#* }"
        if [ "$exists" = true ] && [ "${path%.md}" != "$path" ]; then
            # A markdown record the end state holds and ctx cannot read has no verdict: an empty
            # one in its place would meet every expectation of an absent field. ctx answers a
            # frontmatter block it cannot parse with an empty frontmatter, so a record whose text
            # opens one and whose answer holds no field is one it could not read.
            [ -f "$end/show-$n.json" ] || fail_setup "ctx record show could not read $path in the end state"
            jq -e '(.data.frontmatter | objects | length > 0) or ((.data.text | strings | test("^---\r?\n")) | not)' \
                "$end/show-$n.json" >/dev/null ||
                fail_setup "ctx record show could not read the frontmatter of $path in the end state"
            jq -ce --arg path "$path" --argjson changed "$changed" --argjson added "$added" '
                (.data.frontmatter | objects) as $frontmatter | (.data.cites | arrays) as $cites
                | (.data.text | strings) as $text
                | {path: $path, exists: true, changed: $changed, added: $added,
                   frontmatter: $frontmatter, cites: $cites, text: $text}' "$end/show-$n.json" >>"$made/end.jsonl" ||
                fail_setup "ctx record show's answer for $path in the end state has no frontmatter, cites or text"
        else
            # A file that is no markdown record, such as ctx.toml, and a path the end state lacks
            # have no frontmatter, cites or text.
            jq -nc --arg path "$path" --argjson exists "$exists" --argjson changed "$changed" --argjson added "$added" \
                '{path: $path, exists: $exists, changed: $changed, added: $added, frontmatter: {}, cites: [], text: ""}' >>"$made/end.jsonl"
        fi
    done <"$scratch/paths"
    # The records whose write the server refused for a `gap`, a link of the written record to a
    # record no file holds (src/server/write/validation.rs). It is the fixture's own limit: a case
    # trimmed to the records it is about leaves out the records they link to, so a correct write
    # that adds such a link is refused. Each line of the log that is JSON says what it refused and
    # for which record; anything else in it, such as the runner's own words, is no refusal. The
    # scorer reads these as the run's reasons, and the summary counts the runs that had one
    # (evals/score.jq).
    gaps="$(jq -Rnc '[inputs | fromjson?
        | select(.result? == "refused" and (((.refusals // []) | index("gap")) != null))
        | (.path // "(unnamed)") | strings] | unique' "$server_out/server.log" 2>/dev/null)" || gaps=''
    [ -n "$gaps" ] || gaps='[]'
    # The case's threads as the server named them (threads.json): the keys by which the summary
    # joins the cases that read one thread (evals/units.jq), and, for a replay, the threads it must
    # finish. A pointer whose thread the case's windows do not hold is keyed as itself, with no
    # stored message, which is a case built wrong: it would be joined by that pointer alone, and
    # its end state scored though the engine saw nothing, so it is no verdict; and so is an answer
    # that names no key, since the case's units could not be known.
    [ -f "$server_out/threads.json" ] || fail_setup 'the server half did not name the case'"'"'s threads'
    unstored="$(jq -r '[.data.threads[]? | select((.stored_messages | numbers) == 0) | .input | strings] | join(", ")' \
        "$server_out/threads.json" 2>/dev/null)" ||
        fail_setup 'cannot read the threads ctx thread names for the case'"'"'s pointers'
    [ -z "$unstored" ] || fail_setup "the case's data holds no message of the thread(s) of: $unstored"
    thread_keys="$(jq -ce '[.data.threads[]?.thread_key | strings] | unique | select(length > 0)' \
        "$server_out/threads.json" 2>/dev/null)" ||
        fail_setup 'ctx thread names no thread for the case'"'"'s pointers'
    requested='[]'
    [ "$engine" != replay ] || requested="$thread_keys"
    threads_given="$(grep -v '^#' "$case_dir/threads.txt" | grep -cv '^[[:space:]]*$' || :)"
    # The threads the replay's workers were given and those requested that none finished, from the
    # session results (a cross-thread or review session is no thread's), against the server's
    # requested threads: a worker result without its threads and done lists cannot be read.
    work="$(jq -sc --argjson requested "$requested" '
        map(select(.kind != "cross" and .kind != "review")) as $workers
        | ([$workers[].threads[]] | unique) as $assigned
        | ([$workers[].done[].thread] | unique) as $done
        | {assigned: ($assigned | length), undone: ($requested - $done)}' "$out/results.jsonl")" ||
        fail_setup 'cannot read the sessions'"'"' results'
    jq -ce --arg engine "$engine" --arg base "$base" --arg head "$head" --argjson port "$port" \
        --argjson gaps "$gaps" --argjson thread_keys "$thread_keys" --argjson requested "$requested" \
        --argjson given "$threads_given" --argjson work "$work" '
        {engine: $engine, exit: (.exit | numbers), cycles: (.cycles | numbers),
         started: (.started | numbers), ended: (.ended | numbers), base: $base, head: $head,
         left: (.left | if . == null then null else strings end), port: $port,
         threads: $given, thread_keys: $thread_keys, requested: $requested, gaps: $gaps,
         assigned: $work.assigned, undone: $work.undone}' "$out/runner.json" >"$made/run.json" ||
        fail_setup 'cannot read the runner half'"'"'s runner.json'
    [ "$server_out" = "$out" ] || cp "$server_out/server.log" "$made/server.log" ||
        fail_setup 'cannot copy server.log into the run directory'
    for file in diff.tsv end.jsonl server.log run.json; do
        [ ! -e "$made/$file" ] || mv -fT "$made/$file" "$out/$file" ||
            fail_setup "cannot write $file into the run directory"
    done
}

case "$role" in
all)
    server_setup
    start_server
    server_threads
    runner_half
    server_end
    assemble
    ;;
server)
    server_setup
    start_server
    server_threads
    : >"$out/.server-ready"
    # The runner half runs now, in its own container; the server serves it until it has ended.
    while [ ! -e "$out/.runner-done" ]; do
        kill -0 "$server_pid" 2>/dev/null || fail_setup "the ctx server exited while the runner ran; see server.log"
        sleep 1
    done
    server_end
    ;;
runner)
    runner_half
    ;;
assemble)
    assemble
    ;;
esac
