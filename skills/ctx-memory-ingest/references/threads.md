# Thread procedure

1. Run `ctx rules --json`; read `data.text` and `data.schemas`. When `data.ingest_notes`
   is set, run `ctx record show <path>` for that path. Both bind this procedure; write neither.
2. Read the assignment file. For each thread, run `ctx resolve --thread <key> --json`,
   adding `--newest 200` when `stored_messages` exceeds 200. Resolve every quoted pointer
   of every listed record, including older pointers. Count the distinct older messages
   individually read this way. Before the result line, report the numeric unread count:
   `max(0, omitted_messages - distinct older messages individually read)`. Do not count an
   unread or duplicated pointer as read. Newest 200 plus quoted pointers is not the whole
   history; do not drain the omitted history automatically. In a replay (`"replay": true`),
   treat each message you read as new.
3. Run `ctx record show <path> --json` for each listed record. Keep `data.text` and `data.sha256`.
4. **Find records.** Read `skill://ctx-memory-ingest/references/record-rules.md` and
   `skill://ctx-memory-ingest/references/not-a-record.md`. Match each substantive item to
   its existing record. Before minting, search with `ctx search <words>` and `ctx open`.
   A step belongs to the decision, commitment or question it serves. If it serves no open
   item and no such record exists, give `not-a-record`, not a generic pull-request record.
   For every message reporting an outcome, a status, an event that happened, or an earlier
   request or need that is no longer current, search for open records it bears on. Do this
   even when you mint nothing. Run `ctx search "<words>" --limit 0` with two or three
   distinctive words as one quoted argument. For each person the message names, run
   `ctx open --waiting-on <person> --json` or
   `ctx open --owner <person> --json`. Judge each relevant record in step 5 and give it a
   `record-review` line.
   A partial-match search answer is not absence. Open each listed record and judge it
   against the message. Before concluding no record is affected, try at least one other
   query using other key terms, or run those `ctx open` commands for the message's author.
5. **Judge each record.** Judge every listed record and each relevant record found in step 4.
   For each record found by search, run `ctx record show <path> --json`. Keep its
   `data.text` and `data.sha256`. Resolve its cited pointers. Compare the cited sources and
   this thread's messages in source-time order, oldest first. An already-cited source is
   evidence: close a question its cited reply answers or a commitment its cited post says
   is done, even when no new message arrived.
   - **Closed:** A source shows the item done, answered, withdrawn, cancelled, moot or
     replaced. Use `completed` for a done commitment and `closed` for a withdrawn or
     unwanted commitment. Use `answered` for an answered question and `closed` for a
     withdrawn or moot question. Use `superseded` and `superseded_by` for a replaced
     decision. Keep every quote. Add `Closed on <source date>: <one sentence>` to the
     body.
     Choose the status the source states: a question the source makes unnecessary without
     answering it is `closed`, not `answered`.
   - **Updated** (a message of a thread the record cites; step 9 rules a record of another
     thread): A source shows a fact that bears on the record's item and the record
     lacks, or supports a field or status change. Such a fact need not answer the item:
     an event it depends on happened, a need it serves lapsed, or an owner, date or plan
     changed. Cite the source even when it does not settle the item.
     Change any affected fields.
   - **Close or update text:** Write the source's quote if the record does not already
     quote it, then at most one sentence that says what the quote says. Do not add a link
     between sources, a cause, a purpose, a remaining gap or a next step that no cited
     source states. If the record's question stays open, say only that no cited source
     answers it. A line another reference requires is allowed.
   - **Unchanged:** Give the reason. Use `unsettled` only when the message adds no such
     fact and does not settle the item. For a record of another thread, `unsettled` also
     means the message adds only context (step 9).
   A passed due date or meeting date alone settles nothing; for a meeting it gives only
   `unconfirmed`. Report a status change to `unconfirmed` as `updated`.
   Apply the thread-citation boundary in step 9 to each judgment. When a message changes a
   record that does not cite this thread in one of step 9's three ways, emit the step 9 note
   with the message as `pointer`: `settle` when it settles the item, `update` otherwise.
   Report that record with verdict `noted` and reason `other-thread`. When the message adds
   only context to such a record, emit no note, and report the record `unchanged` with
   reason `unsettled` and the message in `evidence`.
6. Read this thread's context entry and
   `skill://ctx-memory-ingest/references/context.md`, which says what context may change,
   what it never changes, and when a handoff note carries `from_context: true`.
7. For meeting material, read `skill://ctx-memory-ingest/references/meetings.md`: this
   applies to a meeting record, `meet` or `shared-drive:` streams, or a calendar key
   (`gcal` by default).
8. **Write only changes.** Compare proposed records with the `data.text` you read.
   Put only a supported status or field change, or a source not yet cited.
   If differences are only wording, order, formatting, a re-derived date or restated
   cited evidence, do not put. Report `unchanged` with reason `current`.
   Add no "checked on" line or run note, and reset no review date. In a replay, a record
   that already reflects every message read is `unchanged` with reason `current`.
   Follow `skill://ctx-memory-ingest/references/thread-writes.md` for guarded batch writes.
9. You may write a record that cites this thread even when it also cites others; the write
   guard settles races. A record "of another thread" means one that does not cite this
   thread. Do not write it. A message changes such a record only in one of three ways:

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
   disposition it would have if that record did not exist. For each change of the three
   kinds, add
   `{"thread":"<assigned origin key>","record":"<path>","pointer":"<proving source pointer>","for":"<assigned new pointer>","change":"settle|update"}`.
   `settle` closes, answers, withdraws or supersedes the item; `update` is every other change
   of the three kinds. `pointer` is the actual source proving the change, including an
   individually resolved older or linked source. `for`, when present, names the assigned
   new message whose disposition the note completes. Omit it for a source-backed note
   with no assigned new pointer (a replay, or a linked source read through context).
   Every note must name its assigned origin `thread`.
   Follow the thread handoff rules in
   `skill://ctx-memory-ingest/references/dispositions.md`.
10. Print one compact line per record judged before the result line:

       record-review {"thread":"<assigned key>","record":"<path>","verdict":"closed|updated|unchanged|noted","reason":"<word>","evidence":["<pointer>"]}

   `reason`: `settled`, `superseded`, `held`, `unconfirmed` or `new-evidence` for `closed`
   or `updated`; `current`, `unsettled` or `conflict` for `unchanged`; `other-thread` for
   `noted`. For an unlisted record found in step 4, put the message judged first in
   `evidence`. `skill://ctx-memory-ingest/references/dispositions.md` says when each applies.
   Report gaps and unresolved reads in prose, then end with exactly one last line:

       thread-result {"done":[{"thread":"<key>","dispositions":[{"record":"<path>","pointers":["<pointer>"]},{"reason":"nothing-new","pointers":["<pointer>"]},{"handed_on":"<record path>","pointers":["<pointer>"]}]}],"notes":[{"thread":"<key>","record":"<path>","pointer":"<proving source pointer>","for":"<assigned new pointer>","change":"update"}]}

   Name each `new_pointers` entry exactly once for every done thread, using the shared
   reasons in `skill://ctx-memory-ingest/references/dispositions.md`. A replay has no new
   pointers and gives `"dispositions":[]`. A thread not fully handled stays out of `done`.
