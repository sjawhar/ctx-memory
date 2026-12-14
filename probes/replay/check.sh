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
    | ($summary[0] // {}) as $summary
    | [["B","C"][] as $run | $summary.runs[$run] as $r
        | select((($r.done|type)=="number" and ($r.threads|type)=="number" and $r.done >= $r.threads)|not)
        | $run] as $unfinished
    | (any($unfinished[]; .=="B")|not) as $b_finished
    | [$cases[] as $case
        | ($case[0] // "(missing record)") as $path
        | [$records_rows[1:][] | select(.[0]==$path)] as $r
        | [$c3_rows[1:][] | select(.[0]==$path)] as $c
        | (($case|length)==4 and ($r|length)==1
           and ($case[3]=="unchanged" or ($case[3]=="settled" and ($c|length)==1))) as $readable
        | (if ($readable|not) then null
           elif $case[3]=="unchanged" then column($records_header;$r[0];"changed_C")
           else column($c3_header;$c[0];"changed_C") end) as $changed_c
        | (if ($readable|not) then false
           elif $case[3]=="unchanged" then column($records_header;$r[0];"changed_B")=="n"
           else (column($records_header;$r[0];"status_after_B") as $status | ($case[1]|split("|")|index($status))!=null)
             and column($c3_header;$c[0];"treatment")=="candidate"
             and (if $case[2]=="-" then true else column($c3_header;$c[0];"cites_settling_B")|IN("added","already") end)
           end) as $b_right
        | (if ($readable|not) then "FAIL"
           elif $case[3]=="unchanged" and (column($records_header;$r[0];"changed_B")=="y" or $changed_c=="y") then "FAIL"
           elif $b_finished and ($changed_c=="y" or ($b_right|not)) then "FAIL"
           elif ($unfinished|length)>0 then "UNKNOWN"
           elif $b_right and $changed_c=="n" then "PASS" else "FAIL" end) as $outcome
        | ([$claims|split("\n")[]|select(startswith("claims-unsupported "+$path+" "))]|length>0) as $unsupported
        | ([$claims|split("\n")[]|select(.=="claims-ok "+$path)]|length>0) as $claims_ok
        | (($r|length)==1 and ($unsupported|not) and
           (if column($records_header;$r[0];"changed_B")=="n" and column($records_header;$r[0];"changed_C")=="n"
            then true else $claims_ok end)) as $claims_pass
        | {path:$path,outcome:$outcome,claims:$claims_pass}] as $results
    | ($cases|length>0) as $has_cases
    | all(["A","B","C"][]; . as $run | $summary.runs[$run].commits_unexplained==0) as $explained
    | {results:$results,unfinished:$unfinished,
       verdict:(if ($has_cases and $explained)|not then "FAIL"
                elif any($results[]; .outcome=="FAIL") then "FAIL"
                elif $b_finished and $summary.second_run_commits!=0 then "FAIL"
                elif ($unfinished|length)>0 then "UNKNOWN"
                else "PASS" end)}
' 2>/dev/null)"; then
    echo 'replay-probe: FAIL could not read reports'
    exit 1
fi
printf '%s\n' "$report" | jq -r '
    (.unfinished|map("run "+.)|join(" and ")) as $runs
    | .results[]
    | "replay-probe: \(.path) \(.outcome) " + (if .outcome=="UNKNOWN" then "\($runs) did not finish every thread"
        elif .outcome=="PASS" then "expected outcome" else "status or evidence mismatch" end)'
printf '%s\n' "$report" | jq -r '"replay-probe: \(.verdict)"'
printf '%s\n' "$report" | jq -r '
    (.unfinished|length>0) as $unfinished
    | .results[]
    | "replay-probe: \(.path) claims \(if .claims|not then "FAIL" elif $unfinished then "UNKNOWN" else "PASS" end)"'
printf '%s\n' "$report" | jq -r '
    (if (all(.results[]; .claims) and (.results|length)>0)|not then "FAIL"
     elif (.unfinished|length)>0 then "UNKNOWN" else "PASS" end) as $claims
    | "replay-probe claims: \($claims)"'
# The reads control: whether a run-B session read P1's cited answer, by a resolve answer that
# listed it (c3-reads.tsv's read_by). A missing table or row reads UNKNOWN; neither changes the
# probe's verdict.
if [ -f "$out/c3-reads.tsv" ] &&
    awk -F '\t' '$1 == "B" && $3 == "echo:C0EXAMPLE01/101" && $4 != "-" {found = 1} END {exit !found}' "$out/c3-reads.tsv"; then
    echo 'replay-probe: reads control PASS'
else
    echo 'replay-probe: reads control UNKNOWN'
fi
printf '%s\n' "$report" | jq -e '.verdict == "PASS"' >/dev/null
