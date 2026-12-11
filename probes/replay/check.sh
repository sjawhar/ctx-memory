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

if ! report="$(jq -n -c --rawfile expect "$expect" --rawfile records "$out/records.tsv" \
    --rawfile c3 "$out/c3.tsv" --slurpfile summary "$out/summary.json" '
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
        | {path:$path,pass:$pass,why:(if $pass then "expected outcome" else "status or evidence mismatch" end)}] as $results
    | ($summary[0] // {}) as $summary
    | ($cases|length>0) as $has_cases
    | ($summary.second_run_commits==0 and all(["A","B","C"][]; . as $run | $summary.runs[$run].commits_unexplained==0)) as $clean
    | {results:$results,ok:($has_cases and $clean and all($results[];.pass))}
' 2>/dev/null)"; then
    echo 'replay-probe: FAIL could not read reports'
    exit 1
fi
printf '%s\n' "$report" | jq -r '
    .results[] | "replay-probe: \(.path) \(if .pass then "PASS" else "FAIL" end) \(.why)"'
printf '%s\n' "$report" | jq -r 'if .ok then "replay-probe: PASS" else "replay-probe: FAIL" end'
printf '%s\n' "$report" | jq -e '.ok' >/dev/null
