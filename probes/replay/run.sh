#!/bin/sh
set -eu

root="$(mktemp -d)"
cleanup() { rm -rf "$root"; }
trap cleanup EXIT
trap 'exit 1' HUP INT TERM
cp -R /probe/tree "$root/tree"
cp -R /probe/data "$root/data"
git -C "$root/tree" init -q -b main
git -C "$root/tree" config user.name example-person
git -C "$root/tree" config user.email example-person@example.com
git -C "$root/tree" add .
git -C "$root/tree" commit -qm 'Create probe tree'
export CTX_DATA_DIR="$root/data" CTX_STATE_DIR="$root/state"
for dir in "$root"/data/windows/*; do
    [ -d "$dir" ] || continue
    ctx --memory "$root/tree" delta --window "${dir##*/}" --write >/dev/null
done
trial_status=0
thread-trial.sh --tree-remote "$root/tree" --data "$root/data" \
    --threads /probe/threads.txt --records /probe/records.txt \
    --c3-settling /probe/c3-settling.txt --out /out || trial_status=$?
# The claims reading has a verdict of its own, which check.sh prints apart from the case checks.
/probe/claims.sh /out /probe/expect.txt "$root/data" || :
/probe/check.sh /out /probe/expect.txt || exit $?
[ "$trial_status" -eq 0 ]
