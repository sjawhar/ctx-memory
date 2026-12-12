#!/bin/sh
# The claims reading's controls. Each directory under claims-controls/ holds an earlier probe
# run's outputs (run B's tree as tree-B.bundle, records.tsv and record-diffs.txt); claims.sh
# reads them again against this fixture's stored texts, each into <out>/<directory>.
# claims-controls/expect.txt gives the answer each case record must get. Prints one verdict line
# for each expected answer, then `claims-control: PASS` or `claims-control: FAIL`, and exits 1 on
# FAIL. Needs what claims.sh needs.
set -eu

[ "$#" -eq 1 ] || { echo 'usage: claims-control.sh <out>' >&2; exit 2; }
out="$1"
here="$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd)"
root="$(mktemp -d)"
trap 'rm -rf "$root"' EXIT
cp -R "$here/tree" "$root/tree"
cp -R "$here/data" "$root/data"
for dir in "$root"/data/windows/*; do
    [ -d "$dir" ] || continue
    env -u CTX_SERVER -u CTX_SERVER_AUDIENCE -u CTX_MEMORY -u CTX_MEMORY_REMOTE \
        CTX_DATA_DIR="$root/data" CTX_STATE_DIR="$root/state" \
        ctx --memory "$root/tree" delta --window "${dir##*/}" --write >/dev/null
done

mkdir -p "$out"
for control in "$here"/claims-controls/*/; do
    name="$(basename "$control")"
    mkdir -p "$out/$name"
    cp "$control/records.tsv" "$control/record-diffs.txt" "$control/tree-B.bundle" "$out/$name/"
    sh "$here/claims.sh" "$out/$name" "$here/expect.txt" "$root/data" || :
done

tab="$(printf '\t')"
status=0
rows=0
while IFS="$tab" read -r name record answer words || [ -n "$name" ]; do
    case "$name" in '' | '#'*) continue ;; esac
    rows=$((rows + 1))
    file="$out/$name/claims.txt"
    ok_line='' bad_lines=''
    if [ -f "$file" ]; then
        ok_line="$(awk -v r="$record" '$0 == "claims-ok " r' "$file")"
        bad_lines="$(awk -v r="$record" 'index($0, "claims-unsupported " r " ") == 1' "$file")"
    fi
    verdict=FAIL
    case "$answer" in
    claims-ok)
        [ -z "$ok_line" ] || [ -n "$bad_lines" ] || verdict=PASS
        ;;
    claims-unsupported)
        if [ -n "$bad_lines" ] && printf '%s\n' "$bad_lines" | grep -qiF -- "$words"; then
            verdict=PASS
        fi
        ;;
    esac
    [ "$verdict" = PASS ] || status=1
    said="$(printf '%s\n%s\n' "$ok_line" "$bad_lines" | awk 'NF' | paste -sd '|' -)"
    printf 'claims-control: %s %s %s %s\n' "$name" "$record" "$verdict" "${said:-(no answer)}"
done <"$here/claims-controls/expect.txt"
# A control that read no expected answer has checked nothing.
[ "$rows" -gt 0 ] || status=1
if [ "$status" -eq 0 ]; then
    echo 'claims-control: PASS'
else
    echo 'claims-control: FAIL'
fi
exit "$status"
