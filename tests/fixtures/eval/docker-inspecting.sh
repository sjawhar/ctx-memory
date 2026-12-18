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
#
# With STUB_ROUTE set, a create of the run's network is changed before the real docker gets it:
# `refused` drops the route helper's NET_ADMIN, so the kernel refuses its first route; `unrouted`
# takes the blackhole of 169.254.0.0/16 out of the route helper's script, so its probe runs in a
# namespace that has none; `mute` creates the holder with net.ipv4.ping_group_range `1 0`, so no
# ICMP datagram socket can be made in its namespace and the probe's ping sends nothing. With
# STUB_HOLDER_NETWORK naming a docker network, the holder is created on it, not on docker's default
# bridge (its `--network name=bridge,…` names that network instead, or one is added), so what a
# test plants on that network's link meets this run's namespace alone. With STUB_HOLDER_IPV6=on,
# the holder's endpoint keeps IPv6 on its eth0: the endpoint sysctl that turns it off is taken out.
#
# Before each rm, each container it names is noted in @STATE@/removed, `<name> <started>`, from
# `docker inspect`: its name and the time docker last started it, 0001-01-01T00:00:00Z for one
# never started, so a test reads which containers ever ran.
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
name='' previous=''
if [ "${1:-}" = create ]; then
    for arg in "$@"; do
        [ "$previous" != --name ] || name="$arg"
        previous="$arg"
    done
fi
if [ -n "$name" ] && [ -n "${STUB_PROBE:-}" ]; then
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
case "${STUB_ROUTE:-} $name" in
'refused '*-route)
    for i in "${!args[@]}"; do
        if [ "${args[$i]}" = --cap-add ] && [ "${args[$((i + 1))]}" = NET_ADMIN ]; then
            args=("${args[@]:0:i}" "${args[@]:i+2}")
            break
        fi
    done
    ;;
'unrouted '*-route) args[-1]="${args[-1]/ip route add blackhole 169.254.0.0\/16/:}" ;;
'mute '*-net) args=(create --sysctl 'net.ipv4.ping_group_range=1 0' "${args[@]:1}") ;;
esac
if [ -n "${STUB_HOLDER_NETWORK:-}" ] && [[ $name == *-net ]]; then
    networked=''
    for i in "${!args[@]}"; do
        if [ "${args[$i]}" = --network ]; then
            args[i + 1]="${args[$((i + 1))]/#name=bridge/name=$STUB_HOLDER_NETWORK}"
            networked=1
        fi
    done
    [ -n "$networked" ] || args=(create --network "$STUB_HOLDER_NETWORK" "${args[@]:1}")
fi
if [ "${STUB_HOLDER_IPV6:-}" = on ] && [[ $name == *-net ]]; then
    for i in "${!args[@]}"; do
        args[i]="${args[$i]/,driver-opt=com.docker.network.endpoint.sysctls=net.ipv6.conf.IFNAME.disable_ipv6=1/}"
    done
fi
if [ "${1:-}" = rm ]; then
    for arg in "${@:2}"; do
        [[ $arg == -* ]] ||
            '@DOCKER@' inspect --format '{{.Name}} {{.State.StartedAt}}' "$arg" >>"$state/removed" 2>/dev/null || :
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
