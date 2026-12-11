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
4. **Judge each record.** Judge every listed record and each record found in step 7.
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
     body. Cite the source and add its quote if the record does not already cite it.
   - **Updated:** A source changes part of the item, such as a date, owner, partial
     replacement, meeting outcome or series value. Change the affected fields and cite
     the source.
   - **Unchanged:** Give the reason. A passed due date or meeting date alone is not
     evidence that the item was completed or the meeting was held.
   Apply the thread-citation boundary in step 9 to each judgment.
5. Read this thread's context entry and
   `skill://ctx-memory-ingest/references/context.md`, which says what context may change,
   what it never changes, and when a handoff note carries `from_context: true`.
6. For meeting material, read `skill://ctx-memory-ingest/references/meetings.md`: this
   applies to a meeting record, `meet` or `shared-drive:` streams, or a calendar key
   (`gcal` by default).
7. **Find the record an outcome settles.** Read
   `skill://ctx-memory-ingest/references/record-rules.md` and
   `skill://ctx-memory-ingest/references/not-a-record.md`. Match each substantive item to
   its existing record. Before minting, search with `ctx search <words>` and `ctx open`.
   A step belongs to the decision, commitment or question it serves. If it serves no open
   item and no such record exists, give `not-a-record`, not a generic pull-request record.
   For each message reporting work done, an answer, a withdrawn or unneeded request, a
   held meeting or a replaced value, search for its record even if you mint nothing.
   Run `ctx search <two or three distinctive words of the item>`. For each person the
   message names, run `ctx open --waiting-on <person> --json` or
   `ctx open --owner <person> --json`. Judge every record found as in step 4.
   If the message changes a record that does not cite this thread, emit the step 9 note
   with this message as `pointer` and `settle` or `update` as `change`. Omit `for` in a replay. Report that
   record with verdict `noted` and reason `other-thread`.
8. **Write only changes.** Compare proposed records with the `data.text` you read.
   Put only a supported status or field change, or a source not yet cited.
   If differences are only wording, order, formatting, a re-derived date or restated
   cited evidence, do not put. Report `unchanged` with reason `current`.
   Add no "checked on" line or run note, and reset no review date. In a replay, a record
   that already reflects every message read is `unchanged` with reason `current`.
   Resolve each new quote with `ctx resolve <pointer>` to verify it before writing. Write
   the thread's records in one `ctx_record_put` batch. Put the parent/index page that links
   each new record in that same batch, never in a later call: read the page with
   `ctx record show <path> --json` and add the link. Updating that parent/index is an
   allowed exception to the thread-citation boundary. Include each last-read
   `expect_sha256`; a new path uses `"absent"`. On `stale_record`, read again, reconcile
   newer text and retry at most three times. If still stale, leave the thread out of `done`.
9. You may write a record that cites this thread even when it also cites others; the write
   guard settles races. A record "of another thread" means one that does not cite this
   thread. Do not write it. For every change a resolved source makes to that record, add
   `{"thread":"<assigned origin key>","record":"<path>","pointer":"<proving source pointer>","for":"<assigned new pointer>","change":"settle|update"}`.
   `settle` closes or answers; `update` covers new evidence, a new due date or another
   non-closing change. `pointer` is the actual source proving the change, including an
   individually resolved older or linked source. `for`, when present, names the assigned
   new message whose disposition the note completes. Omit it for a source-backed note
   with no assigned new pointer (a replay, or a linked source read through context).
   Every note must name its assigned origin `thread`.
   If a record citing this thread holds any part of a new message, use that `record`
   disposition and still emit all other-record notes. Otherwise use `handed_on`, naming
   the first target in source order, with a matching `for` note. Do not pick one arbitrary
   target from several. All notes for the pointer must be acknowledged before its ledger
   line is written. Every note, including one without `for` or beside an ordinary record
   disposition, holds its origin windows until acknowledged. The runner saves unresolved
   notes and partial acknowledgments across rounds and runs; failures can block.
10. Print one compact line per record judged before the result line:

       record-review {"thread":"<assigned key>","record":"<path>","verdict":"closed|updated|unchanged|noted","reason":"<word>","evidence":["<pointer>"]}

   For `closed` or `updated`, use reason `settled`, `superseded`, `held`, `unconfirmed`
   or `new-evidence`, and include at least one evidence pointer. For `unchanged`, use
   `current` when the record already reflects all sources read, `unsettled` when none
   changes or settles it, or `conflict` when sources conflict. For `noted`, use
   `other-thread`. Report gaps and unresolved reads in prose, then end with exactly one
   last line:

       thread-result {"done":[{"thread":"<key>","dispositions":[{"record":"<path>","pointers":["<pointer>"]},{"reason":"nothing-new","pointers":["<pointer>"]},{"handed_on":"<record path>","pointers":["<pointer>"]}]}],"notes":[{"thread":"<key>","record":"<path>","pointer":"<proving source pointer>","for":"<assigned new pointer>","change":"update"}]}

   Name each `new_pointers` entry exactly once for every done thread, using the shared
   reasons in `skill://ctx-memory-ingest/references/dispositions.md`. A replay has no new
   pointers and gives `"dispositions":[]`. A thread not fully handled stays out of `done`.
   The runner, never a worker, reads pending windows and moves the marker. The cross-thread
   session runs `ctx sweep` after all round writes and reports its findings.
