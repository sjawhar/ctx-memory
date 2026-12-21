# Dispositions

A window lists new messages in `listed_pointers`. Give each new pointer exactly one disposition:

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
Writing nothing is often right, but say so in the disposition: a reason is the only text it
takes, never a sentence of your own and never anything a message said. A windows-mode session
writes `window-result` lines: `window-result` and a space, then compact JSON, alone on its line:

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

