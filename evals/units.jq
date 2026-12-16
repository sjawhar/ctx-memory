# The units of an eval (evals/README.md, "What scripts/eval prints"), the one join `scripts/eval`
# uses, so one run and the same runs summarised as shards answer alike.
#
#   jq -n -L evals --argjson cases '<plan cases>' --argjson recorded '<run keys>' \
#      'include "units"; units(with_recorded_threads($cases; $recorded))'
#
# Cases are of one unit when they name the same unit in their labels.json, or when they share a
# thread, since a thread's cases are not independent. Each is a relation between cases, and a unit
# is a group the two of them join.

# A case of a plan: {id, unit, threads}, the unit its labels.json names or null, and the threads it
# reads, each a key cases are joined by.
def plan_case:
  if type == "object" and (.id | type) == "string"
    and (.unit == null or (.unit | type == "string" and test("^[^\t\r\n]*[^[:space:]][^\t\r\n]*$")))
    and (.threads | type) == "array" and all(.threads[]; type == "string")
  then . else error("plan.json holds a case scripts/eval run does not write: \(.id? // tojson)") end;

# The cases $cases with the thread keys their runs recorded, $recorded, one {id, keys} a run: each
# run's run.json `thread_keys` holds the key `ctx thread` gave each pointer the case lists, under
# either engine, so two cases that list different messages of one thread are joined by that key.
# The runs of one case contribute their keys together, so runs that disagree are joined by all of
# them. A case whose runs recorded no key keeps the pointers its threads.txt lists: no run
# directory holds a run.json for it, or `ctx thread` gave a windows run no answer, which that run
# records as no key rather than refuse it (ctx names a key for every pointer it answers for).
def with_recorded_threads($cases; $recorded):
  ($recorded | map(select((.keys | length) > 0)) | group_by(.id)
   | map({key: .[0].id, value: ([.[].keys[]] | unique)}) | from_entries) as $by_id
  | $cases | map(plan_case | ($by_id[.id] // []) as $keys
      | if ($keys | length) > 0 then .threads = $keys else . end);

# The unit of each case of one, `{<case id>: <unit name>}`: a case joined to no other that names no
# unit is left out, and counts as a unit of its own (evals/stats.awk). A unit's name is the units
# its cases name, or the first of its cases where they name none.
def units($cases):
  # Each case holds the keys that join it to another: its unit, and each of its threads.
  ($cases | map({id, keys: ([.unit | select(. != null) | "unit:" + .] + (.threads | map("thread:" + .)))}))
  | reduce .[] as $case ([];
      (map(select(.keys | any(IN($case.keys[]))))) as $joined
      | (map(select((.keys | any(IN($case.keys[]))) | not))) as $apart
      | $apart + [{members: ([$case.id] + ($joined | map(.members) | add // []) | unique),
                   keys: ($case.keys + ($joined | map(.keys) | add // []) | unique)}])
  | map(select((.members | length) > 1 or (.keys | any(startswith("unit:")))))
  | map((.keys | map(select(startswith("unit:")) | .[5:]) | sort) as $named
        | (if ($named | length) > 0 then $named | join(" + ") else "threads of " + (.members | first) end) as $name
        | .members | map({key: ., value: $name}))
  | add // [] | from_entries;
