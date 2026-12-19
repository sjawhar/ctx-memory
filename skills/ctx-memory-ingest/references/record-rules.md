# Record rules

Read this before the first write in either ingest procedure or a maintenance pass.

## Citations and tiers

- Only configured sources are citable.
- A citation points to committed tree content or to a pointer `ctx_resolve` answers, copied
  from a window, an assignment, resolve output or a linked source resolved through context.
  A web address a message holds is text of that message:
  never a record's source, nor a `tracked_by` entry but as
  `skill://ctx-memory-ingest/references/context.md` allows.
- Typical tiers: a counterparty's own message or a signed document is tier 1; a colleague's
  own message tier 2; generated meeting notes and summaries tier 3; a secondhand account
  tier 4. The calendar is the authoritative attendee list. Ignore automated notification
  noise unless a person acts on it.

## Records

- A commitment is a person's own undertaking, or an explicit named-person meeting action
  under meetings.md. A system alert or a problem report is a question, not a commitment.
- Read human Slack messages with their thread, one-line replies included. Thread mode
  follows the newest-200 plus quoted-pointer coverage rule in
  `skill://ctx-memory-ingest/references/long-reads.md` and states the unread count as a gap.
  A direct unanswered question is open; a person's own "I will" or "I'll" is their commitment.

### Metric series

Before writing or judging a metric, follow
`skill://ctx-memory-ingest/references/metric-series.md`.

### One item, its owner and its existing record

- Keep one record per decision, commitment or question of a thread. A step, review point,
  checklist or action row belongs in the record of the substantive item it serves. If no
  such record exists and the step serves no open item, give `not-a-record`; do not invent
  a generic change record. The named-person meeting action exception is in
  `skill://ctx-memory-ingest/references/meetings.md`.
- Every open record names `owner`, or `owner: unassigned` with a non-empty `owner_note`
  explaining why no one owns it: nobody is named, or nobody undertook it. A question's owner answers;
  a commitment's is the person who does it; a decision's is the person who decides. An item
  two or more people own names each of them, joined by `and` or commas
  (`Ada Lovelace and Alan Turing`), so that `ctx_open` finds it under each name.
- **A name from a meeting.** Before you write a name a meeting transcript or summary speaks
  or transcribes, look it up with `ctx_dossier` and `named: true`; a refused lookup finds no
  record. Its candidates are each person record whose `name` or one of whose `aliases` it is
  and, for a first name, each attendee on the meeting's calendar attendee list with that first
  name. A person counts once, and a short entry that repeats a full one (`Ada` beside
  `Ada Lovelace`) is one attendee. An attendee listed by address is the person whose record's
  `emails`, which `ctx_dossier` with `named: true` returns, lists that address, in any case;
  for a record that lists no address, also the person whose full `name`, of two or more words,
  is the part of the address before `@` with `.`, `_` and `-` read as spaces, in any case. Any
  other address is an attendee of its own, whose first name is the first word of that part,
  and a candidate for that first name that cannot resolve it, since no record names it. When
  the meeting has an attendee list, a person record off it is still a candidate but cannot
  resolve the name. With exactly one candidate, and that one able to resolve it, write that
  person as the tree already writes them, or else by their full name on the attendee list.
  Otherwise write a full name as the tree already writes that person, or as the source gives
  it; any other name, a nickname or a misspelling among them, is unresolved: it goes in
  neither `owner` nor `waiting_on`, and `owner_note`, or for an action row its
  `action_dispositions` entry (meetings.md), says so and names each candidate. Never guess.
- Text written by an agent or bot is tier 3, even verbatim. ctx tells who wrote a message,
  never a name: in an answer, an entry's `author_kind` (`bot` or `agent`) decides, and an
  entry without one is neither; in text, the line's first slot decides, the kind ctx writes
  right after the time (`[ts] (bot) name`, or `- time (bot) name in label` in a delta). A
  sign or `[bot]` anywhere else, in a name or a label, counts for nothing. Where an answer's
  `author_kind` and a file's slot disagree (after `agent_logins` changes, for one), the
  answer's `author_kind` wins. A line with no slot, in an older window's `rendered.md` or
  `delta.md`, tells nothing: use the answer's `author_kind`, or in `records.jsonl` a `raw`
  with a Slack `bot_id`, the `subtype` `bot_message` or the user `USLACKBOT`, or GitHub's
  `author_type` or `actor_type` `Bot`, or a GitHub login ending in `[bot]`. A message that
  says an agent wrote it is an agent's too. It names a person as owner only when that
  person's own message undertakes or decides, with two exceptions:
  a meeting action row that names a person, and a formal GitHub review request or assignment
  naming the person asked. Agent-authored text stays tier 3 in both exceptions. A bot's
  "we'll link it when it merges" is not a person's commitment. It needs an open item only
  when the thread waits on something no record holds; keep that item unassigned with
  `owner_note`. Otherwise retain the step in its existing item's record or give `not-a-record`.
- A later decision updates or closes the record it settles. Search before minting, and
  keep superseded values and their citations, with `superseded_by` when another record
  replaces the item: that record's path, with `.md`.
- A GitHub review request (`…#<n>/review-request/<seconds>`, `raw.kind` `by_name` or
  `ready`) or assignment (`…#<n>/assigned/<seconds>`) is one `question` record citing that
  pointer. Its `question` names the pull request or issue and the head; `owner` and
  `waiting_on` name the person asked. Newer `ready` text at the same pointer updates the
  same record to the new head. Mark it `answered` once that person's review of that head,
  or the request's withdrawal, is in the thread. When context names an open tracker item
  covering the pull request, add that item's link to `tracked_by` by the exact-match rules
  in `skill://ctx-memory-ingest/references/context.md`.
- Name `decided_by` only when a cited source names the person who decided. A recipient,
  a mention that asks nothing, a document owner, a meeting chair, an adjacent owner or
  "the team" does not establish ownership.
- Set `waiting_on` on an open question, decision or commitment to the people a cited
  source puts the question, the decision or the request to by name: addressed, @-mentioned,
  or someone's own message saying they will answer.
  - A mention counts when the message asks that person something or puts a decision to
    them, whether it is written as `cc @Name` or not; a cc that only informs does not count.
    `cc @Kim looks like you reviewed his PRs … Any thoughts?` puts the question to Kim;
    `cc @Kim for visibility` informs Kim.
  - A Slack message shows a person it @-mentions as `@` and their name, such as
    `@Ada Lovelace`; one ctx could not name shows the handle the message carried or else the
    bare id, such as `@U0123ABCD`, which names nobody.
  - A document's owner, a meeting's chair, or the person a question only seems addressed to
    is not enough.
  - A person named in `waiting_on` is written in the full-name form the tree already uses for
    that person (as `owner`, `raised_by` or `waiting_on` elsewhere), or as the link to their
    person record: a Slack display name or handle is mapped to it, and a mention that cannot
    be mapped to a person the tree knows is written as the name the source gives.
  - Take a person off `waiting_on` when a cited message from them answers or decides, or a
    cited source settles the item or hands it to someone else; leave the list out when the
    sources name nobody. Never set or keep a name by inference.
- A new signal updates the record or open item it belongs to before a new record is
  created. An update, also of the index or parent page that links a new record, starts
  with `ctx_record_show`, and the write puts back the whole record
  (`data.text`) with the new evidence added, naming its `data.sha256` as `expect_sha256`
  (`"absent"` for a new path): `ctx_record_put` replaces the file, so text left out is lost,
  and the server refuses the write as `stale_record` when the record changed since that read.
  An update checks the record's existing `owner`, `decided_by` and `waiting_on` by the rules
  above, and corrects them when the sources it cites do not establish them or a newer cited
  source settles the item. It keeps an owner the cited sources still name when only **A name
  from a meeting** fails to resolve that name again. A newer cited source that hands the item to
  someone else, or says its owner no longer has it, removes that owner even when no rule above
  names the new one: write the new owner when one does, or else `owner: unassigned` with an
  `owner_note` that names the handoff, as a person leaves `waiting_on` when a source hands the
  item away. It keeps every `tracked_by` entry people wrote; the cycle only adds one,
  as `skill://ctx-memory-ingest/references/context.md` allows.
- Every record's body says what its sources say. A put that names a record writes all of
  it, so a body left empty, or holding only a stand-in such as `PLACEHOLDER`, `TODO`, `TBD`
  or `[rest of record unchanged]`, replaces the record's content with nothing. The server
  refuses, as `empty-body`, a write that empties a body that said something, or a new record
  with none. Write each record of a batch whole in the call that writes it.
- Give decisions/questions `revisit_by` and commitments `due`, including after closure.
  Use a date the source states; resolve relative dates against the source message's time
  and stated timezone, not the run's date. Retain the existing cited or operational date
  when no new source replaces it; only new source evidence or the daily revisit review
  resets it. If no source gives the required date, use an operational review date: 14 days
  after the source message, unless the tree's ingest notes set another horizon. Add the
  body line `No date stated; review by <date>`. If stated words such as "next Friday" cannot
  be resolved from the source's time and timezone, use that same default review horizon,
  retain the ambiguous words and explain why they could not be resolved. Label the date
  as a review date, not a promise or source deadline. The daily revisit pass acts on these
  dates; an absent or ambiguous date never blocks. Keep every other required schema field.
  - Stated: a source says "due 2026-11-10"; use `due: 2026-11-10`.
  - Relative: a source dated 2026-11-02 says "tomorrow"; use 2026-11-03.
  - Absent: a source dated 2026-11-02 states no date; the default review date is 2026-11-16,
    in `due` or `revisit_by`, with `No date stated; review by 2026-11-16` in the body.
- When a record carries a current-state date, use the date of its newest underlying
  fact, not the date the cycle ran.
