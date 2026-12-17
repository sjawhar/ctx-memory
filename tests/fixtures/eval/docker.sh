#!/usr/bin/env bash
# The eval tests' stand-in for docker as scripts/eval calls it (tests/eval/rig.rs, DOCKER): the test replaces each @...@ placeholder before it runs this.
set -euo pipefail
state='@STATE@'
mkdir -p "$state/images" "$state/containers" "$state/created"
log() { printf '%s\n' "$*" >>"$state/log"; }
image_file() { printf '%s/images/%s' "$state" "$(printf '%s' "$1" | tr '/:' '__')"; }

create() {
    local name='' image='' item ctr host waited=0
    local -a args=("$@") names=() mounts=()
    while [ "$#" -gt 0 ]; do
        case "$1" in
        --rm | --init) shift ;;
        --name | --user | --network | --add-host | -e | -v | --mount)
            [ "$#" -ge 2 ] || { echo "docker: $1 needs a value" >&2; return 125; }
            case "$1" in
            --name) name="$2" ;;
            -e) names+=("$2") ;;
            # -v is host:container[:options], split at each `:`, as docker splits it.
            -v) IFS=: read -r host ctr _ <<<"$2" && mounts+=("$ctr"$'\t'"$host") ;;
            # --mount is comma-separated fields read as CSV, so a quoted source is read whole.
            --mount)
                item="$(python3 -c 'import csv, sys
fields = dict(f.split("=", 1) for f in next(csv.reader([sys.argv[1]])) if "=" in f)
print(fields["target"] + "\t" + fields["source"])' "$2")" || { echo "docker: invalid --mount: $2" >&2; return 125; }
                mounts+=("$item")
                ;;
            esac
            shift 2
            ;;
        -*) echo "docker: unknown flag: $1" >&2; return 125 ;;
        *) image="$1"; shift; break ;;
        esac
    done
    [ -n "$name" ] && [ "$#" -gt 0 ] || { echo "docker: create needs --name, an image and a command" >&2; return 125; }
    [ -f "$(image_file "$image")" ] || { echo "Unable to find image '$image' locally" >&2; return 125; }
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
    printf '%s\n' "${args[@]}" >"$state/created/$name"
    printf '%s\0' "$@" >"$c/command"
    for item in "${names[@]}"; do
        if [[ $item == *=* ]]; then
            printf '%s\0' "$item"
        elif [ -n "${!item+set}" ]; then
            printf '%s=%s\0' "$item" "${!item}"
        fi
    done >"$c/env"
    for item in "${mounts[@]}"; do printf '%s\n' "$item"; done >"$c/mounts"
    log "create-end $name"
    printf '%s\n' "$name"
}

# KILLs every process of session $1, then waits, at most 10 s, for each to end.
kill_session() {
    local pids waited=0
    while pids="$(ps -e -o pid= -o sid= -o stat= | awk -v s="$1" '$2 == s && $3 !~ /^Z/ {print $1}')" &&
        [ -n "$pids" ] && [ "$waited" -lt 100 ]; do
        # shellcheck disable=SC2086
        kill -KILL $pids 2>/dev/null || :
        sleep 0.1
        waited=$((waited + 1))
    done
}

start() {
    [ "${1:-}" = -a ] && [ "$#" -eq 2 ] || { echo "docker: start takes -a and a container" >&2; return 125; }
    local name="$2" c="$state/containers/$2" ctr host pid status=0 i
    local -a argv env
    [ -d "$c" ] || { echo "Error response from daemon: No such container: $name" >&2; return 1; }
    log "start $name"
    mapfile -d '' -t argv <"$c/command"
    mapfile -d '' -t env <"$c/env"
    [ "${argv[0]}" = ctx-eval-run-case ] || { echo "docker: the image has no ${argv[0]}" >&2; return 127; }
    argv[0]='@RUN_CASE@'
    while IFS=$'\t' read -r ctr host; do
        for i in "${!argv[@]}"; do [ "${argv[$i]}" != "$ctr" ] || argv[i]="$host"; done
    done <"$c/mounts"
    : >"$c/starting" 2>/dev/null || return 1
    setsid env -i PATH="$PATH" HOME="$HOME" TMPDIR="${TMPDIR:-/tmp}" \
        TOKIO_WORKER_THREADS="${TOKIO_WORKER_THREADS:-4}" "${env[@]}" "${argv[@]}" &
    pid=$!
    printf '%s\n' "$pid" >"$c/pid" 2>/dev/null || kill_session "$pid"
    wait "$pid" || status=$?
    # The container ends with its process, and --rm forgets it.
    kill_session "$pid"
    rm -rf -- "$c"
    return "$status"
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
    rm -rf -- "$c"
    log "rm $name removed"
}

case "${1:-}" in
build)
    shift
    log "build $*"
    tag=''
    while [ "$#" -gt 0 ]; do
        case "$1" in -t) tag="$2"; shift 2 ;; --build-arg) shift 2 ;; *) shift ;; esac
    done
    [ -n "$tag" ] || exit 125
    : >"$(image_file "$tag")"
    echo sha256:5eed
    ;;
image)
    tag="${*: -1}"
    case "${2:-}" in
    inspect)
        log "image-inspect $tag"
        echo registry.example/ingest@sha256:0123abcd
        ;;
    rm)
        if [ "${STUB_DOCKER_IMAGE_RM_FAIL:-0}" = 1 ]; then
            log "image-rm $tag refused"
            exit 1
        fi
        rm -f -- "$(image_file "$tag")"
        log "image-rm $tag removed"
        ;;
    *) exit 125 ;;
    esac
    ;;
create) shift; create "$@" ;;
start) shift; start "$@" ;;
run)
    shift
    name="$(create "$@")"
    start -a "$name"
    ;;
rm)
    [ "${2:-}" = -f ] && [ "$#" -eq 3 ] || exit 125
    remove "$3"
    ;;
*) echo "docker: the stand-in has no ${1:-command}" >&2; exit 125 ;;
esac
