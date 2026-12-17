# shellcheck shell=bash disable=SC2154
# The summary of an eval's out directories (evals/README.md, "What scripts/eval prints"), which
# scripts/eval sources after evals/calibration.sh: `summarize` reads each directory's plan.json,
# runs.tsv, retries.tsv, calibration.json, unswept.tsv and runs' run.json, and prints the cost line
# and the summary lines. It uses scripts/eval's $evals and die, and calibration.sh's judge_lines.

# The cost line and the summary lines of out directories $@, once each holds every run its
# plan.json asked for, once, and the plans agree on k, the engine, the image (and the server image
# an --image run pairs it with), the model and the
# judge and share no case. A plan.json, runs.tsv or retries.tsv line that is not as `run` writes it
# stops it. A case is in one plan, so in one unit. Each directory whose plan names a judge holds
# its calibration.json, of that judge, with the min_agreement it pins and an agreement at or above
# it; the calibrations of all the directories ran one model and one prompt, and the judge lines are
# those of the lowest agreement among them. With more than one, the cost line sums them "across N
# shards" and the interval line gives the one shard's cost. Each planned run's directory holds its
# run.json, with the thread keys by which its case is joined into units.
summarize() {
    local dir rows problem calibrations calibration lowest judged shards cases_json recorded units_json file id n unswept
    for dir in "$@"; do
        [ -f "$dir/plan.json" ] && [ -f "$dir/runs.tsv" ] || die "$dir has no plan.json or runs.tsv: not an out directory of scripts/eval run"
    done
    if ! problem="$(for dir in "$@"; do jq -c --rawfile runs "$dir/runs.tsv" --arg dir "$dir" '
            if (.ids | type) == "array" and all(.ids[]; type == "string")
                and (.k | type) == "number" and .k >= 1 and .k == (.k | floor)
                and (.engine | IN("replay", "windows")) and all(.image, .model; type == "string")
                and (.server_image == null or (.server_image | type) == "string")
                and ((.cases | type) == "array") and ((.cases | map(.id) | sort) == (.ids | sort))
                and (.judge == null or (.judge | type) == "object")
            then {dir: $dir, ids, k, engine, model, judge,
                  image: (.image + (if .server_image == null then "" else " with server image \(.server_image)" end)),
                  rows: [$runs | split("\n")[] | select(length > 0) | split("\t") | {id: .[0], n: .[1]}]}
            else error("\($dir)/plan.json is not as scripts/eval run writes it") end' "$dir/plan.json" || exit 1
        done | jq -rs '
            # Runs, each `<case>\t<run>`, as a refusal names them.
            def named: map(sub("\t"; " run ")) | join(", ");
            ([.[].k] | unique) as $ks | ([.[].engine] | unique) as $engines
            | ([.[].image] | unique) as $images | ([.[].model] | unique) as $models
            | ([.[].judge | select(. != null)] | unique) as $judges
            | ([.[].ids[]] | group_by(.) | map(select(length > 1) | .[0])) as $twice
            | if ($ks | length) != 1 then "the out directories ask for different k: \($ks | map(tostring) | join(", "))"
              elif ($engines | length) != 1 then "the out directories ran different engines: \($engines | join(", "))"
              elif ($images | length) != 1 then "the out directories ran different images: \($images | join(", "))"
              elif ($models | length) != 1 then "the out directories ran different models: \($models | map(if . == "" then "(named by the image)" else . end) | join(", "))"
              elif ($judges | length) > 1 then "the out directories ran different judges: \($judges | map("\(.model) (prompt \(.prompt_sha256 // "" | .[0:12]))") | join(", "))"
              elif ($twice | length) > 0 then "a case is in more than one out directory: \($twice | join(" "))"
              else first(.[] | . as $d
                | ([$d.ids[] as $id | range(1; $d.k + 1) | "\($id)\t\(.)"] | sort) as $want
                | ([$d.rows[] | "\(.id)\t\(.n)"] | sort) as $got
                | select($want != $got)
                # As many runs as the plan asks for can still be the wrong ones: name what differs.
                | ($got | group_by(.) | map(select(length > 1) | .[0])) as $twice
                | "\($d.dir) does not hold each run its plan.json asks for (\($d.ids | length) cases, k=\($d.k)) once: \([
                    if ($want - $got) != [] then "it lacks \($want - $got | named)" else empty end,
                    if ($got - $want) != [] then "its plan does not ask for \($got - $want | named)" else empty end,
                    if $twice != [] then "it holds \($twice | named) twice" else empty end
                  ] | join("; "))"
                ) // "" end')"; then
        die 'cannot read the out directories'"'"' plan.json and runs.tsv'
    fi
    [ -z "$problem" ] || die "$problem"
    rows="$(for dir in "$@"; do cat "$dir/runs.tsv"; done | sed '/^$/d')"
    [ -n "$rows" ] || die 'no run to summarise'
    # Each out directory's calibration of the judge, as `run` saved it: of the judge its plan
    # names, with the min_agreement that judge pins, and at or above it. A plan that names a judge
    # calibrated one. A calibration it refuses is a line {problem}, which stops it with one plain
    # line; one it cannot read at all stops it as unreadable.
    calibrations="$(for dir in "$@"; do
        judged="$(jq -r '.judge != null' "$dir/plan.json")" || exit 1
        if [ -f "$dir/calibration.json" ]; then
            jq -c --arg dir "$dir" --slurpfile plan "$dir/plan.json" '
                $plan[0].judge as $judge
                | if type == "object" and all(.model, .prompt_sha256; type == "string")
                    and all(.agreed, .n, .cost, .calls, .min_agreement; type == "number") and .n > 0 and .agreed >= 0 and .agreed <= .n
                    and .min_agreement >= 0 and .min_agreement <= 1
                then if $judge == null then {problem: "\($dir)/calibration.json calibrated a judge its plan.json does not name"}
                     elif $judge.model != .model or $judge.prompt_sha256 != .prompt_sha256 then
                       {problem: "\($dir)/calibration.json calibrated \(.model) (prompt \(.prompt_sha256[0:12])), not the judge its plan.json names"}
                     elif $judge.min_agreement != .min_agreement then
                       {problem: "\($dir)/calibration.json holds min_agreement \(.min_agreement), not the \($judge.min_agreement) its plan.json'"'"'s judge pins"}
                     elif .agreed / .n < .min_agreement then
                       {problem: "\($dir)/calibration.json agreed with \(.agreed) of \(.n) items (\(.agreed / .n * 1000 | round / 1000)), below the min_agreement \(.min_agreement) its judge pins, so its verdicts cannot score a run"}
                     else {dir: $dir} + . end
                else {problem: "\($dir)/calibration.json is not as scripts/eval run writes it"} end' "$dir/calibration.json" || exit 1
        elif [ "$judged" = true ]; then
            jq -nc --arg dir "$dir" \
                '{problem: "\($dir) names a judge but holds no calibration.json, so how far its judge agreed with labels is unknown"}'
        fi
    done)" || die 'cannot read the out directories'"'"' calibrations'
    problem="$(printf '%s\n' "$calibrations" | jq -rs 'first(.[] | .problem // empty) // ""')" ||
        die 'cannot read the out directories'"'"' calibrations'
    [ -z "$problem" ] || die "$problem"
    calibration='0 0 0' lowest='' shards=0
    if [ -n "$calibrations" ]; then
        problem="$(printf '%s\n' "$calibrations" | jq -rs '
            ([.[].model] | unique) as $models | ([.[].prompt_sha256] | unique) as $prompts
            | if ($models | length) > 1 then "the out directories calibrated different judge models: \($models | join(", "))"
              elif ($prompts | length) > 1 then "the out directories calibrated different judge prompts: \($prompts | map(.[0:12]) | join(", "))"
              else "" end')" || die 'cannot read the out directories'"'"' calibrations'
        [ -z "$problem" ] || die "$problem"
        calibration="$(printf '%s\n' "$calibrations" | jq -rs '"\(map(.cost) | add) \(map(.calls) | add) \(length)"')" ||
            die 'cannot read the out directories'"'"' calibrations'
        shards="${calibration##* }"
        lowest="$(mktemp)"
        printf '%s\n' "$calibrations" | jq -s 'min_by(.agreed / .n)' >"$lowest" ||
            die 'cannot read the out directories'"'"' calibrations'
    fi
    # The thread keys of each planned run: run.json's thread_keys, as evals/run-case.sh writes them
    # under either engine, a non-empty list of strings. A planned run whose directory holds no such
    # run.json stops it, naming the case and the run, since its case's units are unknown: summarise
    # again with each run's directory, from an image whose ctx has `thread`.
    recorded="$(for dir in "$@"; do
        jq -r --arg dir "$dir" '.k as $k | .ids[] as $id | range(1; $k + 1) | "\($dir)\t\($id)\t\(.)"' \
            "$dir/plan.json" || exit 1
    done | while IFS=$'\t' read -r dir id n; do
        file="$dir/runs/$id/$n/run.json"
        if [ ! -f "$file" ]; then
            jq -nc --arg why "case $id run $n: $dir/runs/$id/$n holds no run.json, so its thread keys, and so the units, are unknown: summarise with each run's directory" \
                '{problem: $why}'
        else
            jq -c --arg id "$id" --arg why "case $id run $n: $file holds no thread_keys as evals/run-case.sh writes them, so its thread keys, and so the units, are unknown" '
                if type == "object" and (.thread_keys | type) == "array" and (.thread_keys | length) > 0
                    and all(.thread_keys[]; type == "string")
                then {id: $id, keys: .thread_keys} else {problem: $why} end' "$file" 2>/dev/null ||
                jq -nc --arg why "case $id run $n: cannot read $file, so its thread keys, and so the units, are unknown" '{problem: $why}'
        fi
    done | jq -sc .)" || die 'cannot read the thread keys the runs recorded'
    problem="$(jq -r 'first(.[] | .problem // empty) // ""' <<<"$recorded")" ||
        die 'cannot read the thread keys the runs recorded'
    [ -z "$problem" ] || die "$problem"
    # The units: the join (evals/units.jq) over the cases of every out directory at once, so one
    # run and the same runs summarised as shards answer alike. Each case is joined by the unit its
    # labels.json names and by the thread keys its runs recorded.
    cases_json="$(for dir in "$@"; do jq -c '.cases' "$dir/plan.json"; done | jq -sc 'add')" ||
        die 'cannot read the out directories'"'"' cases'
    units_json="$(jq -nc -L "$evals" --argjson cases "$cases_json" --argjson recorded "$recorded" \
        'include "units"; units(with_thread_keys($cases; $recorded))')" ||
        die 'cannot read the out directories'"'"' cases'
    # runs.tsv's and retries.tsv's judge columns trail the others: a line written before the judge
    # existed lacks them, and spent nothing on it.
    {
        printf '%s\n' "$rows" | sed 's/^/run\t/'
        for dir in "$@"; do [ ! -f "$dir/retries.tsv" ] || sed '/^$/d; s/^/retry\t/' "$dir/retries.tsv"; done
    } | awk -F '\t' -v calibration="$calibration" '
        function bad(file) {print "eval: cannot read a line of " file ": " substr($0, index($0, "\t") + 1) > "/dev/stderr"; failed = 1; exit 1}
        $1 == "run" && ((NF != 10 && NF != 12 && NF != 13) || ($5 != "unknown" && $5 !~ /^[0-9]+([.][0-9]+)?$/) || $6 !~ /^[0-9]+$/ || $7 !~ /^[0-9]+$/ \
            || (NF >= 12 && (($11 != "unknown" && $11 !~ /^[0-9]+([.][0-9]+)?$/) || $12 !~ /^[0-9]+$/)) \
            || (NF == 13 && $13 !~ /^[0-9]+$/)) {bad("runs.tsv")}
        $1 == "retry" && ((NF != 7 && NF != 9) || $5 !~ /^[0-9]+([.][0-9]+)?$/ || $6 !~ /^[0-9]+$/ || $7 !~ /^[0-9]+$/ \
            || (NF == 9 && (($8 != "unknown" && $8 !~ /^[0-9]+([.][0-9]+)?$/) || $9 !~ /^[0-9]+$/))) {bad("retries.tsv")}
        $1 == "retry" {rn++; rs += $5; if ($6 == 0) ru++; if (NF == 9) {if ($8 == "unknown") ju++; else rs += $8}; next}
        $5 == "unknown" {u++} {n++; turns += $6; nocost += $7; if ($5 != "unknown") s += $5}
        $1 == "run" && NF >= 12 {jc += $12; if ($11 == "unknown") ju++; else js += $11}
        END {
            if (failed) exit 1
            split(calibration, c, " ")
            printf "eval: cost $%.6f over %d runs ($%.6f a run), %d turns, %d turns with no cost, %d runs with no cost line; judge $%.6f in %d calls%s, $%.6f a run (calibration $%.6f in %d calls%s); $%.6f more in %d retried attempts, %d with no cost line; total $%.6f\n", s, n, s / n, turns, nocost, u + 0, js, jc + 0, (ju ? sprintf(", %d judgements with no cost", ju) : ""), js / n, c[1], c[2], (c[3] > 1 ? sprintf(" across %d shards", c[3]) : ""), rs, rn + 0, ru + 0, s + js + c[1] + rs
        }'
    # The sessions the eval could not read once their sentinel was gone (kill_members in
    # scripts/eval): what they left was not ended, and may have run on and spent what no cost here
    # counts, so such an eval is no clean one: its summary names them, and summarize returns 1
    # once it is printed, so `run` and `summarize` exit 1, as an incomplete eval does.
    unswept="$(for dir in "$@"; do [ ! -f "$dir/unswept.tsv" ] || cut -f1 "$dir/unswept.tsv"; done)"
    if [ -n "$unswept" ]; then
        printf 'eval: unswept: %s session(s) could not be read once their sentinel was gone, so what they left may have run on and spent what the cost line does not count: %s\n' \
            "$(printf '%s\n' "$unswept" | wc -l | tr -d ' ')" "$(printf '%s\n' "$unswept" | paste -sd, - | sed 's/,/, /g')"
    fi
    # The judge lines go between the per-run line and the units line.
    judged=''
    if [ -n "$lowest" ]; then
        judged="$(judge_lines "$lowest" "$shards")" || die 'cannot read the out directories'"'"' calibrations'
        rm -f -- "$lowest"
    fi
    # Each run with its case's unit and the writes the fixture refused of it; a line written before
    # that column existed refused none.
    printf '%s\n' "$rows" |
        awk -F '\t' -v OFS='\t' 'FILENAME == ARGV[1] {unit[$1] = $2; next} {print $1, $2, $3, unit[$1], (NF >= 12 ? $12 : 0)}' \
            <(jq -r 'to_entries[] | "\(.key)\t\(.value)"' <<<"$units_json") - |
        EVAL_JUDGE_LINES="$judged" awk -F '\t' -f "$evals/stats.awk"
    [ -z "$unswept" ] || return 1
}
