#!/bin/sh
# shellcheck source-path=SCRIPTDIR
set -eu
export LC_ALL=C
# Every directory this makes for a runner (the scratch's data directories, the windows control's
# window directories) is root's and readable by the session's user whatever the job's umask, as
# run-cycle.sh checks before each session.
umask 022

fail() { printf 'thread-trial: %s\n' "$*" >&2; exit 1; }
usage() { printf 'thread-trial: %s\n' "$*" >&2; exit 2; }
remote='' data='' threads='' records='' c3='' settling='' joined='' out='' bucket='' principal=''
overlay_remote='' overlay_commit='' samples='' c3_expected=''
windows_root=/opt/ctx-memory-s1
project_from=2026-11-27 project_to=2026-12-04
while [ "$#" -gt 0 ]; do
    [ "$#" -ge 2 ] || usage "$1 needs a value"
    case "$1" in
    --tree-remote) remote="$2" ;; --data) data="$2" ;; --threads) threads="$2" ;;
    --records) records="$2" ;; --c3-records) c3="$2" ;; --out) out="$2" ;;
    --c3-settling) settling="$2" ;; --joined-records) joined="$2" ;; --c3-expected) c3_expected="$2" ;;
    --overlay-remote) overlay_remote="$2" ;; --overlay-commit) overlay_commit="$2" ;;
    --filter-samples) samples="$2" ;;
    --windows-root) windows_root="$2" ;; --lease-bucket) bucket="$2" ;; --principal) principal="$2" ;;
    --project-from) project_from="$2" ;; --project-to) project_to="$2" ;;
    *) usage "unknown argument $1" ;;
    esac
    shift 2
done
[ -n "$remote" ] && [ -n "$data" ] && [ -n "$threads" ] && [ -n "$out" ] && [ -n "$settling" ] &&
    [ -n "$joined" ] && [ -n "$c3_expected" ] && [ -n "$overlay_remote" ] && [ -n "$overlay_commit" ] &&
    [ -n "$samples" ] ||
    usage 'required: --tree-remote <url> --data <dir> --threads <file> --c3-settling <map.tsv> --joined-records <file> --c3-expected <n> --out <dir> --overlay-remote <url> --overlay-commit <commit> --filter-samples <path>
  --c3-settling: one "<record path><TAB><pointer>" a line, each C3 record and a message that settles it,
    with an optional last field "expect=<status>[,<status>]...": the statuses the record may end in,
    which the C3 subset judges it by in place of the statuses settled for its type
  --joined-records: one record path a line, each C3 record that only a join reaches (the reach
    control of the design): with the joins off, the reach stage must miss each one; with none
    named here or marked in trial/c3-private.txt, the control is not run, as summary.json and the
    last line say
  --c3-expected: how many C3 records the settling map must hold once trial/c3-private.txt is merged
  The overlay commit must hold trial/c3-private.txt: more lines of the settling map, for the C3
    records no public list may name, each with an optional field "joined" before "expect=" that adds its
    record to the reach control; the trial merges its records into --c3-records and --records'
# 0 is a count: an empty population, which C3 reads as UNKNOWN, never as a pass.
case "$c3_expected" in
'' | *[!0-9]* | 0?*) usage "--c3-expected must be a whole number with no leading zero: '$c3_expected'" ;;
esac
case "$overlay_commit" in
*[!0-9a-f]*) usage "--overlay-commit must be a commit's full hexadecimal name: '$overlay_commit'" ;;
esac
[ "${#overlay_commit}" -eq 40 ] || usage "--overlay-commit must be a commit's full hexadecimal name: '$overlay_commit'"
# The samples file is a path in the overlay commit, overlaid with the files below.
case "/$samples/" in
//* | */../* | */./*) usage "--filter-samples must be a relative path in the overlay commit, with no '.' or '..': '$samples'" ;;
esac
[ -z "$bucket" ] || [ -n "$principal" ] || usage '--lease-bucket needs --principal'
[ -f "$settling" ] || fail 'cannot read c3-settling file'
[ -f "$joined" ] || fail 'cannot read joined-records file'
[ -d "$data/windows" ] && [ -f "$threads" ] || fail 'cannot read the data windows or threads file'
data="$(realpath "$data")"
tab="$(printf '\t')"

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

script_dir="$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd)"
# The runner library the trial reads (contract.jq), in lib beside this script: runner/lib in a
# checkout, and the release's own library beside the trial in an image that installs it.
trial_lib="$script_dir/lib"
runner="$(command -v run-cycle.sh || printf '%s/run-cycle.sh' "$script_dir")"
# Every runner takes its data directory from inside the scratch and checks, as ctx-agent, that it
# can read it (run-cycle.sh). mktemp makes the scratch root's and 0700; it is opened for reading
# only, and stays root's, so ctx-agent can write nothing in it.
scratch="$(mktemp -d)"
chmod 0755 "$scratch"
pid_main='' pid_w='' pid_proxy=''
stop_server() {
    [ -n "$1" ] || return 0
    kill "$1" 2>/dev/null || :
    wait "$1" 2>/dev/null || :
}
cleanup() { stop_server "$pid_proxy"; stop_server "$pid_main"; stop_server "$pid_w"; rm -rf "$scratch"; }
trap 'cleanup' EXIT
# Whether $1 is a line of the settling map; with $2 true, it may carry a field `joined`
# (contract.jq's settling_line, the one definition of the format).
map_line() {
    printf '%s\n' "$1" | jq -Rer -L "$trial_lib" --argjson joined "$2" 'include "contract"; settling_line($joined)' >/dev/null
}
# Adds line $1 of the settling map to the file $2 as its record and pointer, and the statuses its
# `expect=` field names, when it has one, to the expected statuses, each once and in one order, so
# two lines that name the same statuses agree.
keep_map_line() {
    printf '%s\n' "$1" | cut -f1,2 >>"$2"
    case "$1" in
    *"${tab}expect="*)
        printf '%s\t%s\n' "${1%%"$tab"*}" \
            "$(printf '%s\n' "${1##*"${tab}expect="}" | tr ',' '\n' | sort -u | paste -s -d , -)" >>"$scratch/expected"
        ;;
    esac
}
line_no=0
: >"$scratch/expected"
: >"$scratch/map"
while IFS= read -r line || [ -n "$line" ]; do
    line_no=$((line_no+1))
    [ -n "$line" ] || continue
    map_line "$line" false ||
        fail "c3-settling line $line_no is not \"<record path><TAB><pointer>\" with an optional \"<TAB>expect=<status>[,<status>]...\""
    keep_map_line "$line" "$scratch/map"
done <"$settling"
cut -f1 "$scratch/map" | sort -u >"$scratch/map-records"
if [ -n "$c3" ]; then
    [ -f "$c3" ] || fail 'cannot read c3-records file'
    grep -v '^$' "$c3" | sort -u >"$scratch/c3-records" || :
fi
[ -z "$records" ] || [ -f "$records" ] || fail 'cannot read records file'
# The records only a join reaches, which the reach stage's control must miss with the joins off:
# each one a record of the settling map.
grep -v '^$' "$joined" | sort -u >"$scratch/joined-records" || :
unmapped="$(comm -23 "$scratch/joined-records" "$scratch/map-records")"
[ -z "$unmapped" ] || fail "joined-records names records the settling map does not: $unmapped"
# The job log is where the trial's results are read, so each result file is printed between its
# begin and end lines as soon as it is complete, once.
printed=' '
print_block() {
    case "$printed" in *" $1 "*) return 0 ;; esac
    [ -f "$out/$1" ] || return 0
    printf 'thread-trial: begin %s\n' "$1"
    cat "$out/$1"
    printf 'thread-trial: end %s\n' "$1"
    printed="$printed$1 "
}
# One section of record $1's diffs: label $2, between commits $4 and $5 of repository $3.
record_diff() {
    printf '%s %s\n' '---' "$2"
    if git --git-dir="$3" diff --quiet "$4" "$5" -- "$1"; then echo '(no change)'
    else git --git-dir="$3" diff --no-color --no-ext-diff -U3 "$4" "$5" -- "$1"; fi
}
# summary.json from the runs read so far. Each field the trial reads after the runs is null in a
# summary printed before it was read, as when a signal stops the trial: null means not read, never
# none. second_run_commits counts run C's commits but its catch-up commits, which are of threads
# run B held and which catch_up_commits counts, with their changed puts and thread keys;
# cprime_new_records lists the paths run Cprime's commits added; join3_misses counts run B's
# join 3 misses by zone; reach_control says whether the reach stage's control ran, how many
# records it was given and how many it found reached with the joins off.
write_summary() {
    jq -n --arg base "$base" --arg overlay "$overlay_commit" --argjson runs "$runs" --argjson w "$w_summary" \
        --argjson commits "${c_commits:-null}" --argjson writes "${second_run_writes:-null}" \
        --argjson catch_up "${catch_up_commits:-null}" --argjson catch_up_puts "${catch_up_changed_puts:-null}" \
        --argjson catch_up_threads "${catch_up_threads:-null}" --argjson catch_up_writes "${catch_up_writes:-null}" \
        --argjson cprime_new "${cprime_new:-null}" --argjson join3 "${join3_misses:-null}" \
        --argjson reach_control "${reach_control:-null}" \
        '{base:$base,overlay_commit:$overlay,reach_control:$reach_control,runs:($runs+{W:$w}),
        second_run_commits:$commits,second_run_writes:$writes,
        catch_up_commits:$catch_up,catch_up_changed_puts:$catch_up_puts,catch_up_threads:$catch_up_threads,
        catch_up_writes:$catch_up_writes,cprime_new_records:$cprime_new,join3_misses:$join3}' >"$out/summary.json"
}
# Every runner call runs in the background while the trial waits for it, so a stop signal (the
# job's task timeout, say, which Cloud Run follows with SIGKILL ten seconds later) runs the trap
# below at once, and not after the call: the runner is told to stop, and the trial prints what it
# has.
runner_pid=''
run_in_background() {
    "$@" &
    runner_pid=$!
    background_status=0
    wait "$runner_pid" || background_status=$?
    runner_pid=''
    return "$background_status"
}
# shellcheck disable=SC2329 # run by the trap on HUP, INT and TERM below
stopped() {
    trap - HUP INT TERM
    [ -z "$runner_pid" ] || kill -TERM "$runner_pid" 2>/dev/null || :
    # A copy of the runner's output waits for the runner to open its pipe; a pipe opened for
    # reading and writing at once opens without waiting, so a runner stopped before it opened its
    # pipe leaves no copy waiting, and one that holds it keeps its copy going.
    for pipe in "$scratch/runner-out" "$scratch/runner-err"; do
        [ ! -p "$pipe" ] || : 7<>"$pipe"
    done
    echo 'thread-trial: stopped by a signal; printing the results it has' >&2
    if [ -n "${runs-}" ]; then write_summary || :; fi
    for file in settling.tsv subset.tsv subset-diffs.txt report-subset-B.tsv report-subset-C.tsv report-B.tsv report-C.tsv report-Cprime.tsv commit-log.tsv join3-misses.tsv summary.json records.tsv record-diffs.txt c3.tsv projection.json; do
        print_block "$file"
    done
    exit 1
}
trap 'cleanup' EXIT
trap 'stopped' HUP INT TERM
# Freeze the marker, page, and window set together at trial startup. Window files remain on the
# read-only share, but later window directories do not reach any trial server or the projection.
snapshot_at="$(date -u +%Y-%m-%dT%H:%M:%SZ)"
share="$data"
data="$scratch/trial-data"
mkdir -p "$data/windows"
for file in marker.json marker-page.json sources.json; do
    [ ! -f "$share/$file" ] || cp "$share/$file" "$data/$file"
done
for dir in "$share"/windows/*; do
    [ -d "$dir" ] && [ ! -L "$dir" ] && [ -f "$dir/records.jsonl" ] || continue
    window_date "${dir##*/}" >/dev/null || fail "cannot date window ${dir##*/}"
    linked="$data/windows/${dir##*/}"
    mkdir "$linked"
    for file in "$dir"/* "$dir"/.[!.]* "$dir"/..?*; do
        [ -f "$file" ] || continue
        ln -s "$file" "$linked/${file##*/}"
    done
done
# The thread ledger of the servers over the trial's data directory, beside its marker
# (`threads/ledger`, one file a thread, src/ledger.rs): the trial empties it before each run that
# must start with none, and keeps it for a run that reads what the run before it wrote. It reads
# nothing from it: a run's readings come from the run's own lines.
ledger="$data/threads/ledger"
mkdir -p "$out"
out="$(realpath "$out")"
unset CTX_SERVER CTX_SERVER_AUDIENCE CTX_MEMORY CTX_MEMORY_REMOTE CTX_LEASE_BUCKET
[ -z "$bucket" ] || export CTX_LEASE_BUCKET="$bucket"

CTX_MEMORY_REMOTE="$remote" CTX_DATA_DIR="$data" CTX_STATE_DIR="$scratch/source-state" ctx --memory "$scratch/source" rules >/dev/null
git clone -q --bare "$scratch/source" "$scratch/tree.git"
# The overlay: the files of the other repository at its commit that the extraction reads, the
# schemas, extract.toml and its filter samples, the ingest notes and rules.md, each in place of
# the base tree's, in one commit on the base, which every run then starts from. Its remote is
# cloned through ctx's credential path too; a clone holds every branch, so the commit must be on
# one of them.
CTX_MEMORY_REMOTE="$overlay_remote" CTX_DATA_DIR="$data" CTX_STATE_DIR="$scratch/overlay-state" ctx --memory "$scratch/overlay" rules >/dev/null
git -C "$scratch/overlay" cat-file -e "$overlay_commit^{commit}" 2>/dev/null ||
    fail "the overlay remote holds no commit $overlay_commit"
overlay_paths="schemas extract.toml ingest-notes.md rules.md"
# shellcheck disable=SC2086 # overlay_paths is a fixed list of names with no space
git -C "$scratch/overlay" archive --format=tar -o "$scratch/overlay.tar" "$overlay_commit" -- $overlay_paths "$samples" ||
    fail "the overlay commit $overlay_commit lacks one of $overlay_paths $samples"
git clone -q "$scratch/tree.git" "$scratch/overlay-work"
# shellcheck disable=SC2086
git -C "$scratch/overlay-work" rm -rqf --ignore-unmatch -- $overlay_paths "$samples"
tar -xf "$scratch/overlay.tar" -C "$scratch/overlay-work"
# A C3 record the base tree has settled since leaves the runs nothing to do. The overlay commit may
# hold such a record as it stood before, as trial/c3-base/<record path>.txt, and the trial lays it
# over the base tree's. The `.txt` keeps the tree that holds it from reading it as a record of its
# own. The stops give counts, not paths, since the record may be a private one.
: >"$scratch/laid-records"
if git -C "$scratch/overlay" cat-file -e "$overlay_commit:trial/c3-base" 2>/dev/null; then
    git -C "$scratch/overlay" ls-tree -r --name-only "$overlay_commit:trial/c3-base" >"$scratch/laid-files"
    misnamed="$(sed '/\.txt$/d' "$scratch/laid-files" | wc -l)"
    [ "$misnamed" -eq 0 ] || fail "trial/c3-base holds $misnamed file(s) not named <record path>.txt"
    sed 's/\.txt$//' "$scratch/laid-files" | sort >"$scratch/laid-records"
    git --git-dir="$scratch/tree.git" ls-tree -r --name-only main | sort >"$scratch/base-files"
    strays="$(comm -23 "$scratch/laid-records" "$scratch/base-files" | wc -l)"
    [ "$strays" -eq 0 ] || fail "trial/c3-base holds $strays file(s) that are no record of the base tree"
    while IFS= read -r record; do
        git -C "$scratch/overlay" show "$overlay_commit:trial/c3-base/$record.txt" >"$scratch/overlay-work/$record"
    done <"$scratch/laid-records"
fi
git -C "$scratch/overlay-work" add -A
if ! git -C "$scratch/overlay-work" diff --cached --quiet; then
    git -C "$scratch/overlay-work" -c user.name='thread trial' -c user.email='trial@example.org' \
        commit -qm "Overlay $overlay_commit: $overlay_paths $samples"
    git -C "$scratch/overlay-work" push -q origin HEAD:main
fi
base="$(git --git-dir="$scratch/tree.git" rev-parse refs/heads/main)"
printf 'thread-trial: base %s, with %s and %s of %s\n' "$base" "$overlay_paths" "$samples" "$overlay_commit"
printf 'thread-trial: %s record(s) laid over the base from trial/c3-base\n' "$(wc -l <"$scratch/laid-records")"
# C3's private rows: the overlay commit's trial/c3-private.txt holds the C3 records no public list
# may name, as more lines of the settling map ("<record path><TAB><pointer>"; a line that starts
# with # is a comment). Its records join the C3 records and the records list, and its lines the
# settling map, before the reach stage. A record a line marks with a third field, `joined`, is
# one only a join reaches, and joins the reach control beside the records --joined-records names.
# A commit without the file, a line of another form, a line on a record the base tree does not
# hold, or a record the public settling map already names stops the trial here, before any
# server starts, and so does a merged settling map that does not hold exactly the --c3-expected C3
# records: a file that exists but leaves a row out would otherwise let the trial judge fewer.
git -C "$scratch/overlay" show "$overlay_commit:trial/c3-private.txt" >"$scratch/c3-private" 2>/dev/null ||
    fail "the overlay commit $overlay_commit has no trial/c3-private.txt"
line_no=0
: >"$scratch/private-map"
: >"$scratch/private-joined"
while IFS= read -r line || [ -n "$line" ]; do
    line_no=$((line_no+1))
    case "$line" in '' | '#'*) continue ;; esac
    map_line "$line" true ||
        fail "trial/c3-private.txt line $line_no is not \"<record path><TAB><pointer>\" with an optional \"<TAB>joined\" and an optional \"<TAB>expect=<status>[,<status>]...\""
    # A record is a file (a blob) of the base tree; a folder named like one is not.
    [ "$(git --git-dir="$scratch/tree.git" cat-file -t "$base:${line%%"$tab"*}" 2>/dev/null)" = blob ] ||
        fail "trial/c3-private.txt line $line_no names a record the base tree does not hold"
    keep_map_line "$line" "$scratch/private-map"
    case "$line" in *"${tab}joined" | *"${tab}joined${tab}"*) printf '%s\n' "${line%%"$tab"*}" >>"$scratch/private-joined" ;; esac
done <"$scratch/c3-private"
cut -f1 "$scratch/private-map" | sort -u >"$scratch/private-records"
sort -u -o "$scratch/private-joined" "$scratch/private-joined"
# Each private record must be one no public list names: the settling map, the C3 records and the
# records list, all still the public ones here. The stop gives the count, not the records.
shared="$({ cat "$scratch/map-records"; [ -z "$c3" ] || cat "$scratch/c3-records"; [ -z "$records" ] || grep -v '^$' "$records"; } |
    sort -u | comm -12 "$scratch/private-records" - | awk 'END {print NR}')"
[ "$shared" -eq 0 ] || fail "trial/c3-private.txt names $shared record(s) a public list names too"
cat "$scratch/private-map" >>"$scratch/map"
cut -f1 "$scratch/map" | sort -u >"$scratch/map-records"
# Both stops give counts, not records: the settling map now holds the private ones too.
conflicts="$(sort -u "$scratch/expected" | cut -f1 | uniq -d | wc -l)"
[ "$conflicts" -eq 0 ] || fail "the settling map expects different statuses of $conflicts record(s)"
unnamed="$(comm -23 "$scratch/laid-records" "$scratch/map-records" | wc -l)"
[ "$unnamed" -eq 0 ] || fail "trial/c3-base holds $unnamed record(s) the settling map does not name"
sort -u -o "$scratch/joined-records" "$scratch/joined-records" "$scratch/private-joined"
if [ -n "$c3" ]; then
    sort -u -o "$scratch/c3-records" "$scratch/c3-records" "$scratch/private-records"
    c3="$scratch/c3-records"
    difference="$(comm -3 "$scratch/c3-records" "$scratch/map-records")"
    [ -z "$difference" ] || fail "c3-records and c3-settling differ: $difference"
fi
if [ -n "$records" ]; then
    awk 'NF && !seen[$0]++' "$records" "$scratch/private-records" >"$scratch/records-list"
    records="$scratch/records-list"
fi
printf 'thread-trial: trial/c3-private.txt of %s: %s C3 records, %s settling pointers, %s joined\n' "$overlay_commit" \
    "$(awk 'END {print NR}' "$scratch/private-records")" "$(awk 'END {print NR}' "$scratch/private-map")" \
    "$(awk 'END {print NR}' "$scratch/private-joined")"
held="$(awk 'END {print NR}' "$scratch/map-records")"
[ "$held" -eq "$c3_expected" ] ||
    fail "the settling map holds $held C3 records with trial/c3-private.txt's, not the $c3_expected --c3-expected names; stopping before any server starts"
# The filter stage, on the overlay's extract.toml and samples, before any server starts or any
# run spends. ctx's own rules answer for the overlaid tree gives its extract.toml as TOML: a file
# that is not TOML stops the trial. A file with no [[filter]] rule has nothing for the check to
# judge, and its must-drop samples alone would fail it, so the trial says so and runs no check on
# them; otherwise the check runs: every must-drop sample dropped, every must-keep one kept, and no
# rule that drops nothing another does not.
extract_answer="$(env -u CTX_SERVER -u CTX_SERVER_AUDIENCE -u CTX_MEMORY -u CTX_MEMORY_REMOTE -u CTX_DATA_DIR \
    CTX_STATE_DIR="$scratch/overlay-rules-state" ctx --memory "$scratch/overlay-work" --json rules)" ||
    fail "ctx rules failed on the overlay's tree: $extract_answer"
extract_error="$(printf '%s' "$extract_answer" | jq -r '.data.extract_error // empty')"
[ -z "$extract_error" ] || fail "the overlay's extract.toml does not parse: $extract_error"
filter_rules="$(printf '%s' "$extract_answer" | jq '.data.extract.filter // [] | length')"
if [ "$filter_rules" -eq 0 ]; then
    # With no rule there is nothing to judge, but thread --unit still reads the file as the thread
    # ingest's settings and refuses one it cannot (a key its type does not know, a zone that is no
    # IANA name): a check given no samples reads it as that and judges nothing.
    if ! settings_error="$(ctx extract filter --check "$scratch/overlay-work/extract.toml" --samples /dev/null 2>&1 >/dev/null)"; then
        fail "the overlay's extract.toml is not the thread ingest's settings: $settings_error"
    fi
    echo 'thread-trial: no filter rule'
else
    printf 'thread-trial: filter check: %s rule(s)\n' "$filter_rules"
    if ! ctx extract filter --check "$scratch/overlay-work/extract.toml" --samples "$scratch/overlay-work/$samples"; then
        fail 'the filter check failed on the overlay; stopping before any run spends'
    fi
fi
git clone -q "$scratch/tree.git" "$scratch/inspect"

# The tree at one commit, read here rather than through a server: `record show` reads the record
# alone, so it is given no data directory and builds no index of the share.
local_ctx() {
    env -u CTX_SERVER -u CTX_SERVER_AUDIENCE -u CTX_MEMORY -u CTX_MEMORY_REMOTE -u CTX_DATA_DIR \
        CTX_STATE_DIR="$scratch/inspect-state" ctx --memory "$scratch/inspect" "$@"
}
# Record $3 as the tree holds it at commit $2 of $1: its frontmatter, and the pointers it cites
# anywhere in its text, as ctx reads citations (`record show --json`'s data.cites); a path the
# commit lacks is {"frontmatter":{},"cites":[]}.
record_at() (
    git -C "$scratch/inspect" fetch -q "$1" "$2"
    git -C "$scratch/inspect" checkout -q --detach FETCH_HEAD
    if git -C "$scratch/inspect" cat-file -e "FETCH_HEAD:$3" 2>/dev/null; then
        local_ctx record show "$3" --json | jq -ce '.data | {frontmatter:(.frontmatter|objects), cites:(.cites|arrays)}'
    else
        printf '%s\n' '{"frontmatter":{},"cites":[]}'
    fi
)
# How long a server may take to build its index of the share before it binds its listeners:
# `ctx serve` binds once the index is built or --index-wait seconds have passed, and a request it
# answers before the build ends waits for it, past the 120 seconds the client waits. A cold build
# of the 5.04 GB store took the fetch job 8.9 minutes on 2026-12-05. The trial waits for the
# listeners while the server runs, that long and ten minutes more for its clone of the tree.
index_wait=3600
# Starts `$1 serve` of tree $2, named $3, on port $4, over data directory $5 with state directory
# $6, where it keeps its index, and sets new_pid once it answers.
start_server() {
    server_bin="$1" server_tree="$2" server_name="$3" server_port="$4" server_data="$5" server_state="$6"
    set -- serve --index-wait "$index_wait"
    if [ -n "$bucket" ]; then
        set -- "$@" --listen "127.0.0.1:$server_port" --audience "http://127.0.0.1:$server_port" --allow-principal "$principal"
    else
        set -- "$@" --local-listen "127.0.0.1:$server_port" --local-caller 'thread trial <trial@example.org>'
    fi
    CTX_DATA_DIR="$server_data" CTX_MEMORY_REMOTE="$server_tree" CTX_MEMORY="$scratch/served-$server_name" \
        CTX_STATE_DIR="$server_state" "$server_bin" "$@" >"$scratch/$server_name.log" 2>&1 &
    new_pid=$!
    ready_attempt=0
    while [ "$ready_attempt" -lt "$((index_wait + 600))" ]; do
        if ! kill -0 "$new_pid" 2>/dev/null; then cat "$scratch/$server_name.log" >&2; wait "$new_pid" || :; fail "$server_name server exited"; fi
        if CTX_SERVER="http://127.0.0.1:$server_port" CTX_SERVER_AUDIENCE="${bucket:+http://127.0.0.1:$server_port}" ctx protocol >/dev/null 2>&1 && kill -0 "$new_pid" 2>/dev/null; then return 0; fi
        ready_attempt=$((ready_attempt+1))
        sleep 1
    done
    stop_server "$new_pid"
    cat "$scratch/$server_name.log" >&2
    fail "$server_name server did not answer protocol"
}
# The index of the whole share, about 5 GB, which server A builds here; server B builds its own
# in the same place once A's is removed, so the disk holds one at a time.
share_state="$scratch/share-state"
start_server ctx "$scratch/tree.git" A 8181 "$data" "$share_state"
pid_main="$new_pid"
export CTX_SERVER=http://127.0.0.1:8181
[ -z "$bucket" ] || export CTX_SERVER_AUDIENCE=http://127.0.0.1:8181
# Each thread of the `ctx thread --json` answer on stdin or in $1: `keep <key>` when the
# eligibility rule keeps a stored message of it, `drop <key>` when the share holds messages of it
# and the rule keeps none (`dropped_messages`), and `unheld <key>` when the share holds none. The
# ingest never sees a thread of no eligible message (a commit's, say), so no run replays one, and
# none counts in a run's cost or throughput.
classify_threads() {
    jq -r '.data.threads[]
        | if (.stored_messages|type) != "number" then error("no stored_messages for \(.thread_key)")
          elif .stored_messages > 0 then "keep\t\(.thread_key)"
          elif (.dropped_messages // 0) > 0 then "drop\t\(.thread_key)"
          else "unheld\t\(.thread_key)" end' "$@"
}
: >"$scratch/thread-answers"
while IFS= read -r pointer || [ -n "$pointer" ]; do
    [ -n "$pointer" ] || continue
    if ! ctx thread --json "$pointer" >"$scratch/thread-answer"; then
        fail "ctx refused thread $pointer"
    fi
    classify_threads "$scratch/thread-answer" >>"$scratch/thread-answers"
done <"$threads"
while IFS="$tab" read -r record pointer; do
    if ctx thread --json "$pointer" >"$scratch/map-answer"; then
        classify_threads "$scratch/map-answer" >>"$scratch/thread-answers"
    fi
done <"$scratch/map"
# Read each record's base threads from server A for the replay and the cited-source route.
# Keep threads with no eligible messages in the answers, but do not replay them.
: >"$scratch/record-threads.jsonl"
if [ -n "$records" ]; then
    while IFS= read -r record || [ -n "$record" ]; do
        [ -n "$record" ] || continue
        # `ctx thread --record` puts its error on standard output, so the stop prints that answer.
        ctx thread --json --record "$record" >"$scratch/record-threads.json" ||
            fail "ctx refused the threads of record $record: $(cat "$scratch/record-threads.json")"
        classify_threads "$scratch/record-threads.json" >>"$scratch/thread-answers"
        jq -c --arg record "$record" '{record:$record,answer:.}' "$scratch/record-threads.json" >>"$scratch/record-threads.jsonl"
    done <"$records"
fi
awk -F '\t' '$1 == "keep" { print $2 }' "$scratch/thread-answers" | sort -u >"$scratch/threads"
# Prints `thread-trial: thread <key> <why>; not replayed` for each thread classified <label> that
# no run replays.
not_replayed() {
    awk -F '\t' -v label="$1" '$1 == label { print $2 }' "$scratch/thread-answers" | sort -u |
        comm -23 - "$scratch/threads" |
        while IFS= read -r key; do
            printf 'thread-trial: thread %s %s; not replayed\n' "$key" "$2"
        done
}
not_replayed drop 'has no eligible messages'
not_replayed unheld 'has no stored message in the share'
# A run is one replay call, whose runner extracts every thread of it with its workers, and the
# runner takes at most 1000 pointers a call (runner/lib/threads.sh, read_replay_threads). Checked
# before the windows control and before any model run.
workers=4
trial_threads="$(wc -l <"$scratch/threads")"
[ "$trial_threads" -le 1000 ] ||
    fail "$trial_threads trial threads are more than the 1000 one replay call takes"
# The unit of thread $1 as a named replay builds it on server $2, which is the extraction's input
# for that thread, kept in the scratch for the trial's other reads of it on that server; prints the
# file's path, or fails when the server answers no unit.
unit_file() {
    unit_path="$scratch/units-$2/$(printf '%s' "$1" | sha256sum | cut -c1-64).json"
    if [ ! -f "$unit_path" ]; then
        mkdir -p "$scratch/units-$2"
        if ! ctx --json thread --unit "$1" --replay >"$unit_path.part"; then
            rm -f "$unit_path.part"
            return 1
        fi
        mv "$unit_path.part" "$unit_path"
    fi
    printf '%s\n' "$unit_path"
}
# Whether the unit in file $1 holds record $2 as a given record (`records`), as a value of a metric
# series of the thread's channel older than its newest (`series`), which code supersedes, and as a
# record of another thread a join found (`candidates`): three words, y or n each.
unit_holds() {
    jq -r --arg record "$2" '.data | [any(.records[]?; .path == $record),
            any(.series[]? | .as_of as $newest | .current[]? | select(.as_of < $newest); .path == $record), any(.candidates[]?; .path == $record)]
        | map(if . then "y" else "n" end) | join(" ")' "$1"
}
# The reach stage, before any model call: each settling message reaches its record when the unit
# of the message's thread, as run B's replay builds it, holds the record, given, an older value
# of a metric series of the thread's channel, which code supersedes with no verdict, or found by a join,
# and the message itself, not cut by the cap (`record`, `series` or `candidate`); a message of a thread with
# no eligible message, such as a commit, reaches it when the unit of a replayed thread of the
# record holds it as a cited excerpt the record cites (`cited`). reach_no_joins is the same with
# the joins off: candidates do not count. via_thread is the thread whose unit holds both.
printf 'record\tpointer\tstored\twindow\tthread_key\teligible\tassigned\treach\treach_no_joins\tomitted\tvia_thread\n' >"$out/settling.tsv"
: >"$scratch/reach-threads.tsv"
cut -f2 "$scratch/map" | sort -u >"$scratch/map-pointers"
jq -Rsc 'split("\n")|map(select(length>0)|{key:.,value:true})|from_entries' "$scratch/map-pointers" >"$scratch/map-pointer-index.json"
: >"$scratch/map-index.jsonl"
if [ -s "$scratch/map-pointers" ]; then
    for dir in "$data"/windows/*; do
        [ -f "$dir/records.jsonl" ] || continue
        jq -rc --slurpfile pointers "$scratch/map-pointer-index.json" --arg window "${dir##*/}" '
            .record.pointer as $pointer
            | select(($pointer|type)=="string" and ($pointers[0][$pointer] // false))
            | {pointer:$pointer,window:$window}' "$dir/records.jsonl" >>"$scratch/map-index.jsonl" ||
            fail "could not decode $dir/records.jsonl"
    done
fi
jq -s 'reduce .[] as $entry ({}; .[$entry.pointer]=$entry.window)' "$scratch/map-index.jsonl" >"$scratch/map-index.json"
jq -r 'keys[]' "$scratch/map-index.json" >"$scratch/map-windows"
while IFS="$tab" read -r record pointer; do
    stored=n key=- eligible=n assigned=n reach='' no_joins='' omitted=- via=- reason=''
    window="$(jq -r --arg pointer "$pointer" '.[$pointer] // "-"' "$scratch/map-index.json")"
    [ "$window" = - ] || stored=y
    if ctx thread --json "$pointer" >"$scratch/map-answer" 2>/dev/null; then
        key="$(jq -r '.data.threads[0].thread_key // "-"' "$scratch/map-answer")"
    fi
    if [ "$key" != - ]; then
        if ctx resolve --json --thread "$key" >"$scratch/resolved" 2>/dev/null &&
            jq -e --arg pointer "$pointer" 'any(.data.results[]?.records[]?; .pointer == $pointer)' "$scratch/resolved" >/dev/null; then
            eligible=y
        fi
        ! grep -Fxq -- "$key" "$scratch/threads" || assigned=y
    fi
    if [ "$eligible" = y ] && [ "$assigned" = y ]; then
        if unit="$(unit_file "$key" A)"; then
            omitted="$(jq -r '.data.omitted // 0' "$unit")"
            if jq -e --arg pointer "$pointer" 'any(.data.messages[]?; .pointer == $pointer)' "$unit" >/dev/null; then
                read -r given in_series found <<EOF
$(unit_holds "$unit" "$record")
EOF
                if [ "$given" = y ]; then reach=record no_joins=record via="$key"
                elif [ "$in_series" = y ]; then reach=series no_joins=series via="$key"
                elif [ "$found" = y ]; then reach=candidate via="$key"
                else reason=not-given; fi
            else
                reason=omitted
            fi
        else
            reason='unit-unread'
        fi
    elif [ "$eligible" = n ] && [ "$key" != - ]; then
        # A message no unit lists, as no eligible message, reaches the record as an excerpt the
        # unit of a replayed thread of the record holds because the record cites it: a unit's
        # cited excerpts are those of its given records, each naming the records that cite it.
        jq -r --arg record "$record" 'select(.record == $record) | .answer.data.threads[].thread_key' "$scratch/record-threads.jsonl" |
            sort -u >"$scratch/record-keys"
        while IFS= read -r record_key; do
            grep -Fxq -- "$record_key" "$scratch/threads" || continue
            record_unit="$(unit_file "$record_key" A)" || continue
            if jq -e --arg pointer "$pointer" --arg record "$record" \
                'any(.data.cited[]?; .pointer == $pointer and any(.cited_by[]?; . == $record))' "$record_unit" >/dev/null; then
                reach=cited no_joins=cited via="$record_key"
                break
            fi
        done <"$scratch/record-keys"
    fi
    if [ -z "$reach" ]; then
        if [ -n "$reason" ]; then :
        elif [ "$stored" = n ]; then reason=not-stored
        elif [ "$key" = - ]; then reason='thread-refused'
        elif [ "$eligible" = n ]; then reason=ineligible
        else reason=unassigned; fi
        reach="none:$reason"
    fi
    [ -n "$no_joins" ] || no_joins=none
    case "$reach" in none:*) ;; *) printf '%s\t%s\n' "$record" "$via" >>"$scratch/reach-threads.tsv" ;; esac
    printf '%s\t%s\t%s\t%s\t%s\t%s\t%s\t%s\t%s\t%s\t%s\n' "$record" "$pointer" "$stored" "$window" "$key" "$eligible" "$assigned" "$reach" "$no_joins" "$omitted" "$via" >>"$out/settling.tsv"
done <"$scratch/map"
print_block settling.tsv
jq -Rsr 'split("\n") | map(select(length>0)|split("\t")) | .[1:] | group_by(.[0]) as $records
    | ($records | map(select(any(.[]; .[7] | startswith("none:") | not))) | length) as $reached
    | ($records | map(select(any(.[]; .[8] != "none"))) | length) as $no_joins
    | "thread-trial: reach: \($reached) of \($records | length) C3 records reach a settling message; with the joins off, \($no_joins) of \($records | length)"' "$out/settling.tsv"
if ! jq -Rn '[inputs | split("\t")] | .[1:] | group_by(.[0]) | all(.[]; any(.[]; .[7] | startswith("none:") | not))' <"$out/settling.tsv" | grep -qx true; then
    jq -Rsr 'split("\n") | map(select(length>0)|split("\t")) | .[1:] | group_by(.[0])[] |
        select(all(.[]; .[7] | startswith("none:"))) |
        "thread-trial: C3 record \(.[0][0]) has no settling message its extraction reads (\(map(.[1] + " " + (.[7] | ltrimstr("none:"))) | join(", "))); stopping before any run spends"' "$out/settling.tsv" >&2
    exit 1
fi
# The reach stage's control: with the joins off, it must miss every record --joined-records names
# and every record trial/c3-private.txt marks `joined`, the records only a join reaches. Each such
# record it reaches anyway is named, with the settling message and the thread whose unit holds
# both, and the trial stops before any run spends. With no record named the control is not run,
# and summary.json (reach_control) and the last line say so, so whoever reads C3 sees it.
joined_count="$(awk 'END {print NR}' "$scratch/joined-records")"
if [ "$joined_count" -eq 0 ]; then
    echo 'thread-trial: reach control not run: --joined-records names no record'
    reach_control='{"run":false,"named":0,"reached":0}'
else
    jq -Rnr --rawfile joined "$scratch/joined-records" '
        ([$joined | split("\n")[] | select(length > 0)]) as $joined
        | [inputs | split("\t")] | .[1:][]
        | select(.[0] as $record | any($joined[]; . == $record) and .[8] != "none")
        | [.[0], .[1], .[8], .[10]] | @tsv' <"$out/settling.tsv" >"$scratch/joins-reached"
    joined_reached="$(cut -f1 "$scratch/joins-reached" | sort -u | awk 'END {print NR}')"
    printf 'thread-trial: reach control: with the joins off, %s of %s joined records reach a settling message\n' "$joined_reached" "$joined_count"
    if [ -s "$scratch/joins-reached" ]; then
        while IFS="$tab" read -r record pointer no_joins via; do
            printf 'thread-trial: reach control: with the joins off, %s reaches its settling message %s through thread %s (%s); only a join may reach it\n' \
                "$record" "$pointer" "$via" "$no_joins" >&2
        done <"$scratch/joins-reached"
        fail 'the reach control failed; stopping before any run spends'
    fi
    reach_control="$(jq -nc --argjson named "$joined_count" --argjson reached "$joined_reached" '{run:true,named:$named,reached:$reached}')"
fi
cut -f2 "$scratch/reach-threads.tsv" | sort -u >"$scratch/subset-threads"
[ -s "$scratch/threads" ] || fail 'no trial threads were enumerated'

# Run $1's readings from the lines its runner printed ($scratch/lines-$1) and its threads (file
# $2), by contract.jq's one reading of them, which thread-report.sh shares: its `message_end`
# lines (extract_lines), each a thread's cost line, a skipped or filtered thread's cost-0 line no
# turn and an `error` line a call (model_call), one with errorStatus 429 a rate limit; and its
# `extract_end` lines, a thread done when they give it a window by the runner's coverage rule
# (extract_covered) and held, or never ended, otherwise. A call's input a minute is its tokens
# over its own minutes (duration_ms): uncached is `input` + `cacheWrite`, what the provider
# counts toward its input-tokens-a-minute limit.
run_stats() {
    jq -Rn -L "$trial_lib" --rawfile keys "$2" --arg execution "trial-$1" \
        --argjson started "$started" --argjson ended "$ended" --argjson exit "$run_exit" 'include "contract";
        def median: sort | if length == 0 then null elif length % 2 == 1 then .[length / 2 | floor]
            else (.[length / 2 - 1] + .[length / 2]) / 2 end;
        def spread: {median: median, max: max};
        ([$keys | split("\n")[] | select(length > 0)]) as $threads
        | [inputs | fromjson? | objects] as $objects
        | ($objects | extract_lines($execution)) as $lines
        | ([$objects[] | select(.type | IN("extract_end", "extract_again"))] | readings) as $readings
        | [$threads[] | . as $key | select(any($readings[]; extract_covered($key) != null))] as $done
        | [$lines[] | select(model_call)] as $calls
        | [$calls[] | select((.duration_ms | type) == "number" and .duration_ms > 0) | (.duration_ms / 60000) as $minutes
            | {uncached: ((((.usage.input // 0) + (.usage.cacheWrite // 0)) / $minutes) | round),
               cache_read: (((.usage.cacheRead // 0) / $minutes) | round)}] as $rates
        | {exit: $exit, threads: ($threads | length),
           done: ($done | length),
           held: [$threads[] | select(IN($done[]) | not)],
           no_cost_line: [$threads[] | . as $thread | select(any($lines[]; .thread == $thread) | not)],
           cost: ($lines | cost_sum),
           thread_seconds: ($lines | seconds_sum),
           model_turns: ($calls | length),
           rate_limited: ([$calls[] | select(.message.stopReason == "error" and .message.errorStatus == 429)] | length),
           input_per_minute: {uncached_per_minute: ([$rates[].uncached] | spread),
               cache_read_per_minute: ([$rates[].cache_read] | spread)},
           wall_seconds: ($ended - $started)}
        | .complete = (.done == .threads and (.no_cost_line | length) == 0)' "$scratch/lines-$1"
}
mkdir -p "$scratch/runner-data/windows" "$scratch/runner-data/agent-sessions"
printf 'run\tcommits\n' >"$out/commits.tsv"
runs='{}'
: >"$scratch/run-names"
# Run $1: one replay call of the threads in file $2, in the background as run_in_background says,
# from the tree and the ledger as they stand. The runner's standard output and error reach the
# job log as they come, and the trial keeps a copy of each to read the run from: the
# `message_end` and `extract_end` lines `ctx extract` prints, and the `ctx thread:` lines of its
# unit reads. The runner opens the pipes to the copies itself, so the trial's own output stays
# the job's, as a stop signal's report needs it.
replay_run() {
    run="$1"
    printf '%s\t%s\n' "$run" "$2" >>"$scratch/run-names"
    before="$(git --git-dir="$scratch/tree.git" rev-parse main)"
    printf '%s\n' "$before" >"$scratch/before-$run"
    : >"$scratch/lines-$run"
    : >"$scratch/errors-$run"
    mkfifo "$scratch/runner-out" "$scratch/runner-err"
    tee -a "$scratch/lines-$run" <"$scratch/runner-out" &
    tee_out=$!
    tee -a "$scratch/errors-$run" <"$scratch/runner-err" >&2 &
    tee_err=$!
    started="$(date +%s.%N)"
    run_exit=0
    # shellcheck disable=SC2016 # the child shell expands $0 and $@
    run_in_background sh -c 'exec "$@" >"$0-out" 2>"$0-err"' "$scratch/runner" \
        env CLOUD_RUN_TASK_ATTEMPT=0 CTX_INGEST_MODE=threads CTX_EXTRACT_WORKERS="$workers" \
        CTX_DATA_DIR="$scratch/runner-data" CTX_EXECUTION="trial-$run" "$runner" replay "$2" || run_exit=$?
    ended="$(date +%s.%N)"
    wait "$tee_out" || :
    wait "$tee_err" || :
    rm -f "$scratch/runner-out" "$scratch/runner-err"
    head="$(git --git-dir="$scratch/tree.git" rev-parse main)"
    commits="$(git --git-dir="$scratch/tree.git" rev-list --count "$before..$head")"
    printf '%s\t%s\n' "$run" "$commits" >>"$out/commits.tsv"
    printf '%s\n' "$head" >"$scratch/head-$run"
    if ! "$script_dir/thread-report.sh" "$scratch/lines-$run" "trial-$run" >"$out/report-$run.tsv"; then
        echo "thread-trial: run $run has an incomplete cost report" >&2; trial_status=1
    fi
    stats="$(run_stats "$run" "$2")"
    printf '%s' "$stats" | jq -r --arg run "$run" '.no_cost_line | select(length > 0)
        | "thread-trial: run \($run) has no cost line for:\n\(join("\n"))"' >&2
    if [ "$(printf '%s' "$stats" | jq '.no_cost_line | length')" -gt 0 ]; then trial_status=1; fi
    printf '%s' "$stats" | jq -r --arg run "$run" '.held | select(length > 0)
        | "thread-trial: run \($run): \(length) thread(s) held or never ended: \(join(", "))"' >&2
    runs="$(printf '%s' "$runs" | jq -c --arg run "$run" --argjson stats "$stats" '.[$run]=$stats')"
    [ "$run_exit" -eq 0 ] || { echo "thread-trial: run $run exited $run_exit" >&2; trial_status=1; }
    printf 'thread-trial: run %s %s\n' "$run" "$stats"
    print_block "report-$run.tsv"
}
trial_status=0
w_summary='{"exit":null,"cycles":0,"windows":0,"cost":null}'
w_head="$base"
cp "$scratch/map-records" "$scratch/c3-table-records"
# A jq definition: whether $status is a settled status for a record of type $type, one that ends
# the record's item, so a settling message changed it. Of the statuses the tree's record schemas
# list for each type, and the ones the extractor's status table writes (src/extract/inventory.rs),
# these are settled: a commitment `completed`, a question `answered`, a decision `decided`, any of
# them `closed` or `superseded`; a meeting `held`, `cancelled` or `unconfirmed`; a metric
# `superseded`. What `ctx open` still lists (`open`, `deferred`; a meeting `open` or `scheduled`),
# a metric `current` and a question `not_found`, a search that found nothing, are not. The C3
# subset's stop, for a record whose settling map line expects no status of its own, and the C3
# table both judge settlement by it.
settled_def() {
    # The text is a jq program, whose $names are jq's, not the shell's.
    # shellcheck disable=SC2016
    printf '%s\n' '
        def settled($type; $status):
            if $type == "commitment" then $status | IN("completed", "closed", "superseded")
            elif $type == "question" then $status | IN("answered", "closed", "superseded")
            elif $type == "decision" then $status | IN("decided", "superseded", "closed")
            elif $type == "meeting" then $status | IN("held", "cancelled", "unconfirmed")
            elif $type == "metric" then $status == "superseded"
            else $status | IN("superseded", "closed") end;'
}
resolved_messages() {
    jq -ce '.data.results
        | if type=="array" and length>0 and all(.[];.error==null and (.text|type)=="string"
            and (.records|type)=="array" and (.records|length)>0
            and all(.records[];(.pointer|type)=="string" and (.ts|type)=="string"))
          then .[].records[] else error("unread source") end'
}
# The windows control's inputs, chosen before any run writes the tree server A serves: a record's
# threads come from its citations in that tree, and the C3 subset's writes would add the threads
# its answers cite.
if [ -n "$c3" ]; then
    [ -x "$windows_root/bin/ctx" ] && [ -x "$windows_root/runner/run-cycle.sh" ] || fail 'the S1 release is missing under --windows-root'
    [ -f "$windows_root/models.yml" ] || fail 'the windows models.yml is missing under --windows-root'
    : >"$scratch/settling-pointers"
    # Every source a control record cites is read from the share through server A before any run
    # spends, and each one the share does not hold is named, and the trial stops there. Each
    # thread the record cites is read too, as the eligibility rule keeps it: a thread whose stored
    # messages the rule drops all (a commit's, say) has none to settle the record with, which the
    # trial names and goes on from.
    : >"$scratch/unread"
    while IFS= read -r record || [ -n "$record" ]; do
        [ -n "$record" ] || continue
        record_at "$scratch/tree.git" "$base" "$record" | jq -r '.cites[]' >"$scratch/cited"
        [ -s "$scratch/cited" ] || fail "no cited source in $record for the windows control"
        : >"$scratch/cited-messages"
        while IFS= read -r pointer; do
            if ! answer="$(ctx resolve --json "$pointer")" ||
                ! printf '%s' "$answer" | resolved_messages >>"$scratch/cited-messages"; then
                printf '%s cites %s\n' "$record" "$pointer" >>"$scratch/unread"
            fi
        done <"$scratch/cited"
        if ! latest="$(jq -ser 'map(.ts)|max//empty' "$scratch/cited-messages")"; then
            [ -s "$scratch/unread" ] || fail "no source time for $record"
            continue
        fi
        ctx thread --json --record "$record" | jq -er '.data.threads[].thread_key' >"$scratch/cited-keys"
        while IFS= read -r key; do
            # Judged by what it prints: a resolve that asked a source live and failed exits 1
            # with the same JSON.
            resolved="$(ctx resolve --json --thread "$key")" || :
            # No message and a count of the messages the rule drops (`dropped_messages`): the
            # share holds the thread, and the rule keeps none of it.
            if printf '%s' "$resolved" | jq -e '.data.results|type=="array" and length>0 and all(.[];.pointer!=null and .records==[] and .error==null and (.dropped_messages//0)>0)' >/dev/null 2>&1; then
                printf 'thread-trial: control thread %s of %s has no eligible messages\n' "$key" "$record"
                continue
            fi
            if ! messages="$(printf '%s' "$resolved" | resolved_messages)"; then
                printf '%s cites thread %s\n' "$record" "$key" >>"$scratch/unread"
                continue
            fi
            printf '%s\n' "$messages" | jq -r --arg latest "$latest" 'select(.ts>$latest)|.pointer' >>"$scratch/settling-pointers"
        done <"$scratch/cited-keys"
    done <"$c3"
    if [ -s "$scratch/unread" ]; then
        echo 'thread-trial: the windows control cannot read these sources from the share through server A:' >&2
        cat "$scratch/unread" >&2
        fail 'stopping before any run spends'
    fi
    cat "$scratch/map-windows" >>"$scratch/settling-pointers"
    sort -u "$scratch/settling-pointers" >"$scratch/settling-unique"
    [ -s "$scratch/settling-unique" ] || fail 'no source messages for the windows control'
    mkdir -p "$scratch/w-data/windows"
    cp "$data/sources.json" "$scratch/w-data/sources.json"
    w_windows=0
    for dir in "$data"/windows/*; do
        [ -d "$dir" ] && [ ! -L "$dir" ] && [ -f "$dir/records.jsonl" ] || continue
        found=0
        grep -lF -f "$scratch/settling-unique" "$dir/records.jsonl" >/dev/null || found=$?
        case "$found" in 0) ;; 1) continue ;; *) fail "could not inspect $dir" ;; esac
        # Each line of a window is {"source":…,"record":{"pointer":…,…}}, as the fetch writes it.
        matched=0
        jq -ne --rawfile pointers "$scratch/settling-unique" 'any(inputs;.record.pointer|IN($pointers|split("\n")[]))' "$dir/records.jsonl" || matched=$?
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
fi
# Server B serves the C3 subset and run B alike, so the subset, the stop meant to predict run B,
# sees only what run B sees: the tree at the base commit, an empty ledger, and an index of the
# share of its own, built once here in a state directory server A's index is removed from first.
# Server A's holds what it fetched live from the sources for the windows control's inputs above,
# which run B never sees.
stop_server "$pid_main"; pid_main=
rm -rf "$share_state" "$ledger"
start_server ctx "$scratch/tree.git" B 8181 "$data" "$share_state"
pid_main="$new_pid"
# The C3 subset, before the windows control and the full runs spend: run subset-B over the threads
# the reach stage named, from the base tree and an empty ledger, then run subset-C over them with
# that ledger kept. A C3 record subset-B leaves as it was or leaves in a status its settling map
# line does not expect (one not settled for its type, when the line names none), or a commit of
# subset-C, stops the trial here, so the cause is fixed before the full runs. A commit of subset-C
# for a thread subset-B held is that thread's first extraction, as a catch-up commit of run C is,
# and is counted apart. Each record's change is kept, so a stop shows what the runs wrote.
if [ -s "$scratch/subset-threads" ]; then
    rm -rf "$ledger"
    replay_run subset-B "$scratch/subset-threads"
    replay_run subset-C "$scratch/subset-threads"
    subset_b="$(cat "$scratch/head-subset-B")" subset_c="$(cat "$scratch/head-subset-C")"
    printf 'record\tstatus_base\tstatus_subset_B\tchanged_subset_B\texpected\tas_expected_subset_B\n' >"$scratch/subset.tsv"
    : >"$scratch/subset-diffs.txt"
    while IFS= read -r record || [ -n "$record" ]; do
        [ -n "$record" ] || continue
        changed=n
        git --git-dir="$scratch/tree.git" diff --quiet "$base" "$subset_b" -- "$record" || changed=y
        expected="$(awk -F '\t' -v record="$record" '$1 == record {print $2; exit}' "$scratch/expected")"
        jq -nr --arg path "$record" --argjson base "$(record_at "$scratch/tree.git" "$base" "$record")" \
            --argjson after "$(record_at "$scratch/tree.git" "$subset_b" "$record")" --arg changed "$changed" \
            --arg expected "$expected" "$(settled_def)"'
            ($after.frontmatter.status // "") as $status
            | (if $expected == "" then settled($base.frontmatter.type // ""; $status)
               else any($expected | split(",")[]; . == $status) end) as $as_expected
            | [$path, ($base.frontmatter.status // ""), $status, $changed,
               (if $expected == "" then "settled" else $expected end),
               (if $as_expected then "y" else "n" end)] | @tsv' >>"$scratch/subset.tsv"
        {
            printf '=== %s\n' "$record"
            record_diff "$record" 'subset-B base..subset-B' "$scratch/tree.git" "$base" "$subset_b"
            record_diff "$record" 'subset-C subset-B..subset-C' "$scratch/tree.git" "$subset_b" "$subset_c"
        } >>"$scratch/subset-diffs.txt"
    done <"$scratch/c3-table-records"
    for file in subset.tsv subset-diffs.txt; do
        mv "$scratch/$file" "$out/$file"
        print_block "$file"
    done
    subset_unchanged="$(awk -F '\t' 'NR > 1 && $4 == "n" {print $1}' "$out/subset.tsv")"
    subset_unexpected="$(awk -F '\t' 'NR > 1 && $6 == "n" {print $1 ":" $3}' "$out/subset.tsv")"
    git --git-dir="$scratch/tree.git" log --format='%(trailers:key=Ctx-Thread,valueonly,separator=%x2C)' \
        "$subset_b..$subset_c" >"$scratch/subset-c-threads"
    # An assignment, so a count that fails stops the trial: a here-document's would read as empty.
    subset_c_split="$(jq -Rnr --argjson runs "$runs" '[inputs | . as $thread | any($runs["subset-B"].held[]; . == $thread)]
        | "\(map(select(. | not)) | length) \(map(select(.)) | length)"' "$scratch/subset-c-threads")"
    subset_c_commits="${subset_c_split% *}" subset_catch_up="${subset_c_split#* }"
    if [ -n "$subset_unchanged" ] || [ -n "$subset_unexpected" ] || [ "$subset_c_commits" -ne 0 ]; then
        printf 'thread-trial: C3 subset: records run subset-B left as they were: %s; records it left in a status the settling map does not expect: %s; commits of run subset-C: %s, and %s more for threads run subset-B held; stopping before the windows control and the full runs spend\n' \
            "$(printf '%s' "${subset_unchanged:--}" | tr '\n' ' ')" "$(printf '%s' "${subset_unexpected:--}" | tr '\n' ' ')" \
            "$subset_c_commits" "$subset_catch_up" >&2
        write_summary
        print_block summary.json
        exit 1
    fi
fi

if [ -n "$c3" ]; then
    # The windows control starts from the same base as the replays, overlay and all.
    git clone -q --bare "$scratch/tree.git" "$scratch/w-tree.git"
    git --git-dir="$scratch/w-tree.git" update-ref refs/heads/main "$base"
    start_server "$windows_root/bin/ctx" "$scratch/w-tree.git" W 8182 "$scratch/w-data" "$scratch/state-W"
    pid_w="$new_pid"
    set --
    if [ -z "${ANTHROPIC_API_KEY:-}" ] && [ "${CTX_MODEL_TOKEN:-}" = metadata ]; then
        # W uses the archived runner, which requires a key. Only the loopback proxy
        # sees that placeholder; the gateway sees the job's identity.
        ctx model-proxy --listen 127.0.0.1:0 --upstream "$CTX_MODEL_BASE_URL" >"$scratch/model-proxy.port" &
        pid_proxy=$!
        attempts=0
        until IFS= read -r proxy_port <"$scratch/model-proxy.port"; do
            [ "$attempts" -lt 80 ] || fail 'the windows model proxy did not print a port'
            kill -0 "$pid_proxy" 2>/dev/null || fail 'the windows model proxy exited before printing a port'
            attempts=$((attempts + 1))
            sleep 0.1
        done
        case "$proxy_port" in '' | *[!0-9]*) fail 'the windows model proxy did not print a port' ;; esac
        set -- ANTHROPIC_API_KEY=ctx-model-proxy "CTX_MODEL_BASE_URL=http://127.0.0.1:$proxy_port" \
            "CTX_MODELS_FILE=$windows_root/models.yml"
    fi
    # W's exit is its end state: 0 when no window is left, 1 when windows are left, as when two
    # cycles in a row moved neither the marker nor its page. A cycle that failed and was followed
    # by one that drained the windows fails nothing; each cycle's exit is logged.
    cycles=0 stagnant=0
    while :; do
        w_pending="$(CTX_SERVER=http://127.0.0.1:8182 CTX_SERVER_AUDIENCE="${bucket:+http://127.0.0.1:8182}" "$windows_root/bin/ctx" pending --json)"
        windows_left="$(printf '%s' "$w_pending" | jq -er '.data.windows|length')"
        [ "$windows_left" -gt 0 ] || break
        for file in marker.json marker-page.json; do
            if [ -f "$scratch/w-data/$file" ]; then cp "$scratch/w-data/$file" "$scratch/$file.before"; else rm -f "$scratch/$file.before"; fi
        done
        cycles=$((cycles+1))
        cycle_exit=0
        run_in_background env "$@" HOME=/home/ctx-agent-s1 CTX_RUNNER_ROOT="$windows_root/runner" PATH="$windows_root/bin:$PATH" \
            CTX_INGEST_MODE=windows CTX_DATA_DIR="$scratch/w-data" CTX_SERVER=http://127.0.0.1:8182 \
            CTX_SERVER_AUDIENCE="${bucket:+http://127.0.0.1:8182}" CTX_EXECUTION=trial-W \
            "$windows_root/runner/run-cycle.sh" || cycle_exit=$?
        printf 'thread-trial: W cycle %s exited %s\n' "$cycles" "$cycle_exit"
        changed=0
        for file in marker.json marker-page.json; do
            if [ -f "$scratch/$file.before" ] && [ -f "$scratch/w-data/$file" ]; then
                cmp -s "$scratch/$file.before" "$scratch/w-data/$file" || changed=1
            elif [ -f "$scratch/$file.before" ] || [ -f "$scratch/w-data/$file" ]; then changed=1; fi
        done
        if [ "$changed" -eq 0 ]; then stagnant=$((stagnant+1)); else stagnant=0; fi
        if [ "$stagnant" -ge 2 ]; then
            w_pending="$(CTX_SERVER=http://127.0.0.1:8182 CTX_SERVER_AUDIENCE="${bucket:+http://127.0.0.1:8182}" "$windows_root/bin/ctx" pending --json)"
            windows_left="$(printf '%s' "$w_pending" | jq -er '.data.windows|length')"
            if [ "$windows_left" -gt 0 ]; then
                echo "thread-trial: W stopped with $windows_left windows waiting: cycles $((cycles-1)) and $cycles moved neither the marker nor the page" >&2
            fi
            break
        fi
    done
    w_exit=0
    [ "$windows_left" -eq 0 ] || w_exit=1
    w_head="$(git --git-dir="$scratch/w-tree.git" rev-parse main)"
    set -- "$scratch"/w-data/agent-sessions/*/events*.jsonl
    w_cost=null
    if [ -f "$1" ]; then
        w_cost="$(jq -Rn '[inputs|fromjson?|select(.type=="message_end" and .message.role=="assistant")] as $turns
            | if ($turns|length)>0 and all($turns[];(.message.usage.cost.total|type)=="number")
              then [$turns[].message.usage.cost.total]|add else null end' "$@")"
    fi
    w_summary="$(jq -nc --argjson exit "$w_exit" --argjson cycles "$cycles" --argjson windows "$w_windows" --argjson windows_left "$windows_left" --argjson cost "$w_cost" '{exit:$exit,cycles:$cycles,windows:$windows,windows_left:$windows_left,cost:$cost}')"
    printf 'thread-trial: W %s\n' "$w_summary"
    stop_server "$pid_w"; pid_w=
    if [ -d "$scratch/w-data/agent-sessions" ]; then
        archive_reason=
        if [ -e "$out/w-sessions" ] || [ -L "$out/w-sessions" ]; then
            archive_reason="$out/w-sessions exists"
        elif ! cp -R "$scratch/w-data/agent-sessions" "$out/w-sessions"; then
            archive_reason='the copy failed'
        elif ! (cd "$scratch/w-data/agent-sessions" && find . -type f -exec sha256sum -- {} +) >"$scratch/w-source-hashes" ||
             ! (cd "$out/w-sessions" && find . -type f -exec sha256sum -- {} +) >"$scratch/w-copy-hashes" ||
             ! sort "$scratch/w-source-hashes" >"$scratch/w-source-sorted" ||
             ! sort "$scratch/w-copy-hashes" >"$scratch/w-copy-sorted" ||
             ! cmp -s "$scratch/w-source-sorted" "$scratch/w-copy-sorted"; then
            archive_reason='the copy differs'
        fi
        if [ -n "$archive_reason" ]; then
            printf "thread-trial: W sessions not archived: %s; keeping W's state\n" "$archive_reason" >&2
        else
            w_files="$(wc -l <"$scratch/w-source-sorted")"
            w_bytes="$(find "$out/w-sessions" -type f -printf '%s\n' | awk '{n+=$1} END {printf "%.0f", n}')"
            printf 'thread-trial: begin W sessions\nsession\tevents\tbytes\n'
            for w_session in "$out"/w-sessions/*; do
                [ -d "$w_session" ] || continue
                w_events=0
                for w_event in "$w_session"/events*.jsonl; do
                    [ -f "$w_event" ] || continue
                    w_lines="$(awk 'END {print NR}' "$w_event")"
                    w_events=$((w_events + w_lines))
                done
                w_size="$(find "$w_session" -type f -printf '%s\n' | awk '{n+=$1} END {printf "%.0f", n}')"
                printf '%s\t%s\t%s\n' "${w_session##*/}" "$w_events" "$w_size"
            done
            printf 'thread-trial: end W sessions\n'
            w_avail_before="$(df -B1 --output=avail "$scratch" | awk 'NR==2 {print $1}')"
            rm -rf "$scratch/state-W" "$scratch/served-W" "$scratch/w-data/agent-sessions"
            w_avail_after="$(df -B1 --output=avail "$scratch" | awk 'NR==2 {print $1}')"
            printf 'thread-trial: W sessions archived to %s/w-sessions (%s files, %s bytes); removed state-W, served-W and w-data/agent-sessions; %s bytes freed\n' \
                "$out" "$w_files" "$w_bytes" "$((w_avail_after - w_avail_before))"
        fi
    fi
    [ "$w_exit" -eq 0 ] || trial_status=1
fi

# Run B starts from the base tree and an empty ledger. While it runs, server B only fast-forwards
# its clone to the remote, so it would keep serving the subset's commits after `main` is reset
# behind them; it is restarted instead, since a server that starts on a clone ctx made resets that
# clone to the remote (src/git.rs, clone_when_empty). Its state directory, which holds its index
# of the share and nothing a source was asked live, is kept, so the restart reads no window again.
# The ledger the subset wrote goes, so run B starts with none.
stop_server "$pid_main"; pid_main=
rm -rf "$ledger"
git --git-dir="$scratch/tree.git" update-ref refs/heads/main "$base"
start_server ctx "$scratch/tree.git" B 8181 "$data" "$share_state"
pid_main="$new_pid"
# The unit run B builds for each thread a C3 record reaches its settling message through: the
# number of messages its cap left out, read before run B.
: >"$scratch/omitted-B.tsv"
if [ -s "$scratch/subset-threads" ]; then
    while IFS= read -r key; do
        omitted=-
        if unit="$(unit_file "$key" B)"; then omitted="$(jq -r '.data.omitted // 0' "$unit")"; fi
        printf '%s\t%s\n' "$key" "$omitted" >>"$scratch/omitted-B.tsv"
    done <"$scratch/subset-threads"
fi
# Run B from the base tree and an empty ledger, run C with B's ledger kept, as production keeps it
# from one run to the next, and run Cprime with the ledger removed and B's and C's writes kept: a
# second extraction of every thread, which writes no new record when the model agrees with
# itself.
replay_run B "$scratch/threads"
git --git-dir="$scratch/tree.git" bundle create "$out/tree-B.bundle" --all
replay_run C "$scratch/threads"
rm -rf "$ledger"
replay_run Cprime "$scratch/threads"
git --git-dir="$scratch/tree.git" bundle create "$out/tree-Cprime.bundle" --all
head_b="$(cat "$scratch/head-B")" head_c="$(cat "$scratch/head-C")" head_cprime="$(cat "$scratch/head-Cprime")"
# Each path each run's commits changed, with its commit, the thread its Ctx-Thread trailer names
# and git's change status. A commit is explained when its one Ctx-Thread trailer names a thread
# of its run; commits_unexplained counts the others. Run C's catch-up commits, whose trailer names
# a thread run B held (no `extract_end` of it in B carried a window, so B wrote no ledger entry for
# it), count in none of run C's totals: run C keeps B's ledger, so it rightly extracts what B did
# not finish. Every other commit of run C counts, one with no trailer among them.
printf 'run\tcommit\tthread\tstatus\tpath\n' >"$scratch/commit-log.tsv"
while IFS="$tab" read -r run run_threads; do
    before="$(cat "$scratch/before-$run")" head="$(cat "$scratch/head-$run")"
    held_by_b=''
    [ "$run" != C ] || held_by_b="$(printf '%s' "$runs" | jq -r '.B.held // [] | join(" ")')"
    # One git log a run, and the one split of its commits: each commit goes to commits-<run>.tsv
    # with the thread its trailer names and its kind, `catch_up` when that thread is one run B
    # held (only in run C) and `counted` otherwise; each path it changed goes to the commit log,
    # and to counted-<run>.tsv when its commit is counted. The run's totals read counted-<run>.tsv
    # and the summary reads commits-C.tsv, so both take the split from here.
    git --git-dir="$scratch/tree.git" log --reverse --no-renames \
        --format='COMMIT%x09%H%x09%(trailers:key=Ctx-Thread,valueonly,separator=%x2C)' --name-status "$before..$head" |
        awk -F '\t' -v run="$run" -v held="$held_by_b" \
            -v commits="$scratch/commits-$run.tsv" -v counted="$scratch/counted-$run.tsv" '
            BEGIN {
                OFS = "\t"; printf "" > commits; printf "" > counted
                n = split(held, keys, " "); for (i = 1; i <= n; i++) catch_up[keys[i]] = 1
            }
            $1 == "COMMIT" {
                commit = $2; thread = $3; kind = (thread in catch_up) ? "catch_up" : "counted"
                print commit, thread, kind > commits; next
            }
            NF >= 2 {
                print run, commit, thread, $1, $NF
                if (kind == "counted") print run, commit, thread, $1, $NF > counted
            }' >>"$scratch/commit-log.tsv"
    # A catch-up commit's trailer names a thread run B held, which is a thread of run C too, so it
    # is always explained; the unexplained count reads every commit of the run.
    unexplained="$(awk -F '\t' 'NR==FNR {thread[$0]=1; next} NF && !($2 in thread) {print $1}' "$run_threads" "$scratch/commits-$run.tsv")"
    unexplained_count=0
    [ -z "$unexplained" ] || unexplained_count="$(printf '%s\n' "$unexplained" | awk 'END {print NR}')"
    puts="$(awk 'END {print NR}' "$scratch/counted-$run.tsv")"
    added="$(awk -F '\t' '$4 == "A" {n++} END {print n+0}' "$scratch/counted-$run.tsv")"
    runs="$(printf '%s' "$runs" | jq -c --arg run "$run" --argjson puts "$puts" --argjson added "$added" --argjson unexplained "$unexplained_count" \
        '.[$run] += {changed_puts:$puts,new_records:$added,commits_unexplained:$unexplained}')"
    if [ "$unexplained_count" -ne 0 ]; then
        printf 'thread-trial: run %s has %s commit(s) with no Ctx-Thread trailer naming a thread of the run: %s\n' \
            "$run" "$unexplained_count" "$(printf '%s' "$unexplained" | tr '\n' ' ')" >&2
        trial_status=1
    fi
done <"$scratch/run-names"
# Run C's commits by the kind the loop above gave each: a catch-up commit, of a thread run B held,
# or a second-run write, every other commit of C, one with no trailer among them. Each kind is
# listed with its commits' threads and paths; the catch-up commits' changed puts and thread keys
# are reported apart.
jq -Rn --rawfile log "$scratch/commit-log.tsv" '
    [$log | split("\n")[] | select(length > 0) | split("\t") | select(.[0] == "C")] as $rows
    | [inputs | split("\t") | {commit: .[0], thread: (.[1] // ""), catch_up: (.[2] == "catch_up")}
        | .paths = [.commit as $commit | $rows[] | select(.[1] == $commit) | .[4]]]
    | {second_run: map(select(.catch_up | not) | del(.catch_up)),
       catch_up: map(select(.catch_up) | del(.catch_up))}' "$scratch/commits-C.tsv" >"$scratch/c-writes.json"
c_commits="$(jq '.second_run | length' "$scratch/c-writes.json")"
second_run_writes="$(jq -c '.second_run' "$scratch/c-writes.json")"
catch_up_commits="$(jq '.catch_up | length' "$scratch/c-writes.json")"
catch_up_changed_puts="$(jq '[.catch_up[].paths | length] | add // 0' "$scratch/c-writes.json")"
catch_up_threads="$(jq -c '[.catch_up[].thread] | unique' "$scratch/c-writes.json")"
catch_up_writes="$(jq -c '.catch_up' "$scratch/c-writes.json")"
if [ "$catch_up_commits" -ne 0 ]; then
    printf 'thread-trial: run C made %s commit(s) for threads run B held, reported apart from its second-run writes: %s\n' \
        "$catch_up_commits" "$(printf '%s' "$catch_up_threads" | jq -r 'join(", ")')"
fi
cprime_new="$(jq -Rn '[inputs|split("\t")|select(.[0]=="Cprime" and .[3]=="A")|.[4]]' "$scratch/commit-log.tsv")"
if [ "$cprime_new" != '[]' ]; then
    printf 'thread-trial: run Cprime, with the ledger removed, added records a second run must not write: %s\n' \
        "$(printf '%s' "$cprime_new" | jq -r 'join(", ")')" >&2
    trial_status=1
fi
# Run B's join 3 misses by zone, from the two texts of the one `ctx thread:` form its unit reads
# printed, and from no other line: notes whose zone is neither in NOTES_ZONES nor a GMT or UTC
# offset, and notes whose zone gave a time that matched no event. Each message's miss counts once,
# though a unit built again (after a 409 on a linking page) prints its lines again.
printf 'zone\tnot_in_notes_zones\tno_event\n' >"$scratch/join3-misses.tsv"
jq -Rr '
    (capture("^ctx thread: (?<message>.+) join 3: zone (?<zone>[^ ]+) not in NOTES_ZONES$") | . + {miss: "table"}),
    (capture("^ctx thread: (?<message>.+) join 3: no event for zone (?<zone>[^ ]+)$") | . + {miss: "event"})
    | [.message, .zone, .miss] | @tsv' "$scratch/errors-B" | sort -u |
    awk -F '\t' 'BEGIN {OFS="\t"} {if (!($2 in seen)) {seen[$2]=1; order[++n]=$2} count[$2 FS $3]++}
        END {for (i=1; i<=n; i++) print order[i], count[order[i] FS "table"]+0, count[order[i] FS "event"]+0}' |
    sort >>"$scratch/join3-misses.tsv"
join3_misses="$(jq -Rn '[inputs | split("\t")] | .[1:] | map({key: .[0], value: {not_in_notes_zones: (.[1] | tonumber), no_event: (.[2] | tonumber)}}) | from_entries' "$scratch/join3-misses.tsv")"
for file in commit-log.tsv join3-misses.tsv; do
    mv "$scratch/$file" "$out/$file"
    print_block "$file"
done
write_summary
print_block summary.json
# Complete the record table before publishing it.
printf 'path\tstatus_base\tstatus_after_W\tstatus_after_B\tstatus_after_C\tchanged_W\tchanged_B\tchanged_C\n' >"$scratch/records.tsv"
: >"$scratch/diff-paths"
if [ -n "$records" ]; then
    while IFS= read -r record || [ -n "$record" ]; do
        [ -n "$record" ] || continue
        printf '%s\n' "$record" >>"$scratch/diff-paths"
        original="$(record_at "$scratch/tree.git" "$base" "$record")"
        after_b="$(record_at "$scratch/tree.git" "$head_b" "$record")"
        after_c="$(record_at "$scratch/tree.git" "$head_c" "$record")"
        w_status=- changed_w=-
        if [ -n "$c3" ]; then
            after_w="$(record_at "$scratch/w-tree.git" "$w_head" "$record")"
            w_status="$(printf '%s' "$after_w" | jq -r '.frontmatter.status//""')"
            changed_w=n
            git --git-dir="$scratch/w-tree.git" diff --quiet "$base" "$w_head" -- "$record" || changed_w=y
        fi
        changed_b=n changed_c=n
        git --git-dir="$scratch/tree.git" diff --quiet "$base" "$head_b" -- "$record" || changed_b=y
        git --git-dir="$scratch/tree.git" diff --quiet "$head_b" "$head_c" -- "$record" || changed_c=y
        jq -nr --arg path "$record" --argjson base "$original" --arg w "$w_status" --argjson b "$after_b" --argjson c "$after_c" \
            --arg cw "$changed_w" --arg cb "$changed_b" --arg cc "$changed_c" \
            '[$path,($base.frontmatter.status//""),$w,($b.frontmatter.status//""),($c.frontmatter.status//""),$cw,$cb,$cc]|@tsv' >>"$scratch/records.tsv"
    done <"$records"
fi
mv "$scratch/records.tsv" "$out/records.tsv"
print_block records.tsv
git --git-dir="$scratch/tree.git" diff --name-only "$head_b" "$head_cprime" >"$scratch/c-diff-paths"
while IFS= read -r record || [ -n "$record" ]; do
    [ -n "$record" ] || continue
    grep -Fxq -- "$record" "$scratch/diff-paths" || printf '%s\n' "$record" >>"$scratch/diff-paths"
done <"$scratch/c-diff-paths"
: >"$scratch/record-diffs.txt"
while IFS= read -r record || [ -n "$record" ]; do
    [ -n "$record" ] || continue
    {
        printf '=== %s\n' "$record"
        if [ -z "$c3" ]; then printf '%s W base..W\n(not run)\n' '---'
        else record_diff "$record" 'W base..W' "$scratch/w-tree.git" "$base" "$w_head"; fi
        record_diff "$record" 'B base..B' "$scratch/tree.git" "$base" "$head_b"
        record_diff "$record" 'C B..C' "$scratch/tree.git" "$head_b" "$head_c"
        record_diff "$record" 'Cprime C..Cprime' "$scratch/tree.git" "$head_c" "$head_cprime"
    } >>"$scratch/record-diffs.txt"
done <"$scratch/diff-paths"
mv "$scratch/record-diffs.txt" "$out/record-diffs.txt"
print_block record-diffs.txt
# This table is mechanical evidence for a reader, not a judgment of whether an update is correct.
# verdict_B is the trace run B's extraction left on the record: for each run-B commit that changed
# it, the thread its Ctx-Thread trailer names and the record's status after it. omitted_B is the
# most messages the cap left out of the unit of a thread the record reaches its settling message
# through, as run B built it; held_B is y when such a thread did not end in run B's own lines.
printf 'record\ttype\tstatus_base\tstatus_W\tchanged_W\tsettled_status_W\tcites_settling_W\tcontrol\tstatus_B\tchanged_B\tsettled_status_B\tcites_settling_B\tverdict_B\tomitted_B\theld_B\tstatus_C\tchanged_C\ttreatment\n' >"$scratch/c3.tsv"
windows_left="$(printf '%s' "$w_summary" | jq -r '.windows_left // 0')"
while IFS= read -r record || [ -n "$record" ]; do
    [ -n "$record" ] || continue
    original="$(record_at "$scratch/tree.git" "$base" "$record")"
    after_b="$(record_at "$scratch/tree.git" "$head_b" "$record")"
    after_c="$(record_at "$scratch/tree.git" "$head_c" "$record")"
    after_w="$original" w_run=n changed_w=-
    if [ -n "$c3" ]; then
        after_w="$(record_at "$scratch/w-tree.git" "$w_head" "$record")"
        w_run=y changed_w=n
        git --git-dir="$scratch/w-tree.git" diff --quiet "$base" "$w_head" -- "$record" || changed_w=y
    fi
    changed_b=n changed_c=n
    git --git-dir="$scratch/tree.git" diff --quiet "$base" "$head_b" -- "$record" || changed_b=y
    git --git-dir="$scratch/tree.git" diff --quiet "$head_b" "$head_c" -- "$record" || changed_c=y
    pointers="$(jq -Rnc --arg record "$record" '[inputs|split("\t")|select(.[0]==$record)|.[1]]' "$scratch/map")"
    verdict=
    while IFS="$tab" read -r commit thread status; do
        [ -n "$commit" ] || continue
        if [ "$status" = D ]; then after=removed
        else after="$(record_at "$scratch/tree.git" "$commit" "$record" | jq -r '.frontmatter.status // "-"')"; fi
        verdict="${verdict:+$verdict;}$thread:$after"
    done <<EOF
$(awk -F '\t' -v record="$record" 'BEGIN {OFS="\t"} NR > 1 && $1 == "B" && $5 == record {print $2, ($3 == "" ? "-" : $3), $4}' "$out/commit-log.tsv")
EOF
    explained_b="$(awk -F '\t' -v record="$record" 'NR==FNR {thread[$0]=1; next} FNR > 1 && $1 == "B" && $5 == record && ($3 in thread) {n++} END {print n+0}' "$scratch/threads" "$out/commit-log.tsv")"
    held=- omitted_b=-
    if awk -F '\t' -v record="$record" '$1 == record {found=1} END {exit !found}' "$scratch/reach-threads.tsv"; then
        held="$(awk -F '\t' -v record="$record" '$1 == record {print $2}' "$scratch/reach-threads.tsv" | sort -u |
            jq -Rnr --argjson runs "$runs" '[inputs] | if any(.[]; . as $key | any($runs.B.held[]; . == $key)) then "y" else "n" end')"
        omitted_b="$(awk -F '\t' 'NR==FNR {if ($1 == record) via[$2]=1; next} ($1 in via) {print $2}' record="$record" "$scratch/reach-threads.tsv" "$scratch/omitted-B.tsv" |
            jq -Rsr 'split("\n") | map(select(length > 0)) | if length == 0 or any(.[]; . == "-") then "-" else map(tonumber) | max | tostring end')"
    fi
    jq -nr --arg path "$record" --argjson base "$original" --argjson w "$after_w" \
        --argjson b "$after_b" --argjson c "$after_c" --argjson pointers "$pointers" \
        --arg w_run "$w_run" --argjson windows_left "$windows_left" --arg cw "$changed_w" \
        --arg cb "$changed_b" --arg cc "$changed_c" --arg verdict "${verdict:--}" \
        --arg omitted "$omitted_b" --arg held "$held" --argjson explained "$explained_b" "$(settled_def)"'
        def overlap($left;$right): any($left[]; . as $pointer | ($right|index($pointer))!=null);
        def yn: if . then "y" else "n" end;
        ($base.frontmatter.type // "") as $type
        | ($base.frontmatter.status // "") as $base_status
        | ($w.frontmatter.status // "") as $w_status
        | ($b.frontmatter.status // "") as $b_status
        | (if $w_run=="y" then (($w_status!=$base_status and settled($type;$w_status))|yn) else "-" end) as $w_settled
        | (if $w_run=="y" then (overlap(($w.cites-$base.cites);$pointers)|yn) else "-" end) as $w_cites
        | (($b_status!=$base_status and settled($type;$b_status))|yn) as $b_settled
        | (if overlap(($b.cites-$base.cites);$pointers) then "added"
           elif overlap($base.cites;$pointers) then "already" else "n" end) as $b_cites
        | (if $w_run!="y" then "not-run"
           elif $windows_left>0 then "unknown"
           elif $w_settled=="y" or $w_cites=="y" then "broken" else "held" end) as $control
        | [$path,$type,$base_status,(if $w_run=="y" then $w_status else "-" end),$cw,$w_settled,$w_cites,$control,
           $b_status,$cb,$b_settled,$b_cites,$verdict,$omitted,$held,($c.frontmatter.status // ""),$cc,
           (if $cb=="y" and $explained>0 then "candidate" else "fail" end)] | @tsv' >>"$scratch/c3.tsv"
done <"$scratch/c3-table-records"
mv "$scratch/c3.tsv" "$out/c3.tsv"
print_block c3.tsv
awk -F '\t' 'NR>1 {n++; if ($8=="held") held++; if ($8=="broken") broken++; if ($8=="unknown" || $8=="not-run") unknown++; if ($18=="candidate") candidates++} END {print n+0,held+0,candidates+0,broken+0,unknown+0}' "$out/c3.tsv" >"$scratch/c3-counts"
read -r c3_total c3_held c3_candidates c3_broken c3_unknown <"$scratch/c3-counts"
c3_unreachable="$(jq -Rn '[inputs|split("\t")] | .[1:] | group_by(.[0]) | [ .[] | select(all(.[]; .[7] | startswith("none:"))) ] | length' "$out/settling.tsv")"
if [ "$c3_candidates" -ne "$c3_total" ] || [ "$c3_broken" -ne 0 ] || [ "$c_commits" -ne 0 ] || [ "$c3_unreachable" -ne 0 ]; then c3_verdict=FAIL
elif [ "$c3_total" -eq 0 ] || [ "$c3_unknown" -ne 0 ]; then c3_verdict=UNKNOWN
else c3_verdict=PASS; fi
reach_run="$(printf '%s' "$reach_control" | jq -r 'if .run then "run" else "not run" end')"
printf 'thread-trial: C3 mechanical %s: control held %s/%s, treatment candidates %s/%s, second-run commits %s, records with no reachable settling message %s, reach control: %s\n' \
    "$c3_verdict" "$c3_held" "$c3_total" "$c3_candidates" "$c3_total" "$c_commits" "$c3_unreachable" "$reach_run"

# The windows the projection counts: each dated from --project-from up to --project-to, for the
# daily inflow, and each after the marker, for the backlog. No other window's delta is read.
: >"$scratch/windows.jsonl"
marker="$(if [ -f "$data/marker.json" ]; then jq -er '.window//""' "$data/marker.json"; fi)"
for dir in "$data"/windows/*; do
    [ -d "$dir" ] && [ ! -L "$dir" ] && [ -f "$dir/records.jsonl" ] || continue
    window="${dir##*/}"
    date="$(window_date "$window")" || fail "cannot date window $window"
    awk -v date="$date" -v from="$project_from" -v to="$project_to" -v window="$window" -v marker="$marker" \
        'BEGIN { exit !((date >= from && date < to) || window > marker) }' || continue
    ctx --json delta --window "$window" --threads | jq -ce --arg window "$window" --arg date "$date" '
        .data
        | (reduce .threads[] as $thread ({};reduce $thread.new_pointers[] as $pointer (.;.[$pointer]=$thread.thread_key))) as $keys
        | if all(.new_messages[];$keys[.pointer]!=null) then
            {window:$window,date:$date,new_messages:(.new_messages|length),
                threads:([.threads[].thread_key]|unique|length),
                pairs:[.new_messages[]|{pointer,thread_key:$keys[.pointer]}]}
          else error("message missing from thread view") end' >>"$scratch/windows.jsonl"
done
# Run B's readings for C5: its cost and model seconds per thread from its message_end lines, the
# cost a day at the daily inflow, and its throughput as the threads it finished (an `extract_end`
# line that carries a window) an hour of its wall time.
jq -sn --slurpfile summary "$out/summary.json" --slurpfile windows "$scratch/windows.jsonl" --arg marker "$marker" --arg from "$project_from" --arg to "$project_to" --arg snapshot_at "$snapshot_at" '
    (reduce ($windows[]|select(.date>=$from and .date<$to)) as $w ({};.[$w.date].new_messages=(.[$w.date].new_messages//0)+$w.new_messages|.[$w.date].threads=(.[$w.date].threads//0)+$w.threads)) as $daily
    | ([$daily[].threads]|if length>0 then add/length else null end) as $mean
    | [$windows[]|select(.window>$marker)|.pairs[].thread_key] as $backlog
    | ([range(0;$backlog|length;500) as $i|$backlog[$i:$i+500]|unique|length]|add//0) as $pairs
    | $summary[0].runs.B as $b
    | (if $b.threads>0 and $b.cost!=null then $b.cost/$b.threads else null end) as $cost
    | (if $b.threads>0 and $b.thread_seconds!=null then $b.thread_seconds/$b.threads else null end) as $seconds
    | (if $b.wall_seconds>0 then $b.done/($b.wall_seconds/3600) else null end) as $throughput
    | (if $mean==null then null else $mean/24 end) as $inflow
    | {snapshot_at:$snapshot_at,per_day:$daily,backlog_pairs:$pairs,cost_per_thread:$cost,model_seconds_per_thread:$seconds,
        cost_per_day:(if $cost==null or $mean==null then null else $cost*$mean end),
        cost_complete:(($b.complete // false) and $b.cost != null),
        throughput_threads_per_hour:$throughput,inflow_threads_per_hour:$inflow,drain_hours:(if $throughput==null or $inflow==null or $throughput<=$inflow then null else $pairs/($throughput-$inflow) end)}' >"$out/projection.json"
print_block projection.json
cleanup
trap - EXIT
exit "$trial_status"
