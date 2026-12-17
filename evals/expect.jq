# expect.txt as the eval reads it (evals/README.md, "What expect.txt says"), how a line's lexical
# part is checked against one end.jsonl entry, and the record and claim pairs the judge answers
# for a run. evals/score.jq scores a run by it, and scripts/eval reads every case's expect.txt
# with it before any run, so a case the scorer cannot read stops the eval before a run spends.
#
#   jq -n -L evals --rawfile expect <case>/expect.txt 'include "expect"; expectations($expect)'
#
# expectations answers {path, negated, field, values, claim, text} for each line that is neither
# blank nor a comment (`#` first), as scripts/eval's content_lines skips them; claim is the line's
# fourth column, or null. It stops with an error that names the file's line for a line that is not
# `<path>\t<field>\t<value>[\t<claim>]` (a fifth column among them, as a claim with a tab gives),
# a line holding a carriage return (a file saved with CRLF ends: `open\r` would equal no value), a
# path ctx's diff would not name (absolute, ending in `/`, or with an empty, `.` or `..` part: a
# `changed` or `added` line looks its path up in the diff by its text, so `./a.md` would hold
# whatever the run did to `a.md`), a `!` that names no field, the old `claims` field, a value with
# an empty alternative (`contains` would match any text by it), a changed, added or exists value
# other than yes or no (a `!` line would hold by it whatever the end state holds), or an empty
# claim; and for a file that names no expectation.

def expectations($text):
  [$text | split("\n") | to_entries[]
    | (.key + 1) as $n | .value as $line
    | select(($line | test("^[[:space:]]*$") or startswith("#")) | not)
    | ($line | split("\t")) as $f
    | if $line | contains("\r") then
        error("expect.txt line \($n) holds a carriage return: save it with LF line ends: \($line | gsub("\r"; "\\r"))")
      elif ($f | length) > 4 then
        error("expect.txt line \($n) has a fifth column (a claim holds no tab): \($line)")
      elif ($f | length) < 3 or any($f[0:3][]; length == 0) then
        error("expect.txt line \($n) is not <path>\\t<field>\\t<value>[\\t<claim>]: \($line)")
      elif ($f[0] | split("/") | any(IN("", ".", ".."))) then
        error("expect.txt line \($n) expects \($f[0]), which is not a record path as ctx's diff names one: relative to the tree's root, with no empty, . or .. part: \($line)")
      elif ($f | length) == 4 and ($f[3] | test("^[[:space:]]*$")) then
        error("expect.txt line \($n): the claim is empty: \($line)")
      else
        ($f[1] | startswith("!")) as $negated
        | (if $negated then $f[1][1:] else $f[1] end) as $field
        | ($f[2] | split("|")) as $values
        | if $field == "" or ($field | startswith("!")) then
            error("expect.txt line \($n) names no field after its !: \($line)")
          elif $field == "claims" then
            error("expect.txt line \($n): claims is no field; a claim is the fourth column of the line whose fact it states: \($line)")
          elif any($values[]; length == 0) then
            error("expect.txt line \($n) has an empty alternative: \($line)")
          elif ($field | IN("changed", "added", "exists")) and any($values[]; IN("yes", "no") | not) then
            error("expect.txt line \($n): \($field) is yes or no: \($line)")
          else {path: $f[0], negated: $negated, field: $field, values: $values, claim: $f[3], text: $line} end
      end]
  | if length == 0 then error("expect.txt names no expectation") else . end;

# One end.jsonl line as evals/run-case.sh writes it.
def end_entry:
  if type == "object" and (.path | type) == "string" and all(.exists, .changed, .added; type == "boolean")
    and (.frontmatter | type) == "object" and (.cites | type) == "array" and all(.cites[]; type == "string")
    and (.text | type) == "string"
  then . else error("end.jsonl holds a line evals/run-case.sh does not write: \(.path? // tojson)") end;

# The regular expression of an expect.txt path with `*`: `*` within one segment, `**` across them.
def glob_regex:
  def segment: split("*") | map(gsub("(?<c>[.?+^$(){}\\[\\]|\\\\])"; "\\\(.c)")) | join("[^/]*");
  "^" + (split("**") | map(segment) | join(".*")) + "$";

# Whether an end.jsonl entry is a record the judge can read: one the end state holds, with text.
# A record without one asserts nothing.
def has_text: .exists and .text != "";

def none: . == null or . == "" or . == [] or . == {};

# What the end state holds, on one line: a record's own text decides a value, and a line break in
# it would split the eval's line and could fake one of its own.
def shown:
  if none then "(none)"
  elif type == "array" then map(tostring) | join(", ")
  else tostring end
  | gsub("[\r\n]+"; " ");

# Whether the field of expectation . holds one of its values for entry $e, before any `!`, and what
# the end state holds there: {ok, got}.
def holds($e):
  . as $x
  | if $x.field == "changed" or $x.field == "added" or $x.field == "exists" then
      ($e[$x.field] | if . then "yes" else "no" end) as $got
      | {ok: ($x.values | index($got) != null), got: $got}
    elif $x.field == "cites" then
      {ok: any($x.values[]; . as $v | $e.cites | index($v) != null),
       got: (if ($e.cites | length) == 0 then "(none)" else $e.cites | join(", ") end)}
    elif $x.field == "contains" then
      ($e.text | ascii_downcase) as $text
      | any($x.values[]; ascii_downcase as $v | $text | contains($v)) as $ok
      | {ok: $ok,
         got: (if $text == "" then "no text" elif $ok then "a text containing it" else "a text without it" end)}
    else
      ($e.frontmatter[$x.field]) as $value
      | {ok: any($x.values[]; . as $v
             | if $v == "(none)" then ($value | none)
               elif ($value | type) == "array" then any($value[]; tostring == $v)
               elif $value == null then false
               else ($value | tostring) == $v end),
         got: ($value | shown)}
    end;

# Whether expectation .'s lexical part, its `!` included, holds for entry $e.
def lexical($e): (holds($e).ok) != .negated;

# The pairs the judge answers for a run whose end state is $end, end.jsonl's entries, by
# expectations $all. The judge is asked only where a line's lexical part holds, and only of a
# record with text:
# - a line without `*`: its record, when the line holds lexically;
# - a `!` line with `*`: every changed record that matches, when the line holds lexically for each;
# - a group of `*` lines without `!`: each changed record that matches and for which every line of
#   the group holds lexically, once for each claim of the group.
def claim_pairs($all; $end):
  ($end | map(select(.changed))) as $changed
  | [ ($all[] | select(.claim != null and (.path | contains("*") | not)) | . as $x
        | first($end[] | select(.path == $x.path)) // empty | . as $e
        | select(has_text and ($x | lexical($e)))
        | {path, claim: $x.claim, text}),
      ($all[] | select(.claim != null and (.path | contains("*")) and .negated) | . as $x
        | ($x.path | glob_regex) as $re | [$changed[] | select(.path | test($re))] as $matching
        | select(all($matching[]; . as $e | $x | lexical($e)))
        | $matching[] | select(has_text) | {path, claim: $x.claim, text}),
      ($all | map(select((.path | contains("*")) and (.negated | not))) | group_by(.path)[] | . as $group
        | select(any($group[]; .claim != null))
        | ($group[0].path | glob_regex) as $re
        | $changed[] | select((.path | test($re)) and has_text) | . as $e
        | select(all($group[]; lexical($e)))
        | $group[] | select(.claim != null) | {path: $e.path, claim, text: $e.text}) ]
  | unique_by([.path, .claim]);
