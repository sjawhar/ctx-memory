# shellcheck shell=bash disable=SC2154
# The judge's calibration (evals/README.md, "The judge"), which scripts/eval sources: the check of
# a calibration set, the report of the verdicts the judge gave one, and the two judge lines the
# report and the summary print. It uses scripts/eval's $evals, die and judge_cost.

# Stops the eval unless file $1 is a calibration set of the judge whose settings are $2: one item
# a line, {id, case, claim, text, label}, each id once, each claim a sentence on one line without
# a tab, and each label asserts, denies or absent; and one that a judge giving one verdict to every
# item fails. A judge that always asserts agrees with the asserts items, one that never asserts
# with the rest, so neither share may reach the min_agreement the settings pin.
check_calibration_set() {
    local problem
    [ -f "$1" ] || die "cannot read the calibration set $1"
    problem="$(jq -Rrn --argjson settings "$2" '
        [inputs] | to_entries | map(select(.value | test("^[[:space:]]*$") | not)) as $lines
        | ($lines | map(.value | try fromjson catch null)) as $items
        | ($items | length) as $n
        | ([$items[] | select(.label? == "asserts")] | length) as $asserts
        | $settings.min_agreement as $min
        | if ($lines | length) == 0 then "holds no item"
          else first(($lines[] | (.key + 1) as $n | .value | (try fromjson catch null) as $item
                | select(($item | type) != "object"
                    or any($item.id, $item.case, $item.claim, $item.text, $item.label; type != "string")
                    or ($item.id | test("^[^\t\r\n]*[^[:space:]][^\t\r\n]*$") | not)
                    or ($item.claim | test("^[^\t\r\n]*[^[:space:]][^\t\r\n]*$") | not)
                    or ($item.label | IN("asserts", "denies", "absent") | not))
                | "line \($n) is not {id, case, claim, text, label}, with an id and a claim each on one line, and a label of asserts, denies or absent: \(.[0:200])"),
              ($items | map(.id) | group_by(.)[] | select(length > 1) | "names item \(.[0]) twice"),
              (if $asserts / $n >= $min then "lets a judge that always asserts agree with \($asserts) of its \($n) items, at or above the min_agreement \($min) the judge pins: it needs more items labelled denies or absent" else empty end),
              (if ($n - $asserts) / $n >= $min then "lets a judge that never asserts agree with \($n - $asserts) of its \($n) items, at or above the min_agreement \($min) the judge pins: it needs more items labelled asserts" else empty end)
              ) // "" end' "$1")" ||
        die "cannot read the calibration set $1"
    [ -z "$problem" ] || die "the calibration set $1 $problem"
}

# The two judge lines of calibration summary $1 (calibration.json): the agreement, as C-eval
# names it, and its interval, prompt and cost. When $2, the number of calibrations summarised, is
# more than one, the interval line says its cost is the one shard's whose agreement it shows.
judge_lines() {
    local fields model sha agreed n cost lo hi
    fields="$(jq -r '[.model, .prompt_sha256[0:12], .agreed, .n, .cost] | @tsv' "$1")" || return 1
    IFS=$'\t' read -r model sha agreed n cost <<<"$fields"
    read -r lo hi < <(awk -v x="$agreed" -v n="$n" -f "$evals/stats.awk" </dev/null) || return 1
    awk -v model="$model" -v sha="$sha" -v a="$agreed" -v n="$n" -v cost="$cost" -v lo="$lo" -v hi="$hi" \
        -v shards="${2:-1}" 'BEGIN {
        printf "eval: judge %s: agreement %.3f on %d labelled assertions and denials\n", model, a / n, n
        printf "eval: judge agreement 95%% interval %s\342\200\223%s, prompt %s, calibration $%.6f%s\n", lo, hi, sha, cost, (shards > 1 ? " in the shard of lowest agreement" : "")
    }'
}

# The judge's calibration report: the verdicts $1 the judge (settings $2) gave a calibration set.
# Agreement is binary: a verdict agrees with its label when both are asserts or neither is, so an
# absent label counts as a denial. It prints a line for each item that disagrees, writes the
# summary $3 (calibration.json: model, prompt_sha256, agreed, n, cost, calls, min_agreement), and
# prints the two judge lines. It answers 1 when an item has no verdict or a call no cost, so the
# calibration is incomplete, and 3 when the agreement is below judge.json's min_agreement.
calibration_report() {
    local counts n agree none cost calls unknown
    jq -r 'if .verdict == null then "eval: judge calibration \(.id): no verdict: \(.reason)"
        elif (.verdict == "asserts") != (.label == "asserts") then "eval: judge calibration \(.id): want \(.label), got \(.verdict)"
        else empty end' "$1" || return 2
    counts="$(jq -rs '"\(length) \(map(select(.verdict != null and ((.verdict == "asserts") == (.label == "asserts")))) | length) \(map(select(.verdict == null)) | length)"' "$1")" ||
        return 2
    read -r n agree none <<<"$counts"
    counts="$(judge_cost "$1")" || return 2
    read -r cost calls unknown <<<"$counts"
    if [ "$none" -gt 0 ]; then
        echo "eval: judge calibration incomplete: $none of $n items have no verdict, so no agreement"
        return 1
    fi
    if [ "$unknown" -gt 0 ]; then
        echo "eval: judge calibration incomplete: the calls of $unknown items carried no cost, so its cost is unknown"
        return 1
    fi
    jq -n --argjson settings "$2" --argjson agreed "$agree" --argjson n "$n" --argjson cost "$cost" --argjson calls "$calls" \
        '{model: $settings.model, prompt_sha256: $settings.prompt_sha256, agreed: $agreed, n: $n, cost: $cost,
          calls: $calls, min_agreement: $settings.min_agreement}' >"$3" || return 2
    judge_lines "$3" || return 2
    if ! jq -e '.agreed / .n >= .min_agreement' "$3" >/dev/null; then
        jq -r '"eval: judge calibration failed: agreement \(.agreed) of \(.n) is below the min_agreement \(.min_agreement) judge.json pins, so its verdicts cannot score a run"' "$3"
        return 3
    fi
}
