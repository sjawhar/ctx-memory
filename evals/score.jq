# The scorer of one eval run (evals/README.md, "What expect.txt says"): it compares the end state
# evals/run-case.sh read with the case's expect.txt and answers {outcome, met, total, reasons}.
# outcome is "pass" when the runner exited 0, left no work (run.json's left) and every expectation
# holds, else "fail"; reasons says, for each expectation that does not hold, what was wanted and
# what the end state holds, and names the writes the server refused for a link the case holds no
# file for (run.json's gaps), which can only cost a run that would otherwise pass.
#
#   jq -n -L evals --rawfile expect <case>/expect.txt --slurpfile end <run>/end.jsonl \
#      --slurpfile run <run>/run.json --slurpfile judge <run>/judge.jsonl -f evals/score.jq
#
# An expect.txt line is `<record path>\t<field>\t<value>[\t<claim>]`. The value may list
# alternatives separated by `|`. A field is:
#   changed   yes or no: whether the run changed the path (git diff from the case's commit)
#   added     yes or no: whether the run created the path, which the case's tree did not hold
#   exists    yes or no: whether the end state holds the path
#   cites     a pointer the record cites anywhere in its text (`ctx record show --json`'s cites)
#   contains  text the record's whole text (frontmatter and body) holds, matched without regard to
#             case: what names the item a record is about, beside where it sits
#   any other name: that frontmatter field. A scalar must equal the value; a list must hold it;
#             `(none)` is a field that is absent, null, empty or an empty list.
# A field written `!<field>` must not hold. A claim, the fourth column, is a sentence the judge
# reads with the record's whole text (evals/judge.sh), its verdict read from judge.jsonl: a line
# with one holds when its lexical part holds and the record asserts the claim, or for a `!` line,
# does not assert it (denies and absent both do not). A path with `*` names any record the run
# changed whose path matches it (`*` matching within one path segment, `**` across segments): the
# lines that share one such path and no `!` must all hold, claims included, for one changed
# record; a `!` line holds when its field holds for no changed record that matches, and its claim,
# when it has one, is asserted by none of them.
# evals/expect.jq reads expect.txt and stops at a line it cannot read. A run.json, end.jsonl or
# judge.jsonl line that is not as evals/run-case.sh or scripts/eval writes it stops the scorer too,
# rather than be read with a default, and so does a claim judge.jsonl holds no verdict for where
# the scorer needs one (evals/expect.jq, claim_pairs): a run it cannot read has no verdict.

include "expect";

# run.json as evals/run-case.sh writes it.
def run_facts:
  if type == "object" and (.engine | IN("replay", "windows"))
    and all(.exit, .started, .ended, .threads, .assigned; type == "number")
    and (.left == null or (.left | type) == "string")
    and (.undone | type) == "array" and all(.undone[]; type == "string")
    and (.requested | type) == "array" and all(.requested[]; type == "string")
    and (.gaps | type) == "array" and all(.gaps[]; type == "string")
    and (.engine != "replay" or (.requested | length) > 0)
  then . else error("run.json is not as evals/run-case.sh writes it") end;

# One judge.jsonl line as scripts/eval writes it: a verdict, never the null of no usable answer.
def judge_entry:
  if type == "object" and all(.path, .claim, .reason; type == "string")
    and (.verdict | IN("asserts", "denies", "absent")) and (.cost == null or (.cost | type) == "number")
    and (.cached | type) == "boolean"
  then . else error("judge.jsonl holds a line scripts/eval does not write: \(.path? // tojson)") end;

# The judge's verdict on entry $e and claim $claim, from $judged.
def verdict($e; $judged; $claim):
  $judged["\($e.path)\t\($claim)"]
  // error("judge.jsonl holds no verdict for \($e.path) on the claim: \($claim)");

# Whether entry $e asserts expectation .'s claim, by the judge, and what the judge answered: a
# record without text asserts nothing and needs no verdict.
def asserted($e; $judged):
  if ($e | has_text) then
    verdict($e; $judged; .claim) as $v
    | {asserts: ($v.verdict == "asserts"), got: "\($v.verdict): \($v.reason | gsub("[\r\n\t]+"; " "))"}
  else {asserts: false, got: (if $e.exists then "no text" else "no record" end)} end;

# How a line names its field, values and claim in a reason.
def named: "\(.field) \(.values | join("|"))\(if .claim then " asserting \"\(.claim)\"" else "" end)";

($run[0] // error("run.json is missing") | run_facts) as $run
| expectations($expect) as $all
| ($end | map(end_entry)) as $end
| ($judge | map(judge_entry) | group_by([.path, .claim])
   | if any(length > 1) then error("judge.jsonl judges \(map(select(length > 1))[0][0].path) on one claim twice") else . end
   | map(.[0] | {key: "\(.path)\t\(.claim)", value: .}) | from_entries) as $judged
| ([claim_pairs($all; $end)[] | select($judged["\(.path)\t\(.claim)"] == null)] | .[0]) as $unjudged
| if $unjudged != null then error("judge.jsonl holds no verdict for \($unjudged.path) on the claim: \($unjudged.claim)") else . end
| ($end | map({key: .path, value: .}) | from_entries) as $by_path
| [$end[] | select(.changed)] as $changed
| [$all[] | select((.path | contains("*")) | not)
    | . as $x
    | ($by_path[$x.path] // error("the end state does not name \($x.path)")) as $e
    | ($x | holds($e)) as $c
    | if $c.ok == $x.negated then
        {ok: false, reason: "\($x.path) \(if $x.negated then "!" else "" end)\($x.field): want \(if $x.negated then "not " else "" end)\($x.values | join("|")), got \($c.got)"}
      elif $x.claim == null then {ok: true}
      else ($x | asserted($e; $judged)) as $a
        | if $a.asserts != $x.negated then {ok: true}
          else {ok: false, reason: "\($x.path) \(if $x.negated then "!" else "" end)\($x.field) \($x.values | join("|")): want it \(if $x.negated then "not " else "" end)to assert \"\($x.claim)\", got \($a.got)"}
          end
      end] as $plain
| [$all[] | select((.path | contains("*")) and .negated)
    | . as $x | ($x.path | glob_regex) as $re
    | [$changed[] | select(.path | test($re))] as $matching
    | [$matching[] | . as $e | select(($x | holds($e)).ok) | .path] as $hits
    | if ($hits | length) > 0 then
        {ok: false, reason: "\($x.path) !\($x.field): want no changed record with \($x.values | join("|")), got \($hits | join(", "))"}
      elif $x.claim == null then {ok: true}
      else [$matching[] | . as $e | select(($x | asserted($e; $judged)).asserts) | .path] as $asserting
        | if ($asserting | length) == 0 then {ok: true}
          else {ok: false, reason: "\($x.path) !\($x.field) \($x.values | join("|")): want no changed record to assert \"\($x.claim)\", got \($asserting | join(", "))"}
          end
      end] as $absent
| [$all | map(select((.path | contains("*")) and (.negated | not))) | group_by(.path)[]
    | . as $group | ($group[0].path | glob_regex) as $re
    | [$changed[] | select(.path | test($re))] as $candidates
    # The judge's verdicts are read only for a record every line of the group holds lexically for.
    | if any($candidates[]; . as $e
          | if all($group[]; lexical($e)) then all($group[] | select(.claim != null); asserted($e; $judged).asserts)
            else false end)
      then {ok: true, count: ($group | length)}
      else {ok: false, count: ($group | length),
            reason: "\($group[0].path): want one changed record with \($group | map(named) | join(" and ")), got \(if ($candidates | length) == 0 then "no changed record there" else $candidates | map(.path) | join(", ") end)"}
      end] as $present
| ($plain + $absent) as $single
| (($single | map(select(.ok)) | length) + ($present | map(select(.ok) | .count) | add // 0)) as $met
| (($single | length) + ($present | map(.count) | add // 0)) as $total
| ([$single[], $present[] | select(.ok | not) | .reason]) as $reasons
| ((if $run.exit != 0 then ["runner exited \($run.exit)"] else [] end)
   + (if $run.left != null then ["the engine left work: \($run.left)"] else [] end)
   + (if $run.engine != "replay" then []
      elif $run.assigned == 0 then ["the engine took none of the case's \($run.requested | length) thread(s)"]
      elif $run.undone != [] then ["the engine left \($run.undone | length) of the case's \($run.requested | length) thread(s) undone: \($run.undone | join(", "))"]
      else [] end)
   ) as $runner
# A write the server refused for a `gap` is named in the run's reasons, and the summary counts
# those runs beside its rates (evals/stats.awk). It is no outcome of its own: the server's log
# names the record written and the kinds it refused for, not the link's target, so a link to a
# record production holds, which the case leaves out, reads the same as a link to a record nobody
# holds, which is the engine's own error. Such a refusal can only cost a run that would otherwise
# pass, the same way for every engine, so the run is scored by its expectations as any other is.
| (if ($run.gaps | length) > 0 then ["the fixture refused \($run.gaps | length) write(s) for a link to a record the case holds no file for: \($run.gaps | join(", "))"] else [] end) as $gaps
| {outcome: (if ($reasons | length) == 0 and ($runner | length) == 0 then "pass" else "fail" end),
   met: $met, total: $total, reasons: ($gaps + $runner + $reasons)}
