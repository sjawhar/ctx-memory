#!/bin/sh
# The eval tests' wrapper of the real docker (tests/eval/rig.rs, DOCKER_INSPECTING): the test replaces each @...@ placeholder before it runs this.
# Every call goes to the real docker, @DOCKER@. After each create that succeeds it keeps
# `docker inspect` of the container under @STATE@/<name>.json and the name in @STATE@/created,
# and after each volume create the volume's name in @STATE@/volumes, so a test reads what docker
# made and removes all of it, whatever the eval did. With STUB_ROOT_WRITES naming an image, after
# each create it also writes, as root, root-written and root-dir/root-written into the directory
# the container mounts at /out, as a container that runs as root writes there.
state='@STATE@'
'@DOCKER@' "$@" || exit
case "${1:-} ${2:-}" in
'volume create') printf '%s\n' "${3:-}" >>"$state/volumes" ;;
create*)
    name='' out='' previous=''
    for arg in "$@"; do
        [ "$previous" != --name ] || name="$arg"
        case "$previous $arg" in --mount*target=/out) out="$arg" ;; esac
        previous="$arg"
    done
    '@DOCKER@' inspect "$name" >"$state/$name.json"
    printf '%s\n' "$name" >>"$state/created"
    if [ -n "${STUB_ROOT_WRITES:-}" ] && [ -n "$out" ]; then
        '@DOCKER@' run --rm --user 0 --network none --mount "$out" --entrypoint /bin/sh "$STUB_ROOT_WRITES" \
            -c 'mkdir -p /out/root-dir && echo root >/out/root-written && echo root >/out/root-dir/root-written' >/dev/null
    fi
    ;;
esac
