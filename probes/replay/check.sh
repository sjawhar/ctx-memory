#!/bin/sh
set -eu

if [ "$#" -ne 2 ]; then
    echo 'replay-probe: FAIL expected <out> <expect>'
    exit 1
fi
out="$1" expect="$2"
for file in "$expect" "$out/records.tsv" "$out/c3.tsv" "$out/summary.json"; do
    if [ ! -f "$file" ]; then
        printf 'replay-probe: FAIL cannot read %s\n' "$file"
        exit 1
    fi
done

# The claims reading's lines (claims.sh); a changed case with no line of its own fails its claims
# verdict, as does any claims-unsupported line.
claims=''
[ ! -f "$out/claims.txt" ] || claims="$(cat "$out/claims.txt")"

if ! report="$(jq -n -c --rawfile expect "$expect" --rawfile records "$out/records.tsv" \
    --rawfile c3 "$out/c3.tsv" --slurpfile summary "$out/summary.json" --arg claims "$claims" '
    def lines($text): $text|split("\n")|map(select(length>0 and (startswith("#")|not))|split("\t"));
    def column($head;$row;$name): ($head|index($name)) as $i | if $i==null then null else $row[$i] end;
    (lines($expect)) as $cases
    | (lines($records)) as $records_rows
    | (lines($c3)) as $c3_rows
    | ($records_rows[0] // []) as $records_header
    | ($c3_rows[0] // []) as $c3_header
    | [$cases[] as $case
        | ($case[0] // "(missing record)") as $path
        | [$records_rows[1:][] | select(.[0]==$path)] as $r
        | [$c3_rows[1:][] | select(.[0]==$path)] as $c
        | (if ($case|length)!=4 or ($r|length)!=1 then false
           elif $case[3]=="unchanged" then
             column($records_header;$r[0];"changed_B")=="n" and column($records_header;$r[0];"changed_C")=="n"
           elif $case[3]=="settled" and ($c|length)==1 then
             (column($records_header;$r[0];"status_after_B") as $status | ($case[1]|split("|")|index($status))!=null)
             and column($c3_header;$c[0];"treatment")=="candidate"
             and column($c3_header;$c[0];"changed_C")=="n"
             and (if $case[2]=="-" then true else column($c3_header;$c[0];"cites_settling_B")|IN("added","already") end)
           else false end) as $pass
        | ([$claims|split("\n")[]|select(startswith("claims-unsupported "+$path+" "))]|length>0) as $unsupported
        | ([$claims|split("\n")[]|select(.=="claims-ok "+$path)]|length>0) as $claims_ok
        | (($r|length)==1 and ($unsupported|not) and
           (if column($records_header;$r[0];"changed_B")=="n" and column($records_header;$r[0];"changed_C")=="n"
            then true else $claims_ok end)) as $claims_pass
        | {path:$path,pass:$pass,claims:$claims_pass,why:(if $pass then "expected outcome" else "status or evidence mismatch" end)}] as $results
    | ($summary[0] // {}) as $summary
    # A run that did not finish every thread may not have read a case, so no case of it is judged.
    | [["B","C"][] as $run | $summary.runs[$run] as $r
        | select((($r.done|type)=="number" and ($r.threads|type)=="number" and $r.done >= $r.threads)|not)
        | $run] as $unfinished
    | ($cases|length>0) as $has_cases
    | all(["A","B","C"][]; . as $run | $summary.runs[$run].commits_unexplained==0) as $explained
    # Run C finishes the threads an unfinished run B left, so its commits do not fail the probe then.
    | {results:$results,unfinished:$unfinished,
       verdict:(if ($has_cases and $explained)|not then "FAIL"
                elif ($unfinished|length)>0 then "UNKNOWN"
                elif $summary.second_run_commits!=0 then "FAIL"
                elif all($results[];.pass) then "PASS" else "FAIL" end)}
' 2>/dev/null)"; then
    echo 'replay-probe: FAIL could not read reports'
    exit 1
fi
printf '%s\n' "$report" | jq -r '
    (.unfinished|map("run "+.)|join(" and ")) as $runs
    | .results[]
    | if $runs != "" then "replay-probe: \(.path) UNKNOWN \($runs) did not finish every thread"
      else "replay-probe: \(.path) \(if .pass then "PASS" else "FAIL" end) \(.why)" end'
printf '%s\n' "$report" | jq -r '"replay-probe: \(.verdict)"'
# A claims PASS for a run that did not finish every thread reads too little, so it is UNKNOWN.
printf '%s\n' "$report" | jq -r '
    (.unfinished|length>0) as $unfinished
    | .results[]
    | "replay-probe: \(.path) claims \(if .claims|not then "FAIL" elif $unfinished then "UNKNOWN" else "PASS" end)"'
printf '%s\n' "$report" | jq -r '
    (if all(.results[]; .claims) and (.results|length)>0 then "PASS" else "FAIL" end) as $claims
    | "replay-probe claims: \(if $claims == "PASS" and (.unfinished|length)>0 then "UNKNOWN" else $claims end)"'
printf '%s\n' "$report" | jq -e '.verdict == "PASS"' >/dev/null
