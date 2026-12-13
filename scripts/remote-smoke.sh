#!/bin/sh
# Drives a running ctx server through the surface an agent uses: protocol, health and reads.
# With --write it proves an orphan is refused, then writes, rewrites and removes a linked pair.
#
# Usage:
#   CTX_SERVER='http://ctx-memory.<tailnet>.ts.net' scripts/remote-smoke.sh [--write] [query]
#
# CTX_SERVER is required: the script names no server of its own and stops before any request
# without one. On a dev box the tailnet says who is calling and no token is needed. Inside
# Google Cloud, set CTX_SERVER to the Cloud Run URL and CTX_SERVER_AUDIENCE to the same value,
# and from a Kubernetes pod without a Google service account of its own also set
# CTX_IMPERSONATE_SA.
set -eu

write=0
if [ "${1-}" = "--write" ]; then
    write=1
    shift
fi
query=${1-renewal}

: "${CTX_SERVER:?set CTX_SERVER to the server URL, for example http://ctx-memory.<tailnet>.ts.net}"
ctx=${CTX_BIN:-ctx}

echo "server: $CTX_SERVER"

echo "--- ctx protocol"
"$ctx" protocol

# On a run.app URL Cloud Run's front end answers /healthz itself, as it does every path it
# reserves (some that end in z), so the server never sees it there.
case "$CTX_SERVER" in
*.run.app | *.run.app/* | *.run.app:*)
    echo "--- healthz: skipped, Cloud Run answers it on a run.app URL"
    ;;
*)
    echo "--- healthz"
    curl -fsS "$CTX_SERVER/healthz"
    echo
    ;;
esac

echo "--- ctx rules (first line)"
"$ctx" rules | head -n 1

echo "--- ctx search $query"
"$ctx" search "$query" | head -n 12

echo "--- ctx pending"
"$ctx" pending

if [ "$write" -eq 0 ]; then
    echo "read-only smoke finished; pass --write to also write a record"
    exit 0
fi

stamp=$(date -u +%Y%m%dT%H%M%SZ)
lone="smoke/remote-$stamp-lone.md"
path="smoke/remote-$stamp.md"
pair="smoke/remote-$stamp-pair.md"
record() {
    printf -- '---\ntype: note\ntitle: Remote smoke %s\n---\n%s\n' "$stamp" "$1"
}
remove_lone() {
    lone_exit=$?
    trap - EXIT
    if "$ctx" record show "$lone" >/dev/null 2>&1; then
        if "$ctx" record rm "$lone"; then
            echo "remote-smoke: removed $lone, which the server accepted" >&2
        else
            echo "remote-smoke: could not remove $lone" >&2
        fi
    fi
    exit "$lone_exit"
}
trap remove_lone EXIT

echo "--- ctx record put $lone --expect-sha256 absent: refused as orphan"
status=0
refused=$(record "A record no page links to." |
    "$ctx" record put "$lone" --expect-sha256 absent -) || status=$?
echo "$refused"
case "$status:$refused" in
1:*"orphan — no page links to $lone"*) ;;
*)
    echo "remote-smoke: a put of a record no page links to was not refused as orphan (exit $status)" >&2
    exit 1
    ;;
esac
if "$ctx" record show "$lone" >/dev/null 2>&1; then
    echo "remote-smoke: the refused put left $lone in the tree" >&2
    exit 1
fi

echo "--- ctx record put linked pair"
printf '[{"path":"%s","content":"---\\ntype: note\\ntitle: Remote smoke %s\\n---\\nLinks [[%s]].\\n","expect_sha256":"absent"},{"path":"%s","content":"---\\ntype: note\\ntitle: Remote smoke pair %s\\n---\\nLinks [[%s]].\\n","expect_sha256":"absent"}]\n' \
    "$path" "$stamp" "${pair%.md}" "$pair" "$stamp" "${path%.md}" |
    "$ctx" record put --batch -

echo "--- ctx record put $path with a hash it does not hold: refused as stale_record"
wrong=0000000000000000000000000000000000000000000000000000000000000000
status=0
stale=$(record "Rewritten under a hash the record never had." |
    "$ctx" record put "$path" --expect-sha256 "$wrong" -) || status=$?
echo "$stale"
case "$status:$stale" in
1:stale_record:*) ;;
*)
    echo "remote-smoke: a put under a wrong hash exited $status, not 1 with stale_record" >&2
    exit 1
    ;;
esac

echo "--- ctx record put $path --expect-sha256 <the sha256 ctx record show --json gives>"
sha=$("$ctx" --json record show "$path" | sed -n 's/.*"sha256":"\([0-9a-f]\{64\}\)".*/\1/p')
if [ -z "$sha" ]; then
    echo "remote-smoke: ctx record show --json gave no sha256 for $path" >&2
    exit 1
fi
record "Rewritten under the hash ctx record show gave, and linked to [[${pair%.md}]]." |
    "$ctx" record put "$path" --expect-sha256 "$sha" -

echo "--- ctx record show $path"
"$ctx" record show "$path"

echo "--- ctx record rm $path"
"$ctx" record rm "$path"

# Between these removals the pair is an orphan. Do not run --write in a sweep measurement window.
echo "--- ctx record rm $pair"
"$ctx" record rm "$pair"

echo "write round trip finished"
