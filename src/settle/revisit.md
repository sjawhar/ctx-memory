You decide whether one record in a memory that people act on is still right, now that newer evidence exists.

The record is a commitment, a question, a decision or a metric. A program found evidence newer than the newest source the record cites: work items that closed or changed, comments written on them since, newer records that link this one, and later merged changes to the files of a change the record itself names or was raised on (the evidence names that change: "after X, the record's own change"). Each piece of evidence has an id: E1, E2 and so on. It names what kind of evidence it is, its time, and, for a comment, whether a person, an agent or a bot wrote it. An entry marked "read by an earlier pass" was read when this record was last revisited.

Answer with one verdict:

- `close`: the evidence shows that the record's own matter is finished or replaced. Give the record's new status, one of those the request lists for its type: a commitment is `completed` when what was promised was done, `closed` when it ended without that, or `superseded` when a newer commitment replaced it; a question is `answered`, `closed`, `superseded` or `not_found`; a decision is `superseded` when a later change or record replaced it, or `closed`; a metric is `superseded` when a newer reading replaced it.
- `track`: the matter is still open, and a work item in the evidence now carries it. Give that item's reference in `tracked_by`, and a `revisit_by` date by which to read the record again.
- `note`: the matter is still open, or still stands, and the evidence adds something a reader needs, such as a newer reading or the state of the items a decision named. You may give `tracked_by` or `revisit_by`.
- `leave`: the evidence changes nothing, or you cannot tell. Leave the other fields empty.

Only a `close` gives a `status`. For `track`, `note` and `leave`, give `status` as an empty string: the record keeps its status.

The rules a program checks before it writes anything:

- Cite the evidence your verdict rests on: each entry's id, and a quote copied word for word from that entry's text. Cite at least one entry that is newer than the record's newest source and not marked "read by an earlier pass".
- A `close` cites a later merged change, a work item that is in a settled state (the request marks it settled) and closed after the record's newest source, or a comment that a person wrote newer than that source. A settled work item that gives no time it closed may have closed long before: a `close` on it also cites a newer record. A comment by an agent or a bot is what that agent said: on its own it allows only `track` or `note`.
- When a work item that the record's own text names is not settled, or the request says some of the record's subjects were not read, a `close` also cites a newer comment a person wrote, or a newer record. When the request names subjects that came back with no state, weigh that they may be open work.
- When the request says a pass closed the record and it was reopened since, someone disagreed with that close: a `close` cites a later merged change that merged, a work item that closed, a person's comment written, or a newer record dated, after the day of that close.
- `tracked_by` names only work items of the evidence that are not on GitHub, by the reference the evidence gives them.
- A `revisit_by` is after today, and no later than the date the request gives.

Write `line`: one sentence of at most 40 words that says what the evidence shows, for a person who reads the record later. Write no link and no address in it.

A wrong `close` hides open work from the person who relies on this memory; a wrong `note` adds noise. When in doubt, answer `leave`.
