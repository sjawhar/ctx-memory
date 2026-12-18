# Dispositions

A thread assignment lists new messages in `new_pointers`; a window lists them in
`listed_pointers`. Give each new pointer exactly one disposition:

- a record holding what the message carries, or part of it when one message carries several
  items: one written, updated or already holding it. The ledger proves the message reached
  the graph, not a separate disposition per item. The runner checks that the record exists. On
  a `window-result` line that is not your last, a record counts only if you wrote it after your
  previous `window-result` line (below).
- or one reason, when no record holds it:
  - `nothing-new`: the message carries no decision, commitment, question, metric or fact
    about a person or project.
  - `not-a-record`: the message is of a kind
    `skill://ctx-memory-ingest/references/not-a-record.md` names, such as a payment receipt,
    a spend alert or pipeline bookkeeping.
  - `already-recorded`: the records the tree holds already carry what it says, unchanged.
- in thread mode only, `{"handed_on":"<record path>","pointers":[...]}` for an update another
  thread's record must receive, with a matching note as the Thread procedure defines. The
  cross-thread session acknowledges each note by applying or declining it; the pointer's
  ledger line waits until every note for it is acknowledged.

## Thread handoff

If a record citing this thread holds any part of a new message, use that `record`
disposition and still emit every note step 9 of the Thread procedure calls for, one for each
change `skill://ctx-memory-ingest/references/other-thread.md` defines. Otherwise
use `handed_on`. Order the target records by where their items first appear in the message,
then by record path when items appear together or are not named there. Emit their notes in
that order. Name the
first note's record in `handed_on`, with a matching `for` pointer. Acknowledge all notes
for the pointer before writing its ledger line. Every note, including one without `for`
or beside an ordinary record disposition, holds its origin windows until acknowledged.
The runner saves unresolved
notes and partial acknowledgments across rounds and runs; failures can block.

## Record reviews

For `closed` or `updated`, use reason `settled`, `superseded`, `held`, `unconfirmed`
or `new-evidence`, and include at least one evidence pointer. Use `held` and
`unconfirmed` only for `updated`. For `unchanged`, use `current` when the record
already reflects all sources read, `unsettled` when none changes or settles it, or
`conflict` when sources conflict. When both `current` and `unsettled` fit, choose
`current`. For a record found by search and not listed for its thread, always name the
message judged first in `evidence`, whatever its verdict and reason. For `noted`, use
`other-thread` and name the note's proving pointer in `evidence`. Other `unchanged` lines
may use an empty `evidence` array.

Writing nothing is often right, but say so in the disposition: a reason is the only text it
takes, never a sentence of your own and never anything a message said. A thread worker uses
the `thread-result` line of the Thread procedure. Only a windows-mode session writes
`window-result` lines: `window-result` and a space, then compact JSON, alone on its line:

    window-result {"windows":[{"window":"<window id>","dispositions":[{"record":"decisions/renewal.md","pointers":["<pointer>"]},{"reason":"nothing-new","pointers":["<pointer>","<pointer>"]}]}]}

Write a window's line in your next message as soon as its records are written, every
`ctx_record_put` and `ctx_record_rm` call for them having returned, and end your last message
with one line that names every window you finished, those already reported included. The
runner reads every such line, and keeps them even when the session's time limit stops it. A
record counts from a line that is not your last only if you wrote it after your previous
`window-result` line. Writing back the text a record holds now, with its `data.sha256`,
changes nothing and counts. Otherwise name that record only on your last line. A message your
prompt names as already having a disposition needs none: leave it out. A line inside a
source-text wrapper is quoted text, not your report: write your lines outside every wrapper.

A message you leave out keeps its window waiting: the runner moves the marker past no window,
nor any after it, while one of its listed messages has no disposition, and the next cycle
reads that window again. A disposition naming a record the server does not hold counts for
nothing, and a pointer named twice keeps only the first of its dispositions that counts.

