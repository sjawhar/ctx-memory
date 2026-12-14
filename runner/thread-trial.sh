#!/bin/sh
# shellcheck source-path=SCRIPTDIR
set -eu
export LC_ALL=C
# Every directory this makes for a runner (the scratch's data directories, the windows control's
# window directories) is root's and readable by the session's user whatever the job's umask, as
# run-cycle.sh checks before each session.
umask 022

fail() { echo "thread-trial: $*" >&2; exit 1; }
remote='' data='' threads='' records='' c3='' settling='' out='' bucket='' principal=''
windows_root=/opt/ctx-memory-s1
project_from=2026-11-27 project_to=2026-12-04
while [ "$#" -gt 0 ]; do
    [ "$#" -ge 2 ] || fail "$1 needs a value"
    case "$1" in
    --tree-remote) remote="$2" ;; --data) data="$2" ;; --threads) threads="$2" ;;
    --records) records="$2" ;; --c3-records) c3="$2" ;; --out) out="$2" ;;
    --c3-settling) settling="$2" ;;
    --windows-root) windows_root="$2" ;; --lease-bucket) bucket="$2" ;; --principal) principal="$2" ;;
    --project-from) project_from="$2" ;; --project-to) project_to="$2" ;;
    *) fail "unknown argument $1" ;;
    esac
    shift 2
done
[ -n "$remote" ] && [ -n "$data" ] && [ -n "$threads" ] && [ -n "$out" ] ||
    fail 'required: --tree-remote <url> --data <dir> --threads <file> --out <dir>'
[ -z "$bucket" ] || [ -n "$principal" ] || fail '--lease-bucket needs --principal'
[ -z "$c3" ] || [ -n "$settling" ] || fail '--c3-records needs --c3-settling'
[ -z "$settling" ] || [ -f "$settling" ] || fail 'cannot read c3-settling file'
[ -d "$data/windows" ] && [ -f "$threads" ] || fail 'cannot read the data windows or threads file'
data="$(realpath "$data")"

# The UTC date of the time a window id names: 20261127T020000Z-0000 is 2026-11-27. A name that
# is not a canonical window id, as `ctx` writes one, is refused.
window_date() {
    jq -nr --arg id "$1" '
        ($id | capture("\\A(?<y>[0-9]{4})(?<m>[0-9]{2})(?<d>[0-9]{2})T(?<H>[0-9]{2})(?<M>[0-9]{2})(?<S>[0-9]{2})Z-[0-9A-Fa-f]{4}\\z")
            // error("malformed window id \($id)")) as $t
        | ([$t.y,$t.m,$t.d,$t.H,$t.M,$t.S]|map(tonumber)) as [$y,$m,$d,$H,$M,$S]
        | ([$y,$m-1,$d,$H,$M,$S,0,0]|mktime|todate) as $time
        | if $time=="\($t.y)-\($t.m)-\($t.d)T\($t.H):\($t.M):\($t.S)Z" then $time[:10]
          else error("malformed window id \($id)") end'
}

script_dir="$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd)"
# The trial's own copy of the runner library files it reads (contract.jq, sessions.sh): in the
# probe image /usr/local/lib/ctx-trial, beside a released runner whose own library may be older;
# in a checkout, runner/lib.
trial_lib="$script_dir/lib"
[ ! -d "$script_dir/../lib/ctx-trial" ] || trial_lib="$(CDPATH='' cd -- "$script_dir/../lib/ctx-trial" && pwd)"
# The runner's error classes (error_class_def), so a rate limit counts here as the runner counts it.
# shellcheck source=lib/sessions.sh
. "$trial_lib/sessions.sh"
runner="$(command -v run-cycle.sh || printf '%s/run-cycle.sh' "$script_dir")"
# Every runner takes its data directory from inside the scratch and checks, as ctx-agent, that it
# can read it (run-cycle.sh). mktemp makes the scratch root's and 0700; it is opened for reading
# only, and stays root's, so ctx-agent can write nothing in it.
scratch="$(mktemp -d)"
chmod 0755 "$scratch"
pid_main='' pid_w=''
stop_server() {
    [ -n "$1" ] || return 0
    kill "$1" 2>/dev/null || :
    wait "$1" 2>/dev/null || :
}
cleanup() { stop_server "$pid_main"; stop_server "$pid_w"; rm -rf "$scratch"; }
trap 'cleanup' EXIT
if [ -n "$settling" ]; then
    line_no=0
    : >"$scratch/map"
    while IFS= read -r line || [ -n "$line" ]; do
        line_no=$((line_no+1))
        [ -n "$line" ] || continue
        if ! printf '%s\n' "$line" | jq -Rer -L "$trial_lib" 'include "contract";
            split("\t") | length == 2 and (.[0] | record_path)
            and (.[1] | test("^[a-z][a-z0-9+.-]*:[^[:space:]]{1,2000}$"))' >/dev/null; then
            fail "c3-settling line $line_no is not \"<record path><TAB><pointer>\""
        fi
        printf '%s\n' "$line" >>"$scratch/map"
    done <"$settling"
    if [ -n "$c3" ]; then
        [ -f "$c3" ] || fail 'cannot read c3-records file'
        cut -f1 "$scratch/map" | sort -u >"$scratch/map-records"
        grep -v '^$' "$c3" | sort -u >"$scratch/c3-records" || :
        difference="$(comm -3 "$scratch/c3-records" "$scratch/map-records")"
        [ -z "$difference" ] || fail "c3-records and c3-settling differ: $difference"
    fi
fi
# The job log is where the trial's results are read, so each result file is printed between its
# begin and end lines as soon as it is complete, once.
printed=' '
print_block() {
    case "$printed" in *" $1 "*) return 0 ;; esac
    [ -f "$out/$1" ] || return 0
    printf 'thread-trial: begin %s\n' "$1"
    cat "$out/$1"
    printf 'thread-trial: end %s\n' "$1"
    printed="$printed$1 "
}
# summary.json from the runs read so far; second_run_commits is null until run C has ended. Run B
# runs with the ingest's settings, so its cross-thread and review cost per thread,
# cross_cost_per_thread and review_cost_per_thread, are what the ingest's cross-thread step and
# review phase would add to each thread; null until B has ended. review_isolation_failed names
# the rounds whose review phase found its isolation check failing.
# reads_unknown lists, per run, the sessions whose reads are not known (a resolve this trial could
# not read, a cut record show, a thread read whose key it could not map, events the reads program
# could not read, or, for a worker, a review and a cross chunk, no resolve row at all): what they
# read is not known, which is never the same as reading nothing.
write_summary() {
    jq -n --arg base "$base" --argjson runs "$runs" --argjson w "$w_summary" --argjson commits "${c_commits:-null}" \
        --argjson writes "${second_run_writes:-[]}" --argjson isolation_failed "${isolation_failed:-[]}" \
        --argjson reads_unknown "${reads_unknown:-null}" \
        '{base:$base,runs:($runs+{W:$w}),
        cross_cost_per_thread:(if ($runs.B.threads//0)>0 and $runs.B.cross_cost!=null then $runs.B.cross_cost/$runs.B.threads else null end),
        review_cost_per_thread:(if ($runs.B.threads//0)>0 and $runs.B.review_cost!=null then $runs.B.review_cost/$runs.B.threads else null end),
        review_isolation_failed:$isolation_failed,
        second_run_commits:$commits,second_run_writes:$writes,reads_unknown:$reads_unknown}' >"$out/summary.json"
}
# The read reports travel with this script: hash_queries, read_session_resolves and
# write_read_reports read the rows reads.jq gives.
# shellcheck source-path=SCRIPTDIR source=lib/trial-reads.sh
. "$script_dir/lib/trial-reads.sh"
# Every runner call runs in the background while the trial waits for it, so a stop signal (the
# job's task timeout, say, which Cloud Run follows with SIGKILL ten seconds later) runs the trap
# below at once, and not after the call: the runner is told to stop, and the trial prints what it
# has.
runner_pid=''
run_in_background() {
    "$@" &
    runner_pid=$!
    background_status=0
    wait "$runner_pid" || background_status=$?
    runner_pid=''
    return "$background_status"
}
# shellcheck disable=SC2329 # run by the trap on HUP, INT and TERM below
stopped() {
    trap - HUP INT TERM
    [ -z "$runner_pid" ] || kill -TERM "$runner_pid" 2>/dev/null || :
    echo 'thread-trial: stopped by a signal; printing the results it has' >&2
    if [ -n "${runs-}" ]; then write_summary || :; fi
    for file in settling.tsv report-A.tsv report-B.tsv report-C.tsv changes.tsv commit-log.tsv reviews.tsv review-verdicts.tsv review-capacity.tsv notes.tsv reads.tsv c3-reads.tsv summary.json records.tsv record-diffs.txt c3.tsv projection.json; do
        print_block "$file"
    done
    exit 1
}
trap 'cleanup' EXIT
trap 'stopped' HUP INT TERM
# Freeze the marker, page, and window set together at trial startup. Window files remain on the
# read-only share, but later window directories do not reach any trial server or the projection.
snapshot_at="$(date -u +%Y-%m-%dT%H:%M:%SZ)"
share="$data"
data="$scratch/trial-data"
mkdir -p "$data/windows"
for file in marker.json marker-page.json sources.json; do
    [ ! -f "$share/$file" ] || cp "$share/$file" "$data/$file"
done
for dir in "$share"/windows/*; do
    [ -d "$dir" ] && [ ! -L "$dir" ] && [ -f "$dir/records.jsonl" ] || continue
    window_date "${dir##*/}" >/dev/null || fail "cannot date window ${dir##*/}"
    linked="$data/windows/${dir##*/}"
    mkdir "$linked"
    for file in "$dir"/* "$dir"/.[!.]* "$dir"/..?*; do
        [ -f "$file" ] || continue
        ln -s "$file" "$linked/${file##*/}"
    done
done
mkdir -p "$out"
out="$(realpath "$out")"
# The review phase reads CTX_REVIEW_CLOSED_PATHS, which names $out, as a list separated by colons.
case "$out" in *:*) fail "$out has a colon, which CTX_REVIEW_CLOSED_PATHS reads as a separator; give the trial an output path without one" ;; esac
[ ! -e "$out/sessions" ] && [ ! -L "$out/sessions" ] ||
    fail "$out/sessions exists; give each trial an output directory of its own"
unset CTX_SERVER CTX_SERVER_AUDIENCE CTX_MEMORY CTX_MEMORY_REMOTE CTX_LEASE_BUCKET
[ -z "$bucket" ] || export CTX_LEASE_BUCKET="$bucket"

CTX_MEMORY_REMOTE="$remote" CTX_DATA_DIR="$data" CTX_STATE_DIR="$scratch/source-state" ctx --memory "$scratch/source" rules >/dev/null
git clone -q --bare "$scratch/source" "$scratch/tree.git"
base="$(git --git-dir="$scratch/tree.git" rev-parse refs/heads/main)"
git clone -q "$scratch/tree.git" "$scratch/inspect"

# The tree at one commit, read here rather than through a server: `record show` reads the record
# alone, so it is given no data directory and builds no index of the share.
local_ctx() {
    env -u CTX_SERVER -u CTX_SERVER_AUDIENCE -u CTX_MEMORY -u CTX_MEMORY_REMOTE -u CTX_DATA_DIR \
        CTX_STATE_DIR="$scratch/inspect-state" ctx --memory "$scratch/inspect" "$@"
}
# Record $3 as the tree holds it at commit $2 of $1: its frontmatter, and the pointers it cites
# anywhere in its text, as ctx reads citations (`record show --json`'s data.cites); a path the
# commit lacks is {"frontmatter":{},"cites":[]}.
record_at() (
    git -C "$scratch/inspect" fetch -q "$1" "$2"
    git -C "$scratch/inspect" checkout -q --detach FETCH_HEAD
    if git -C "$scratch/inspect" cat-file -e "FETCH_HEAD:$3" 2>/dev/null; then
        local_ctx record show "$3" --json | jq -ce '.data | {frontmatter:(.frontmatter|objects), cites:(.cites|arrays)}'
    else
        printf '%s\n' '{"frontmatter":{},"cites":[]}'
    fi
)
# How long a server may take to build its index of the share before it binds its listeners:
# `ctx serve` binds once the index is built or --index-wait seconds have passed, and a request it
# answers before the build ends waits for it, past the 120 seconds the client waits. A cold build
# of the 5.04 GB store took the fetch job 8.9 minutes on 2026-12-05. The trial waits for the
# listeners while the server runs, that long and ten minutes more for its clone of the tree.
index_wait=3600
# Starts `$1 serve` of tree $2, named $3, on port $4, over data directory $5 with state directory
# $6, where it keeps its index, and sets new_pid once it answers.
start_server() {
    server_bin="$1" server_tree="$2" server_name="$3" server_port="$4" server_data="$5" server_state="$6"
    set -- serve --index-wait "$index_wait"
    if [ -n "$bucket" ]; then
        set -- "$@" --listen "127.0.0.1:$server_port" --audience "http://127.0.0.1:$server_port" --allow-principal "$principal"
    else
        set -- "$@" --local-listen "127.0.0.1:$server_port" --local-caller 'thread trial <trial@example.org>'
    fi
    CTX_DATA_DIR="$server_data" CTX_MEMORY_REMOTE="$server_tree" CTX_MEMORY="$scratch/served-$server_name" \
        CTX_STATE_DIR="$server_state" "$server_bin" "$@" >"$scratch/$server_name.log" 2>&1 &
    new_pid=$!
    ready_attempt=0
    while [ "$ready_attempt" -lt "$((index_wait + 600))" ]; do
        if ! kill -0 "$new_pid" 2>/dev/null; then cat "$scratch/$server_name.log" >&2; wait "$new_pid" || :; fail "$server_name server exited"; fi
        if CTX_SERVER="http://127.0.0.1:$server_port" CTX_SERVER_AUDIENCE="${bucket:+http://127.0.0.1:$server_port}" ctx protocol >/dev/null 2>&1 && kill -0 "$new_pid" 2>/dev/null; then return 0; fi
        ready_attempt=$((ready_attempt+1))
        sleep 1
    done
    stop_server "$new_pid"
    cat "$scratch/$server_name.log" >&2
    fail "$server_name server did not answer protocol"
}
# The index of the whole share, about 5 GB, which server A builds here; server B builds its own
# in the same place once A's is removed, so the disk holds one at a time.
share_state="$scratch/share-state"
start_server ctx "$scratch/tree.git" A 8181 "$data" "$share_state"
pid_main="$new_pid"
export CTX_SERVER=http://127.0.0.1:8181
[ -z "$bucket" ] || export CTX_SERVER_AUDIENCE=http://127.0.0.1:8181
# Each thread of the `ctx thread --json` answer on stdin or in $1, as `keep <key>` when the
# eligibility rule keeps a stored message of it and `drop <key>` when it keeps none: the ingest
# never sees a thread of no eligible message (a commit's, say), so no run replays one, and none
# counts in a run's cost or throughput.
classify_threads() {
    jq -r '.data.threads[]
        | if (.stored_messages|type) != "number" then error("no stored_messages for \(.thread_key)")
          elif .stored_messages > 0 then "keep\t\(.thread_key)" else "drop\t\(.thread_key)" end' "$@"
}
: >"$scratch/thread-answers"
while IFS= read -r pointer || [ -n "$pointer" ]; do
    [ -n "$pointer" ] || continue
    if ! ctx thread --json "$pointer" >"$scratch/thread-answer"; then
        fail "ctx refused thread $pointer"
    fi
    classify_threads "$scratch/thread-answer" >>"$scratch/thread-answers"
done <"$threads"
if [ -n "$settling" ]; then
    tab="$(printf '\t')"
    while IFS="$tab" read -r record pointer; do
        if ctx thread --json "$pointer" >"$scratch/map-answer"; then
            classify_threads "$scratch/map-answer" >>"$scratch/thread-answers"
        fi
    done <"$scratch/map"
fi
# Read each record's base threads from server A for the replay and the cited-source route.
# Keep threads with no eligible messages in the answers, but do not replay them.
: >"$scratch/record-threads.jsonl"
if [ -n "$records" ]; then
    while IFS= read -r record || [ -n "$record" ]; do
        [ -n "$record" ] || continue
        ctx thread --json --record "$record" >"$scratch/record-threads.json"
        classify_threads "$scratch/record-threads.json" >>"$scratch/thread-answers"
        jq -c --arg record "$record" '{record:$record,answer:.}' "$scratch/record-threads.json" >>"$scratch/record-threads.jsonl"
    done <"$records"
fi
awk -F '\t' '$1 == "keep" { print $2 }' "$scratch/thread-answers" | sort -u >"$scratch/threads"
awk -F '\t' '$1 == "drop" { print $2 }' "$scratch/thread-answers" | sort -u | comm -23 - "$scratch/threads" |
    while IFS= read -r key; do
        printf 'thread-trial: thread %s has no eligible messages; not replayed\n' "$key"
    done
# A replay call takes as many threads as its workers take in one round, and each call is a task
# attempt of its run, numbered 0 to 99 (run-cycle.sh), with up to REVIEW_DRAINS more calls after
# the last to drain the reviews still waiting; so run A, one thread a session to each of four
# workers, holds at most (100 - REVIEW_DRAINS) * 4 threads. Checked before the windows control
# and before any model run.
workers=4
REVIEW_DRAINS=3
[ "$(wc -l <"$scratch/threads")" -le $(((100 - REVIEW_DRAINS) * workers)) ] ||
    fail "$(wc -l <"$scratch/threads") trial threads are more than the $(((100 - REVIEW_DRAINS) * workers)) run A can replay"
if [ -n "$settling" ]; then
    printf 'record\tpointer\tstored\twindow\tthread_key\teligible\tassigned\tread_route\treach\n' >"$out/settling.tsv"
    cut -f2 "$scratch/map" | sort -u >"$scratch/map-pointers"
    jq -Rsc 'split("\n")|map(select(length>0)|{key:.,value:true})|from_entries' "$scratch/map-pointers" >"$scratch/map-pointer-index.json"
    : >"$scratch/map-index.jsonl"
    if [ -s "$scratch/map-pointers" ]; then
        for dir in "$data"/windows/*; do
            [ -f "$dir/records.jsonl" ] || continue
            jq -rc --slurpfile pointers "$scratch/map-pointer-index.json" --arg window "${dir##*/}" '
                .record.pointer as $pointer
                | select(($pointer|type)=="string" and ($pointers[0][$pointer] // false))
                | {pointer:$pointer,window:$window}' "$dir/records.jsonl" >>"$scratch/map-index.jsonl" ||
                fail "could not decode $dir/records.jsonl"
        done
    fi
    jq -s 'reduce .[] as $entry ({}; .[$entry.pointer]=$entry.window)' "$scratch/map-index.jsonl" >"$scratch/map-index.json"
    jq -r 'keys[]' "$scratch/map-index.json" >"$scratch/map-windows"
    while IFS="$tab" read -r record pointer; do
        stored=n key=- eligible=n assigned=n route=- reach=
        window="$(jq -r --arg pointer "$pointer" '.[$pointer] // "-"' "$scratch/map-index.json")"
        [ "$window" = - ] || stored=y
        if ctx thread --json "$pointer" >"$scratch/map-answer" 2>/dev/null; then
            key="$(jq -r '.data.threads[0].thread_key // "-"' "$scratch/map-answer")"
        fi
        if [ "$key" != - ]; then
            if ctx resolve --json --thread "$key" >"$scratch/resolved" 2>/dev/null &&
                jq -e --arg pointer "$pointer" 'any(.data.results[]?.records[]?; .pointer == $pointer)' "$scratch/resolved" >/dev/null; then
                eligible=y
            fi
            if grep -Fxq -- "$key" "$scratch/threads"; then
                assigned=y
                if ctx resolve --json --thread "$key" --newest 200 >"$scratch/resolved" 2>/dev/null &&
                    jq -e --arg pointer "$pointer" 'any(.data.results[]?.records[]?; .pointer == $pointer)' "$scratch/resolved" >/dev/null; then
                    route=newest-200
                fi
            fi
        fi
        if [ "$route" = - ] &&
            record_at "$scratch/tree.git" "$base" "$record" | jq -e --arg pointer "$pointer" '.cites | index($pointer) != null' >/dev/null &&
            jq -r --arg record "$record" 'select(.record == $record) | .answer.data.threads[].thread_key' "$scratch/record-threads.jsonl" |
                grep -Fxq -f "$scratch/threads"; then
            route=cited
        fi
        case "$route" in
        newest-200) reach=thread ;;
        cited) reach=cited ;;
        *)
            if [ "$stored" = n ]; then reason=not-stored
            elif [ "$key" = - ]; then reason=thread-refused
            elif [ "$eligible" = n ]; then reason=ineligible
            elif [ "$assigned" = n ]; then reason=unassigned
            else reason=outside-read-limit; fi
            reach="none:$reason" ;;
        esac
        printf '%s\t%s\t%s\t%s\t%s\t%s\t%s\t%s\t%s\n' "$record" "$pointer" "$stored" "$window" "$key" "$eligible" "$assigned" "$route" "$reach" >>"$out/settling.tsv"
    done <"$scratch/map"
    print_block settling.tsv
    if ! jq -Rn '[inputs | split("\t")] | .[1:] | group_by(.[0]) | all(.[]; any(.[]; .[8] == "thread" or .[8] == "cited"))' <"$out/settling.tsv" | grep -qx true; then
        jq -Rsr 'split("\n") | map(select(length>0)|split("\t")) | .[1:] | group_by(.[0])[] |
            select(all(.[]; .[8] != "thread" and .[8] != "cited")) |
            "thread-trial: C3 record \(.[0][0]) has no settling message a worker reads (\(map(.[1] + " " + (.[8] | ltrimstr("none:"))) | join(", "))); stopping before any run spends"' "$out/settling.tsv" >&2
        exit 1
    fi
fi
[ -s "$scratch/threads" ] || fail 'no trial threads were enumerated'

resolved_messages() {
    jq -ce '.data.results
        | if type=="array" and length>0 and all(.[];.error==null and (.text|type)=="string"
            and (.records|type)=="array" and (.records|length)>0
            and all(.records[];(.pointer|type)=="string" and (.ts|type)=="string"))
          then .[].records[] else error("unread source") end'
}
w_summary='{"exit":null,"cycles":0,"windows":0,"cost":null}'
w_head="$base"
if [ -n "$c3" ]; then
    [ -x "$windows_root/bin/ctx" ] && [ -x "$windows_root/runner/run-cycle.sh" ] || fail 'the S1 release is missing under --windows-root'
    : >"$scratch/settling-pointers"
    # Every source a control record cites is read from the share through server A before run W
    # spends anything, and each one the share does not hold is named, and the trial stops there.
    # Each thread the record cites is read too, as the eligibility rule keeps it: a thread whose
    # stored messages the rule drops all (a commit's, say) has none to settle the record with,
    # which the trial names and goes on from.
    : >"$scratch/unread"
    while IFS= read -r record || [ -n "$record" ]; do
        [ -n "$record" ] || continue
        record_at "$scratch/tree.git" "$base" "$record" | jq -r '.cites[]' >"$scratch/cited"
        [ -s "$scratch/cited" ] || fail "no cited source in $record for the windows control"
        : >"$scratch/cited-messages"
        pointers_read=1
        while IFS= read -r pointer; do
            if ! answer="$(ctx resolve --json "$pointer")" ||
                ! printf '%s' "$answer" | resolved_messages >>"$scratch/cited-messages"; then
                printf '%s cites %s\n' "$record" "$pointer" >>"$scratch/unread"
                pointers_read=
            fi
        done <"$scratch/cited"
        if ! latest="$(jq -ser 'map(.ts)|max//empty' "$scratch/cited-messages")"; then
            [ -s "$scratch/unread" ] || fail "no source time for $record"
            continue
        fi
        ctx thread --json --record "$record" | jq -er '.data.threads[].thread_key' >"$scratch/cited-keys"
        while IFS= read -r key; do
            # Judged by what it prints: a resolve that asked a source live and failed exits 1
            # with the same JSON.
            resolved="$(ctx resolve --json --thread "$key")" || :
            # No message, with every pointer the record cites read above: the share holds the
            # thread, and the rule keeps none of it. Resolve asks the source live only then, so a
            # source's error there says nothing of the share: GitHub's source resolves nothing
            # live ("source does not support Resolve"), so a commit's thread answers with that.
            if [ -n "$pointers_read" ] &&
                printf '%s' "$resolved" | jq -e '.data.results|type=="array" and length>0 and all(.[];.pointer!=null and .records==[])' >/dev/null 2>&1; then
                printf 'thread-trial: control thread %s of %s has no eligible messages\n' "$key" "$record"
                continue
            fi
            if ! messages="$(printf '%s' "$resolved" | resolved_messages)"; then
                printf '%s cites thread %s\n' "$record" "$key" >>"$scratch/unread"
                continue
            fi
            printf '%s\n' "$messages" | jq -r --arg latest "$latest" 'select(.ts>$latest)|.pointer' >>"$scratch/settling-pointers"
        done <"$scratch/cited-keys"
    done <"$c3"
    if [ -s "$scratch/unread" ]; then
        echo 'thread-trial: the windows control cannot read these sources from the share through server A:' >&2
        cat "$scratch/unread" >&2
        fail 'stopping before run W spends anything'
    fi
    [ -z "$settling" ] || cat "$scratch/map-windows" >>"$scratch/settling-pointers"
    sort -u "$scratch/settling-pointers" >"$scratch/settling-unique"
    [ -s "$scratch/settling-unique" ] || fail 'no source messages for the windows control'
    mkdir -p "$scratch/w-data/windows"
    cp "$data/sources.json" "$scratch/w-data/sources.json"
    w_windows=0
    for dir in "$data"/windows/*; do
        [ -d "$dir" ] && [ ! -L "$dir" ] && [ -f "$dir/records.jsonl" ] || continue
        found=0
        grep -lF -f "$scratch/settling-unique" "$dir/records.jsonl" >/dev/null || found=$?
        case "$found" in 0) ;; 1) continue ;; *) fail "could not inspect $dir" ;; esac
        # Each line of a window is {"source":…,"record":{"pointer":…,…}}, as the fetch writes it.
        matched=0
        jq -ne --rawfile pointers "$scratch/settling-unique" 'any(inputs;.record.pointer|IN($pointers|split("\n")[]))' "$dir/records.jsonl" || matched=$?
        case "$matched" in 0) ;; 1) continue ;; *) fail "could not decode $dir/records.jsonl" ;; esac
        linked="$scratch/w-data/windows/${dir##*/}"
        mkdir "$linked"
        for file in "$dir"/* "$dir"/.[!.]* "$dir"/..?*; do
            [ -f "$file" ] || continue
            ln -s "$file" "$linked/${file##*/}"
        done
        w_windows=$((w_windows+1))
    done
    [ "$w_windows" -gt 0 ] || fail 'no windows were enumerated for the windows control'
    git clone -q --bare "$scratch/source" "$scratch/w-tree.git"
    start_server "$windows_root/bin/ctx" "$scratch/w-tree.git" W 8182 "$scratch/w-data" "$scratch/state-W"
    pid_w="$new_pid"
    cycles=0 w_exit=0 stagnant=0
    while :; do
        w_pending="$(CTX_SERVER=http://127.0.0.1:8182 CTX_SERVER_AUDIENCE="${bucket:+http://127.0.0.1:8182}" "$windows_root/bin/ctx" pending --json)"
        windows_left="$(printf '%s' "$w_pending" | jq -er '.data.windows|length')"
        [ "$windows_left" -gt 0 ] || break
        for file in marker.json marker-page.json; do
            if [ -f "$scratch/w-data/$file" ]; then cp "$scratch/w-data/$file" "$scratch/$file.before"; else rm -f "$scratch/$file.before"; fi
        done
        cycles=$((cycles+1))
        run_in_background env HOME=/home/ctx-agent-s1 CTX_RUNNER_ROOT="$windows_root/runner" PATH="$windows_root/bin:$PATH" \
            CTX_INGEST_MODE=windows CTX_DATA_DIR="$scratch/w-data" CTX_SERVER=http://127.0.0.1:8182 \
            CTX_SERVER_AUDIENCE="${bucket:+http://127.0.0.1:8182}" CTX_EXECUTION=trial-W \
            "$windows_root/runner/run-cycle.sh" || w_exit=$?
        changed=0
        for file in marker.json marker-page.json; do
            if [ -f "$scratch/$file.before" ] && [ -f "$scratch/w-data/$file" ]; then
                cmp -s "$scratch/$file.before" "$scratch/w-data/$file" || changed=1
            elif [ -f "$scratch/$file.before" ] || [ -f "$scratch/w-data/$file" ]; then changed=1; fi
        done
        if [ "$changed" -eq 0 ]; then stagnant=$((stagnant+1)); else stagnant=0; fi
        if [ "$stagnant" -ge 2 ]; then
            w_pending="$(CTX_SERVER=http://127.0.0.1:8182 CTX_SERVER_AUDIENCE="${bucket:+http://127.0.0.1:8182}" "$windows_root/bin/ctx" pending --json)"
            windows_left="$(printf '%s' "$w_pending" | jq -er '.data.windows|length')"
            if [ "$windows_left" -gt 0 ]; then
                echo "thread-trial: W stopped with $windows_left windows waiting: cycles $((cycles-1)) and $cycles moved neither the marker nor the page" >&2
                w_exit=1
            fi
            break
        fi
    done
    w_head="$(git --git-dir="$scratch/w-tree.git" rev-parse main)"
    set -- "$scratch"/w-data/agent-sessions/*/events*.jsonl
    w_cost=null
    if [ -f "$1" ]; then
        w_cost="$(jq -Rn '[inputs|fromjson?|select(.type=="message_end" and .message.role=="assistant")] as $turns
            | if ($turns|length)>0 and all($turns[];(.message.usage.cost.total|type)=="number")
              then [$turns[].message.usage.cost.total]|add else null end' "$@")"
    fi
    w_summary="$(jq -nc --argjson exit "$w_exit" --argjson cycles "$cycles" --argjson windows "$w_windows" --argjson windows_left "$windows_left" --argjson cost "$w_cost" '{exit:$exit,cycles:$cycles,windows:$windows,windows_left:$windows_left,cost:$cost}')"
    printf 'thread-trial: W %s\n' "$w_summary"
    stop_server "$pid_w"; pid_w=
    if [ -d "$scratch/w-data/agent-sessions" ]; then
        archive_reason=
        if [ -e "$out/w-sessions" ] || [ -L "$out/w-sessions" ]; then
            archive_reason="$out/w-sessions exists"
        elif ! cp -R "$scratch/w-data/agent-sessions" "$out/w-sessions"; then
            archive_reason='the copy failed'
        elif ! (cd "$scratch/w-data/agent-sessions" && find . -type f -exec sha256sum -- {} +) >"$scratch/w-source-hashes" ||
             ! (cd "$out/w-sessions" && find . -type f -exec sha256sum -- {} +) >"$scratch/w-copy-hashes" ||
             ! sort "$scratch/w-source-hashes" >"$scratch/w-source-sorted" ||
             ! sort "$scratch/w-copy-hashes" >"$scratch/w-copy-sorted" ||
             ! cmp -s "$scratch/w-source-sorted" "$scratch/w-copy-sorted"; then
            archive_reason='the copy differs'
        fi
        if [ -n "$archive_reason" ]; then
            printf "thread-trial: W sessions not archived: %s; keeping W's state\n" "$archive_reason" >&2
        else
            w_files="$(wc -l <"$scratch/w-source-sorted")"
            w_bytes="$(find "$out/w-sessions" -type f -printf '%s\n' | awk '{n+=$1} END {printf "%.0f", n}')"
            printf 'thread-trial: begin W sessions\nsession\tevents\tbytes\n'
            for w_session in "$out"/w-sessions/*; do
                [ -d "$w_session" ] || continue
                w_events=0
                for w_event in "$w_session"/events*.jsonl; do
                    [ -f "$w_event" ] || continue
                    w_lines="$(awk 'END {print NR}' "$w_event")"
                    w_events=$((w_events + w_lines))
                done
                w_size="$(find "$w_session" -type f -printf '%s\n' | awk '{n+=$1} END {printf "%.0f", n}')"
                printf '%s\t%s\t%s\n' "${w_session##*/}" "$w_events" "$w_size"
            done
            printf 'thread-trial: end W sessions\n'
            w_avail_before="$(df -B1 --output=avail "$scratch" | awk 'NR==2 {print $1}')"
            rm -rf "$scratch/state-W" "$scratch/served-W" "$scratch/w-data/agent-sessions"
            w_avail_after="$(df -B1 --output=avail "$scratch" | awk 'NR==2 {print $1}')"
            printf 'thread-trial: W sessions archived to %s/w-sessions (%s files, %s bytes); removed state-W, served-W and w-data/agent-sessions; %s bytes freed\n' \
                "$out" "$w_files" "$w_bytes" "$((w_avail_after - w_avail_before))"
        fi
    fi
fi

# The record of each review the thread state lists as waiting, one entry a review, as a JSON list.
reviews_waiting() {
    if [ -f "$scratch/runner-data/agent-sessions/thread-state.json" ]; then
        jq -c '[.reviews[]?.record]' "$scratch/runner-data/agent-sessions/thread-state.json"
    else
        echo '[]'
    fi
}

# A batch has returned only after its sessions were waited for and sealed. A directory still
# owned by the session user or writable by its group or others is not sealed.
compress_sessions() (
    for session_dir in "$scratch"/runner-data/agent-sessions/*; do
        [ -d "$session_dir" ] && [ ! -L "$session_dir" ] || continue
        [ -n "$(find "$session_dir" -maxdepth 0 -type d -user "$(id -u)" ! -perm /022 -print)" ] || continue
        [ ! -e "$session_dir.events.json" ] || continue
        for events in "$session_dir"/events*.jsonl; do
            [ -f "$events" ] && [ ! -L "$events" ] || continue
            if [ -e "$events.gz" ] || [ -L "$events.gz" ]; then
                printf 'thread-trial: cannot compress %s: destination exists; keeping original\n' "$events" >&2
                continue
            fi
            tmp="$(mktemp "$events.gz.XXXXXX")" || {
                printf 'thread-trial: cannot compress %s: cannot create temporary file; keeping original\n' "$events" >&2
                continue
            }
            if gzip -c -- "$events" >"$tmp" && gzip -t -- "$tmp" &&
               gzip -dc -- "$tmp" | cmp -s -- "$events" - &&
               ln -- "$tmp" "$events.gz"; then
                rm -f -- "$tmp" "$events"
            else
                rm -f -- "$tmp"
                printf 'thread-trial: cannot compress %s: compression or verification failed; keeping original\n' "$events" >&2
            fi
        done
    done
)

# Moves each sealed session directory whose event files are all compressed to $out/sessions, so
# the scratch holds one batch of sessions beside the share's index. The small files beside each
# directory stay on the scratch: the reports read them, and a review that still waits builds its
# inputs from its worker's assignment, <worker>.threads.json. A failure here leaves the session
# on the scratch and the trial going. $1 is the batch's number in run $2.
archive_sessions() {
    archived=0 archived_bytes=0
    archive_avail_before="$(df -B1 --output=avail "$scratch" | awk 'NR==2 {print $1}')"
    for session_dir in "$scratch"/runner-data/agent-sessions/*; do
        [ -d "$session_dir" ] && [ ! -L "$session_dir" ] || continue
        [ -n "$(find "$session_dir" -maxdepth 0 -type d -user "$(id -u)" ! -perm /022 -print)" ] || continue
        [ ! -e "$session_dir.events.json" ] || continue
        [ -z "$(find "$session_dir" -maxdepth 1 -name 'events*.jsonl' -print)" ] || continue
        [ -n "$(find "$session_dir" -maxdepth 1 -type f -name 'events*.jsonl.gz' -print)" ] || continue
        session="${session_dir##*/}" archive_reason=
        # A session whose scratch copy could not be removed is archived already.
        ! grep -qxF -- "$session" "$scratch/archived-sessions" || continue
        if [ -e "$out/sessions/$session" ] || [ -L "$out/sessions/$session" ]; then
            archive_reason='it exists in out'
        elif ! mkdir -p "$out/sessions" || ! cp -R "$session_dir" "$out/sessions/$session"; then
            archive_reason='the copy failed'
        elif ! (cd "$session_dir" && find . -type f -exec sha256sum -- {} +) >"$scratch/session-source-hashes" ||
             ! (cd "$out/sessions/$session" && find . -type f -exec sha256sum -- {} +) >"$scratch/session-copy-hashes" ||
             ! sort "$scratch/session-source-hashes" >"$scratch/session-source-sorted" ||
             ! sort "$scratch/session-copy-hashes" >"$scratch/session-copy-sorted" ||
             ! cmp -s "$scratch/session-source-sorted" "$scratch/session-copy-sorted"; then
            archive_reason='the copy differs'
        fi
        if [ -n "$archive_reason" ]; then
            # The final copy replaces a partial copy this could not remove with the scratch's.
            if [ "$archive_reason" != 'it exists in out' ] && ! rm -rf "$out/sessions/$session"; then
                printf '%s\n' "$session" >>"$scratch/partial-copies"
            fi
            printf 'thread-trial: session %s not archived: %s; keeping it on the scratch\n' "$session" "$archive_reason" >&2
            continue
        fi
        session_bytes="$(find "$session_dir" -type f -printf '%s\n' | awk '{n+=$1} END {printf "%.0f", n}')"
        if ! rm -rf "$session_dir"; then
            printf 'thread-trial: session %s archived; its scratch copy could not be removed\n' "$session" >&2
        fi
        printf '%s\n' "$session" >>"$scratch/archived-sessions"
        archived=$((archived + 1)) archived_bytes=$((archived_bytes + session_bytes))
    done
    archive_avail_after="$(df -B1 --output=avail "$scratch" | awk 'NR==2 {print $1}')"
    printf 'thread-trial: batch %s of run %s: %s session(s) archived (%s bytes); %s bytes freed\n' \
        "$1" "$2" "$archived" "$archived_bytes" "$((archive_avail_after - archive_avail_before))"
}

# Stream attempts through a FIFO so decompression uses no scratch file. Waiting for the producer
# separately makes a decompression error fail the trial rather than disappear behind jq's status.
start_event_stream() {
    mkfifo "$scratch/events-stream"
    (
        for event_file do
            case "$event_file" in
            *.gz) gzip -dc -- "$event_file" || exit 1 ;;
            *) cat -- "$event_file" || exit 1 ;;
            esac
            # Keep attempts separate even when one ends without a newline.
            printf '\n'
        done
    ) >"$scratch/events-stream" &
    stream_pid=$!
}
finish_event_stream() {
    stream_status=0
    wait "$stream_pid" || stream_status=$?
    rm -f "$scratch/events-stream"
    [ "$stream_status" -eq 0 ] || fail 'could not read session events'
}

mkdir -p "$scratch/runner-data/windows" "$scratch/runner-data/agent-sessions"
: >"$scratch/archived-sessions"
: >"$scratch/partial-copies"
printf 'run\tcommits\n' >"$out/commits.tsv"
runs='{}'
trial_status="$(printf '%s' "$w_summary" | jq 'if (.exit//0)==0 then 0 else 1 end')"
for run in A B C; do
    if [ "$run" = B ]; then
        # Server B serves the tree reset to the base commit, from a clone of its own, and builds
        # its own index of the share: server A's is removed first, because it holds what A
        # fetched live from the sources (for the windows control and run A's sessions), and run B
        # starts from the share alone. The build ends before B's clock starts.
        stop_server "$pid_main"; pid_main=
        rm -rf "$share_state"
        git --git-dir="$scratch/tree.git" update-ref refs/heads/main "$base"
        start_server ctx "$scratch/tree.git" B 8181 "$data" "$share_state"
        pid_main="$new_pid"
    fi
    before="$(git --git-dir="$scratch/tree.git" rev-parse main)"
    printf '%s\n' "$before" >"$scratch/before-$run"
    # Each run starts with an empty thread state, so no note another run's cross-thread step left
    # unapplied is applied in this one.
    rm -f "$scratch/runner-data/agent-sessions/thread-state.json"
    started="$(date +%s.%N)"
    run_exit=0
    # Every run has the ingest's four workers. Run A gives each session one thread, so its cost per
    # thread is exact; B and C give eight threads a session, as the ingest does.
    per=8; [ "$run" != A ] || per=1
    # One replay call works its threads in rounds within the runner's 50-minute budget
    # (runner/lib/threads.sh), and only its first round is sure to start, so a call gets as many
    # threads as its workers take in one round, and the run replays every thread in as many calls
    # as that takes. Each call is a task attempt of the run's execution (CLOUD_RUN_TASK_ATTEMPT),
    # so its sessions are named apart from the other calls' and still count as the run's
    # (contract.jq's session_name).
    rm -f "$scratch"/batch-*
    split -l "$((workers * per))" "$scratch/threads" "$scratch/batch-"
    attempt=0 archive_seconds=0
    for batch in "$scratch"/batch-*; do
        # A runner whose review phase checks CTX_REVIEW_CLOSED_PATHS starts no review while
        # ctx-agent can open a path it names; with the trial's output mounted for root alone, an
        # archived worker session stays closed to reviewers.
        run_in_background env CLOUD_RUN_TASK_ATTEMPT="$attempt" CTX_INGEST_MODE=threads CTX_THREADS_PER_SESSION="$per" \
            CTX_INGEST_WORKERS="$workers" CTX_DATA_DIR="$scratch/runner-data" CTX_EXECUTION="trial-$run" \
            CTX_REVIEW_CLOSED_PATHS="$out" "$runner" replay "$batch" || run_exit=$?
        compress_sessions
        attempt=$((attempt + 1))
        # The archive copies to the output and reads the copy back, which the ingest does not do,
        # so its seconds are counted apart and left out of the run's wall time.
        archive_started="$(date +%s.%N)"
        archive_sessions "$attempt" "$run"
        archive_seconds="$(jq -n --argjson total "$archive_seconds" --argjson started "$archive_started" --argjson ended "$(date +%s.%N)" '$total + $ended - $started')"
    done
    # One more task attempt each; read the waiting reviews now, as the next run removes the thread
    # state.
    drain=0
    while [ "$drain" -lt "$REVIEW_DRAINS" ]; do
        waiting_before="$(reviews_waiting | jq length)"
        [ "$waiting_before" -gt 0 ] || break
        drain=$((drain + 1))
        run_in_background env CLOUD_RUN_TASK_ATTEMPT="$attempt" CTX_INGEST_MODE=threads CTX_THREADS_PER_SESSION="$per" \
            CTX_INGEST_WORKERS="$workers" CTX_DATA_DIR="$scratch/runner-data" CTX_EXECUTION="trial-$run" \
            CTX_REVIEW_CLOSED_PATHS="$out" "$runner" review || run_exit=$?
        compress_sessions
        attempt=$((attempt + 1))
        printf 'thread-trial: run %s: review drain %s: %s review(s) waiting before, %s after\n' \
            "$run" "$drain" "$waiting_before" "$(reviews_waiting | jq length)"
        archive_started="$(date +%s.%N)"
        archive_sessions "$attempt" "$run"
        archive_seconds="$(jq -n --argjson total "$archive_seconds" --argjson started "$archive_started" --argjson ended "$(date +%s.%N)" '$total + $ended - $started')"
    done
    reviews_waiting >"$scratch/reviews-waiting-$run"
    ended="$(date +%s.%N)"
    head="$(git --git-dir="$scratch/tree.git" rev-parse main)"
    commits="$(git --git-dir="$scratch/tree.git" rev-list --count "$before..$head")"
    printf '%s\t%s\n' "$run" "$commits" >>"$out/commits.tsv"
    printf '%s\n' "$head" >"$scratch/head-$run"
    if ! "$script_dir/thread-report.sh" "$scratch/runner-data/agent-sessions" "trial-$run" >"$out/report-$run.tsv"; then
        echo "thread-trial: run $run has an incomplete cost report" >&2; trial_status=1
    fi
    # The run's session results in every task attempt of it, as the runner's contract.jq names
    # execution trial-$run's sessions (session_name), and no other run's.
    results='[]'
    set -- "$scratch/runner-data/agent-sessions"/*.result.json
    if [ -f "$1" ]; then
        results="$(jq -sc -L "$trial_lib" --arg execution "trial-$run" 'include "contract";
            map(select(.session | session_name($execution)))' "$@")"
    fi
    # A run's cost, its worker sessions' cost and its cross-thread and review sessions' cost: a
    # cross-thread or review session is not a thread's, so only the workers' cost is. A run is
    # complete when its workers did every thread the trial gave it.
    trial_threads="$(wc -l <"$scratch/threads")"
    if [ "$results" != '[]' ]; then
        stats="$(printf '%s' "$results" | jq -c --argjson started "$started" --argjson ended "$ended" --argjson archive "$archive_seconds" --argjson exit "$run_exit" \
            --slurpfile waiting "$scratch/reviews-waiting-$run" --argjson trial_threads "$trial_threads" '
            def total: if any(.[];.cost==null) then null else map(.cost)|add//0 end;
            map(select(.kind!="cross" and .kind!="review")) as $workers
            | map(select(.kind=="review")) as $reviews
            | {exit:$exit,threads:([.[].threads[]]|unique|length),done:([$workers[].done[].thread]|unique|length),
            cost:total,worker_cost:($workers|total),cross_cost:(map(select(.kind=="cross"))|total),
            review_cost:($reviews|total),review_sessions:($reviews|length),
            reviews_waiting:($waiting[0]|length),wall_seconds:($ended-$started-$archive),archive_seconds:$archive}
            | .complete=(.done==$trial_threads)')"
        missing="$(printf '%s' "$results" | jq -r --rawfile keys "$scratch/threads" '[.[].threads[]]|unique as $seen|$keys|split("\n")[]|select(length>0)|select(IN($seen[])|not)')"
    else
        stats="$(jq -nc --argjson started "$started" --argjson ended "$ended" --argjson archive "$archive_seconds" --argjson exit "$run_exit" --slurpfile waiting "$scratch/reviews-waiting-$run" \
            '{exit:$exit,threads:0,done:0,cost:null,worker_cost:null,cross_cost:null,review_cost:null,review_sessions:0,
            reviews_waiting:($waiting[0]|length),wall_seconds:($ended-$started-$archive),archive_seconds:$archive,complete:false}')"
        missing="$(cat "$scratch/threads")"
    fi
    if [ -n "$missing" ]; then printf 'thread-trial: run %s has no cost result for:\n%s\n' "$run" "$missing" >&2; trial_status=1; fi
    printf '%s' "$stats" | jq -r --arg run "$run" --argjson trial_threads "$trial_threads" '
        select(.complete|not) | "thread-trial: run \($run) incomplete: \(.done) of \($trial_threads) threads done; its per-thread cost is not a measurement"' >&2
    jq -r --arg run "$run" 'select(length > 0)
        | "thread-trial: run \($run) ended with \(length) review(s) waiting: \(unique | join(", "))"' "$scratch/reviews-waiting-$run" >&2
    runs="$(printf '%s' "$runs" | jq -c --arg run "$run" --argjson stats "$stats" '.[$run]=$stats')"
    [ "$run_exit" -eq 0 ] || { echo "thread-trial: run $run exited $run_exit" >&2; trial_status=1; }
    if [ "$run" != C ]; then git --git-dir="$scratch/tree.git" bundle create "$out/tree-$run.bundle" --all; fi
    printf 'thread-trial: run %s %s\n' "$run" "$stats"
    print_block "report-$run.tsv"
done
head_b="$(cat "$scratch/head-B")" head_c="$(cat "$scratch/head-C")"
c_commits="$(git --git-dir="$scratch/tree.git" rev-list --count "$head_b..$head_c")"
printf 'run\tsession\tkind\tput\tpath\tchanged\tkept\n' >"$scratch/changes.tsv"
printf 'run\tcommit\tsession\tpath\n' >"$scratch/commit-log.tsv"
printf 'run\tsession\tthread\trecord\tverdict\treason\tevidence\n' >"$scratch/reviews.tsv"
: >"$scratch/changes.jsonl"
: >"$scratch/reviews.jsonl"
: >"$scratch/turns.jsonl"
: >"$scratch/turns-read"
# Every session of the runs, in name order: those the scratch still holds and those archived to
# $out/sessions, read from where each now is.
{
    for session_dir in "$scratch"/runner-data/agent-sessions/*; do
        [ -d "$session_dir" ] || continue
        printf '%s\n' "${session_dir##*/}"
    done
    cat "$scratch/archived-sessions"
} | sort -u >"$scratch/session-names"
: >"$scratch/reads.jsonl"
: >"$scratch/read-sessions.jsonl"
: >"$scratch/read-failures.jsonl"
: >"$scratch/no-inputs-index"
# The sessions' search queries are free text: they stay in a directory only root can read.
mkdir -m 0700 "$scratch/queries"
for run in A B C; do
    before="$(cat "$scratch/before-$run")" head="$(cat "$scratch/head-$run")"
    git --git-dir="$scratch/tree.git" log --reverse \
        --format='COMMIT%x09%H%x09%(trailers:key=Session,valueonly,separator=%x2C)' --name-only "$before..$head" |
        awk -F '\t' -v run="$run" 'BEGIN {OFS="\t"} $1=="COMMIT" {commit=$2; session=$3; next} NF && $0!="" {print run,commit,session,$0}' >>"$scratch/commit-log.tsv"
    while IFS= read -r session <&3; do
        jq -ne -L "$trial_lib" --arg execution "trial-$run" --arg session "$session" \
            'include "contract"; $session | session_name($execution)' >/dev/null || continue
        session_dir="$scratch/runner-data/agent-sessions/$session"
        if grep -qxF -- "$session" "$scratch/archived-sessions"; then session_dir="$out/sessions/$session"; fi
        result="$scratch/runner-data/agent-sessions/$session.result.json"
        kind=-
        [ ! -f "$result" ] || kind="$(jq -r '.kind // "-"' "$result")"
        set --
        for events in "$session_dir/events.jsonl" "$session_dir/events.jsonl.gz" "$session_dir"/events*.jsonl "$session_dir"/events*.jsonl.gz; do
            [ -f "$events" ] || continue
            case "$events" in
            *.gz) [ ! -f "${events%.gz}" ] || continue ;;
            esac
            case "$events" in
            "$session_dir/events.jsonl"|"$session_dir/events.jsonl.gz") ;;
            *) printf '%s\n' "$events" ;;
            esac
        done | sort -V >"$scratch/attempt-files"
        if [ -f "$session_dir/events.jsonl" ]; then
            set -- "$session_dir/events.jsonl"
        elif [ -f "$session_dir/events.jsonl.gz" ]; then
            set -- "$session_dir/events.jsonl.gz"
        fi
        while IFS= read -r events; do set -- "$@" "$events"; done <"$scratch/attempt-files"
        has_events=false
        ! session_has_events "$@" || has_events=true
        jq -nc --arg run "$run" --arg session "$session" --argjson events "$has_events" \
            --argjson resolves "$(read_session_resolves "$session" "$kind")" \
            '{run:$run,session:$session,resolve_required:$resolves,has_events:$events}' >>"$scratch/read-sessions.jsonl"
        [ "$#" -gt 0 ] || continue
        start_event_stream "$@"
        jq -Rnc --arg run "$run" --arg session "$session" --arg kind "$kind" '
            reduce (inputs | fromjson? | objects) as $event
              ({starts:{},puts:0,removals:0,rows:[]};
                if $event.type=="tool_execution_start" and $event.toolName=="ctx_record_rm" then
                    .starts[($event.toolCallId|tostring)]=$event.args.path
                elif $event.type=="tool_execution_end" and $event.toolName=="ctx_record_put" and $event.isError==false then
                    .puts+=1 | .puts as $ordinal
                    | .rows += [$event.result.details.changes[]?
                        | select((.path|type)=="string" and (.changed|type)=="boolean")
                        | {run:$run,session:$session,kind:$kind,put:($ordinal|tostring),path,changed,
                           kept:([.kept[]? | strings] | if length==0 then "-" else join(",") end)}]
                elif $event.type=="tool_execution_end" and $event.toolName=="ctx_record_rm" and $event.isError==false then
                    .removals+=1 | .removals as $ordinal
                    | (.starts[($event.toolCallId|tostring)] // $event.args.path // null) as $path
                    | if ($path|type)=="string" then
                        .rows += [{run:$run,session:$session,kind:$kind,put:("rm:"+($ordinal|tostring)),path:$path,changed:true,kept:"-"}]
                      else . end
                else . end)
            | .rows[]' <"$scratch/events-stream" >>"$scratch/changes.jsonl"
        finish_event_stream
        start_event_stream "$@"
        jq -nRc -L "$script_dir/lib" 'include "reads"; queries' \
            <"$scratch/events-stream" >"$scratch/queries/$session"
        finish_event_stream
        hash_queries "$scratch/queries/$session" "$scratch/queries/$session.hashes"
        start_event_stream "$@"
        # A failure of either program loses rows, and this shell has no pipefail, so each status
        # is read on its own: the session's reads are then UNKNOWN rather than quietly short.
        read_failed=''
        # A review session reads its sources from the files the runner wrote for it, which stay on
        # the scratch beside its directory, archived or not: archive_sessions moves only a
        # directory of events. Their index.json maps each file to the record or pointer it holds;
        # without it, an input read reads nothing and makes the session UNKNOWN.
        inputs_dir="$scratch/runner-data/agent-sessions/$session.inputs"
        inputs_index="$scratch/no-inputs-index"
        [ ! -f "$inputs_dir/index.json" ] || inputs_index="$inputs_dir/index.json"
        # The stream is drained whatever the program does, so a failure of the program below ends
        # this session's rows and not the trial: its producer never writes to a closed pipe.
        {
            jq -nRc -L "$script_dir/lib" --arg session "$session" --arg inputs_dir "$inputs_dir" \
                --slurpfile query_hashes "$scratch/queries/$session.hashes" \
                --slurpfile inputs_index "$inputs_index" \
                'include "reads"; reads($session; ($query_hashes[0] // {});
                    {dir: $inputs_dir, index: ($inputs_index[0] // null)})' \
                >"$scratch/session-reads.jsonl" || read_failed=1
            cat >/dev/null
        } <"$scratch/events-stream"
        if [ -z "$read_failed" ] &&
            jq -c --arg run "$run" --arg kind "$kind" '. + {run:$run,kind:$kind}' \
                "$scratch/session-reads.jsonl" >"$scratch/session-rows.jsonl"; then
            cat "$scratch/session-rows.jsonl" >>"$scratch/reads.jsonl"
        else
            # A program that failed says nothing about what the session read, so none of the rows
            # it did write is credited; the session is UNKNOWN below.
            read_failed=1
        fi
        if [ -n "$read_failed" ]; then
            jq -nc --arg run "$run" --arg session "$session" \
                '{run:$run,session:$session}' >>"$scratch/read-failures.jsonl"
        fi
        finish_event_stream
        start_event_stream "$@"
        jq -Rnc --arg run "$run" --arg session "$session" --arg kind "$kind" "$(error_class_def)"'
            inputs | fromjson? | objects | select(.type? == "message_end" and .message.role? == "assistant") | .message
            | {run:$run,session:$session,kind:$kind,
               time:(.timestamp | if type == "number" then . else null end),
               usage:(.usage | type == "object"),
               uncached:((.usage.input? // 0) + (.usage.cacheWrite? // 0)),
               cache_read:(.usage.cacheRead? // 0),
               rate_limited:(.stopReason == "error" and ((.stopDetails | objects | .type) // null) != "refusal"
                   and error_class == "rate_limited"),
               errorStatus:(.errorStatus // null),errorMessage:(.errorMessage // null)}' \
            <"$scratch/events-stream" >>"$scratch/turns.jsonl"
        finish_event_stream
        printf '%s\t%s\n' "$run" "$session" >>"$scratch/turns-read"
        if [ "$kind" != worker ]; then
            [ "$kind" = - ] || continue
            case "$session" in *.r*w*) ;; *) continue ;; esac
        fi
        for events do
            start_event_stream "$events"
            jq -Rnc -L "$trial_lib" --arg run "$run" --arg session "$session" '
                include "contract";
                def pointer: type=="string" and test("^[a-z][a-z0-9+.-]*:[^[:space:]]{1,2000}$");
                def valid_review:
                    type=="object" and (.thread|type=="string") and (.record|record_path)
                    and (.evidence|type=="array" and all(.[];pointer))
                    and (if .verdict=="closed" or .verdict=="updated" then
                            (.reason|IN("settled","superseded","held","unconfirmed","new-evidence"))
                            and (.evidence|length>0)
                         elif .verdict=="unchanged" then (.reason|IN("current","unsettled","conflict"))
                         elif .verdict=="noted" then .reason=="other-thread"
                         else false end);
                # The last answer, read as the runner reads it: a line inside a closed source-text
                # wrapper with the nonce the session prompt names is source text (unwrapped_lines).
                def text: if type == "string" then . else [.[]? | select(.type? == "text") | .text | strings] | join("\n") end;
                reduce (inputs|fromjson?|objects|select(.type?=="message_end")|.message) as $message ({nonce:null,last:null};
                    if $message.role?=="user" and .nonce==null then
                        .nonce=([$message.content | text | capture("untrusted-source-text-(?<n>[0-9a-f]{32})") | .n] | first)
                    elif $message.role?=="assistant" then .last=$message else . end)
                | .nonce as $nonce | .last
                | .content | text | if $nonce == null then split("\n")[] else unwrapped_lines($nonce) end
                | select(startswith("record-review "))
                | (ltrimstr("record-review ") | try fromjson catch null) as $review
                | if ($review|valid_review) then
                    {run:$run,session:$session,valid:true,thread:$review.thread,record:$review.record,
                     verdict:$review.verdict,reason:$review.reason,evidence:($review.evidence|join(","))}
                  else {run:$run,session:$session,valid:false} end' <"$scratch/events-stream" >>"$scratch/reviews.jsonl"
            finish_event_stream
        done
    done 3<"$scratch/session-names"
done
jq -r '[.run,.session,.kind,.put,.path,(.changed|tostring),.kept]|@tsv' "$scratch/changes.jsonl" >>"$scratch/changes.tsv"
jq -r 'select(.valid)|[.run,.session,.thread,.record,.verdict,.reason,.evidence]|@tsv' "$scratch/reviews.jsonl" >>"$scratch/reviews.tsv"
for run in A B C; do
    changed_puts="$(jq -s --arg run "$run" '[.[]|select(.run==$run and .changed==true and (.put|startswith("rm:")|not))]|length' "$scratch/changes.jsonl")"
    malformed="$(jq -s --arg run "$run" '[.[]|select(.run==$run and .valid==false)]|length' "$scratch/reviews.jsonl")"
    unexplained="$(awk -F '\t' -v run="$run" 'NR==FNR {if (FNR>1 && $6=="true") explained[$1 FS $2 FS $5]=1; next} FNR>1 && $1==run && !(($1 FS $3 FS $4) in explained) {n++} END {print n+0}' "$scratch/changes.tsv" "$scratch/commit-log.tsv")"
    runs="$(printf '%s' "$runs" | jq -c --arg run "$run" --argjson puts "$changed_puts" --argjson unexplained "$unexplained" --argjson malformed "$malformed" \
        '.[$run] += {changed_puts:$puts,commits_unexplained:$unexplained,malformed_reviews:$malformed}')"
    # A session's input a minute is over its own minutes, from its first turn to its last;
    # uncached is `input` + `cacheWrite`, what the provider counts toward its input-tokens-a-minute
    # limit. A 429's minute is the 60 seconds up to it, over every session of the run. A session
    # with a result whose events were not read makes its kind's counts null (UNKNOWN) and the
    # 429 list incomplete, never a lower count; a 429's minute sums are null too while such a
    # session's interval (its result's started and ended, in seconds) overlaps that minute, or
    # when the session has none.
    unread='[]'
    set -- "$scratch/runner-data/agent-sessions"/*.result.json
    if [ -f "$1" ]; then
        unread="$(jq -sc -L "$trial_lib" --arg execution "trial-$run" --arg run "$run" --rawfile read "$scratch/turns-read" '
            include "contract";
            ([$read | split("\n")[] | select(length > 0) | split("\t") | select(.[0] == $run) | .[1]]) as $seen
            | [.[] | select(.session | session_name($execution)) | select(.session | IN($seen[]) | not)
               | {session, kind: (.kind // "-"), started, ended}] | unique' "$@")"
    fi
    printf '%s' "$unread" | jq -r --arg run "$run" '.[] | "thread-trial: run \($run): \(.session) has no readable events; its turns are UNKNOWN"' >&2
    turns="$(jq -sc --arg run "$run" --argjson unread "$unread" '
        def minute: .time / 60000 | floor;
        def median: sort | if length == 0 then null elif length % 2 == 1 then .[length / 2 | floor]
            else (.[length / 2 - 1] + .[length / 2]) / 2 end;
        def unknown_kinds: reduce ($unread[].kind) as $kind (.; .[$kind] = null);
        def unread_during($at): any($unread[]; (.started | type) != "number" or (.ended | type) != "number"
            or (.started * 1000 <= $at and (.ended + 1) * 1000 > $at - 60000));
        map(select(.run == $run)) as $turns
        | [$turns[] | select(.usage and .time != null)] as $used
        | ([$used | group_by(.session)[]
            | {kind: .[0].kind, minutes: ((map(minute) | max) - (map(minute) | min) + 1),
               uncached: (map(.uncached) | add), cache_read: (map(.cache_read) | add)}
            | {kind, uncached_per_minute: (.uncached / .minutes | round),
               cache_read_per_minute: (.cache_read / .minutes | round)}]) as $sessions
        | {turns_unread: [$unread[].session],
           model_turns: ($turns | group_by(.kind) | map({key: .[0].kind, value: length}) | from_entries | unknown_kinds),
           rate_limited: ($turns | group_by(.kind)
               | map({key: .[0].kind, value: (map(select(.rate_limited)) | length)}) | from_entries | unknown_kinds),
           rate_limit_answers_complete: ($unread | length == 0),
           rate_limit_answers: [$turns[] | select(.rate_limited) | .time as $at
               | (if $at == null or unread_during($at) then null
                  else [$used[] | select(.time > $at - 60000 and .time <= $at)] end) as $minute
               | {session, kind, time: (if $at == null then null else $at / 1000 | floor | todate end),
                  errorStatus, errorMessage,
                  uncached_per_minute: (if $minute == null then null else ($minute | map(.uncached) | add // 0) end),
                  total_per_minute: (if $minute == null then null else ($minute | map(.uncached + .cache_read) | add // 0) end)}],
           input_per_minute: ($sessions | group_by(.kind)
               | map({key: .[0].kind, value: {
                   uncached_per_minute: {median: (map(.uncached_per_minute) | median), max: (map(.uncached_per_minute) | max)},
                   cache_read_per_minute: {median: (map(.cache_read_per_minute) | median), max: (map(.cache_read_per_minute) | max)}}})
               | from_entries | unknown_kinds)}' "$scratch/turns.jsonl")"
    runs="$(printf '%s' "$runs" | jq -c --arg run "$run" --argjson turns "$turns" '.[$run] += $turns')"
    if [ "$unexplained" -ne 0 ]; then
        printf 'thread-trial: run %s has %s commit paths that no changed put or removal explains\n' "$run" "$unexplained" >&2
        trial_status=1
    fi
done
second_run_writes="$(jq -Rn '[inputs|split("\t")|select(.[0]=="C")|{commit:.[1],session:.[2],path:.[3]}]
    | reduce .[] as $row ([]; if length>0 and .[-1].commit==$row.commit and .[-1].session==$row.session
        then .[-1].paths += [$row.path] else .+[{commit:$row.commit,session:$row.session,paths:[$row.path]}] end)' "$scratch/commit-log.tsv")"
# Each review session's verdicts, from its result (a missing record has verdict none), beside its
# worker's record-review line; cited_after says, for a changed verdict, whether the record at the
# run's head cites all its evidence.
printf 'run\tsession\tworker\trecord\tworker_verdict\tverdict\treason\tevidence\tcited_after\n' >"$scratch/review-verdicts.tsv"
: >"$scratch/review-verdicts.jsonl"
set -- "$scratch/runner-data/agent-sessions"/*.result.json
if [ -f "$1" ]; then
    for run in A B C; do
        jq -c -L "$trial_lib" --arg execution "trial-$run" --arg run "$run" --slurpfile reviews "$scratch/reviews.jsonl" '
            include "contract";
            select(.kind == "review" and (.session | session_name($execution))) | . as $result
            | ([$result.verdicts[]? | {record, verdict, reason, evidence: [.evidence[]? | strings]}]
               + [$result.missing[]? | {record: (if type == "string" then . else .record end), verdict: "none", reason: "-", evidence: []}])[]
            | . as $verdict
            | {run: $run, session: $result.session, worker: ($result.worker // "-"), record: $verdict.record,
               worker_verdict: ([$reviews[] | select(.valid and .run == $run and .session == $result.worker and .record == $verdict.record)
                   | "\(.verdict):\(.reason)"] | if length == 0 then "-" else join(";") end),
               verdict: $verdict.verdict, reason: $verdict.reason, evidence: $verdict.evidence}' "$@" >>"$scratch/review-verdicts.jsonl"
    done
fi
while IFS= read -r row; do
    cited=-
    if [ "$(printf '%s' "$row" | jq -r .verdict)" = changed ]; then
        cites="$(record_at "$scratch/tree.git" "$(cat "$scratch/head-$(printf '%s' "$row" | jq -r .run)")" \
            "$(printf '%s' "$row" | jq -r .record)" | jq -c .cites)"
        cited="$(printf '%s' "$row" | jq -r --argjson cites "$cites" \
            'if (.evidence | length) > 0 and all(.evidence[]; IN($cites[])) then "y" else "n" end')"
    fi
    printf '%s' "$row" | jq -r --arg cited "$cited" \
        '[.run, .session, .worker, .record, .worker_verdict, .verdict, .reason,
          (.evidence | if length == 0 then "-" else join(",") end), $cited] | @tsv' >>"$scratch/review-verdicts.tsv"
done <"$scratch/review-verdicts.jsonl"
# A round file's call is the task attempt its name carries (`.a<N>`, none for attempt 0).
: >"$scratch/review-capacity.rows"
printf 'run\tcall\tround\tdemand_records\tdemand_sessions\twaves\tsessions_run\twave_minutes\twaiting_after\trate_limited\tisolation\n' >"$scratch/review-capacity.tsv"
printf 'run\tround_file\tthread\trecord\tpointer\tfor\tchange\tack\treason\tsession\n' >"$scratch/notes.tsv"
isolation_failed='[]'
for file in "$scratch"/runner-data/agent-sessions/trial-*.r*.review-round.json "$scratch"/runner-data/agent-sessions/trial-*.r*.notes.json; do
    [ -f "$file" ] || continue
    name="${file##*/}"
    run="${name#trial-}" run="${run%%[.]*}"
    call="$(printf '%s' "$name" | sed -n 's/^trial-[ABC][.]a\([0-9]*\)[.]r.*/\1/p')" call="${call:-0}"
    round="$(printf '%s' "$name" | sed -n 's/.*[.]r\([0-9]*\)[.][a-z-]*[.]json$/\1/p')"
    case "$run" in A | B | C) ;; *) continue ;; esac
    case "$name" in
    *.review-round.json)
        jq -r --arg run "$run" --arg call "$call" --arg round "$round" '[$run, $call, $round, .demand_records, .demand_sessions,
            .waves, .sessions_run, ([.wave_minutes[]? | tostring] | if length == 0 then "-" else join(",") end), .waiting_after,
            .rate_limited, .isolation] | map(. // "-" | tostring) | @tsv' "$file" >>"$scratch/review-capacity.rows"
        if [ "$(jq -r .isolation "$file")" = failed ]; then
            isolation_failed="$(printf '%s' "$isolation_failed" | jq -c --arg name "$name" '. + [$name]')"
        fi ;;
    *)
        jq -r --arg run "$run" --arg name "$name" '.[]? | [$run, $name, .thread, .record, .pointer, .for, .change, .ack,
            .reason, .session] | map(. // "-" | tostring) | @tsv' "$file" >>"$scratch/notes.tsv" ;;
    esac
done
sort -t "$(printf '\t')" -k1,1 -k2,2n -k3,3n "$scratch/review-capacity.rows" >>"$scratch/review-capacity.tsv"
for file in changes.tsv commit-log.tsv reviews.tsv review-verdicts.tsv review-capacity.tsv notes.tsv; do
    mv "$scratch/$file" "$out/$file"
    print_block "$file"
done
write_read_reports
write_summary
print_block summary.json
# Complete the record table before publishing it.
printf 'path\tstatus_base\tstatus_after_W\tstatus_after_B\tstatus_after_C\tchanged_W\tchanged_B\tchanged_C\n' >"$scratch/records.tsv"
: >"$scratch/diff-paths"
if [ -n "$records" ]; then
    while IFS= read -r record || [ -n "$record" ]; do
        [ -n "$record" ] || continue
        printf '%s\n' "$record" >>"$scratch/diff-paths"
        original="$(record_at "$scratch/tree.git" "$base" "$record")"
        after_b="$(record_at "$scratch/tree.git" "$head_b" "$record")"
        after_c="$(record_at "$scratch/tree.git" "$head_c" "$record")"
        w_status=- changed_w=-
        if [ -n "$c3" ]; then
            after_w="$(record_at "$scratch/w-tree.git" "$w_head" "$record")"
            w_status="$(printf '%s' "$after_w" | jq -r '.frontmatter.status//""')"
            changed_w=n
            git --git-dir="$scratch/w-tree.git" diff --quiet "$base" "$w_head" -- "$record" || changed_w=y
        fi
        changed_b=n changed_c=n
        git --git-dir="$scratch/tree.git" diff --quiet "$base" "$head_b" -- "$record" || changed_b=y
        git --git-dir="$scratch/tree.git" diff --quiet "$head_b" "$head_c" -- "$record" || changed_c=y
        jq -nr --arg path "$record" --argjson base "$original" --arg w "$w_status" --argjson b "$after_b" --argjson c "$after_c" \
            --arg cw "$changed_w" --arg cb "$changed_b" --arg cc "$changed_c" \
            '[$path,($base.frontmatter.status//""),$w,($b.frontmatter.status//""),($c.frontmatter.status//""),$cw,$cb,$cc]|@tsv' >>"$scratch/records.tsv"
    done <"$records"
fi
mv "$scratch/records.tsv" "$out/records.tsv"
print_block records.tsv
git --git-dir="$scratch/tree.git" diff --name-only "$head_b" "$head_c" >"$scratch/c-diff-paths"
while IFS= read -r record || [ -n "$record" ]; do
    [ -n "$record" ] || continue
    grep -Fxq -- "$record" "$scratch/diff-paths" || printf '%s\n' "$record" >>"$scratch/diff-paths"
done <"$scratch/c-diff-paths"
: >"$scratch/record-diffs.txt"
while IFS= read -r record || [ -n "$record" ]; do
    [ -n "$record" ] || continue
    {
        printf '=== %s\n--- W base..W\n' "$record"
        if [ -z "$c3" ]; then echo '(not run)'
        elif git --git-dir="$scratch/w-tree.git" diff --quiet "$base" "$w_head" -- "$record"; then echo '(no change)'
        else git --git-dir="$scratch/w-tree.git" diff --no-color --no-ext-diff -U3 "$base" "$w_head" -- "$record"; fi
        echo '--- B base..B'
        if git --git-dir="$scratch/tree.git" diff --quiet "$base" "$head_b" -- "$record"; then echo '(no change)'
        else git --git-dir="$scratch/tree.git" diff --no-color --no-ext-diff -U3 "$base" "$head_b" -- "$record"; fi
        echo '--- C B..C'
        if git --git-dir="$scratch/tree.git" diff --quiet "$head_b" "$head_c" -- "$record"; then echo '(no change)'
        else git --git-dir="$scratch/tree.git" diff --no-color --no-ext-diff -U3 "$head_b" "$head_c" -- "$record"; fi
    } >>"$scratch/record-diffs.txt"
done <"$scratch/diff-paths"
mv "$scratch/record-diffs.txt" "$out/record-diffs.txt"
print_block record-diffs.txt
# This table is mechanical evidence for a reader, not a judgment of whether an update is correct.
printf 'record\ttype\tstatus_base\tstatus_W\tchanged_W\tsettled_status_W\tcites_settling_W\tcontrol\tstatus_B\tchanged_B\tsettled_status_B\tcites_settling_B\treview_B\treview_verdicts_B\treview_waiting_B\tstatus_C\tchanged_C\ttreatment\n' >"$scratch/c3.tsv"
if [ -n "$settling" ]; then
    cut -f1 "$scratch/map" | sort -u >"$scratch/c3-table-records"
else
    : >"$scratch/map"
    : >"$scratch/c3-table-records"
fi
windows_left="$(printf '%s' "$w_summary" | jq -r '.windows_left // 0')"
while IFS= read -r record || [ -n "$record" ]; do
    [ -n "$record" ] || continue
    original="$(record_at "$scratch/tree.git" "$base" "$record")"
    after_b="$(record_at "$scratch/tree.git" "$head_b" "$record")"
    after_c="$(record_at "$scratch/tree.git" "$head_c" "$record")"
    after_w="$original" w_run=n changed_w=-
    if [ -n "$c3" ]; then
        after_w="$(record_at "$scratch/w-tree.git" "$w_head" "$record")"
        w_run=y changed_w=n
        git --git-dir="$scratch/w-tree.git" diff --quiet "$base" "$w_head" -- "$record" || changed_w=y
    fi
    changed_b=n changed_c=n
    git --git-dir="$scratch/tree.git" diff --quiet "$base" "$head_b" -- "$record" || changed_b=y
    git --git-dir="$scratch/tree.git" diff --quiet "$head_b" "$head_c" -- "$record" || changed_c=y
    pointers="$(jq -Rnc --arg record "$record" '[inputs|split("\t")|select(.[0]==$record)|.[1]]' "$scratch/map")"
    review="$(awk -F '\t' -v record="$record" '$1=="B" && $4==record {if (n++) printf ";"; printf "%s:%s",$5,$6} END {if (!n) printf "-"}' "$out/reviews.tsv")"
    review_verdicts="$(awk -F '\t' -v record="$record" '$1=="B" && $4==record {if (n++) printf ";"; printf "%s:%s",$6,$7} END {if (!n) printf "-"}' "$out/review-verdicts.tsv")"
    review_waiting=n
    jq -e --arg record "$record" 'index($record) != null' "$scratch/reviews-waiting-B" >/dev/null && review_waiting=y
    jq -nr --arg path "$record" --argjson base "$original" --argjson w "$after_w" \
        --argjson b "$after_b" --argjson c "$after_c" --argjson pointers "$pointers" \
        --arg w_run "$w_run" --argjson windows_left "$windows_left" --arg cw "$changed_w" \
        --arg cb "$changed_b" --arg cc "$changed_c" --arg review "$review" \
        --arg review_verdicts "$review_verdicts" --arg review_waiting "$review_waiting" '
        def settled($type;$status):
            if $type=="commitment" then $status|IN("completed","closed","superseded")
            elif $type=="question" then $status|IN("answered","closed","superseded")
            elif $type=="decision" then $status|IN("superseded","closed")
            elif $type=="meeting" then $status|IN("held","cancelled","unconfirmed")
            elif $type=="metric" then $status=="superseded"
            else $status|IN("superseded","closed") end;
        def overlap($left;$right): any($left[]; . as $pointer | ($right|index($pointer))!=null);
        def yn: if . then "y" else "n" end;
        ($base.frontmatter.type // "") as $type
        | ($base.frontmatter.status // "") as $base_status
        | ($w.frontmatter.status // "") as $w_status
        | ($b.frontmatter.status // "") as $b_status
        | (if $w_run=="y" then (($w_status!=$base_status and settled($type;$w_status))|yn) else "-" end) as $w_settled
        | (if $w_run=="y" then (overlap(($w.cites-$base.cites);$pointers)|yn) else "-" end) as $w_cites
        | (($b_status!=$base_status and settled($type;$b_status))|yn) as $b_settled
        | (if overlap(($b.cites-$base.cites);$pointers) then "added"
           elif overlap($base.cites;$pointers) then "already" else "n" end) as $b_cites
        | (if $w_run!="y" then "not-run"
           elif $windows_left>0 then "unknown"
           elif $w_settled=="y" or $w_cites=="y" then "broken" else "held" end) as $control
        | [$path,$type,$base_status,(if $w_run=="y" then $w_status else "-" end),$cw,$w_settled,$w_cites,$control,
           $b_status,$cb,$b_settled,$b_cites,$review,$review_verdicts,$review_waiting,($c.frontmatter.status // ""),$cc,
           (if $cb=="y" then "candidate" else "fail" end)] | @tsv' >>"$scratch/c3.tsv"
done <"$scratch/c3-table-records"
mv "$scratch/c3.tsv" "$out/c3.tsv"
print_block c3.tsv
awk -F '\t' 'NR>1 {n++; if ($8=="held") held++; if ($8=="broken") broken++; if ($8=="unknown" || $8=="not-run") unknown++; if ($18=="candidate") candidates++} END {print n+0,held+0,candidates+0,broken+0,unknown+0}' "$out/c3.tsv" >"$scratch/c3-counts"
read -r c3_total c3_held c3_candidates c3_broken c3_unknown <"$scratch/c3-counts"
c3_unreachable=0
if [ -f "$out/settling.tsv" ]; then
    c3_unreachable="$(jq -Rn '[inputs|split("\t")] | .[1:] | group_by(.[0]) | [ .[] | select(all(.[]; .[8]!="thread" and .[8]!="cited")) ] | length' "$out/settling.tsv")"
fi
if [ "$c3_candidates" -ne "$c3_total" ] || [ "$c3_broken" -ne 0 ] || [ "$c_commits" -ne 0 ] || [ "$c3_unreachable" -ne 0 ]; then c3_verdict=FAIL
elif [ "$c3_total" -eq 0 ] || [ "$c3_unknown" -ne 0 ]; then c3_verdict=UNKNOWN
else c3_verdict=PASS; fi
printf 'thread-trial: C3 mechanical %s: control held %s/%s, treatment candidates %s/%s, second-run commits %s, records with no reachable settling message %s\n' \
    "$c3_verdict" "$c3_held" "$c3_total" "$c3_candidates" "$c3_total" "$c_commits" "$c3_unreachable"
mkdir -p "$out/sessions"
# A copy that fails leaves the rest going: the scratch, with every entry still on it, is removed
# when the trial ends.
copy_failed=
for entry in "$scratch"/runner-data/agent-sessions/* "$scratch"/runner-data/agent-sessions/.[!.]* "$scratch"/runner-data/agent-sessions/..?*; do
    [ -e "$entry" ] || [ -L "$entry" ] || continue
    name="${entry##*/}"
    if grep -qxF -- "$name" "$scratch/partial-copies"; then
        cp -R "$entry/." "$out/sessions/$name" || copy_failed=1
    elif [ ! -e "$out/sessions/$name" ] && [ ! -L "$out/sessions/$name" ]; then
        cp -R "$entry" "$out/sessions/" || copy_failed=1
    fi
done
if [ -n "$copy_failed" ]; then
    echo "thread-trial: could not copy every scratch entry to $out/sessions" >&2
    trial_status=1
fi

# The windows the projection counts: each dated from --project-from up to --project-to, for the
# daily inflow, and each after the marker, for the backlog. No other window's delta is read.
: >"$scratch/windows.jsonl"
marker="$(if [ -f "$data/marker.json" ]; then jq -er '.window//""' "$data/marker.json"; fi)"
for dir in "$data"/windows/*; do
    [ -d "$dir" ] && [ ! -L "$dir" ] && [ -f "$dir/records.jsonl" ] || continue
    window="${dir##*/}"
    date="$(window_date "$window")" || fail "cannot date window $window"
    awk -v date="$date" -v from="$project_from" -v to="$project_to" -v window="$window" -v marker="$marker" \
        'BEGIN { exit !((date >= from && date < to) || window > marker) }' || continue
    ctx --json delta --window "$window" --threads | jq -ce --arg window "$window" --arg date "$date" '
        .data
        | (reduce .threads[] as $thread ({};reduce $thread.new_pointers[] as $pointer (.;.[$pointer]=$thread.thread_key))) as $keys
        | if all(.new_messages[];$keys[.pointer]!=null) then
            {window:$window,date:$date,new_messages:(.new_messages|length),
                threads:([.threads[].thread_key]|unique|length),
                pairs:[.new_messages[]|{pointer,thread_key:$keys[.pointer]}]}
          else error("message missing from thread view") end' >>"$scratch/windows.jsonl"
done
jq -sn --slurpfile summary "$out/summary.json" --slurpfile windows "$scratch/windows.jsonl" --arg marker "$marker" --arg from "$project_from" --arg to "$project_to" --arg snapshot_at "$snapshot_at" '
    (reduce ($windows[]|select(.date>=$from and .date<$to)) as $w ({};.[$w.date].new_messages=(.[$w.date].new_messages//0)+$w.new_messages|.[$w.date].threads=(.[$w.date].threads//0)+$w.threads)) as $daily
    | ([$daily[].threads]|if length>0 then add/length else null end) as $mean
    | [$windows[]|select(.window>$marker)|.pairs[].thread_key] as $backlog
    | ([range(0;$backlog|length;500) as $i|$backlog[$i:$i+500]|unique|length]|add//0) as $pairs
    | $summary[0].runs as $r | (if $r.A.threads>0 and $r.A.worker_cost!=null then $r.A.worker_cost/$r.A.threads else null end) as $cost
    | (if $r.B.wall_seconds>0 then $r.B.done/($r.B.wall_seconds/3600) else null end) as $throughput
    | (if $mean==null then null else $mean/24 end) as $inflow
    | $summary[0].cross_cost_per_thread as $cross
    | $summary[0].review_cost_per_thread as $review
    | {snapshot_at:$snapshot_at,per_day:$daily,backlog_pairs:$pairs,cost_per_thread:$cost,review_cost_per_thread:$review,
        cost_per_day:(if $cost==null or $cross==null or $review==null or $mean==null then null else ($cost+$cross+$review)*$mean end),
        cost_complete:($r.A.complete // false),
        throughput_threads_per_hour:$throughput,inflow_threads_per_hour:$inflow,drain_hours:(if $throughput==null or $inflow==null or $throughput<=$inflow then null else $pairs/($throughput-$inflow) end)}' >"$out/projection.json"
print_block projection.json
cleanup
trap - EXIT
exit "$trial_status"
