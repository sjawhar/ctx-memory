# Thread batch writes

Resolve each new quote with `ctx resolve <pointer>` to verify it before writing. Write
the thread's records in one `ctx_record_put` batch. Put the parent/index page that links
each new record in that same batch, never in a later call: read the page with
`ctx record show <path> --json` and add the link. Updating that parent/index is an
allowed exception to the thread-citation boundary. Include each last-read
`expect_sha256`; a new path uses `"absent"`. On `stale_record`, read again, reconcile
newer text and retry at most three times. If still stale, leave the thread out of `done`.
