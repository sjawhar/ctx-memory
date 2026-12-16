# The units of an eval (evals/README.md, "What scripts/eval prints"), the one join `scripts/eval`
# uses, so one run and the same runs summarised as shards answer alike.
#
#   jq -n -L evals --argjson cases '<plan cases>' --argjson recorded '<run keys>' \
#      'include "units"; units(with_thread_keys($cases; $recorded))'
#
# Cases are of one unit when they name the same unit in their labels.json, or when they read one
# thread, since a thread's cases are not independent. Each is a relation between cases, and a unit
# is a group the two of them join.

# A case of a plan: {id, unit}, the unit its labels.json names or null.
def plan_case:
  if type == "object" and keys == ["id", "unit"] and (.id | type) == "string"
    and (.unit == null or (.unit | type == "string" and test("^[^\t\r\n]*[^[:space:]][^\t\r\n]*$")))
  then . else error("plan.json holds a case scripts/eval run does not write: \(.id? // tojson)") end;

# The cases $cases, each with the thread keys its runs recorded, $recorded, one {id, keys} a run:
# each run's run.json `thread_keys` holds the key `ctx thread` gave each pointer the case lists,
# under either engine, so two cases that list different messages of one thread are joined by that
# key. The runs of one case contribute their keys together, so runs that disagree are joined by all
# of them. Every case has a run with keys: `summarize` refuses an out directory where one lacks
# them, so a case with none stops the join rather than be joined by nothing.
def with_thread_keys($cases; $recorded):
  ($recorded | group_by(.id) | map({key: .[0].id, value: ([.[].keys[]] | unique)}) | from_entries) as $by_id
  | $cases | map(plan_case
      | . + {threads: ($by_id[.id] // error("case \(.id) has no run whose run.json records its thread keys"))});

# The unit of each case of one, `{<case id>: <unit name>}`: a case joined to no other that names no
# unit is left out, and counts as a unit of its own (evals/stats.awk). A unit's name is the units
# its cases name, or the first of its cases where they name none.
def units($cases):
  # Each case holds the keys that join it to another: its unit, and each of its threads.
  ($cases | map({id, keys: ([.unit | select(. != null) | "unit:" + .] + (.threads | map("thread:" + .)))}))
  | reduce .[] as $case ([];
      # The case's keys as an object, so each group's keys are looked up, not scanned.
      ($case.keys | map({key: ., value: true}) | from_entries) as $wanted
      | (map(select(.keys | any(. as $key | $wanted | has($key))))) as $joined
      | (map(select((.keys | any(. as $key | $wanted | has($key))) | not))) as $apart
      | $apart + [{members: ([$case.id] + ($joined | map(.members) | add // []) | unique),
                   keys: ($case.keys + ($joined | map(.keys) | add // []) | unique)}])
  | map(select((.members | length) > 1 or (.keys | any(startswith("unit:")))))
  | map((.keys | map(select(startswith("unit:")) | .[5:]) | sort) as $named
        | (if ($named | length) > 0 then $named | join(" + ") else "threads of " + (.members | first) end) as $name
        | .members | map({key: ., value: $name}))
  | add // [] | from_entries;
