#!/usr/bin/env bash
# The eval tests' stand-in for docker as scripts/eval calls it (tests/eval/rig.rs, DOCKER): the test replaces each @...@ placeholder before it runs this.
set -euo pipefail
state='@STATE@'
mkdir -p "$state/images" "$state/containers" "$state/created" "$state/volumes"
log() { printf '%s\n' "$*" >>"$state/log"; }
image_file() { printf '%s/images/%s' "$state" "$(printf '%s' "$1" | tr '/:' '__')"; }

create() {
    local name='' image='' entrypoint='' network='' item waited=0
    local -a args=("$@") names=() mounts=()
    while [ "$#" -gt 0 ]; do
        case "$1" in
        --rm | --init) shift ;;
        --name | --user | --network | --add-host | -e | --env-file | -v | --mount | --entrypoint | --cap-drop | --cap-add | --sysctl)
            [ "$#" -ge 2 ] || { echo "docker: $1 needs a value" >&2; return 125; }
            case "$1" in
            --name) name="$2" ;;
            --entrypoint) entrypoint="$2" ;;
            --network) network="$2" ;;
            -e) names+=("$2") ;;
            # --env-file holds a NAME=VALUE a line, as docker reads it: a line starting with `#`
            # and an empty one are none.
            --env-file)
                [ -f "$2" ] || { echo "docker: open $2: no such file or directory" >&2; return 125; }
                while IFS= read -r item || [ -n "$item" ]; do
                    [ -z "$item" ] || [[ $item == \#* ]] || names+=("$item")
                done <"$2"
                ;;
            # -v is host:container[:options], split at each `:`, as docker splits it.
            -v) IFS=: read -r host ctr _ <<<"$2" && mounts+=("$ctr"$'\t'"$host") ;;
            # --mount is comma-separated fields read as CSV, so a quoted source is read whole; a
            # volume's source is its name, kept under the stand-in's volumes/.
            --mount)
                item="$(python3 -c 'import csv, sys
fields = dict(f.split("=", 1) for f in next(csv.reader([sys.argv[1]])) if "=" in f)
source = fields["source"]
if fields.get("type") == "volume":
    source = sys.argv[2] + "/volumes/" + source
print(fields["target"] + "\t" + source)' "$2" "$state")" || { echo "docker: invalid --mount: $2" >&2; return 125; }
                if [[ $2 == type=volume,* ]] && [ ! -d "${item#*$'\t'}" ]; then
                    echo "Error response from daemon: no such volume: ${item#*$'\t'}" >&2
                    return 125
                fi
                mounts+=("$item")
                ;;
            esac
            shift 2
            ;;
        -*) echo "docker: unknown flag: $1" >&2; return 125 ;;
        *) image="$1"; shift; break ;;
        esac
    done
    if [ -z "$name" ] || { [ "$#" -eq 0 ] && [ -z "$entrypoint" ]; }; then
        echo "docker: create needs --name, an image and a command" >&2
        return 125
    fi
    [ -f "$(image_file "$image")" ] || { echo "Unable to find image '$image' locally" >&2; return 125; }
    if [[ $network == container:* ]] && [ ! -d "$state/containers/${network#container:}" ]; then
        echo "Error response from daemon: No such container: ${network#container:}" >&2
        return 125
    fi
    log "create-start $name"
    if [ -n "${STUB_DOCKER_HOLD:-}" ] && [[ $name == *"$STUB_DOCKER_HOLD" ]]; then
        : >"$state/held"
        while [ ! -e "$STUB_DOCKER_RELEASE" ] && [ "$waited" -lt 3000 ]; do sleep 0.1; waited=$((waited + 1)); done
        log "create-released $name"
        waited=0
        while [ "${STUB_DOCKER_LINGER:-0}" = 1 ] && ! grep -q "^rm $name " "$state/log" && [ "$waited" -lt 100 ]; do
            sleep 0.1
            waited=$((waited + 1))
        done
    fi
    local c="$state/containers/$name"
    mkdir "$c" || { echo "docker: the container name $name is in use" >&2; return 125; }
    printf '%s\0' "${args[@]}" >"$state/created/$name"
    printf '%s\n' "$image" >"$c/image"
    printf '%s\n' "$network" >"$c/network"
    { [ -z "$entrypoint" ] || printf '%s\0' "$entrypoint"; [ "$#" -eq 0 ] || printf '%s\0' "$@"; } >"$c/command"
    for item in "${names[@]}"; do
        if [[ $item == *=* ]]; then
            printf '%s\0' "$item"
        elif [ -n "${!item+set}" ]; then
            printf '%s=%s\0' "$item" "${!item}"
        fi
    done >"$c/env"
    for item in "${mounts[@]}"; do printf '%s\n' "$item"; done >"$c/mounts"
    # The hosts file and resolv.conf a container mounts at /etc/hosts and /etc/resolv.conf, kept
    # as they are now (the eval removes its own once it ends), as <name>-hosts and <name>-resolv,
    # with the mode of the directory that holds the hosts file, as <name>-files-mode; and the
    # listing of what it mounts at /case, as <name>-case: the stand-in's containers, run here, read
    # the host's files and see every path.
    for item in "${mounts[@]}"; do
        case "${item%%$'\t'*}" in
        /etc/hosts)
            cp -- "${item#*$'\t'}" "$state/$name-hosts"
            stat -c '%a' -- "$(dirname -- "${item#*$'\t'}")" >"$state/$name-files-mode"
            ;;
        /etc/resolv.conf) cp -- "${item#*$'\t'}" "$state/$name-resolv" ;;
        /case) (cd -- "${item#*$'\t'}" && find . -mindepth 1 -printf '%P\n' | sort) >"$state/$name-case" ;;
        esac
    done
    log "create-end $name"
    printf '%s\n' "$name"
}

# The processes of session $1 that have not ended (a zombie has), each read from its
# /proc/<pid>/stat as scripts/eval's session_pids reads them: ps -e reads more of each process, and
# on a machine running 27,000 processes took 9 s where this took 3 (and once over 2 minutes).
session_pids() {
    printf '%s\n' /proc/[0-9]*/stat | { LC_ALL=C xargs grep -H '' 2>/dev/null || :; } |
        LC_ALL=C awk -v sid="$1" '
            {i = index($0, ":"); last[substr($0, 1, i - 1)] = substr($0, i + 1)}
            END {
                for (file in last) {
                    rest = last[file]
                    if (!sub(/^.*\) /, "", rest)) continue
                    split(rest, f, " ")
                    split(file, p, "/")
                    if (f[1] != "Z" && f[4] == sid) print p[3]
                }
            }'
}

# KILLs every process of session $1, then waits, at most 10 s, for each to end.
kill_session() {
    local pids waited=0
    while pids="$(session_pids "$1")" && [ -n "$pids" ] && [ "$waited" -lt 100 ]; do
        # shellcheck disable=SC2086
        kill -KILL $pids 2>/dev/null || :
        sleep 0.1
        waited=$((waited + 1))
    done
}

# The PATH of a container of an image with no git: a directory of links to every command this
# PATH finds, the first of each name, and none named git or git-*, so the container finds no git
# by name, as an image without it finds none.
no_git_path() {
    local farm="$1/bin" dir
    local -a dirs
    mkdir -p "$farm"
    IFS=: read -r -a dirs <<<"$PATH"
    for dir in "${dirs[@]}"; do
        [ -d "$dir" ] || continue
        ln -s "$dir"/* "$farm"/ 2>/dev/null || :
    done
    rm -f "$farm"/git "$farm"/git-*
    printf '%s\n' "$farm"
}

# The host path of word $2 in container directory $1: a mount's target, or a path under one, at
# its host path, the longest target first; /out, or a path under it, that no mount holds, under the
# container's own root, as a directory of the container's own filesystem; any other word as it is.
host_word() {
    local c="$1" word="$2" ctr host found='' length=0
    while IFS=$'\t' read -r ctr host; do
        if { [ "$word" = "$ctr" ] || [[ $word == "$ctr"/* ]]; } && [ "${#ctr}" -gt "$length" ]; then
            found="$host${word#"$ctr"}" length="${#ctr}"
        fi
    done <"$c/mounts"
    if [ -n "$found" ]; then
        printf '%s' "$found"
    elif [ "$word" = /out ] || [[ $word == /out/* ]]; then
        mkdir -p "$c/root/out"
        printf '%s' "$c/root$word"
    else
        printf '%s' "$word"
    fi
}

# Runs container $2 (start -a $2) as a session of its own: its entrypoint and command, each word
# put at its host path (host_word); its environment, that of each -e beside PATH, HOME, a TMPDIR of
# its own, TOKIO_WORKER_THREADS, each STUB_ variable this call was given and STUB_CONTAINER, its
# name. A container in another's network namespace starts only while that one runs. A container of
# an image whose file says `no git` gets a PATH with no git. The container stays, stopped, until
# rm -f. It keeps, as <name>-saw-summary.txt, the summary.txt beside its first mount's source as it
# was when it started, so a test can tell what the eval had written by then. `start <name>`, with no
# -a, starts it in the background and returns once it runs, naming it, as docker does.
start() {
    if [ "$#" -eq 1 ]; then
        local waited=0
        start -a "$1" </dev/null >/dev/null 2>&1 &
        while [ ! -s "$state/containers/$1/pid" ] && [ "$waited" -lt 300 ]; do
            running_or_ended "$!" || return 1
            sleep 0.1
            waited=$((waited + 1))
        done
        [ -s "$state/containers/$1/pid" ] || return 1
        printf '%s\n' "$1"
        return 0
    fi
    [ "${1:-}" = -a ] && [ "$#" -eq 2 ] || { echo "docker: start takes -a and a container" >&2; return 125; }
    local name="$2" c="$state/containers/$2" pid status=0 i network path="$PATH" git
    local -a argv env stubs
    [ -d "$c" ] || { echo "Error response from daemon: No such container: $name" >&2; return 1; }
    log "start $name"
    # STUB_DOCKER_START_FAIL names the end of a container name whose start fails, as one the
    # daemon cannot start would.
    if [ -n "${STUB_DOCKER_START_FAIL:-}" ] && [[ $name == *"$STUB_DOCKER_START_FAIL" ]]; then
        log "start-refused $name"
        echo "Error response from daemon: cannot start $name" >&2
        return 1
    fi
    network="$(cat "$c/network")"
    if [[ $network == container:* ]] && [ ! -s "$state/containers/${network#container:}/pid" ]; then
        echo "Error response from daemon: cannot join network of a non running container: ${network#container:}" >&2
        return 1
    fi
    # The trusted route helper (scripts/eval, start_run) changes the network namespace's routes and
    # probes the metadata address there, which the stand-in's containers, run here, do not have: a
    # container whose command adds a blackhole route is logged, not run (it would change this
    # machine's routes), and fails where STUB_DOCKER_ROUTE_FAIL says so: `1`, as one whose route
    # the kernel refused would (the helper's exit 1); `probe`, as one whose probe found the address
    # answering (exit 4); or `killed`, as one killed before its probe ended (exit 137).
    mapfile -d '' -t argv <"$c/command"
    if [[ ${argv[*]} == *"ip route add blackhole"* ]]; then
        case "${STUB_DOCKER_ROUTE_FAIL:-0}" in
        1)
            log "route-refused $name"
            echo "RTNETLINK answers: Operation not permitted" >&2
            return 1
            ;;
        probe)
            log "probe-refused $name"
            echo "probe on-link: 169.254.169.254 answered ARP on eth0"
            return 4
            ;;
        killed)
            log "helper-killed $name"
            return 137
            ;;
        esac
        log "route $name"
        return 0
    fi
    mapfile -d '' -t env <"$c/env"
    for i in "${!argv[@]}"; do argv[i]="$(host_word "$c" "${argv[$i]}")"; done
    i="$(head -n 1 "$c/mounts" | cut -f2)"
    [ -z "$i" ] || cp -- "$(dirname -- "$i")/summary.txt" "$state/$name-saw-summary.txt" 2>/dev/null || :
    if grep -qx 'no git' "$(image_file "$(cat "$c/image")")"; then
        path="$(no_git_path "$c")"
    fi
    git="$(PATH="$path" && hash -r && command -v git || echo none)"
    log "start $name git $git"
    mapfile -t stubs < <(env | grep -o '^STUB_[A-Z0-9_]*=' | tr -d = || :)
    for i in "${stubs[@]}"; do env+=("$i=${!i}"); done
    mkdir -p "$c/tmp"
    : >"$c/starting" 2>/dev/null || return 1
    setsid env -i PATH="$path" HOME="$HOME" TMPDIR="$c/tmp" \
        TOKIO_WORKER_THREADS="${TOKIO_WORKER_THREADS:-4}" STUB_CONTAINER="$name" "${env[@]}" "${argv[@]}" &
    pid=$!
    printf '%s\n' "$pid" >"$c/pid" 2>/dev/null || kill_session "$pid"
    wait "$pid" || status=$?
    # The container ends with its process.
    kill_session "$pid"
    rm -f -- "$c/pid" "$c/starting"
    # STUB_CTX_SERVE_DIE: once a server container has ended, <file>.ended is made, which the
    # runner stand-in waits on.
    if [ -n "${STUB_CTX_SERVE_DIE:-}" ] && [[ $name == *-server ]]; then
        : >"$STUB_CTX_SERVE_DIE.ended"
    fi
    # STUB_DOCKER_RUNNER_LINK: once a runner container ends, results.jsonl in its /out is a link to
    # the path this names, as an image under test could leave it: it runs every tool run-case.sh
    # runs in the runner's container.
    if [ -n "${STUB_DOCKER_RUNNER_LINK:-}" ] && [[ $name == *-runner ]]; then
        ln -sfn -- "$STUB_DOCKER_RUNNER_LINK" "$(host_word "$c" /out/results.jsonl)"
    fi
    return "$status"
}

# Whether process $1 still runs.
running_or_ended() { kill -0 "$1" 2>/dev/null; }

# exec $1 <command>: the command, each word put at its host path, run here while container $1 runs.
# STUB_DOCKER_EXEC_FAIL names a command whose exec fails, as one the daemon cannot run would.
exec_in() {
    local name="${1:-}" c="$state/containers/${1:-}" i
    local -a argv=("${@:2}")
    [ -s "$c/pid" ] || { echo "Error response from daemon: container $name is not running" >&2; return 1; }
    if [ -n "${STUB_DOCKER_EXEC_FAIL:-}" ] && [ "${argv[0]:-}" = "$STUB_DOCKER_EXEC_FAIL" ]; then
        log "exec-refused $name ${argv[*]}"
        echo "Error response from daemon: cannot exec in $name" >&2
        return 1
    fi
    for i in "${!argv[@]}"; do argv[i]="$(host_word "$c" "${argv[$i]}")"; done
    "${argv[@]}"
}

# kill $1: ends the container's process, as docker kill does; its start -a then returns.
kill_container() {
    local c="$state/containers/${1:-}"
    [ -s "$c/pid" ] || { echo "Error response from daemon: container ${1:-} is not running" >&2; return 1; }
    log "kill $1"
    kill_session "$(cat "$c/pid")"
}

# cp <container>:<path> <dest>: the path, put at its host path, copied to dest, running or not, with
# its links, FIFOs and modes, set-id bits among them, as docker cp keeps them. STUB_DOCKER_CP_FAIL
# makes it fail, as a copy out of a container the daemon lost would. STUB_DOCKER_CP_PLANT puts in
# the copied /out, first, what a hostile server image could leave there: `link`, server.log as a
# link to /proc/self/environ; `fifo`, end/base as a FIFO; `setuid`, a file `extra` with mode 4755.
copy_out() {
    local name="${1%%:*}" c source
    c="$state/containers/$name"
    [ -d "$c" ] && [ "$#" -eq 2 ] || { echo "Error response from daemon: No such container: $name" >&2; return 1; }
    if [ "${STUB_DOCKER_CP_FAIL:-0}" = 1 ]; then
        log "cp $1 refused"
        echo "Error response from daemon: cannot copy out of $name" >&2
        return 1
    fi
    source="$(host_word "$c" "${1#*:}")"
    case "${STUB_DOCKER_CP_PLANT:-}" in
    link) rm -f "${source%/.}/server.log" && ln -s /proc/self/environ "${source%/.}/server.log" ;;
    fifo) rm -f "${source%/.}/end/base" && mkfifo "${source%/.}/end/base" ;;
    setuid) printf 'x\n' >"${source%/.}/extra" && chmod 4755 "${source%/.}/extra" ;;
    esac
    log "cp $1"
    cp -a -- "$source" "$2"
}

# cp <host path> <container>:<path>: the host path copied to the container's path, put at its host
# path, as docker cp copies one in.
copy_in() {
    local name="${2%%:*}" c
    c="$state/containers/$name"
    [ -d "$c" ] && [ "$#" -eq 2 ] || { echo "Error response from daemon: No such container: $name" >&2; return 1; }
    log "cp-in $2"
    cp -a -- "$1" "$(host_word "$c" "${2#*:}")"
}

remove() {
    local name="$1" c="$state/containers/$1" waited=0
    log "rm-start $name"
    [ -z "${STUB_DOCKER_RM_DELAY:-}" ] || sleep "$STUB_DOCKER_RM_DELAY"
    if [ "${STUB_DOCKER_RM_FAIL:-0}" = 1 ]; then
        log "rm $name refused"
        echo "Error response from daemon: cannot remove container $name" >&2
        return 1
    fi
    # docker rm -f of no such container exits 0.
    if [ ! -d "$c" ]; then
        log "rm $name missing"
        return 0
    fi
    while [ -f "$c/starting" ] && [ ! -s "$c/pid" ] && [ "$waited" -lt 50 ]; do sleep 0.1; waited=$((waited + 1)); done
    [ ! -s "$c/pid" ] || kill_session "$(cat "$c/pid")"
    # The container's files are set aside in one rename, not removed a file at a time: a runner's
    # PATH of links holds thousands, and at a load average near 2,000 removing them one by one took
    # longer than the eval's 300 s wait for docker rm -f. The test's scratch directory, which holds
    # the stand-in's state, goes with them once the test ends.
    mkdir -p "$state/trash"
    mv -- "$c" "$(mktemp -u "$state/trash/$name.XXXXXX")"
    log "rm $name removed"
}

# A volume is a directory under volumes/; one a container, running or not, mounts is in use.
volume() {
    local verb="${1:-}" name="${*: -1}" c
    case "$verb" in
    create)
        mkdir -p "$state/volumes/$name"
        log "volume-create $name"
        printf '%s\n' "$name"
        ;;
    rm)
        if [ ! -d "$state/volumes/$name" ]; then
            log "volume-rm $name missing"
            return 0
        fi
        for c in "$state"/containers/*/mounts; do
            [ -f "$c" ] || continue
            if cut -f2 "$c" | grep -Fxq "$state/volumes/$name"; then
                log "volume-rm $name in use"
                echo "Error response from daemon: remove $name: volume is in use" >&2
                return 1
            fi
        done
        rm -rf -- "${state:?}/volumes/$name"
        log "volume-rm $name removed"
        ;;
    *) echo "docker: the stand-in's volume has no ${verb:-command}" >&2; return 125 ;;
    esac
}

case "${1:-}" in
image)
    tag="${*: -1}"
    case "${2:-}" in
    inspect)
        log "image-inspect $tag"
        echo registry.example/ingest@sha256:0123abcd
        ;;
    *) exit 125 ;;
    esac
    ;;
volume) shift; volume "$@" ;;
create) shift; create "$@" ;;
start) shift; start "$@" ;;
exec) shift; exec_in "$@" ;;
cp)
    shift
    if [[ ${1:-} == *:* ]]; then copy_out "$@"; else copy_in "$@"; fi
    ;;
kill) shift; kill_container "$@" ;;
rm)
    [ "${2:-}" = -f ] && [ "$#" -eq 3 ] || exit 125
    remove "$3"
    ;;
*) echo "docker: the stand-in has no ${1:-command}" >&2; exit 125 ;;
esac
