#!/bin/sh
# The eval tests' wrapper of the real docker (tests/eval/rig.rs, DOCKER_INSPECTING): the test replaces each @...@ placeholder before it runs this.
# Every call goes to the real docker, @DOCKER@. After each create that succeeds it keeps
# `docker inspect` of the container under @STATE@/<name>.json and the name in @STATE@/created,
# and after each volume create the volume's name in @STATE@/volumes, so a test reads what docker
# made and removes all of it, whatever the eval did.
state='@STATE@'
'@DOCKER@' "$@" || exit
case "${1:-} ${2:-}" in
'volume create') printf '%s\n' "${3:-}" >>"$state/volumes" ;;
create*)
    name='' previous=''
    for arg in "$@"; do
        [ "$previous" != --name ] || name="$arg"
        previous="$arg"
    done
    '@DOCKER@' inspect "$name" >"$state/$name.json"
    printf '%s\n' "$name" >>"$state/created"
    ;;
esac
