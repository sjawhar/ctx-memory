# Dispositions

A thread assignment lists new messages in `new_pointers`; a window lists them in
`listed_pointers`. Give each new pointer exactly one disposition:

- a record holding what the message carries, or part of it when one message carries several
  items: one written, updated or already holding it. The ledger proves the message reached
  the graph, not a separate disposition per item. The runner checks that the record exists.
- or one reason, when no record holds it:
  - `nothing-new`: the message carries no decision, commitment, question, metric or fact
    about a person or project.
  - `not-a-record`: the message is of a kind
    `skill://ctx-memory-ingest/references/not-a-record.md` names, such as a payment receipt,
    a spend alert or pipeline bookkeeping.
  - `already-recorded`: the records the tree holds already carry what it says, unchanged.
- in thread mode only, `{"handed_on":"<record path>","pointers":[...]}` for an update another
  thread's record must receive. Each note names the assigned origin `thread`, target `record`,
  proving source `pointer`, optional `for` (the assigned new pointer it completes), and
  `change: settle|update`, as the Thread procedure defines. The three reason codes above
  are the worker's ordinary dispositions, not the cross-thread decline vocabulary.
  The cross-thread session acknowledges an existing target after a successful write,
  or declines with `nothing-new`, `not-a-record`, `already-recorded`, `unsupported` or
  `conflict`. All notes for a handed-on pointer must be acknowledged before its ledger line.
  Unacknowledged notes hold their origin windows across runs; repeated failures block.

Writing nothing is often right, but say so in the disposition: a reason is the only text it
takes, never a sentence of your own and never anything a message said. A thread worker uses
the `thread-result` line of the Thread procedure. Only a windows-mode session ends with
`window-result` and a space, then compact JSON, alone on that line:

    window-result {"windows":[{"window":"<window id>","dispositions":[{"record":"decisions/renewal.md","pointers":["<pointer>"]},{"reason":"nothing-new","pointers":["<pointer>","<pointer>"]}]}]}

A message you leave out keeps its window waiting: the runner moves the marker past no window,
nor any after it, while one of its listed messages has no disposition, and the next cycle
reads that window again. A window that names one pointer twice is read as giving none, and a
disposition naming a record the server does not hold counts for nothing.

