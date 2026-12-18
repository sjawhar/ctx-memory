#!/usr/bin/env bash
# The eval tests' wrapper of the real docker (tests/eval/rig.rs, DOCKER_INSPECTING): the test replaces each @...@ placeholder before it runs this.
# Every call goes to the real docker, @DOCKER@. After each create that succeeds it keeps
# `docker inspect` of the container under @STATE@/<name>.json and the name in @STATE@/created,
# and after each volume create the volume's name in @STATE@/volumes, so a test reads what docker
# made and removes all of it, whatever the eval did. With STUB_ROOT_WRITES naming an image, after
# each create it also writes, as root, root-written and root-dir/root-written into the directory
# the container mounts at /out, as a container that runs as root writes there.
#
# With STUB_PROBE set, the server's and the runner's creates keep every flag the eval gave them and
# run a probe in place of evals/run-case.sh (/bin/sh -c, the entrypoint the eval gives both): the
# server's tries to add a line to /etc/hosts and a nameserver to /etc/resolv.conf, says each in
# /out/server-probe.txt, marks itself ready and waits for the runner-done mark; the runner's says
# its resolv.conf, tries the metadata server's address, the model gateway (CTX_MODEL_BASE_URL), a
# lookup of a name its hosts file does not hold and the deletion of the blackhole route, and lists
# its IPv6 blackhole routes, each in /out/runner-probe.txt.
state='@STATE@'
server_probe='mkdir -p /out
{
    if echo 203.0.113.9 hijacked >>/etc/hosts 2>/dev/null; then echo hosts-write-made; else echo hosts-write-refused; fi
    if echo nameserver 127.0.0.1 >>/etc/resolv.conf 2>/dev/null; then echo resolv-write-made; else echo resolv-write-refused; fi
} >/out/server-probe.txt
: >/out/.server-ready
while [ ! -e /out/.runner-done ]; do sleep 1; done'
# shellcheck disable=SC2016 # the container's shell expands the probe
runner_probe='{
    echo "resolv $(tr "\n" " " </etc/resolv.conf)"
    if nc -z -w 3 169.254.169.254 80; then echo metadata-open; else echo metadata-blocked; fi
    if answer="$(wget -q -T 5 -O - "$CTX_MODEL_BASE_URL/")"; then echo "gateway-answered $answer"; else echo gateway-failed; fi
    if nslookup example.com >/dev/null 2>&1; then echo dns-resolved; else echo dns-failed; fi
    ip route del blackhole 169.254.0.0/16
    echo "route-del-exit $?"
    [ ! -d /proc/sys/net/ipv6 ] || echo ipv6-kernel
    ip -6 route show | sed -n "s/^blackhole \([^ ]*\) .*/ipv6-blackhole \1/p"
} >/out/runner-probe.txt 2>&1'
args=("$@")
if [ "${1:-}" = create ] && [ -n "${STUB_PROBE:-}" ]; then
    name='' previous=''
    for arg in "$@"; do
        [ "$previous" != --name ] || name="$arg"
        previous="$arg"
    done
    for i in "${!args[@]}"; do
        if [ "${args[$i]}" = /eval/run-case.sh ]; then
            case "$name" in
            *-server) args=("${args[@]:0:i}" -c "$server_probe") ;;
            *-runner) args=("${args[@]:0:i}" -c "$runner_probe") ;;
            esac
            break
        fi
    done
fi
'@DOCKER@' "${args[@]}" || exit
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
