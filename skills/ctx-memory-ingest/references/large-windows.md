# More than one answer holds

Read this when `ctx pending --json` answers with `later_windows` above zero, or lists a window
with a `page`.

When `later_windows` is above zero, more windows wait than the answer lists; handle the ones it
lists, and the next cycle gets the rest.

A window listed with a `page` holds more new messages than one answer lists: more than the
tree's page size (`page_messages` in its `ctx.toml`, 500 unless set), or more than fits in one
reply. It is worked one page a cycle, oldest messages first. The answer's delta lists only this
page: the window's `page.worked` oldest messages are done already, this page ends at message
`page.through` of its `new_messages`, and its `listed_pointers` are this page's messages.

1. Work the page as you would a window: read the records of the messages the delta lists, by
   their pointers, a few at a time, then write and verify their records.
2. Give each pointer of the page's `listed_pointers` a disposition in your last line, as the
   `skill://ctx-memory-ingest/references/dispositions.md` says, and end the windows-mode
   procedure. Do not read the next page in this cycle.

Once the session has ended, the runner records the page when each of its messages has a
disposition, and the next cycle's `ctx pending` lists the next page; after the window's last
page (`page.last` is true) it moves the marker past the window instead. A page one of whose
messages has no disposition is not recorded, and the next cycle reads that page again and no
page before it; the records already written for it are updated, not minted twice.
