# A message and a record of another thread

A record "of another thread" is one that does not cite the message's thread. A message
changes such a record only in one of three ways:

- **Its state.** A field of the record's type must take another value. The source
  settles, answers, withdraws or supersedes the item (step 5, Closed), or it changes one
  of these: `status`, `superseded_by`, `owner`, `waiting_on`, `due` or `revisit_by`; a
  decision's `statement`, a question's `question` or a commitment's `what`; a metric's
  `value`, `unit` or `as_of`; a meeting's `date` or `attendees`; or the outcome of a
  meeting's decision or action row (`skill://ctx-memory-ingest/references/meetings.md`,
  "Linked rows").
- **The event it waits for.** The source reports, or may be, the very event the record
  waits for: the act a commitment promises, by its owner; the answer a question asks for;
  the condition a decision names as its end or its revisit point; the meeting itself.
  Write it even when it settles nothing. A step toward that event is not that event, and
  neither is an event of another item; either may still change the record by the third
  way.
- **Its own people, after its day.** All three hold: the record is an open question or an
  open commitment; a day the record names for its item — its `due` or `revisit_by`, a day
  its title, `question` or `what` names, or a day one of its quotes names, read against
  that quote's source date — is earlier than the date of the source's timestamp, in UTC,
  as ctx gives it; and the source's author is the record's `owner`, its `raised_by`, a
  person in its `waiting_on` or the author of a source it cites, and speaks of the
  record's subject. Write it as an update under step 5's Close or update text rule, or
  close the record when the source settles it. A line that says no help or nothing is
  needed is not a withdrawal, so it does not close the record as moot. A record's `date`
  counts as such a day only when its title, `question` or `what` names that day for the
  item.

Any other fact is context: every field keeps its value, the source is not that event, and
the three conditions above do not all hold. Context gets no note. Give the record
`unchanged` with reason `unsettled` and the source in `evidence`. Give the message the
disposition it would have if that record did not exist. For a record of another thread,
`unsettled` also means the message adds only context.

When a message changes a record that does not cite this thread in one of the three ways,
emit the step 9 note with the message as `pointer`: `settle` when it settles the item,
`update` otherwise. Report that record with verdict `noted` and reason `other-thread`. When
the message adds only context to such a record, emit no note, and report the record
`unchanged` with reason `unsettled` and the message in `evidence`.

Steps 5 and 9 and the Close or update text rule are in
`skill://ctx-memory-ingest/references/threads.md`.
