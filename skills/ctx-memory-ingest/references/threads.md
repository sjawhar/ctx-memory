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
3. Run `ctx record show <path> --json` for every listed record and keep `data.sha256`.
4. Read this thread's context entry and
   `skill://ctx-memory-ingest/references/context.md`. A newer cited source wins over older
   context. Context alone never closes another thread's record: the daily revisit pass
   handles that. A resolving tier-3 settling source in the unrelated-context route changes
   nothing; report it in prose before the result line. If handing its pointer to another
   record's session, set `from_context: true` on the note so the same tier-1/2 rule applies.
5. For meeting material, read `skill://ctx-memory-ingest/references/meetings.md`: this
   applies when `streams` contains `meet`, a stream starts `shared-drive:`, or the key uses
   the calendar source's scheme (`gcal` by default).
6. Read `skill://ctx-memory-ingest/references/record-rules.md` and
   `skill://ctx-memory-ingest/references/not-a-record.md`. Match each substantive item to
   its existing record. Search with `ctx search <words>` and `ctx open` before minting.
   A step belongs to the decision, commitment or question it serves. If it serves no open
   item and no such record exists, give `not-a-record`, not a generic pull-request record.
7. Resolve each new quote with `ctx resolve <pointer>` to verify it before writing. Write
   the thread's records in one `ctx_record_put` batch. Read its parent/index with
   `ctx record show <path> --json`, then link each new record from it in the same batch;
   updating that parent/index is an allowed exception to the
   thread-citation boundary. Include each last-read `expect_sha256`; a new path uses
   `"absent"`. On `stale_record`, read again, reconcile newer text and retry at most three
   times. If still stale, leave the thread out of `done`.
8. You may write a record that cites this thread even when it also cites others; the write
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
   notes and partial acknowledgments across rounds and runs; repeated failures can block.
9. Report gaps and unresolved reads in prose, then end with exactly one last line:

       thread-result {"done":[{"thread":"<key>","dispositions":[{"record":"<path>","pointers":["<pointer>"]},{"reason":"nothing-new","pointers":["<pointer>"]},{"handed_on":"<record path>","pointers":["<pointer>"]}]}],"notes":[{"thread":"<key>","record":"<path>","pointer":"<proving source pointer>","for":"<assigned new pointer>","change":"update"}]}

   Name each `new_pointers` entry exactly once for every done thread, using the shared
   reasons in `skill://ctx-memory-ingest/references/dispositions.md`. When one message holds
   several items, name one record holding part of it: the ledger proves the message reached
   the graph, not a separate disposition per item. A replay has no new pointers and gives
   `"dispositions":[]`. A thread not fully handled stays out of `done`. The runner, never
   a worker, reads pending windows and moves the marker. The cross-thread session runs
   `ctx sweep` after all round writes and reports its findings.
