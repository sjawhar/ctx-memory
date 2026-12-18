# Converting a meeting

The meeting step of `skill://ctx-memory-ingest/references/threads.md` and the windows-mode
procedure in `skill://ctx-memory-ingest/references/windows.md` send you here for meeting
notes, a transcript or a calendar event.

## Meeting status

Judge the meeting status on each read. Use only these values:

- `scheduled`: the meeting date is later than the newest source read. When a source
  moves the meeting, update the date and keep `scheduled`.
- `held`: a cited source shows the meeting took place, such as notes, a transcript, a
  recording or a participant's message.
- `cancelled`: a cited source cancels the meeting.
- `unconfirmed`: the meeting date is earlier than the newest source read, and no source
  shows it was held or cancelled. Add `Date passed; no source read shows it was held or cancelled.`
  to the body.

Replace any other status with the supported value. A passed date alone never proves
the meeting was held.

## Meeting content

- Keep one meeting record, with notes and transcript as separate sources. Check generated
  notes against the transcript when available. Notes alone are usable: state that the
  transcript is missing and which actions remain unverified; generated notes stay tier 3.
- Where a transcript and generated notes disagree, the transcript's people's words win.
  Apply later source evidence in source-time order, retaining earlier values as superseded.
- Mint or update a commitment for each action-list row naming an identifiable person: one
  whom the **A name from a meeting** bullet of record-rules.md resolves. A row whose names
  resolve to no one is omitted with outcome `unassigned`, its `reason` naming each unresolved
  name and any candidates. A generated note's named action row is an explicit exception to
  the bot-text own-undertaking test: it can name that person as owner while the generated
  source stays tier 3. For "Ada Lovelace to send the draft", Ada Lovelace is the owner, not
  its recipient. Read record-rules.md for required dates.
- Such a named action is that person's commitment, never a step of the meeting's thread
  under `skill://ctx-memory-ingest/references/not-a-record.md`.
- Keep omitted action rows in the meeting record's `action_dispositions` list. Each entry
  has `action`, `outcome` (`unassigned`, `already-closed` or `rejected`), `reason` and the
  source `pointer`. Here `reason` explains the source evidence; these are meeting-record
  fields, not the runner's three-reason disposition protocol. A transcript rejecting the
  alleged assignment supports `rejected`; generated notes cannot overrule it. A later
  personal acceptance supersedes the rejection and requires its commitment.
- With only a transcript, read it for assigned actions. Speaker labels from diarization
  are provisional: establish who spoke from the attendee list and transcript content,
  and state attribution uncertainty when they do not settle it. The calendar is the
  authoritative attendee list.

## Linked rows

When a decision or action row links a record you close or update, write the outcome and
its source pointer in the meeting row. Do the same when the linked record's own text
shows the outcome. Follow the thread-citation boundary when the meeting is another
thread's record.
