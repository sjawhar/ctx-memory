# Converting a meeting

The meeting step of `skill://ctx-memory-ingest/references/threads.md` and the windows-mode
procedure in `skill://ctx-memory-ingest/references/windows.md` send you here for meeting
notes, a transcript or a calendar event.

- Keep one meeting record, with notes and transcript as separate sources. Check generated
  notes against the transcript when available. Notes alone are usable: state that the
  transcript is missing and which actions remain unverified; generated notes stay tier 3.
- Where a transcript and generated notes disagree, the transcript's people's words win.
  Apply later source evidence in source-time order, retaining earlier values as superseded.
- Mint or update a commitment for each action-list row naming an identifiable person,
  unless the action is already closed or the source rejects it. A generated note's named
  action row is an explicit exception to the bot-text own-undertaking test: it can name
  that person as owner while the generated source stays tier 3. For "Ada to send the
  draft", Ada is the owner, not its recipient. Read record-rules.md for required dates.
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
