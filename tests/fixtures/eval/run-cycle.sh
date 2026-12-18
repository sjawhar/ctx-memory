#!/bin/sh
# The eval tests' stand-in for runner/run-cycle.sh (tests/eval/rig.rs, RUNNER): the test replaces each @...@ placeholder before it runs this.
set -eu
printf '%s %s\n' "$CTX_EXECUTION" "$*" >>'@ROOT@/calls.log'
printf 'CTX_MODEL=%s CTX_MODEL_BASE_URL=%s ANTHROPIC_API_KEY=%s CTX_CYCLE_MAX_WINDOWS=%s\n' \
    "${CTX_MODEL-(unset)}" "${CTX_MODEL_BASE_URL-(unset)}" "${ANTHROPIC_API_KEY-(unset)}" \
    "${CTX_CYCLE_MAX_WINDOWS-(unset)}" >>'@ROOT@/settings.log'
# The word of list $1 for this call, which run-case.sh counts from 0 in CLOUD_RUN_TASK_ATTEMPT,
# and the list's last word once it ran out.
nth() { printf '%s\n' "$1" | awk -v i="$CLOUD_RUN_TASK_ATTEMPT" '{print (i < NF) ? $(i + 1) : $NF}'; }
# STUB_CTX_SERVE_DIE: the call makes the file it names, which ends the server's `ctx serve` (the
# ctx stand-in), waits until the server half's container has ended (the stand-in docker then makes
# <file>.ended), and ends with no word and no turn, as a runner whose server crashed under it and
# that has nothing to say of it would. It waits on that end, 600 s at most, not on a clock: at a
# load average near 2,000 the server half took longer to end than the 5 s it once waited.
if [ -n "${STUB_CTX_SERVE_DIE:-}" ]; then
    rm -f -- "$STUB_CTX_SERVE_DIE.ended"
    : >"$STUB_CTX_SERVE_DIE"
    waited=0
    while [ ! -e "$STUB_CTX_SERVE_DIE.ended" ] && [ "$waited" -lt 6000 ]; do sleep 0.1; waited=$((waited + 1)); done
    exit 0
fi
# STUB_LEASE_CHILD: a child as `ctx lease run` starts one, in a process group of its own
# (src/lease/run.rs) but in the run's session, that ignores TERM. It writes `<pid> <group>
# <session>` to that file, and the runner its own to <file>.runner, before the turn's cost, so a
# stop at the cost finds it running.
if [ -n "${STUB_LEASE_CHILD:-}" ]; then
    python3 -c '
import os, signal, sys, time
os.setpgid(0, 0)
signal.signal(signal.SIGTERM, signal.SIG_IGN)
with open(sys.argv[1] + ".tmp", "w") as ids:
    ids.write("%d %d %d\n" % (os.getpid(), os.getpgid(0), os.getsid(0)))
os.rename(sys.argv[1] + ".tmp", sys.argv[1])
time.sleep(600)
' "$STUB_LEASE_CHILD" &
    waited=0
    while [ ! -f "$STUB_LEASE_CHILD" ] && [ "$waited" -lt 600 ]; do sleep 0.1; waited=$((waited + 1)); done
    printf '%s %s %s\n' "$$" "$(ps -o pgid= -p "$$" | tr -d ' ')" "$(ps -o sid= -p "$$" | tr -d ' ')" \
        >"$STUB_LEASE_CHILD.runner"
fi
# STUB_SPENDER: a child in a process group of its own and in the run's session, as a lease's child
# still making model calls, that outlives the runner and logs a turn of $0.001 into the job log
# every 0.25 s until it is ended. It writes its process id to that file before its first turn; a
# later call starts no other.
if [ -n "${STUB_SPENDER:-}" ] && [ ! -f "$STUB_SPENDER" ]; then
    python3 -c '
import os, sys, time
os.setpgid(0, 0)
with open(sys.argv[1] + ".tmp", "w") as ids:
    ids.write("%d\n" % os.getpid())
os.rename(sys.argv[1] + ".tmp", sys.argv[1])
while True:
    print("{\"type\":\"message_end\",\"severity\":\"INFO\",\"cost\":0.001}", flush=True)
    time.sleep(0.25)
' "$STUB_SPENDER" &
    waited=0
    while [ ! -f "$STUB_SPENDER" ] && [ "$waited" -lt 600 ]; do sleep 0.1; waited=$((waited + 1)); done
fi
# STUB_NAMED_CHILD: a child of the run's session, in a process group of its own, that names itself
# `z<line break><STUB_OTHER_PID> (q`, as any process may, so a reading of /proc/<pid>/stat line by
# line would take it for process STUB_OTHER_PID of the run's session. It writes its process id to
# that file once named; a later call starts no other.
if [ -n "${STUB_NAMED_CHILD:-}" ] && [ ! -f "$STUB_NAMED_CHILD" ]; then
    python3 -c '
import os, sys, time
os.setpgid(0, 0)
with open("/proc/self/comm", "w") as comm:
    comm.write("z\n%s (q" % sys.argv[2])
with open(sys.argv[1] + ".tmp", "w") as ids:
    ids.write("%d\n" % os.getpid())
os.rename(sys.argv[1] + ".tmp", sys.argv[1])
time.sleep(600)
' "$STUB_NAMED_CHILD" "$STUB_OTHER_PID" </dev/null >/dev/null 2>&1 &
    waited=0
    while [ ! -f "$STUB_NAMED_CHILD" ] && [ "$waited" -lt 600 ]; do sleep 0.1; waited=$((waited + 1)); done
fi
# STUB_FORKER: a child of the run's session, in a process group of its own, that ignores TERM and
# starts a `sleep 600`, which ignores TERM too, every 0.2 s, each named for that file, until it is
# ended; with STUB_FORKS=<n> it starts n of them and then only lives on. It writes its process id
# to that file before its first; a later call starts no other.
if [ -n "${STUB_FORKER:-}" ] && [ ! -f "$STUB_FORKER" ]; then
    python3 -c '
import os, signal, sys, time
os.setpgid(0, 0)
signal.signal(signal.SIGTERM, signal.SIG_IGN)
with open(sys.argv[1] + ".tmp", "w") as ids:
    ids.write("%d\n" % os.getpid())
os.rename(sys.argv[1] + ".tmp", sys.argv[1])
forks = int(sys.argv[2]) if sys.argv[2] else None
started = 0
while forks is None or started < forks:
    if os.fork() == 0:
        os.execvp("sleep", ["left-over " + sys.argv[1], "600"])
    started += 1
    time.sleep(0.2)
time.sleep(600)
' "$STUB_FORKER" "${STUB_FORKS:-}" </dev/null >/dev/null 2>&1 &
    waited=0
    while [ ! -f "$STUB_FORKER" ] && [ "$waited" -lt 600 ]; do sleep 0.1; waited=$((waited + 1)); done
fi
# STUB_KILL_SENTINEL: the sentinel of the run's session is killed from inside that session, as a
# broad pkill on a shared machine could.
if [ "${STUB_KILL_SENTINEL:-0}" = 1 ]; then
    pkill -KILL -s 0 -f '^ctx-eval-sentinel ' || :
fi
printf '{"type":"message_end","severity":"INFO","cost":%s}\n' "${STUB_COST:-0.01}"
# STUB_TOUCH: a file the call makes once its turn's cost is in the job log.
[ -z "${STUB_TOUCH:-}" ] || : >"$STUB_TOUCH"
# STUB_APPEND_NEWLINE: a file the call adds a line break to, as an edit while the eval runs would.
[ -z "${STUB_APPEND_NEWLINE:-}" ] || printf '\n' >>"$STUB_APPEND_NEWLINE"
# STUB_PLANT: a file outside the run, at which the call points a link at each name the eval
# writes in the run's directory once the runner is done (found from the job log it writes to): the
# assembly's and the judge's. A runner that means to have the eval write through it would.
if [ -n "${STUB_PLANT:-}" ]; then
    run_dir="$(dirname "$(readlink /proc/$$/fd/1)")"
    for name in diff.tsv end.jsonl server.log run.json judge-pairs.jsonl judge.jsonl judge.log judge-calls.jsonl; do
        ln -sfn "$STUB_PLANT" "$run_dir/$name"
    done
fi
# STUB_HARNESS_ENVIRON: the call leaves a link to /proc/self/environ at harness.log in the run's
# directory and ends the run half (TERM to the script that called it, which then exits 1), as a
# runner that means to have the eval print its own environment through a log it reads would.
if [ "${STUB_HARNESS_ENVIRON:-0}" = 1 ]; then
    run_dir="$(dirname "$(readlink /proc/$$/fd/1)")"
    ln -sfn /proc/self/environ "$run_dir/harness.log"
    kill -TERM "$PPID"
    exit 1
fi
if [ "${STUB_ORPHAN:-0}" = 1 ]; then
    bash -c 'trap "" TERM; printf "%s\n" "$$" >"$1"; exec -a "$1" sleep 600' bash "$STUB_CHILD_PID" &
fi
# A runner that ignores TERM, as one mid-request may: only KILL ends it, and its sleep with it.
[ "${STUB_IGNORE_TERM:-0}" != 1 ] || trap '' TERM
# STUB_LATE_COST: a turn that ends while a stop is carried out: once TERM ends the runner's wait,
# it logs one more turn of that cost, then exits.
if [ -n "${STUB_LATE_COST:-}" ]; then
    trap ':' TERM
    sleep "${STUB_SLEEP:-600}" &
    wait "$!" || :
    printf '{"type":"message_end","severity":"INFO","cost":%s}\n' "$STUB_LATE_COST"
    exit 143
fi
[ -z "${STUB_SLEEP:-}" ] || sleep "$STUB_SLEEP"
if [ -n "${STUB_REVIEWS:-}" ]; then
    mkdir -p "$CTX_DATA_DIR/agent-sessions"
    printf '%s\n' "$STUB_REVIEWS" >"$CTX_DATA_DIR/agent-sessions/thread-state.json"
fi
# STUB_REVIEWS_SEQ: how many reviews each call leaves waiting in the thread state, a number a call.
if [ -n "${STUB_REVIEWS_SEQ:-}" ]; then
    mkdir -p "$CTX_DATA_DIR/agent-sessions"
    jq -n --argjson n "$(nth "$STUB_REVIEWS_SEQ")" '{reviews: [range($n) | {id: "review-\(.)"}]}' \
        >"$CTX_DATA_DIR/agent-sessions/thread-state.json"
fi
# STUB_FAIL_ONCE: the first attempt of that run leaves a thread state whose reviews no reader can
# read, so the attempt has no verdict; a later attempt runs as usual. With STUB_FAIL_WRITES=1 that
# attempt first answers the question and adds first-attempt.txt in the tree the run serves, and
# logs what the tree then holds to first-attempt.log.
if [ "${STUB_FAIL_ONCE:-}" = "$CTX_EXECUTION" ] && mkdir '@ROOT@/failed-once' 2>/dev/null; then
    if [ "${STUB_FAIL_WRITES:-0}" = 1 ]; then
        work="$(mktemp -d)"
        git clone -q "$(dirname "$CTX_DATA_DIR")/tree.git" "$work/tree"
        sed -i 's/^status: open$/status: answered/' "$work/tree/@RECORD@"
        printf '%s\n' 'written by the first attempt' >"$work/tree/first-attempt.txt"
        git -C "$work/tree" add -A
        git -C "$work/tree" -c user.name=stub -c user.email=stub@example.org commit -qm first
        git -C "$work/tree" push -q origin HEAD:main
        rm -rf "$work"
        git --git-dir="$(dirname "$CTX_DATA_DIR")/tree.git" show 'main:@RECORD@' main:first-attempt.txt |
            grep -e '^status:' -e 'first attempt' >>'@ROOT@/first-attempt.log'
    fi
    mkdir -p "$CTX_DATA_DIR/agent-sessions"
    printf '%s\n' '{"reviews":"none"}' >"$CTX_DATA_DIR/agent-sessions/thread-state.json"
fi
# STUB_WINDOWS_SEQ: how many windows `ctx pending` lists after each call, a number a call (the ctx
# stand-in reads it). Each call the list names moves the marker, or with STUB_MARKER=marker-page
# only the page record beside it; a call past the list's end moves neither.
if [ -n "${STUB_WINDOWS_SEQ:-}" ]; then
    nth "$STUB_WINDOWS_SEQ" >"$CTX_DATA_DIR/stub-pending"
    if printf '%s\n' "$STUB_WINDOWS_SEQ" | awk -v i="$CLOUD_RUN_TASK_ATTEMPT" '{exit !(i < NF)}'; then
        if [ "${STUB_MARKER:-marker}" = marker-page ]; then
            printf '{"version":1,"window":"w","worked":%s,"last":{"ts":"2026-01-01T00:00:00Z","pointer":"echo:C0EXAMPLE01/100"},"recorded_at":"2026-01-01T00:00:00Z","by":"stub"}\n' \
                "$CLOUD_RUN_TASK_ATTEMPT" >"$CTX_DATA_DIR/marker-page.json"
        else
            printf '{"version":1,"window":"w%s","advanced_at":"2026-01-01T00:00:00Z","by":"stub"}\n' \
                "$CLOUD_RUN_TASK_ATTEMPT" >"$CTX_DATA_DIR/marker.json"
        fi
    fi
fi
if [ -n "${STUB_EXTRA_PATH:-}" ]; then
    work="$(mktemp -d)"
    git clone -q "$(dirname "$CTX_DATA_DIR")/tree.git" "$work/tree"
    printf '%s\n' 'Unicode and quoted path' >"$work/tree/$STUB_EXTRA_PATH"
    git -C "$work/tree" add -A
    git -C "$work/tree" -c user.name=stub -c user.email=stub@example.org commit -qm extra
    git -C "$work/tree" push -q origin HEAD:main
    rm -rf "$work"
fi
# STUB_DELETE_PATH: a record the run deletes, pushed to the tree the run serves as
# STUB_BREAK_RECORD's record is.
if [ -n "${STUB_DELETE_PATH:-}" ]; then
    work="$(mktemp -d)"
    git clone -q "$(dirname "$CTX_DATA_DIR")/tree.git" "$work/tree"
    git -C "$work/tree" rm -q -- "$STUB_DELETE_PATH"
    git -C "$work/tree" -c user.name=stub -c user.email=stub@example.org commit -qm delete
    git -C "$work/tree" push -q origin HEAD:main
    rm -rf "$work"
fi
# STUB_WRITE: a run's first call answers the question; a later cycle finds it answered. A record
# whose body holds a `LINK: <target>` line is answered with a link to that target, so a case can
# make its own write one the server refuses for a `gap` its starting tree did not hold.
if [ "${STUB_WRITE:-0}" = 1 ] && [ "$CLOUD_RUN_TASK_ATTEMPT" = 0 ]; then
    ctx record show -- @RECORD@ | sed 's/^status: open$/status: answered/' >"$CTX_DATA_DIR/answered.md"
    link="$(sed -n 's/^LINK: //p' "$CTX_DATA_DIR/answered.md" | head -n 1)"
    [ -z "$link" ] || printf 'The answer links [[%s]].\n' "$link" >>"$CTX_DATA_DIR/answered.md"
    CTX_SESSION="$CTX_EXECUTION" ctx record put -- @RECORD@ - <"$CTX_DATA_DIR/answered.md" >/dev/null ||
        echo "the write was refused" >&2
fi
# A record the server would refuse, pushed past it to the tree the run serves (run-case.sh keeps
# it as tree.git beside the data directory), so the end state holds one ctx cannot read.
if [ "${STUB_BREAK_RECORD:-0}" = 1 ]; then
    work="$(mktemp -d)"
    git clone -q "$(dirname "$CTX_DATA_DIR")/tree.git" "$work/tree"
    printf -- '---\ntype: [question\n---\nbroken\n' >"$work/tree/questions/broken.md"
    git -C "$work/tree" add -A
    git -C "$work/tree" -c user.name=stub -c user.email=stub@example.org commit -qm broken
    git -C "$work/tree" push -q origin HEAD:main
    rm -rf "$work"
fi
# The session results: STUB_RESULTS, a JSON array of them, one result file each, named as this
# run's sessions are (`<CTX_EXECUTION>.<name>`). Else a replay's worker reports the threads it was
# given and finished, as runner/lib/sessions.sh's session result does: all of them, none when
# STUB_SKIP_THREADS is 1, and no result at all when STUB_NO_RESULT is 1, as a runner that started
# no session. STUB_FOREIGN_RESULT=1 adds the result of another execution's session, one that
# finished the case's thread, as a data directory another run shares would hold.
if [ "${STUB_FOREIGN_RESULT:-0}" = 1 ]; then
    mkdir -p "$CTX_DATA_DIR/agent-sessions"
    printf '%s\n' '{"session":"eval-other-1","kind":"worker","threads":["echo:C0EXAMPLE01/100"],"done":[{"thread":"echo:C0EXAMPLE01/100","dispositions":[]}],"status":0,"cost":0.01,"turns":1}' \
        >"$CTX_DATA_DIR/agent-sessions/eval-other-1.result.json"
fi
if [ -n "${STUB_RESULTS:-}" ]; then
    mkdir -p "$CTX_DATA_DIR/agent-sessions"
    printf '%s' "$STUB_RESULTS" | jq -c '.[]' |
        awk -v dir="$CTX_DATA_DIR/agent-sessions" -v run="$CTX_EXECUTION" '{file = dir "/" run ".stub-" NR ".result.json"; print > file; close(file)}'
elif [ "${1:-}" = replay ] && [ "${STUB_NO_RESULT:-0}" != 1 ]; then
    mkdir -p "$CTX_DATA_DIR/agent-sessions"
    # The worker finishes the thread keys the server names for its pointers, as a real session
    # reports them (runner/lib/sessions.sh), so a pointer to a message counts as its thread.
    threads_file="$2"
    set -- thread --json
    while IFS= read -r pointer; do [ -z "$pointer" ] || set -- "$@" "$pointer"; done <"$threads_file"
    keys="$(ctx "$@" 2>/dev/null | jq -c '[.data.threads[].thread_key | strings] | unique')" || keys=''
    jq -Rn --arg session "$CTX_EXECUTION" --arg skip "${STUB_SKIP_THREADS:-0}" --argjson keys "${keys:-[]}" '
        [inputs | select(length > 0)] as $threads
        | (if ($keys | length) > 0 then $keys else $threads end) as $finished
        | {session: $session, kind: "worker", threads: $threads,
           done: (if $skip == "1" then [] else [$finished[] | {thread: ., dispositions: []}] end),
           status: 0, cost: 0.01, turns: 1}' "$threads_file" >"$CTX_DATA_DIR/agent-sessions/$CTX_EXECUTION.result.json"
fi
# STUB_EXIT: the call's exit status, every call's or, with STUB_EXIT_CYCLE, that call's only.
if [ -n "${STUB_EXIT:-}" ] && { [ -z "${STUB_EXIT_CYCLE:-}" ] || [ "$STUB_EXIT_CYCLE" = "$CLOUD_RUN_TASK_ATTEMPT" ]; }; then
    exit "$STUB_EXIT"
fi
