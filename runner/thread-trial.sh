#!/bin/sh
set -eu
export LC_ALL=C

fail() { echo "thread-trial: $*" >&2; exit 1; }
remote='' data='' threads='' records='' c3='' out='' bucket='' principal=''
windows_root=/opt/ctx-memory-s1
project_from=2026-11-27 project_to=2026-12-04
while [ "$#" -gt 0 ]; do
    [ "$#" -ge 2 ] || fail "$1 needs a value"
    case "$1" in
    --tree-remote) remote="$2" ;; --data) data="$2" ;; --threads) threads="$2" ;;
    --records) records="$2" ;; --c3-records) c3="$2" ;; --out) out="$2" ;;
    --windows-root) windows_root="$2" ;; --lease-bucket) bucket="$2" ;; --principal) principal="$2" ;;
    --project-from) project_from="$2" ;; --project-to) project_to="$2" ;;
    *) fail "unknown argument $1" ;;
    esac
    shift 2
done
[ -n "$remote" ] && [ -n "$data" ] && [ -n "$threads" ] && [ -n "$out" ] ||
    fail 'required: --tree-remote <url> --data <dir> --threads <file> --out <dir>'
[ -z "$bucket" ] || [ -n "$principal" ] || fail '--lease-bucket needs --principal'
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
# Every window the trial reads is dated before a server or a run starts, so a malformed id
# costs no model run.
for dir in "$data"/windows/*; do
    [ -d "$dir" ] && [ ! -L "$dir" ] && [ -f "$dir/records.jsonl" ] || continue
    window_date "${dir##*/}" >/dev/null || fail "cannot date window ${dir##*/}"
done

mkdir -p "$out"
out="$(realpath "$out")"
script_dir="$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd)"
runner="$(command -v run-cycle.sh || printf '%s/run-cycle.sh' "$script_dir")"
scratch="$(mktemp -d)"
pid_main='' pid_w=''
stop_server() {
    [ -n "$1" ] || return 0
    kill "$1" 2>/dev/null || :
    wait "$1" 2>/dev/null || :
}
cleanup() { stop_server "$pid_main"; stop_server "$pid_w"; rm -rf "$scratch"; }
trap 'cleanup' EXIT
trap 'exit 1' HUP INT TERM
unset CTX_SERVER CTX_SERVER_AUDIENCE CTX_MEMORY CTX_MEMORY_REMOTE CTX_LEASE_BUCKET
[ -z "$bucket" ] || export CTX_LEASE_BUCKET="$bucket"

CTX_MEMORY_REMOTE="$remote" CTX_DATA_DIR="$data" CTX_STATE_DIR="$scratch/source-state" ctx --memory "$scratch/source" rules >/dev/null
git clone -q --bare "$scratch/source" "$scratch/tree.git"
base="$(git --git-dir="$scratch/tree.git" rev-parse refs/heads/main)"
git clone -q "$scratch/tree.git" "$scratch/inspect"

local_ctx() {
    env -u CTX_SERVER -u CTX_SERVER_AUDIENCE -u CTX_MEMORY -u CTX_MEMORY_REMOTE \
        CTX_DATA_DIR="$data" CTX_STATE_DIR="$scratch/inspect-state" \
        ctx --memory "$scratch/inspect" "$@"
}
record_at() (
    git -C "$scratch/inspect" fetch -q "$1" "$2"
    git -C "$scratch/inspect" checkout -q --detach FETCH_HEAD
    if git -C "$scratch/inspect" cat-file -e "FETCH_HEAD:$3" 2>/dev/null; then
        local_ctx record show "$3" --json | jq -ce '.data.frontmatter | objects'
    else
        printf '%s\n' '{}'
    fi
)
record_pointers() {
    jq -c '[.source?,.sources?,(.quotes? | .. | objects | .source?)]
        | [.. | strings | scan("[a-z][a-z0-9+.-]*:[^[:space:]<>`\"\\[\\]{}]+")]|unique'
}
start_server() {
    server_bin="$1" server_tree="$2" server_name="$3" server_port="$4" server_data="$5"
    set -- serve
    if [ -n "$bucket" ]; then
        set -- "$@" --listen "127.0.0.1:$server_port" --audience "http://127.0.0.1:$server_port" --allow-principal "$principal"
    else
        set -- "$@" --local-listen "127.0.0.1:$server_port" --local-caller 'thread trial <trial@example.org>'
    fi
    CTX_DATA_DIR="$server_data" CTX_MEMORY_REMOTE="$server_tree" CTX_MEMORY="$scratch/served-$server_name" \
        CTX_STATE_DIR="$scratch/state-$server_name" "$server_bin" "$@" >"$scratch/$server_name.log" 2>&1 &
    new_pid=$!
    ready_attempt=0
    while [ "$ready_attempt" -lt 30 ]; do
        if ! kill -0 "$new_pid" 2>/dev/null; then cat "$scratch/$server_name.log" >&2; wait "$new_pid" || :; fail "$server_name server exited"; fi
        if CTX_SERVER="http://127.0.0.1:$server_port" CTX_SERVER_AUDIENCE="${bucket:+http://127.0.0.1:$server_port}" ctx protocol >/dev/null 2>&1 && kill -0 "$new_pid" 2>/dev/null; then return 0; fi
        ready_attempt=$((ready_attempt+1))
        sleep 1
    done
    stop_server "$new_pid"
    cat "$scratch/$server_name.log" >&2
    fail "$server_name server did not answer protocol"
}
start_server ctx "$scratch/tree.git" A 8181 "$data"
pid_main="$new_pid"
export CTX_SERVER=http://127.0.0.1:8181
[ -z "$bucket" ] || export CTX_SERVER_AUDIENCE=http://127.0.0.1:8181
: >"$scratch/keys"
while IFS= read -r pointer || [ -n "$pointer" ]; do
    [ -n "$pointer" ] || continue
    ctx thread --json "$pointer" | jq -er '.data.threads[].thread_key' >>"$scratch/keys"
done <"$threads"
if [ -n "$records" ]; then
    while IFS= read -r record || [ -n "$record" ]; do
        [ -n "$record" ] || continue
        ctx thread --json --record "$record" | jq -er '.data.threads[].thread_key' >>"$scratch/keys"
    done <"$records"
fi
sort -u "$scratch/keys" >"$scratch/threads"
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
    while IFS= read -r record || [ -n "$record" ]; do
        [ -n "$record" ] || continue
        metadata="$(record_at "$scratch/tree.git" "$base" "$record")"
        cited="$(printf '%s' "$metadata" | record_pointers)"
        [ "$cited" != '[]' ] || fail "no cited source in $record for the windows control"
        : >"$scratch/cited-messages"
        printf '%s' "$cited" | jq -r '.[]' | while IFS= read -r pointer; do
            ctx resolve --json "$pointer" | resolved_messages
        done >"$scratch/cited-messages"
        latest="$(jq -ser 'map(.ts)|max//empty' "$scratch/cited-messages")" || fail "no source time for $record"
        ctx thread --json --record "$record" | jq -er '.data.threads[].thread_key' >"$scratch/cited-keys"
        while IFS= read -r key; do
            resolved="$(ctx resolve --json --thread "$key")"
            messages="$(printf '%s' "$resolved" | resolved_messages)"
            printf '%s\n' "$messages" | jq -r --arg latest "$latest" 'select(.ts>$latest)|.pointer'
        done <"$scratch/cited-keys" >>"$scratch/settling-pointers"
    done <"$c3"
    sort -u "$scratch/settling-pointers" >"$scratch/settling-unique"
    [ -s "$scratch/settling-unique" ] || fail 'no newer source messages for the windows control'
    mkdir -p "$scratch/w-data/windows"
    cp "$data/sources.json" "$scratch/w-data/sources.json"
    w_windows=0
    for dir in "$data"/windows/*; do
        [ -d "$dir" ] && [ ! -L "$dir" ] && [ -f "$dir/records.jsonl" ] || continue
        found=0
        grep -lF -f "$scratch/settling-unique" "$dir/records.jsonl" >/dev/null || found=$?
        case "$found" in 0) ;; 1) continue ;; *) fail "could not inspect $dir" ;; esac
        matched=0
        jq -ne --rawfile pointers "$scratch/settling-unique" 'any(inputs;.pointer|IN($pointers|split("\n")[]))' "$dir/records.jsonl" || matched=$?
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
    start_server "$windows_root/bin/ctx" "$scratch/w-tree.git" W 8182 "$scratch/w-data"
    pid_w="$new_pid"
    cycles=0 w_exit=0
    while [ "$cycles" -lt 12 ]; do
        w_pending="$(CTX_SERVER=http://127.0.0.1:8182 CTX_SERVER_AUDIENCE="${bucket:+http://127.0.0.1:8182}" "$windows_root/bin/ctx" pending --json)"
        [ "$(printf '%s' "$w_pending" | jq -er '.data.windows|length')" -gt 0 ] || break
        cycles=$((cycles+1))
        HOME=/home/ctx-agent-s1 CTX_RUNNER_ROOT="$windows_root/runner" PATH="$windows_root/bin:$PATH" \
            CTX_INGEST_MODE=windows CTX_DATA_DIR="$scratch/w-data" CTX_SERVER=http://127.0.0.1:8182 \
            CTX_SERVER_AUDIENCE="${bucket:+http://127.0.0.1:8182}" CTX_EXECUTION=trial-W \
            "$windows_root/runner/run-cycle.sh" || w_exit=$?
    done
    w_pending="$(CTX_SERVER=http://127.0.0.1:8182 CTX_SERVER_AUDIENCE="${bucket:+http://127.0.0.1:8182}" "$windows_root/bin/ctx" pending --json)"
    [ "$(printf '%s' "$w_pending" | jq -er '.data.windows|length')" -eq 0 ] || w_exit=1
    w_head="$(git --git-dir="$scratch/w-tree.git" rev-parse main)"
    set -- "$scratch"/w-data/agent-sessions/*/events*.jsonl
    w_cost=null
    if [ -f "$1" ]; then
        w_cost="$(jq -Rn '[inputs|fromjson?|select(.type=="message_end" and .message.role=="assistant")] as $turns
            | if ($turns|length)>0 and all($turns[];(.message.usage.cost.total|type)=="number")
              then [$turns[].message.usage.cost.total]|add else null end' "$@")"
    fi
    w_summary="$(jq -nc --argjson exit "$w_exit" --argjson cycles "$cycles" --argjson windows "$w_windows" --argjson cost "$w_cost" '{exit:$exit,cycles:$cycles,windows:$windows,cost:$cost}')"
    printf 'thread-trial: W %s\n' "$w_summary"
    stop_server "$pid_w"; pid_w=
fi

mkdir -p "$scratch/runner-data/windows" "$scratch/runner-data/agent-sessions"
printf 'run\tcommits\n' >"$out/commits.tsv"
runs='{}'
trial_status="$(printf '%s' "$w_summary" | jq 'if (.exit//0)==0 then 0 else 1 end')"
for run in A B C; do
    if [ "$run" = B ]; then
        stop_server "$pid_main"; pid_main=
        git --git-dir="$scratch/tree.git" update-ref refs/heads/main "$base"
        start_server ctx "$scratch/tree.git" B 8181 "$data"
        pid_main="$new_pid"
    fi
    before="$(git --git-dir="$scratch/tree.git" rev-parse main)"
    started="$(date +%s.%N)"
    run_exit=0
    per=8; [ "$run" != A ] || per=1
    CTX_INGEST_MODE=threads CTX_THREADS_PER_SESSION="$per" CTX_INGEST_WORKERS=4 \
        CTX_DATA_DIR="$scratch/runner-data" CTX_EXECUTION="trial-$run" \
        "$runner" replay "$scratch/threads" || run_exit=$?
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
        results="$(jq -sc -L "$script_dir/lib" --arg execution "trial-$run" 'include "contract";
            map(select(.session | session_name($execution)))' "$@")"
    fi
    if [ "$results" != '[]' ]; then
        stats="$(printf '%s' "$results" | jq -c --argjson started "$started" --argjson ended "$ended" --argjson exit "$run_exit" '
            {exit:$exit,threads:([.[].threads[]]|unique|length),done:([.[]|select(.kind!="cross")|.done[].thread]|unique|length),
            cost:(if any(.[];.cost==null) then null else [.[].cost]|add end),wall_seconds:($ended-$started)}')"
        missing="$(printf '%s' "$results" | jq -r --rawfile keys "$scratch/threads" '[.[].threads[]]|unique as $seen|$keys|split("\n")[]|select(length>0)|select(IN($seen[])|not)')"
    else
        stats="$(jq -nc --argjson started "$started" --argjson ended "$ended" --argjson exit "$run_exit" '{exit:$exit,threads:0,done:0,cost:null,wall_seconds:($ended-$started)}')"
        missing="$(cat "$scratch/threads")"
    fi
    if [ -n "$missing" ]; then printf 'thread-trial: run %s has no cost result for:\n%s\n' "$run" "$missing" >&2; trial_status=1; fi
    runs="$(printf '%s' "$runs" | jq -c --arg run "$run" --argjson stats "$stats" '.[$run]=$stats')"
    [ "$run_exit" -eq 0 ] || { echo "thread-trial: run $run exited $run_exit" >&2; trial_status=1; }
    if [ "$run" != C ]; then git --git-dir="$scratch/tree.git" bundle create "$out/tree-$run.bundle" --all; fi
done
head_b="$(cat "$scratch/head-B")" head_c="$(cat "$scratch/head-C")"
c_commits="$(git --git-dir="$scratch/tree.git" rev-list --count "$head_b..$head_c")"
jq -n --arg base "$base" --argjson runs "$runs" --argjson w "$w_summary" --argjson commits "$c_commits" \
    '{base:$base,runs:($runs+{W:$w}),second_run_commits:$commits}' >"$out/summary.json"
printf 'path\tstatus_base\tstatus_after_W\tstatus_after_B\tstatus_after_C\tchanged_B\tchanged_C\tcites_own_thread\n' >"$out/records.tsv"
if [ -n "$records" ]; then
    # Run B's cross-thread round files, one path a line: each <session>.round.json whose session
    # is one of execution trial-B's (contract.jq's session_name), in any task attempt of it.
    set -- "$scratch"/runner-data/agent-sessions/*.round.json
    b_rounds=
    if [ -f "$1" ]; then
        b_rounds="$(jq -rn -L "$script_dir/lib" --arg execution trial-B 'include "contract";
            $ARGS.positional[] | select(sub(".*/"; "") | rtrimstr(".round.json") | session_name($execution))' --args "$@")"
    fi
    while IFS= read -r record || [ -n "$record" ]; do
        [ -n "$record" ] || continue
        original="$(record_at "$scratch/tree.git" "$base" "$record")"
        local_ctx thread --json --record "$record" >"$scratch/own-keys.json"
        after_b="$(record_at "$scratch/tree.git" "$head_b" "$record")"
        after_c="$(record_at "$scratch/tree.git" "$head_c" "$record")"
        after_w="$original"
        [ -z "$c3" ] || after_w="$(record_at "$scratch/w-tree.git" "$w_head" "$record")"
        old_pointers="$(printf '%s' "$original" | record_pointers)"
        added="$(printf '%s' "$after_b" | record_pointers | jq -c --argjson old "$old_pointers" '.-$old')"
        own=n
        printf '%s' "$added" | jq -r '.[]' >"$scratch/added-pointers"
        while IFS= read -r pointer; do
            keys="$(ctx thread --json "$pointer")"
            if printf '%s' "$keys" | jq -e --slurpfile own "$scratch/own-keys.json" 'any(.data.threads[];.thread_key|IN($own[0].data.threads[].thread_key))' >/dev/null; then own=y; fi
            printf '%s\n' "$b_rounds" | while IFS= read -r round_file; do
                [ -n "$round_file" ] || continue
                if jq -e --arg record "$record" --arg pointer "$pointer" 'any(.notes[];.record==$record and .pointer==$pointer)' "$round_file" >/dev/null; then echo y; fi
            done | grep -q y && own=y
        done <"$scratch/added-pointers"
        changed_b=n changed_c=n
        git --git-dir="$scratch/tree.git" diff --quiet "$base" "$head_b" -- "$record" || changed_b=y
        git --git-dir="$scratch/tree.git" diff --quiet "$head_b" "$head_c" -- "$record" || changed_c=y
        jq -nr --arg path "$record" --argjson base "$original" --argjson w "$after_w" --argjson b "$after_b" --argjson c "$after_c" \
            --arg cb "$changed_b" --arg cc "$changed_c" --arg own "$own" '[$path,($base.status//""),($w.status//""),($b.status//""),($c.status//""),$cb,$cc,$own]|@tsv' >>"$out/records.tsv"
    done <"$records"
fi

: >"$scratch/windows.jsonl"
marker="$(if [ -f "$data/marker.json" ]; then jq -er '.window//""' "$data/marker.json"; fi)"
for dir in "$data"/windows/*; do
    [ -d "$dir" ] && [ ! -L "$dir" ] && [ -f "$dir/records.jsonl" ] || continue
    window="${dir##*/}"
    date="$(window_date "$window")" || fail "cannot date window $window"
    ctx --json delta --window "$window" --threads | jq -ce --arg window "$window" --arg date "$date" '
        .data
        | (reduce .threads[] as $thread ({};reduce $thread.new_pointers[] as $pointer (.;.[$pointer]=$thread.thread_key))) as $keys
        | if all(.new_messages[];$keys[.pointer]!=null) then
            {window:$window,date:$date,new_messages:(.new_messages|length),
                threads:([.threads[].thread_key]|unique|length),
                pairs:[.new_messages[]|{pointer,thread_key:$keys[.pointer]}]}
          else error("message missing from thread view") end' >>"$scratch/windows.jsonl"
done
jq -sn --slurpfile summary "$out/summary.json" --slurpfile windows "$scratch/windows.jsonl" --arg marker "$marker" --arg from "$project_from" --arg to "$project_to" '
    (reduce ($windows[]|select(.date>=$from and .date<$to)) as $w ({};.[$w.date].new_messages=(.[$w.date].new_messages//0)+$w.new_messages|.[$w.date].threads=(.[$w.date].threads//0)+$w.threads)) as $daily
    | ([$daily[].threads]|if length>0 then add/length else null end) as $mean
    | [$windows[]|select(.window>$marker)|.pairs[].thread_key] as $backlog
    | ([range(0;$backlog|length;500) as $i|$backlog[$i:$i+500]|unique|length]|add//0) as $pairs
    | $summary[0].runs as $r | (if $r.A.threads>0 and $r.A.cost!=null then $r.A.cost/$r.A.threads else null end) as $cost
    | (if $r.B.wall_seconds>0 then $r.B.done/($r.B.wall_seconds/3600) else null end) as $throughput
    | (if $mean==null then null else $mean/24 end) as $inflow
    | {per_day:$daily,backlog_pairs:$pairs,cost_per_thread:$cost,cost_per_day:(if $cost==null or $mean==null then null else $cost*$mean end),
        throughput_threads_per_hour:$throughput,inflow_threads_per_hour:$inflow,drain_hours:(if $throughput==null or $inflow==null or $throughput<=$inflow then null else $pairs/($throughput-$inflow) end)}' >"$out/projection.json"
cp -R "$scratch/runner-data/agent-sessions" "$out/sessions"
for file in summary.json projection.json records.tsv report-A.tsv report-B.tsv; do
    printf 'thread-trial: begin %s\n' "$file"
    cat "$out/$file"
    printf 'thread-trial: end %s\n' "$file"
done
cleanup
trap - EXIT
exit "$trial_status"
