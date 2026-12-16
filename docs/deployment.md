# Deploying ctx-memory

A team deployment runs three programs against one tree, kept in a git repository, and one data directory on a share every program mounts:

- **the server**, `ctx serve`, the only writer of records, which every agent and person reads and writes through ([README](../README.md#remote-mode));
- **the fetch job**, `ctx fetch` on a schedule, which stores each source's new messages as a window in the data directory ([sources.md](sources.md));
- **the ingest cycle**, [`runner/run-cycle.sh`](../runner/run-cycle.sh) on a schedule, one headless Oh My Pi (omp) session that turns the pending windows into records through the server ([the ingest skill](../skills/ctx-memory-ingest/SKILL.md)).

This page is the contract between those programs and the deployment that runs them: what to install, the arguments and environment each takes, and what each checks. It names no platform account, project or address; a deployment supplies its own. The programs were built to run as Cloud Run services and jobs with a Filestore share, and the names below that are Cloud Run's or Google Cloud's say so. [One machine](#one-machine) runs all three on one Linux machine for one person, with no cloud account.

## What a release holds

Each `v*` tag publishes, through [`.github/workflows/release.yml`](../.github/workflows/release.yml), once the tagged commit passes CI:

- `ctx-x86_64-unknown-linux-musl.tar.gz` and `ctx-aarch64-unknown-linux-musl.tar.gz`, static Linux builds, and `ctx-aarch64-apple-darwin.tar.gz`, each holding the `ctx` binary alone;
- `ctx-memory-<version>-share.tar.gz`, the tag's `skills/` and `runner/` trees, which an image installs beside the binary;
- `SHA256SUMS`, and a GitHub build attestation of each archive (`gh attestation verify <archive> --repo sjawhar/ctx-memory`);
- once those are published, two `linux/amd64` images built from them by [`.github/workflows/images.yml`](../.github/workflows/images.yml), each tagged with the version and, for the newest release, `latest`, and each with a GitHub build attestation: `ghcr.io/sjawhar/ctx-memory/server` for the server and the fetch job ([`images/server/Dockerfile`](../images/server/Dockerfile)), and `ghcr.io/sjawhar/ctx-memory/agent` for the ingest cycle ([`images/agent/Dockerfile`](../images/agent/Dockerfile)). The [README](../README.md#the-images) says how to run them.

An image builds from a release, never from a checkout: download the archives from the release, check each against a SHA-256 the image's own build pins, and unpack them. The share archive's `runner/omp.lock` names the omp release the runner is tested against and that archive's SHA-256, so an image that installs omp from it runs the build the runner's tests drove. The published images build that way, with the version and each SHA-256 taken from the release's `SHA256SUMS` once each archive's attestation is checked; a deployment that builds its own can start from their Dockerfiles. Those download through GitHub's REST API, which answers 60 anonymous requests an hour from one address; a build given a GitHub token as the build secret `github_token` (`docker build --secret id=github_token,env=GH_TOKEN …`) downloads with that token, as the published images' build does.

## The server and the fetch job

Both run the `ctx` binary in an image that also holds `git` and the CA certificates (`ca-certificates` on Debian), such as `ghcr.io/sjawhar/ctx-memory/server`. Neither keeps a tree on the share: each clones its own into its container's disk.

| Variable | Server | Fetch job | What it is |
| --- | --- | --- | --- |
| `CTX_MEMORY` | yes | yes | Where the container keeps its clone of the tree, on its own disk. |
| `CTX_MEMORY_REMOTE` | yes | yes | The tree's git URL. At start `ctx` clones it into an empty `CTX_MEMORY`, puts a clone it made itself back the way the remote has it, and fast-forwards any other clone. |
| `CTX_SECRET_GITHUB_APP` | yes | unless `CTX_SECRET_GITHUB_TOKENS` | The Secret Manager secret holding the GitHub App's credential, the JSON `{app_id, private_key}`. `app_id` is a number, as GitHub's `GET /app` answer gives it, or a string of digits; other fields, such as `client_id`, are ignored. `ctx` mints installation tokens from it, keeps each until it is near expiry, and sends one on every git call; the GitHub source reads with it too. A `github_app` credential that is named but cannot be read or parsed is an error, and git does not run without it: `ctx` exits with that error at start, and a running server, once the token it holds is near expiry, fails each follow pass (its `following main:` line) and each write (its `write failed:` line) with it. |
| `CTX_SECRET_GITHUB_TOKENS` | | instead of `CTX_SECRET_GITHUB_APP` | The Secret Manager secret that a minter outside `ctx`, which holds the App's key, writes the App's installation tokens to, so the fetch job holds no key. Its newest version is one JSON object from each installation id to `{owner, token}`: the login of the account the installation is on, and a read-only installation token; other fields are ignored, and an entry whose token is empty counts as no entry. The GitHub source reads that version again before it lists each installation's repositories, again before it reads each installation's repositories, and again when GitHub answers a token with `401`, after which it sends the refused request once more. Each time `ctx` opens the clone to reach `CTX_MEMORY_REMOTE`, as at start for the clone or the pull, it reads the secret again and gives git the token whose `owner` is the remote's owner; with no such entry, `ctx` exits with an error that names the owner, before git reaches the remote. `ctx` mints no token, signs no JWT and looks up no installation. The tokens are read-only, so the server, which pushes, keeps `CTX_SECRET_GITHUB_APP`. Set it beside a variable that names an app key, `CTX_SECRET_GITHUB_APP`, `CTX_CREDENTIAL_GITHUB_APP_FILE` or `CTX_CREDENTIAL_GITHUB_APP`, or set it empty, and `ctx` refuses to start, naming the variables. A `github_app` entry under `[credentials]` in the tree's `ctx.toml` is not refused: nothing reads it while this variable is set. |
| `CTX_DATA_DIR` | yes | yes | The data directory on the share. |
| `CTX_STATE_DIR` | yes | yes | The container's own state directory, never on the share. |
| `CTX_LEASE_BUCKET` | yes | yes | The Cloud Storage bucket the leases live in. Required on Cloud Run: two copies can run at once there, and the lease keeps one the only writer. |
| `CTX_SERVER_AUDIENCE`, `CTX_SERVER_PRINCIPALS` | yes | | The audience every identity token at `--listen` must carry, and who may call it (`--audience`, `--allow-principal`). |
| `CTX_SERVER_LOCAL_CALLER` | with `--local-listen` | | Who every request at `--local-listen` is, as `Name <email>` (`--local-caller`) ([One machine](#one-machine)). |
| `CTX_EMBED_MODEL`, `GOOGLE_CLOUD_PROJECT`, `GOOGLE_CLOUD_LOCATION` | optional | optional | Meaning search with a Vertex AI embedding model. |
| `CTX_SECRET_SLACK`, `CTX_SECRET_SLACK_APP`, `CTX_SECRET_GOOGLE`, `CTX_GITHUB_INSTALLATIONS` | | as configured | Each source's credential and settings ([sources.md](sources.md)). The Slack source reads direct messages only with a token that holds the direct-message scopes, which `ctx slack login` asks for only for a tree that sets `direct_messages = true`: set it in a checkout of the tree, update the live app from what `ctx slack manifest` prints there, and run `ctx slack login` there, before the fetch job's tree sets it ([sources.md](sources.md#turning-direct-messages-on)). |
| `CTX_EXCLUDE` | yes | yes | Pointer patterns of messages the deployment never ingests, comma-separated, added to the tree's `ingest.exclude` ([sources.md](sources.md#excluded-and-repeated-messages)). Set it on both: the fetch job skips and drops what it names, and the server leaves it out of every delta it answers with, including windows fetched before the pattern existed. |
| `CTX_GMAIL_EXCLUDE_LIST_IDS` | yes | yes | List-IDs whose mail the Gmail source never stores, comma-separated, added to its `exclude_list_ids` ([sources.md](sources.md#gmail)): GitHub's notification mail about a repository is `<repo>.<owner>.github.com`. The fetch job drops that mail before it is a record, and a server whose Gmail source can run drops it from a live resolve. |
| `CTX_GITHUB_EXCLUDE_REPOSITORY_IDS` | | yes | GitHub's ids of repositories the GitHub source never reads, comma-separated, added to its `exclude_repository_ids` ([sources.md](sources.md#github-source)), so a renamed or transferred repository stays excluded. The fetch alone reads it: the GitHub source has no resolve, so the server never runs it. |
| `CTX_EXCLUDE_KEYS` | yes | yes | Project keys of the content net, comma-separated, added to the `exclude_keys` of the Gmail, Slack, Drive and Calendar sources ([sources.md](sources.md#excluded-and-repeated-messages)): an item whose text names one, as `<KEY>-<number>`, `dispatch://<KEY>` or `/projects/<KEY>`, is dropped before it is a record. The fetch job drops such items, and a server whose Gmail or Slack source can run drops them from a live resolve. |
| `CTX_EXCLUDE_TERMS` | yes | yes | Whole terms of the content net, three characters or more, comma-separated, added to the `exclude_terms` of the Gmail, Slack, Drive and Calendar sources: an item whose text names one, in any case, is dropped before it is a record. For a term a deployment keeps in a secret, such as a project's name. |
| `CTX_EXCLUDE_REPOSITORIES` | yes | yes | Repositories of the content net as `owner/name`, comma-separated, added to the `exclude_repositories` of the Gmail, Slack, Drive and Calendar sources: an item that names one, `github.com/owner/name` included, is dropped. A bare name is refused, since it would drop every item that mentions the word. |
| `CTX_EXCLUDE_EMAILS` | yes | yes | Whole addresses of the content net, comma-separated, added to the `exclude_emails` of the Gmail, Slack, Drive and Calendar sources: a mail an excluded address sends, receives, or is carried for in a list's or relay's headers, a Slack message whose text names one, a file one owns, last modified, shared or holds a permission on, and an event one organizes, created or attends is dropped before it is a record. An empty entry is skipped, so `,` names no one. |

Ingest sources apply each of the six variables above, and any of the settings they add to, only with `--content-net`, which `fetch` and `serve` take (`ctx fetch --content-net`, `ctx serve --content-net --listen …`); without it `fetch` and `serve` stop before they read anything while one names anything, and a source refuses a setting it is given. Pass it to those processes wherever the variables are set: a ctx too old to apply them refuses the argument and does not start, so the deployment never runs one that would store what they exclude. Stored Slack mention filling always applies the net without requiring the flag; an invalid net disables filling and warns without its values, rather than failing the read. Each drop is logged to standard error as one JSON line naming its reason, key and pointer ([sources.md](sources.md#excluded-and-repeated-messages)). The settings act only on what a source reads from then on: set them, then start keeping a project's items out only once every fetch that started before has ended.

The server's arguments are `serve --listen <addr> --allow-principal <email|@domain>…` for callers that bring a Google identity token, and `--tailnet-listen 127.0.0.1:<port>` for a Tailscale sidecar in the same instance, which reaches it on loopback and names the caller with Tailscale's login header. A tagged node (the ingest job's sidecar, for example) gets no login header from Tailscale Serve; to let it call the server, add `--tailnet-allow-tag tag:<name>` (`CTX_SERVER_TAILNET_TAGS`, repeatable or comma-separated) and `--tailscale-socket <path>` (`CTX_TAILSCALE_SOCKET`), the unix socket of the sidecar's tailscaled local API, which the server must be able to read. The server then asks tailscaled who the address Tailscale Serve wrote into `X-Forwarded-For` is and answers a node carrying an allowed tag under that tag's name ([README](../README.md#remote-mode)); without both flags, and `--tailnet-listen`, it refuses to start. `--local-listen 127.0.0.1:<port>` is for a machine with one person on it ([One machine](#one-machine)). Run one instance at a time: a server holds the `server` lease while it runs, and a copy that cannot cover a write with the lease answers it `503` and commits nothing. A rollout moves traffic to the new copy before the old one stops, so the new copy meets the old copy's lease at each deploy: for `--handover` seconds from when it opens its listeners (300 by default), while it has never held the lease, it answers such a write `503` with `Retry-After` and logs `write deferred:`, which `ctx` sends again after that pause; any other write it cannot cover logs `write failed:`. Any copy also answers `503` with `Retry-After: 30` and logs `write deferred:` for a write whose push the remote failed on its own side — made again inside the write up to twice, 2 seconds apart, while the request has been in the server under 30 seconds, each retry logged `push retried (…)` — after it has put its clone back and seen that the remote does not hold the commit, as during a hosting service's outage; `ctx` sends that write again too, while 180 seconds have not passed since its first try. A guarded put whose record changed since its writer read it is answered `409` `stale_record` and logs `write stale: <route> 409 <paths>`: the writer reads the record again and writes again, which writers that share records, such as parallel ingest workers, do all the time. An alert on failed writes matches `write failed:` and leaves `write deferred:` and `write stale:` alone; an alert on the request log can leave out `result: deferred`, which is filed as `WARNING`. A real second writer that a new copy meets in its first `--handover` seconds is deferred too, so its `write failed:` line can come up to `--handover` seconds late. A startup probe can connect to the `--listen` port, which the server opens only after its first health check passed and after its record index was built and every window's `delta.json` that `ctx open` reads was read, each of them done, failed, or still running when `--index-wait` seconds (90 by default, one bound for both) ran out. That index is replayed from every window on the share whenever `CTX_STATE_DIR` holds none, which a container's does at every start, and the deltas are read at every start too, so give the startup probe at least `--index-wait` plus the health check to reach the port — Cloud Run's default TCP probe, at `periodSeconds × failureThreshold`, is what bounds it — and raise both together where the share has grown enough for the replay to need it. A copy that binds before the deltas are read says so in one line on standard error, and its first `ctx open` reads what is left, as every first `ctx open` did before. `/healthz` is the health endpoint ([README](../README.md#remote-mode)).

The fetch job's argument is `fetch`. Its timeout must not be longer than 3,600 seconds: at fetch start it renews a Slack token that expires within that time (`FETCH_JOB_MAX_RUNTIME_SECONDS` in `src/api/slack.rs`), so a longer run could outlive the token it renewed. The Slack app it signs in with is created from [`slack/app-manifest.yaml`](../slack/app-manifest.yaml) ([sources.md](sources.md#the-ctx-memory-slack-app)).

The fetch prepares every selected source before starting any of them, then runs different source kinds concurrently. Sources of the same kind run one after another in `ctx.toml` order. The built-in `github` source kind sends at most one GitHub request at a time. An external source kind using the App's credentials runs beside it and is not covered by that limit. The fetch applies results in `ctx.toml` order and publishes the window and cursors after all sources finish. A source that cannot be prepared prevents every source from starting; a failed stream holds its own cursor.

The fetch job keeps its index on the share, in `fetch-index/` under `CTX_DATA_DIR`, so an execution that starts with an empty state directory reads only the windows published since the last one ([sources.md](sources.md#what-each-directory-holds) says how). It writes the index back under the fetch lease, and the share needs room for about twice the index while it does. An execution killed while it writes the index back, as at the job's timeout, leaves a temporary copy of up to the index's size in `fetch-index/`; the next execution that writes the index back removes it before it writes its own. When the kept index cannot be used or an indexed window was removed, the fetch reads every complete window. A changed `records.jsonl` also causes a rebuild when a message whose latest indexed delivery was in that window comes again ([sources.md](sources.md#excluded-and-repeated-messages)). The rebuild reads the whole share. Standard error carries these lines, with the warnings the index write-back names just before its line:

- `ctx fetch: index: kept, <bytes> bytes, <n> window(s) caught up`, or `ctx fetch: index: rebuilt (<why>), <n> window(s) caught up`, where `<why>` is `no kept index`, `kept index of version <n>`, `kept index unreadable: <error>` or `indexed window removed or changed`;
- `ctx fetch: index timing: copy <s> s, catch-up <s> s`: opening the local copy of the kept index, including its checks, then catching up the windows it lacks;
- after all sources finish, for each source in the order `ctx.toml` lists them, `ctx fetch: source <id>: <s> s`: how long it ran, in seconds. A Slack source also writes `ctx fetch: source <id>: calls <method> <n>, 429s <m>; …; threads with a reply newer than latest_reply <k>` as it runs: for each Web API method its reads called, the requests it sent, retries included, and how many of them Slack answered with a rate limit (`429`, or `ratelimited` in the body); then how many threads it read had a reply, posted by the window end, newer than the `latest_reply` the channel's history showed for them, or `unknown` when the fetch failed. A reply posted after the window end can come while the run reads, so it is not counted. That count should stay 0: the source skips a thread whose `latest_reply` is at or before the cursor, so a `latest_reply` that lags a new reply would lose that reply ([sources.md](sources.md#what-a-fetch-reads)). The token renewal at fetch start is not among the calls, and a fetch that could not get a token writes no such line;
- right after each source's `ctx fetch: source <id>: <s> s`, `ctx fetch: lag: source <id> <s> s (stream <name>)`: how far behind the source's furthest-behind stream is, in whole seconds, the first stream by name among equals. A stream's lag is the time from the end of the last window in which it read to its end (its `stream_end` was `ok` and did not say `stopped`, [sources.md](sources.md#protocol)) to this window's end, so a stream that read to its end in this window reads `0`. A stream that one run's bound stopped short of the window end keeps growing with every run until one reads it to its end ([sources.md](sources.md#cursors)): a GitHub repository that the run's request budget, its installation's rate limit or GitHub's throttle stopped, whose watched items the run's GraphQL fact budget or an unanswered fact query left for a later run, that the run could not list because GitHub refused an installation's listing or gave no answer on a public repository, or that holds its cursor while the watch list cannot be read; a Gmail history walk at 2,000 messages; the Drive changes feed at 500 files, or a Meet stream that finds no Meet folder; a Matrix room that the run's request budget, the homeserver's rate limit, 50 pages or 100 lookups stopped; and a stream that reads a long gap seven days at a time. So does a stream that fails. A stream that holds an item dated after the window end read to its end: that item belongs to the next window. `lag.json` in the data directory keeps what the lag counts from ([sources.md](sources.md#what-each-directory-holds)); a `lag.json` removed or reset starts each stream's clock again at the next window. A source that has never reported a stream, as one whose installations list no repository, prints no line; a source whose streams all leave its reports keeps the entries it had, and its line goes on counting from them. `ctx fetch: lag unreadable: <error>; each stream's lag counts from this window` says the file could not be read, and `ctx fetch: lag not kept: <error>` that it could not be written; neither fails the fetch;
- `ctx fetch: index: rebuilt (indexed window <id> changed), <n> window(s) read`: a source sent a message whose latest indexed delivery was in that window, and the window's records file changed or disappeared;
- `ctx fetch: index kept: <bytes> bytes`, or `ctx fetch: index not kept: <error>`, which fails nothing: the next execution reads the windows the kept index lacks. Two warnings can come before it:
  - `ctx fetch: index leftover not removed: removing <file>: <error>` names each copy a killed execution left that this one could not remove, and `ctx fetch: index leftover not removed: listing <directory>: <error>` says it could not list `fetch-index/` at all; either way the write-back goes on, and the next execution tries again;
  - `ctx fetch: index not synced: <directory>: <error>` says the new index was renamed into place but its directory could not be synced. The index counts as kept; a crash of the file server before it syncs on its own can bring back the old one, and the next execution then reads the windows that one lacks;
- `ctx fetch: publish timing: window <s> s, previous <s> s, delta <s> s, complete <s> s, index <s> s, cursors <s> s, keep <s> s`: writing the window, finding its predecessor, computing and writing its delta, completing it, noting it in the index, moving cursors, backfill and lag, and keeping the index;
- last, `ctx fetch: timing: index <s> s, sources <s> s, publish <s> s, total <s> s`, in seconds: opening the index and reading the windows it lacks, running the sources, publishing the window with the cursor move and the write-back, and the whole run from its start.

[`scripts/fetch-runs`](../scripts/fetch-runs) measures a fixed UTC span with the caller's gcloud:

```sh
CTX_FETCH_JOB=<job> CTX_FETCH_REGIONS=<region>[,<region>…] \
  scripts/fetch-runs --from <pin-time-UTC> --to <pin-plus-72h-UTC>
```

Run this at least 15 minutes after the 72-hour span ends. Both bounds are UTC RFC 3339 times, such as `2026-12-01T12:00:00Z`, and `--to` is required. `--hours N` can replace `--from`, calculating the start as `--to` minus N hours (72 by default). An end less than 15 minutes ago gives `UNKNOWN` and the time the span can be read. An execution that started in the span and had not ended when it was read gives `UNKNOWN` too, naming the execution: read the span again once it ends. Neither bound is shifted.

Each scheduled quarter-hour start in the span is a slot. The report counts scheduled starts, executions, execution successes and published windows separately. Success or a `ctx fetch: timing:` line proves publication, so a run that publishes and then exits with a source error still counts. Published runs' completion minus start times give the duration median; timing lines give each phase's median. When available, the report also gives each source's median, the index and publish parts' medians, and the count of GitHub rate-limit pauses for published runs. These diagnosis lines do not affect the verdict. Cloud Run retains only some executions, so the script also reads the job's system-event audit log and joins executions by name. The driver works with jq 1.7 and jaq 3.1.1.

The driver exits 0 only when the duration median is at most 300 seconds (or `--max-median-seconds S`), every slot published a window, and no execution logged `lease is held by`. Every lease-held execution is listed by name and fails the verdict even if another execution published in the same slot. Exit 1 means failure or `UNKNOWN` (nothing listed, an unreadable response, a span not ready to read, or an execution in it that had not ended); exit 2 means a usage error, a missing `--to` among them.

Where the share lets only root write, both containers run as root.

[`scripts/sweep-runs`](../scripts/sweep-runs) lists a repository's sweep workflow runs over a fixed UTC interval: `scripts/sweep-runs --repo OWNER/NAME --workflow sweep.yml --branch main --from <start-UTC> --to <end-UTC>`. It reads the failed runs' logs and reports orphan findings, other sweep findings, failures without a sweep, cancelled or unfinished runs, and unread logs. The interval includes its start and excludes its end. Exit 0 means no run reported orphan or other sweep findings; exit 1 means at least one did. Exit 2 means the input was invalid or the reading is unknown, including an empty window, an unreadable log or a list that may be cut at 1,000 runs. A failed run without sweep output is counted separately and does not by itself change exit 0.

### Enabling the GitHub eligibility rule

The GitHub App needs `statuses: read` and `checks: read` for a change ever to be marked ready.

Before enabling the rule in the deployed tree, run [`scripts/eligibility-check`](../scripts/eligibility-check) with a configuration that enables it, on a copy of the data directory. The driver copies the tree and state into an empty work directory, links the existing windows there, fills the copy, and writes the report and its input rows under `--out`. Give it the fetch job's source credentials, a read-only mount of the source data directory, and local writable work and output directories:

```bash
scripts/eligibility-check --share /mnt/ctx --from <first-window> \
  --tree /srv/tree --config /srv/eligible-ctx.toml \
  --work /srv/eligibility-work --out /srv/eligibility-results \
  --expect-kept /srv/expect-kept.txt --expect-ready /srv/expect-ready.txt
```

`--from` includes that window and every later one. The expectation files hold one message pointer (`--expect-kept`) or GitHub item pointer such as `github:example-org/tasks#58` (`--expect-ready`) per line. `--github-source <id>` selects a source whose id is not `github`; `CTX_BIN` selects the binary. The first fill fetch uses `--watch-waiting`; later ones revisit the watch list and read on from where the one before stopped, and the driver makes another only while every facts-unread line of the one before is retryable: a spent GraphQL fact budget (`graphql-budget`) or REST request budget (`rest-budget`), never a REST rate limit (`rest-rate-limit`, `rest-throttled`) or any other reason, which ends the fill `UNKNOWN` at once. The fill makes at most 20 fetches by default (`--fill-runs <n>`). Unanswered facts or an exhausted fill limit produce `UNKNOWN` and exit 1, not a successful check. The output includes `fill-<n>.json`, `fill-<n>.log`, `requests.jsonl`, `rows.jsonl` and `report.txt`. A successful check exits 0; a failed or unknown check exits 1; invalid arguments exit 2.

Once the check passes and the rule is enabled, run `ctx fetch --watch-waiting` once against the deployed data directory, with the ordinary fetch job's identity, credentials and lease. This seeds the watch list from items named in windows after the marker, then fetches normally. It recovers review requests whose checks changed without updating the issue feed. Subsequent scheduled runs use ordinary `ctx fetch`; they revisit waiting requests without needing the flag again.

The fetch writes a JSON line to standard error for each review-request decision:

```json
{"event":"review-request","item":"github:example-org/tasks#58","to":"person","verdict":"waiting","why":"checks"}
```

`to` is `person` or `team`. `verdict` is `by-name`, `ready`, `waiting` or `not-eligible`; `why` gives the decision's reason. The line contains the item pointer, not its title, body or the person's login. Keep these lines with the fetch logs: they include requests that produce no stored record, and the check driver collects them in `requests.jsonl`.

### The server's request log

The server writes one line of JSON to standard output for each request any listener takes, and Cloud Run puts each line in its entry's `jsonPayload`. A request is logged when its answer is ready, or, when its caller hangs up first, at that moment. Cloud Run's own request log covers only `--listen`: a request through the Tailscale sidecar reaches the server on loopback, and only this log has it. The only other lines on standard output are the `listen <addr>`, `tailnet-listen <addr>` and `local-listen <addr>` lines the server prints when it binds a port. Standard error keeps the lines an alert matches ([README](../README.md#remote-mode)).

| Field | What it is |
| --- | --- |
| `time` | When the request was logged: RFC 3339, UTC, to the millisecond. Cloud Logging takes it as the entry's timestamp and leaves it out of `jsonPayload`. |
| `severity` | `INFO`; `WARNING` for a `4xx` answer or none, and for a deferred write; `ERROR` for any other `5xx` answer. Cloud Logging takes it as the entry's severity and leaves it out of `jsonPayload`. |
| `door` | `tailnet` for `--tailnet-listen`, `identity-token` for `--listen`, `local` for `--local-listen`. |
| `caller` | The Tailscale login name at `tailnet`, or, for a tagged node `--tailnet-allow-tag` admits, its allowed tag (`tag:ctx-ingest`); the email of the identity token's principal at `identity-token`; the email of `--local-caller` at `local`. `null` for a caller the server did not identify, for `/healthz` and `/v1/protocol`, which take no identity, and for the `404`, `405` and `413` answers axum gives before a handler identifies anyone. Tailscale Serve sends no device name, so no line names the node. |
| `session` | The session the caller says it is: the one value of the request's `X-Ctx-Session` header, which `ctx` fills from `CTX_SESSION`, else `OMP_SESSION_ID`, else `PI_SESSION_ID`, else `CLAUDE_CODE_SESSION_ID`. Self-reported: any caller can write any value there, so it tells apart the sessions behind one `caller` and proves nothing, and the server never uses it to decide anything. Logged only when it is 1 to 128 ASCII letters, digits, `.`, `_`, `:` and `-`, with any credential or identity token in it replaced by `[redacted]`, as in `path`. Absent when the request carries no such header, carries it twice, or carries a value of another shape; present on any request that carries one, `/healthz` and a request from a caller the server did not identify included. |
| `command` | The ctx command: `search`, `open`, `record show`, `resolve`, `pending`, `delta` or any other command a caller sends to `/v1/command`, one it refuses included; `record put`, `record rm`, `marker advance` and `marker page` for the write routes; `healthz` for the probe; `protocol` for `/v1/protocol`. A `/v1/command` argv that clap refuses is named by its first word, when that is a command a remote caller may run, and the subcommand after it, when clap knows one by that word. `null` when the server cannot tell: a `/v1/command` request from a caller it did not identify or with a body it cannot read; an argv that names no ctx command, or that clap refuses and that does not start with a command a remote caller may run; a request for a window's context that the local door refused as a web page's ([One machine](#one-machine)); and a path no route has. |
| `path` | The record path of `record show`, `record put` and `record rm`, as one line with control characters shown as spaces, any credential of a shape the server refuses in a write and any identity token, or the start of one, replaced by `[redacted]`, and cut after 300 characters with `…` added. Absent for other commands, and for an argv clap refuses. |
| `paths` | The record paths of a batch put (`/v1/records/put-batch`), each as `path` gives one, in the order the batch names them. Absent for other requests, and for a batch whose body the server could not read. |
| `query_chars` | How many characters the text of a `search`, or the entity of a `dossier`, holds. Absent for other commands, and for an argv clap refuses. |
| `result` | `ok`; `exit-<code>` for a command that ran and exited non-zero; `refused` for a write a check refused (`422`); `deferred` for a write a new copy deferred while the copy it replaces still held the write lease, or one whose every push the remote failed on its own side (`503` with `Retry-After`, logged `write deferred:`); `unanswered` for a request whose caller hung up before its answer was ready, which hyper then drops (a write runs on: it lands, or prints its `write failed:`, `write deferred:` or `write stale:` line as any write that does not land does); otherwise the status's class: `bad-request` (`400`), `unidentified` (`401`), `not-found` (`404`), `method-not-allowed` (`405`), `conflict` (`409`: a lost race, and a stale guarded put, logged `write stale:`), `too-large` (`413`), `server-error` (`500`), `unavailable` (`503`), or `http-<status>`. |
| `refusals` | For a refused write, the `kind` of each finding that refused it, in the answer's order, such as `gap`, `quote` or `credential`. Absent otherwise. |
| `status` | The answer's HTTP status; `null` when the request was unanswered. |
| `duration_ms` | Milliseconds from the request reaching the server to its answer being ready, or to its caller hanging up. |
| `response_bytes` | How many bytes the answer's body holds: `0` for an answer to `HEAD`, and `null` when the request was unanswered or the length is not known before the body is sent, which no answer the server gives today is. |

A line carries nothing else from the request: no other argument, no search text, no quote, no record text, no draft that `cite verify` sent, no session named in a write's body and no identity token.

A request never waits for its line. A thread of the server's own writes the lines, from a queue of 1,024: when standard output is not read — a log collector that stopped — the pipe fills, then the queue, and later lines are dropped while the server answers on. The first dropped line, and the first line standard output refuses, are each said once on standard error, from a thread of their own, so a full standard error stops no request either. A stopping server waits up to 2 seconds for its last lines to be written.

### Replaying windows the ingest never read

`ctx fetch --replay <cohort> [--max-messages N] [--max-windows M]` delivers again, as new messages in new windows, messages that windows already delivered and that the ingest never read, such as the messages of windows its session could not open. The cohort file lists them, one line each: the window that first delivered the message (its origin window), a tab, and the message's pointer, sorted by window, then by pointer. A line of another shape, a file out of that order, a pointer listed under two origin windows, and a file that lists no message are refused.

Each run takes the first origin window no run has replayed, whole, however many messages it keeps, then each next one, whole, while the run's kept messages stay at most `N` (350 unless given) and its origin windows that keep a message at most `M` (25 unless given). A message the deployment excludes (`ingest.exclude` and `CTX_EXCLUDE`) is left out, counted in `excluded`, and not looked up; it counts against neither limit, and an origin window that keeps nothing is taken and writes no window. The run writes one window for each origin window that keeps a message, with one record for each kept message: the version the store holds now (the one the newest fetch saw), not the copy in the origin window, and new even when the store already delivered it unchanged, ordered as a fetch's window is, by source, then time, then pointer. Each window's manifest names its origin window in `replay_of` and the cohort file's SHA-256 in `replay_cohort`, and its delta is computed as a fetch computes one. The run stages its windows at the later of now and a second past both the newest window and the window the marker holds, so every replay window sorts after them and `ctx pending` lists it. A replay contacts no source and moves no cursor. It notes each origin window it took in `replay/<cohort file name>.json` in the data directory, beside the cohort's SHA-256, so the next run goes on after it; a cohort of the same file name and another SHA-256 is refused, so a second cohort takes a file name of its own. A window a run published counts as replayed in every later run of the same cohort, even when that run stopped before it noted it, so no origin window is delivered twice.

A replay takes the fetch's lock and, with `CTX_LEASE_BUCKET` set, the fetch lease: while another fetch holds either, it fails at once (`fetch already running`, or the lease's holder) and writes nothing. A kept message the store does not hold fails the run, naming the message and its origin window, before any window is written.

With `--json` it answers `{"windows": […], "replayed": […], "excluded": <n>, "remaining": <n>}`: each window it wrote, oldest first, in the shape a fetch answers with its window, with `replay_of` added and no cursor moved; the origin windows it took, in the cohort's order, those that kept no message among them; how many cohort lines of those the deployment excludes; and how many origin windows of the cohort no run has replayed yet. A run with nothing left writes no window and answers `excluded` and `remaining` 0. A release before the one that added `--replay` refuses the manifest of a replay window, because it does not know `replay_of`: once the data directory holds one, `ctx pending`, `ctx fetch` and the server of such a release fail on it. So the server, the fetch job and the cycle's `ctx` all run this release or a later one before the first replay, and none of them goes back to an earlier release while a replay window is in the data directory.

## The ingest cycle

The cycle reads text that people outside the deployment wrote, so its session runs with the narrowest rights that still do the work, and `run-cycle.sh` refuses to start one when its image or its job does not hold what follows. Each refusal is one `run-cycle: refusing to start the session: …` line on standard error and exit status 1. Its header comment says why each check is there.

Sessions of one run may run beside each other, and a maintenance pass may run beside an ingest cycle. Each session has its own execution-suffixed directory, capture, root-written status and `CTX_SESSION` job-log label. The runner waits for every session it started and seals every transcript on exit; a termination signal reaches all of its running sessions and marks each terminated, while a session whose omp had already exited keeps the end it had and is judged on it, so a worker that gave its final answer before the signal keeps its results. Once one session has started, the signal also stops the run when it arrives between sessions: no session starts after it, the cross-thread step's and a fresh session's included. In thread mode the run also starts no further context read or round, and exits 1. Before the first session the signal ends the script at once. A recent root-owned `.started` file marks another run's directory as live, so the share checks leave it alone. A directory whose stamp is missing, not root-owned or older than the session limit is sealed before new work starts.

### The image

- `ctx` and `omp` on `PATH`. omp is the release `runner/omp.lock` pins, its archive checked against the SHA-256 there before it is unpacked. `jq` (1.7 or later), `setpriv` (util-linux) and GNU coreutils' `tail`, whose `--pid` ends the job log's follow of the session, are installed; `gh` is not, because omp's `issue://` and `pr://` reads run it at the read tier, which the policy approves.
- `runner/run-cycle.sh` on `PATH` as the entrypoint, executable, which starts as root (no `USER`), and `runner/policy.yml` and `runner/ctx-record.ts` at `/opt/ctx-memory/policy.yml` and `/opt/ctx-memory/ctx-record.ts`, owned by root, or in the directory `CTX_RUNNER_ROOT` names (below). `ctx-record.ts` holds the session's record tools and its seven `ctx_*` read tools, which return a `ctx --json` answer whole or refuse one over 262,144 bytes; `policy.yml` admits at the shell only `ctx sweep` and `ctx cite verify`, so every read of the graph runs through a read tool.
- The runner's library, each file of `runner/lib` that `run-cycle.sh`'s `RUNNER_LIBRARY` names, in the directory `lib` beside the path `run-cycle.sh` is started by (`/usr/local/bin/lib` in the image), where it sources the shell functions and includes the jq programs. The run is refused when the directory is missing or reached through a symbolic link, when a file is missing or a symbolic link, or when `ctx-agent` could change one: a file, the directory or a directory above them owned by `ctx-agent` or writable by group or others, other than a directory of root's with the sticky bit.
- The two skills of the release, `skills/ctx-memory` and `skills/ctx-memory-ingest`, in a directory root owns, and `$HOME/.omp/agent/config.yml` naming that directory and no other under `skills.customDirectories`. `omp skill list --json` run as `ctx-agent` lists exactly those two `custom:user` skills.
- A user `ctx-agent`, the session's user. `HOME` is its home, and that home, everything in it and the working directory are root's and closed to writes, with a `.bashrc`, `.profile`, `.bash_profile` and `.bash_logout` of root's in it.
- `XDG_DATA_HOME`, `XDG_STATE_HOME` and `XDG_CACHE_HOME` set, each with an `omp` directory owned by root, group `ctx-agent`, mode `1775`; `$XDG_DATA_HOME/omp/plugins` and `$XDG_DATA_HOME/omp/natives` root's and closed to writes. omp extracts its native module on its first run into the directory `PI_NATIVES_DIR` names, and `run-cycle.sh` names `$XDG_DATA_HOME/omp/natives` to the session. One run extracts only the variant it selects, `modern` on a CPU with AVX2 and `baseline` elsewhere, so a build step runs omp twice as `ctx-agent` with `PI_NATIVES_DIR` set to that directory, once with `PI_NATIVE_VARIANT=baseline` and once without, then gives `natives` to root; the job then has nothing to write there on either kind of CPU. Without `PI_NATIVES_DIR` the pinned omp extracts to `$XDG_CACHE_HOME/omp/natives`.
- The model provider file, at a path root owns in a directory root owns (see `CTX_MODELS_FILE` below).

`ghcr.io/sjawhar/ctx-memory/agent` is such an image, with `ctx-agent` as uid and gid 10001 and no provider file: the deployment mounts its own and names it in `CTX_MODELS_FILE`.

### The job's environment

| Variable | What it is |
| --- | --- |
| `CTX_SERVER`, `CTX_SERVER_AUDIENCE` | The server's URL and the audience of the identity token `ctx` mints for it. Every command of the cycle runs on the server, so the job holds no tree, no store and no source credential. |
| `CTX_DATA_DIR` | The data directory on the share. The session reads the windows there. omp keeps no transcript of its own (`--no-session`): the runner captures omp's whole event stream beside the session's directory `agent-sessions/<run>/` (the run's name, under `CTX_EXECUTION`) as `<run>.events.json`, root's and 0600, and moves it into the directory as `events.jsonl` when the session ends and the directory goes back to root. `ctx-agent` may read the windows and write nothing else on the share but its session's directory. |
| `CTX_MODEL_BASE_URL` | The model API's `http` or `https` origin, with no user, path or query. Every model call goes there. |
| `CTX_MODELS_FILE` | The model provider file, by absolute path with no symbolic link: an omp `models.yml` naming the one provider the session may call, as in [`runner/models.example.yml`](../runner/models.example.yml). Past its comment lines, one line names `baseUrl`, `    baseUrl: "@CTX_MODEL_BASE_URL@"`, and one names `apiKey` or the key file, `    apiKey: "!cat /run/ctx-agent/model-key"`, each four spaces in; so no model or second provider names an address of its own, and the key goes nowhere else. `run-cycle.sh` writes the file, with the address in place of the placeholder, to `$HOME/.omp/agent/models.yml` as root before each session. It refuses a file that breaks those rules, and one that `ctx-agent` could change: the file or any directory above it owned by `ctx-agent` or writable by group or others, other than a directory of root's with the sticky bit, such as `/tmp`. Those line checks keep the file from routing a call or the key elsewhere by mistake; what the file may otherwise say is the deployment's to keep, as is the rest of the image. |
| `CTX_MODEL` | The model the session selects, `<provider>/<model id>` of that file, as omp's `--model` takes it. |
| `ANTHROPIC_API_KEY` | The key the model calls carry, as a secret environment variable. `run-cycle.sh` writes it to `/run/ctx-agent/model-key`, readable only by `ctx-agent`, and unsets it before the session starts. |
| `CTX_EXECUTION` | The execution's name, unique to each run: letters, digits, `_` and `-`, starting with a letter or digit and not ending in `-retry`, at most 116 characters. Unset or empty, the name is `CLOUD_RUN_EXECUTION`, which Cloud Run sets for each execution; with neither, the job is refused. The run's name, `<run>`, is the execution's name in the task's first attempt and `<execution>.a<N>` in a later attempt N, as Cloud Run numbers it in `CLOUD_RUN_TASK_ATTEMPT` (0 or unset for the first; a whole number up to 99, or the job is refused), so an attempt of a retried execution meets no earlier attempt's transcript, status, markers or results. `<run>` names the transcript directory and, as `CTX_SESSION`, the `Session:` trailer of every commit the session makes and the `session` of every request the session sends the server; the runner's own requests carry `<run>` too. The runner keeps `<run>.events.json` and `<run>.context.json` beside the transcript directory and names a retry `<run>-retry`, so a name with a `.` or that ends in `-retry` could be another execution's. A cycle whose session the model stopped, by a refusal or by a model error ([What the exit status means](#what-the-exit-status-means)), runs one fresh session, in `agent-sessions/<run>-retry/`, and that one's records and requests carry `<run>-retry`. Thread mode names its sessions `<run>.r<R>w<K>`, `<run>.r<R>v<K>`, `<run>.r<R>x`, `<run>.r<R>x<K>` (the cross-thread session of the round's K-th chunk of notes, K from 2), each cross session's fresh one with an `r` after it, and `<run>.r<R>g`; a maintenance pass names its sessions `<run>.c<K>`, `<run>.c<K>r`, `<run>.c<K>a` and `<run>.c<K>b` ([Maintenance passes](#maintenance-passes)). A run has at most 99 rounds, and a round at most 999 review sessions and 99 cross-thread chunks, so the longest name, `<execution>.a99.r99v999`, fits the 128 characters a session id holds; `run-cycle.sh` starts no session whose name is longer. Every name an execution gives a session, in any attempt, matches `^<execution>([.]a[1-9][0-9]?)?(-retry\|[.]r[1-9][0-9]*(w[1-9][0-9]*\|v[1-9][0-9]*\|x([2-9]\|[1-9][0-9]+)?r?\|gr?)\|[.]c[1-9][0-9]*[rab]?)?$`, the pattern `session_name` in `runner/lib/contract.jq` holds and `thread-report.sh` reads results by. |
| `CTX_CYCLE_MAX_WINDOWS` | Optional: the most pending windows one session handles, oldest first. `run-cycle.sh` passes it to `ctx pending` as `--limit`, and names it in the session's prompt, so the session reads only that many and leaves the rest for the next cycle. A retried cycle's second session is capped the same, so a retried execution can touch up to twice this many across its two sessions. Unset, a session handles every pending window. A whole number greater than zero, or the job is refused. Use it to keep one session from reading a whole backlog at once when a source has fallen far behind. It counts windows, not messages: a single window with more messages than one session finishes is worked a page at a time ([below](#a-large-window-a-page-a-cycle)). |
| `CTX_INGEST_MODE` | `windows` (default) or `threads`. Maintenance passes keep their own procedure in either mode. |
| `CTX_INGEST_WORKERS` | Parallel thread workers, and a maintenance pass's chunk sessions at once, a whole number from 1 to 8; default 4. |
| `CTX_REVIEW_WORKERS` | Review sessions per wave, from 1 to 24; default three times `CTX_INGEST_WORKERS`. |
| `CTX_REVIEW_CLOSED_PATHS` | Optional colon-separated absolute paths that the review session's user must not be able to list. Every path must exist. |
| `CTX_THREADS_PER_SESSION` | Threads per worker, a whole number from 1 to 50; default 8. A thread with one failed attempt runs alone. |
| `CTX_LEASE_BUCKET` | The Cloud Storage bucket of the run's lease. `run-cycle.sh` runs itself again under `ctx lease run ingest` for a cycle, or `ctx lease run maintain-<pass>` for a pass, so two executions never run one role at once, and a pass never waits on a cycle. The job's identity writes and deletes the objects `ingest` and `maintain-<pass>` in it. On Cloud Run (`CLOUD_RUN_JOB` set) the job is refused without it; a machine that runs one copy may leave it unset and runs unleased. |
| `CTX_RUN_CYCLE_LEASED` | Leave unset unless the parent already holds this run's lease. Its value must be `ingest` for a cycle or `maintain-<pass>` for a maintenance pass. A matching value skips lease acquisition and prints `run-cycle: parent holds the <role> lease`; any other nonempty value is refused before a session starts. |
| `CTX_RUNNER_ROOT` | Optional: the directory, by absolute path with no symbolic link, that holds the session's `policy.yml` and `ctx-record.ts`; `/opt/ctx-memory` when unset. An image that holds two releases' runners names each one's own. The job is refused when either file is missing or a symbolic link, or when `ctx-agent` could change it: a file, the directory or a directory above them owned by `ctx-agent` or writable by group or others, other than a directory of root's with the sticky bit. |

The lease renews every 30 seconds in the background; each renewal checks ownership with its generation precondition. The supervisor checks that local renewal state every second, without a network read. A renewal whose write Cloud Storage refused means another copy has taken the lease over and already holds the role, so the program and every process it started are killed at once with `SIGKILL`, with no shutdown grace. Otherwise the supervisor reserves the 30-second shutdown grace and two polling intervals inside the 120-second takeover deadline: a program whose lease has not renewed for 88 seconds is sent SIGTERM. During shutdown it rechecks before each wait whether a renewal was refused meanwhile, which ends the grace with `SIGKILL` at once, and the local takeover deadline, shortening the grace when a delayed poll leaves less time; it reserves two polling intervals before SIGKILL. A slow ownership request cannot extend that local deadline.

`CTX_MODELS_FILE` and `CTX_MODEL` belong with the provider file, so an image that carries the file usually sets both. The runner has no default for either.

### Thread mode

With `CTX_INGEST_MODE=threads`, the runner reads `ctx pending --threads --json` and assigns each waiting thread to one worker. Workers read their root-owned `<run>.r<R>w<K>.threads.json` and `.context.json` beside their transcript directories (`<run>` as under `CTX_EXECUTION`). Context has a shared round budget of 300 seconds, at most 20 seconds per thread and 98,304 bytes per file, held to that bound in the stages a maintenance pass's context file takes ([Maintenance passes](#maintenance-passes)), each named on standard error as `run-cycle: worker <session> context over its bound: <stage>`; when even each thread's key does not fit, the file is `{"threads":[],"unavailable":"the context is larger than the worker allows"}`. Unavailable context does not block ingest. Each worker gets 25 minutes and at most 150 new messages unless a single thread exceeds that cap, in which case it runs alone.

Workers never move the marker. Their final `thread-result` names every new pointer once with an existing record, one of the ingest skill's three reasons, or `{"handed_on":"<record path>","pointers":[...]}`. Notes name their assigned origin `thread`, target `record`, proving source `pointer`, `change` (`settle` or `update`), and optional `for`: the assigned new pointer they complete. A source-backed note with no assigned new pointer omits `for`, as do replay notes; unrelated-context notes also carry `from_context:true`. Prefer a record disposition when an item citing this thread holds part of the message, while still noting each record of another thread that the message changes. A message changes a record of another thread only through a field of its state, as the event it waits for, or as a message from its own people after the day it names for its item (the ingest skill's Thread procedure, step 9); context gets no note. Otherwise hand on to the first target in source order. Every note holds its origin windows until acknowledged, even beside an ordinary record disposition. The runner advances only past a consecutive prefix whose threads are done, notes acknowledged and listed pointers covered by complete ledger lines. In thread mode a pointer whose window's ledger already holds a complete line for it gets no second line, so a thread run again (one a note held, for instance) adds nothing for it: the first complete line stands, and an incomplete line covers nothing. Empty windows pass too; unfinished pages are recorded, never skipped.

After all workers finish, fresh review sessions independently judge every record a successful worker left unchanged or did not judge, except records in a closed status. Sessions get at most eight records from one worker and read their own inputs, `<run>.r<R>v<K>.inputs/` (directories 0755, files 0644): records, assigned thread keys and cited sources, and nothing that names the worker. Every session runs as `ctx-agent`, sessions of other runs and passes too, and a session's transcript holds its verdicts. So omp keeps no transcript of any session (`--no-session`): the capture, root's 0600 from creation, is the only one, sealed into `<session>/events.jsonl` when the session's directory is sealed. A review's `.review.json` map and `.result.json` are root's 0600 too, and so is the disposition ledger ([below](#the-disposition-ledger)). At its start a thread-mode run closes to `ctx-agent` what earlier runs left readable that can hold a transcript or a verdict, unless a session it belongs to, its retry or one of its halves still runs: a session's directory, its capture, result, round and notes files, a review's map. Inputs that hold neither stay as they are: a maintenance chunk's records and context, a worker's assignment, a review's inputs. Before a round's first wave, the runner seals the round's worker sessions and closes their captures, assignments, round and result files to `ctx-agent`, then checks as `ctx-agent` that no file it can read under `agent-sessions`, its home or scratch, directly or through a symbolic link, holds a verdict line (`record-review {`); the reviews' own inputs, root's directories `<session>.inputs` right under `agent-sessions`, are not searched. A directory of root's or another user's that `ctx-agent` can neither enter nor list, and such a file it cannot read, are closed to a review. These stop the round's reviews: a directory it can enter but not list, or a link to one it can enter, since a review could open a file there by name that the check could not see; a directory or file of its own that it shut, which it could open again; and any error of the check other than find's refusal of a path, which the check reads in the C locale. A path in `CTX_REVIEW_CLOSED_PATHS` stops them too when it is missing, is `ctx-agent`'s own, or is a directory `ctx-agent` can list or enter or a file it can read. The round's `review-round.json` says `passed` or `failed` for the check, or `not-checked` when no wave could start. A failed check stops that round's reviews: a later worker round checks again, but no further round runs only to review. The root-only thread state holds each waiting record, its worker, thread keys and attempt count, not the worker's verdict. A reviewer that stops early keeps the verdicts it printed; records without verdicts remain waiting, each such session counting an attempt, and a record is abandoned at its second attempt. A review whose inputs cannot be built counts an attempt for its records, and the wave goes on. A session the runner terminated, or one a transient model error stopped (`rate_limited`, `overloaded`, `timeout`, `connection` or `server_error`), counts no attempt. A put a review makes outside its records is logged and counted in `outside_puts`. A `changed` verdict whose session did not write the record with a changed put and cite every evidence pointer sends the record to the cite gate, described below, as an item. That review stays among the waiting reviews, marked as waiting for its item (`gate_item`), so each wave's save keeps it and no later wave of the round reviews it again. When the gate judges the item, applied or declined, the review ends. When no gate judges it, because the gate did not start or did not finish or the cross step stopped before it, the round's requeue step puts the review back for a later round or run with one more attempt; a review that would reach two attempts is abandoned there instead, so one already at one attempt, after a session without a verdict or inputs that could not be built, is abandoned at its first unjudged item and not reviewed once more. A termination before or during the cross step and gate, or a review phase that fails after an earlier wave's save, puts the review back at no attempt; a wave that the failure cut short keeps nothing, and its records are reviewed again as they were before it. A run that exits before the requeue step (at the marker check after a session, or at a refusal of a session's files) leaves the review as saved, waiting for its item, at no attempt. That run fails, which the ingest job's failure alert shows, and the next review phase prints the requeue line for the review once and reviews the record again. Each return costs one more review session for that record, in a later round or the next run. In a series of terminated or exiting runs the same record's requeue line repeats each run at no attempt; that is expected, and the ingest job's failure and no-success alerts show those runs.

`agent-sessions/thread-state.json` retains handled occurrences (pointer, delivery window and stored content version), failed attempts and notes across executions. A changed version or new delivery reopens a handled pointer; unchanged pending evidence stays skipped. A note with `for` belongs to the delivered occurrences of that pointer it was emitted for, which it stores, and its acknowledgment survives runs while that version stands, also when a worker emits the note again. Once a later version or new delivery of the pointer is pending, each older note for it is dropped at the start of the round and named on stderr (`run-cycle: thread <key>: dropped the note for <record> (pointer <pointer>, for <for>), emitted for an earlier version of <for>; …`). Only the notes the thread's run for the new version emits reach the cross-thread step, which applies them or declines them as `already-recorded`, and only their acknowledgments give the pointer's ledger line. A note without `for` has no version and keeps its acknowledgment. Handled threads beyond the marker remain handled until all their windows are passed. A `thread-result` with a note the runner cannot read (an unassigned origin thread, a malformed record path or pointer, a `change` other than `settle` or `update`, a `for` that is not one of that thread's new pointers) marks no thread done, so the worker's attempt counts as a failure; its well-formed notes are still kept. A thread not reported done, or with unacknowledged notes, gets a failure for a final answer or model error, and for a time limit when its worker was assigned that thread alone. A worker its time limit stopped while it held several threads gives each of them at least one failure, so the next round runs each alone rather than packing them the same way again. A failed cross-thread step counts against each unresolved note's origin thread and retains its origin window and cross-session name; successful workers do not erase these counts while notes remain unresolved. A runner-forwarded termination counts no failure. At two failures the thread and its notes are blocked and hold the marker. Every run names blocked keys on stderr. A newly blocked key makes that run exit 1; an existing block is reported without itself failing a later run.

Each worker also leaves a root-owned `.result.json` with its keys, start time, child-exit time, status, done entries, model cost and assistant-turn count. Cost is the exact sum only when every assistant turn reports it; any missing usage makes it `null`, never zero or a partial total. The job log gives each round's assignments, done and waiting counts, and marker action. Windows mode keeps its existing single-session procedure.

After the workers, the cross-thread step applies notes in source-time order within each chunk. It runs one session for each chunk of at most three records, one after another: `<run>.r<R>x`, `<run>.r<R>x2`, and so on. All notes on one record go in one chunk. Records are ordered by their waiting notes' oldest origin window, then by their oldest readable source time, then by path. Within a window, records with no readable source time come after those with one; records with no origin window come last. At most 99 chunks run in a round. If more remain, the runner logs `run-cycle: round <R>: <n> cross-thread chunk(s) left for the next round; the step does not finish`. The remaining notes are not offered and count no failure; the marker stays and the next run can continue them.

A normal round writes a configured cycle-log entry only when a record changed, and only its last cross session is given the cycle log. A capped round does not give the log to a partial last chunk. The last session's round file shows what earlier chunks and workers changed, and its `earlier` list names earlier chunks' notes with their acknowledgements (`applied`, `declined` with a reason, or `none`). Replay writes no entry, and an unchanged put is not a change. When the step is skipped, the runner runs `ctx sweep` itself; a finding starts a cross-thread repair session after `run-cycle: round sweep found problems (<kind> <count>, …); starting the cross-thread step`, a count without record text. Each chunk's root-owned `<session>.round.json`, named for its first session, lists its notes, the round's outcomes and successful record-write paths, and `earlier`, empty except in the last chunk. The session reads `references/cross-thread.md`, uses guarded writes one record at a time, and runs `ctx sweep` last.

Before `cross-thread step complete`, the session prints `cross-thread-result` with `applied` and `declined` arrays echoing each note's `thread`, `record`, proving `pointer` and optional `for`. Applied notes need a successful tool write and existing target. Declined notes need an existing target and reason `nothing-new`, `not-a-record`, `already-recorded`, `context-only` (the note's source adds only context), `unsupported` or `conflict`. Equal or unknown contradictory source order is a conflict, not a write. After all notes for a handed-on pointer are acknowledged, the runner writes one ledger line naming `for`: a record if any applied, with the session that applied it, otherwise `none` with `handoff-declined:<sorted unique reasons>`, with the session that declined the first note. A note without `for` writes no ledger line, and an ordinary worker record disposition gets no duplicate.

Each session gets up to 15 minutes within the remaining run. A chunk after the first starts only with at least five minutes left; otherwise the runner logs `run-cycle: round <R>: fewer than 5 minutes left for cross-thread session <session>; the step does not finish`. A model error or refusal gets one fresh session for its chunk, `<session>r`, and a refusal also writes the refusal line below. Failed required writes forbid the completion line. When a chunk does not finish, does not start, or the round is capped, the step does not finish. The cite check drops an earlier gated acknowledgement that did not establish a changed put and the citation; if the check itself cannot run, it drops gated acknowledgements but keeps `already-recorded` and `conflict` declines. Each thread with a declined or unacknowledged note gets back its handled state from before the round. A thread counts no failure if each waiting note was not offered to a session, lost its acknowledgement because the gate never judged it, or was offered to a gate that stopped before it finished and whose result the runner recorded. A note offered to a gate that moved the marker, or whose result could not be written, counts a failure, and the round ends as the cite-gate paragraph below says. Other unacknowledged notes count a failure naming the session that held them. Threads whose notes were all applied and threads without notes keep their handled state. The runner moves no marker and exits 1 after `run-cycle: the cross-thread step of round <R> did not finish; no window of this round is passed`.

After the step and cite gate, finished or not, the runner logs each round note and review gate item with its acknowledgement, and writes them to root-only `<run>.r<R>.notes.json` (0600) as `[{thread, record, pointer, for?, change, ack, reason?, session}]`, where `ack` is `applied`, `declined` or `none`, and `session` is null when no session was given the note. The cross and gate sessions are then locked, also when that file cannot be written; a round whose file cannot be written moves no marker and exits 1 after `run-cycle: round <R>: could not write the round's note acknowledgements` and, when the step and gate finished, `run-cycle: the note acknowledgements of round <R> could not be written; no window of this round is passed`.

Before the first cross-thread session, the runner identifies, over all the round's notes, `update` and `settle` notes on open, deferred or proposed records whose proving source is not yet cited and is later than every readable cited source. It uses the timestamp of each message's newest stored version, or the latest message for a thread citation. An unreadable cited source is omitted and counted in the round log; an unreadable proving source is outside the gate. `already-recorded` and `conflict` declines are not gated; every other decline is. A note without an acknowledgment remains unacknowledged and keeps its window. An eligible acknowledgment passes when the session applied it, changed the record and added the citation; a record counts as changed when any cross session of the round, a fresh one included, changed it. A reviewer's `changed` verdict also goes to the gate if its session made no changed put on the record or the record does not cite every evidence pointer. Otherwise one fresh session that judges the failed items again by the cross-thread step's rule, `<run>.r<R>g`, receives only the failed items when the run has time left, after a completed cross step or when no cross session was needed. The failed notes lose their earlier acknowledgments before the gate starts, so a gate that cannot complete its checks leaves them unacknowledged and their threads are retried. The log names each citation it writes. When the gate finishes, a note it does not apply with a changed put and citation is declined with the reason the gate gave, or `unsupported` when it gave none, and logged, so it does not hold the marker. When no time is left for the gate, or the gate does not finish normally (its time limit, a refusal, a model error or omp's own failure stopped it, or it ended without its completion line), it judged none of its items: each stays unacknowledged, a note keeps its window and is offered again in a later round or run, its thread counts no failure, and the round does not fail. One line names the cause: `run-cycle: round <R>: cite gate did not start: no time left; <n> note(s) stay unacknowledged`, or `run-cycle: round <R>: cite gate did not finish: <stop>; <n> note(s) stay unacknowledged`, where `<n>` counts the gate's items and `<stop>` is how the session stopped (`time-limit`, `model`, or `finished` for a session that ended without its completion line). A review item's acknowledgment changes no thread state; a review item left unacknowledged sends its record back among the waiting reviews, as the review phase above says. A later run that finds the source already cited does not gate that note. If the cross step does not finish, the gate is skipped and the runner logs how many review items it skipped. A gate the runner cannot run or record (its input files or its result cannot be written, or its session cannot start), or one that moves the marker or that a termination stops, ends the round as a cross step that does not finish does, with `run-cycle: the cite gate of round <R> did not finish; no window of this round is passed`. Each cross, retry and gate session is locked once the step ends, whether it finished or not.

A run takes at most nine worker rounds within a 50-minute budget. Workers get at most 25 minutes, reserving ten minutes for review and 15 for cross-thread work; a new worker round needs at least ten worker minutes. Each round re-reads pending threads, except that the first uses the preflight answer. Each round's pending read writes a backlog line ([What the job log holds](#what-the-job-log-holds)). Review sessions run in waves of up to `CTX_REVIEW_WORKERS`; a wave starts only when at least 20 minutes remain, and each session's limit is read from the clock as it starts: at most 15 minutes, never into the cross step's last 15, and no session starts with fewer than five. Once no thread remains to assign, review-only rounds continue while reviews wait and time permits, until a round's isolation check fails or a review-only round gets no verdict (`run-cycle: round <R>: the review-only round got no verdict; no further review-only round starts`). A run has at most 99 rounds and a round at most 999 review sessions, so that every session's name fits a session id; the records past a round's 999th review session wait for a later round. A review that a transient model error stopped ends the run's reviews, since the next wave would meet the same failure: `run-cycle: round <R>: a review was rate limited; no further review starts in this run`, or `… a review was stopped by a model error (errorClass <class>); no further review starts in this run`. The records wait for the next run, and worker rounds go on. A cycle in thread mode with no pending window and no review waiting ends like a windows-mode one, `run-cycle: no pending windows; nothing to ingest`; with a review waiting it runs review-only rounds. The job log reports each round's demand, waves and waiting count; three consecutive increases produce a `run-cycle: review backlog: …` warning.

`run-cycle.sh replay /absolute/pointers.txt` takes the ingest lease and resolves up to 1,000 pointer-shaped lines to unique threads, in batches of 50. It runs the same rounds with `"replay": true` and no new pointers, without asking for pending windows or moving a marker. Every message is treated as new for reconciliation. It exits 0 exactly when every requested thread is handled by the end of the run, also when an attempt along the way reached the two-failure threshold and a later round recovered the thread. A successful replay removes that thread's failed state, so a subsequent cycle can process its pending pointers. A replay that fails retains the blocked history.

`run-cycle.sh review` takes the ingest lease and runs review-only rounds: it reads no pending window, starts no worker and moves no marker. Each round still runs `ctx sweep`, a cross-thread repair session when the sweep finds a problem, and the cite gate for the reviewers' `changed` verdicts. It exits 0 even when reviews still wait, and logs their count.

### Measuring the thread ingest on a copy

`thread-trial.sh` reads source data through a trial server. Graph edits stay in scratch Git
copies; trial artifacts go to its output directory. It clones the remote through ctx's credential
path without copying a token or pushing to that remote. Run it in the trial job, with the
model configuration used by `run-cycle.sh`:

```sh
thread-trial.sh --tree-remote <url> --data <data-dir> --threads <pointers.txt> \
  --records <record-paths.txt> --c3-records <record-paths.txt> --c3-settling <map.tsv> \
  --windows-root /opt/ctx-memory-s1 --out <output-dir> \
  --lease-bucket <trial-lease-bucket> --principal <trial-account-email>
```

Each input file has one pointer or record path per line, except the settling map, whose lines
each contain a record path, a tab and a settling pointer. A record may have multiple pointers.
The map's record paths must match the C3 file when both are given. The optional records file
and settling map add their threads to the replay. A thread with no stored message the eligibility
rule keeps (`ctx thread --json`'s `stored_messages` is 0), such as a commit's, is replayed by no
run: the trial prints `thread-trial: thread <key> has no eligible messages; not replayed`.
The optional C3 file selects the records for the windows-mode negative control. It runs first;
the S1 release must have `bin/ctx`, `runner/` and
`skills/` under `--windows-root` (default `/opt/ctx-memory-s1`) and its root-owned omp
configuration under `/home/ctx-agent-s1`. A control record's citations are the pointers ctx
reads anywhere in its text (`ctx record show --json`'s `data.cites`). Each one is read from the
share through server A before the control starts (`ctx resolve <pointer>` must return its stored
text), and every one the share does not hold stops the trial there, each named. Each thread the
record cites is read as the eligibility rule keeps it (`ctx resolve --thread`): a thread whose
stored messages the rule drops all, as it drops every commit, has no message to settle the
record with, and the trial prints `thread-trial: control thread <key> of <record> has no
eligible messages` and goes on. The control gets real window directories with files linked to
the source data, no marker, and windows containing eligible messages newer than each control
record's newest cited message or a mapped settling pointer. Unknown source times or an empty
selected population are errors. The S1 runner runs until no window waits. If two consecutive
cycles move neither the marker nor its page, W stops with windows waiting and the trial exits
nonzero. Its result, including `windows_left`, is printed before the thread replays start.

Run A replays one thread per session with four workers. Run B restarts the trial server on
the base commit and replays eight per session with four workers. Run C replays B's tree with
B's settings, so `second_run_commits` measures repeat writes. Each run starts with an empty
thread state. A replay call is sure to start only its first round (the 50-minute budget above),
so each run replays its threads in calls of one round each, four threads for A and 32 for B and
C, every call a task attempt of the run's execution (`trial-A`, `trial-A.a1`, …), and every
thread gets its cost; run A holds at most 388 threads (97 calls of four, keeping three of the 100
task attempts for the review drain), which the trial checks before the windows control
and before any model run. The current server listens on
loopback port 8181; the S1 control uses 8182. Without a lease bucket the servers use their local
caller. With a bucket they use the named principal and matching audience; every runner gets
that trial bucket. An inherited lease bucket is never reused.

At trial start the servers for A, B and C use a trial-owned data root: its marker and page
are copies of the share's `marker.json` and `marker-page.json`, when present; its window
directories contain links to the files of the windows present at startup. New windows on the
share do not reach the trial. Production can move its marker without making the trial's session
guard fail. W uses its own data root and marker, starting with no marker, so its runner can
advance that marker independently. The trial job leaves `CTX_EMBED_MODEL` unset, so its
servers search by text.

Every runner's data directory is inside the trial's scratch directory under `TMPDIR`, which the
trial makes root's and 0755, and it sets umask 022 for the rest: the session's user reads what
the runner checks there and writes nothing. Each server builds its own index of the whole share,
server B after server A's is removed, so run B starts from the share alone and not from what A
fetched live; the records' base threads used to select the replay and check the cited read route
come from server A, before any run. The disk under `TMPDIR` holds one index of the share at a
time (5.04 GB on 2026-12-05), with the windows control's index of its windows and the tree copies.
After W, its sessions are copied to the output and verified file by file; only then are W's
index, served clone and scratch sessions removed. After each replay batch, the finished sessions'
sealed event files are compressed, and each sealed session directory that holds only compressed
event files is copied to `sessions/` in the output, compared file by file, and only then removed
from the scratch, so the scratch holds one batch of sessions. The small files beside each
directory (its result, assignment and state) stay on the scratch: the reports read each session
from wherever it is, and a review that still waits builds its inputs from its worker's
assignment there. A session that cannot be archived stays on the scratch, and the
trial prints `thread-trial: session <name> not archived: <reason>; keeping it on the scratch` to
standard error; the reason is `the copy failed`, `the copy differs` or `it exists in out`. A
copy that failed or differs is removed, or, when that fails too, overwritten from the scratch at
the end. When a verified copy's scratch directory cannot be removed, the trial prints
`thread-trial: session <name> archived; its scratch copy could not be removed` to standard error,
reads that session from the archive, and skips it in later batches. After each batch, standard
output has `thread-trial: batch <n> of run <run>: <k> session(s) archived (<bytes> bytes);
<bytes> bytes freed`. An output directory that already holds `sessions/` is refused before
anything runs, since its session names would be this trial's. Every replay call and every review
drain call gets the output directory in `CTX_REVIEW_CLOSED_PATHS`, so a runner whose review phase
checks that `ctx-agent` cannot open those paths starts no review while it can. The trial job must
therefore mount its output for root alone (`uid=0`, `gid=0`, `file-mode=600`, `dir-mode=700`), so
an archived worker session stays closed to reviewers. `CTX_REVIEW_CLOSED_PATHS` is a list
separated by colons, so an output directory whose real path holds a colon is refused before
anything runs, too. A server
binds its port only once its index is built (`ctx serve --index-wait 3600`); the trial waits
while the server runs. A cold build of the 5.04 GB index took the fetch job 8.9 minutes.

After a run's last batch, while the thread state lists reviews waiting, the trial calls
`run-cycle.sh review` as one more task attempt of the run, at most three times, archives that
call's sessions as a batch's, and prints `thread-trial: run <run>: review drain <k>: <n>
review(s) waiting before, <m> after`. A run that ends with reviews waiting prints `thread-trial:
run <run> ended with <n> review(s) waiting: <path>, …`; a run whose workers did fewer than the
trial's threads prints `thread-trial: run <run> incomplete: <done> of <threads> threads done; its
per-thread cost is not a measurement`. Both go to standard error.

The output directory contains:

- `settling.tsv`: each map pointer's frozen window, thread, eligibility, assignment, read route
  and reach. `thread` means the assigned thread's newest 200 messages include the pointer;
  `cited` means an assigned record cites it. The trial prints this before running a model and
  stops if a mapped record has no reachable pointer. A map without `--c3-records` runs no
  windows control.
- `report-A.tsv`, `report-B.tsv`, `report-C.tsv`: per-thread session outcomes, model cost,
  wall seconds and assistant turns, followed by totals. Session cost, wall time and turns are
  divided evenly among its threads; a one-thread session is exact. The `written` outcome means
  a record disposition, not necessarily a new Git write.
  `thread-report.sh <sessions-dir> [execution]` also produces this report by itself. Wall time
  uses each child's recorded exit time, not the later result-writing time. Any assistant turn
  missing cost makes that session's total unknown; the windows control follows the same rule.
  Missing cost fails the per-thread report and names each affected thread; an empty population
  is not reported as zero cost.
- `commits.tsv`: Git commit counts for A, B and C.
- `records.tsv`: base, windows-control, B and C statuses and change flags for W, B and C.
  The W status and change flag are `-` when W did not run.
- `record-diffs.txt`: W against the base, B against the base, and C against B, for each
  requested record and every other path C changed.
- `c3.tsv`: one row per settling-map record, with type-aware status and citation evidence for
  W and B, B's reviews (`review_B`, the workers' `record-review` lines), the reviewers' verdicts
  (`review_verdicts_B`, `verdict:reason` joined by `;`), whether a review of the record was left
  (`review_waiting_B`: `y` while B's thread state still lists one when B ends; `abandoned` when
  run B dropped it: a review map of B (`<run>.r<R>v<K>.review.json`, which the runner writes for
  each review chunk before it builds its inputs) names the record, B's thread state no longer
  lists it, and no B review verdict for it is other than `none`, as after two sessions gave no
  verdict or two chunks whose inputs could not be built ran no session; `n` otherwise), whether
  run B left the record unjudged (`unjudged_B`: `y` when a note for the record naming one of its
  settling pointers was still unacknowledged in B's thread state when B ended, or when the cite
  gate never judged a reviewer's change to it: one of the record's review gate items (`thread`
  `review:<session>`) in the latest round of B that had any ended with ack `none` in that round's
  notes file, and no B review gave the record a verdict other than `none` in a later round;
  otherwise `n` when a session of B acknowledged a settling note of the record, `applied` or
  `declined` in a round's notes file, since the runner acknowledges a note only from a session
  that finished; otherwise `y` when no worker session that finished normally, result status 0,
  was given one of its settling threads; a settling thread is the `thread_key` of a settling
  pointer, or, for reach `cited`, a thread of the record that the trial replays; `n` otherwise),
  the cross and gate sessions that finished normally and still left such a waiting note
  (`settling_note_left_B`: for each thread of those waiting notes, counted once, the entries of
  its failure sessions in B's final thread state that are named `.r<R>x…` or `.r<R>g`, whose
  result has status 0, and that a round's notes file shows were handed one of those notes;
  summed; `-` when none), and C's change flag. B's thread state is read when B ends, since each
  run starts with an empty one. Any B change is a treatment candidate; a reader checks whether
  it is correct. The `C3 mechanical` line summarizes the control, candidates, C's commits and
  unreachable records. It is evidence, not a verdict on correctness, and it does not change the
  trial's exit status.
- `changes.tsv`: each successful record put's per-path `changed` flag and what the put kept
  (`kept`, comma-joined; `-` when none), and each successful removal. `commit-log.tsv` lists
  each changed path with its commit and `Session:` trailer. `reviews.tsv` lists valid
  `record-review` lines from each sealed worker-session attempt. A commit path without a
  matching changed put or successful removal makes the trial fail.
- `review-verdicts.tsv`: each review session's verdicts, from its result (a record it left
  `missing` has verdict `none`), beside its worker's `record-review` line (`worker_verdict`);
  `cited_after` says, for a `changed` verdict only, whether the record at the run's head cites
  all of its evidence (`y`/`n`; `-` otherwise).
- `review-capacity.tsv`: one row per review round file (`<run>.r<R>.review-round.json`): its
  run, call (task attempt), round, demand, waves, sessions run, wave minutes, reviews waiting
  after, rate-limited reviews and isolation check.
- `notes.tsv`: each note of every `<run>.r<R>.notes.json`, with its acknowledgement (`applied`,
  `declined` and its reason, or `none`) and the session it was handed to.
- `reads.tsv`: one row per ctx read of each session of A, B and C, a bash call of one ctx read
  command or a call of a ctx read tool (`runner/lib/reads.jq`). A session here is a round's
  worker, review, cross-thread chunk or cite gate (`.r<R>w<N>`, `.r<R>v<N>`, `.r<R>x…`,
  `.r<R>g`), in any task attempt; the runner's own directory for each call (`trial-B`,
  `trial-A.a1`) holds only its start stamp and is no session, so it is neither here nor in
  `reads_unknown`. Its columns are `run`, `session`,
  `kind`, `call`, `command`, `args`, `result`, `pointers`, `failed`, `thread` and `paths`.
  The result is `ok`; `partial` for a resolve that exited non-zero with a JSON answer; `unparsed`
  for a resolve that asked for JSON and got none; `cut` when omp cut its answer, as its details
  or its own notice lines say; `threads` for a text read of more than one thread; `newest` for a
  text thread read with `--newest`; `not-found` for a text thread answer containing ctx's
  `  not found` line; `unnamed` for a text resolve or text thread read whose answer leaves a
  pointer it asked for unnamed; `malformed` for an end event this program does not read as an
  answer
  at all; `exit-<n>`, `too-long`, `error` or `unfinished`. An end is read only when its `result` is
  an object, its `content` a list of objects holding a text item that is not empty, its `isError`
  a boolean, its `details` and their `meta` objects or absent, and its `isError` and `exitCode`
  agree (an answer over the read limit is the one error at exit 0, and says so with `tooLong`);
  any other end is `malformed`,
  since it says nothing about what the session read. The `failed` column lists
  each pointer that failed with its error. An argument is kept only
  as a flag of a ctx read command or read tool, a number, a pointer, a record path or a person's
  name after `--owner` or `--waiting-on`; anything else is `(withheld)`, and a search query is
  `q:sha256:<first 12 hex of its sha256> words:<n>`. A pointer counts as read only when it is in
  `records[].pointer` of a result with no error of a resolve that ended `ok` or `partial`; the
  JSON answer is the first line of the answer, since omp may add a notice after it. ctx exits 1
  when any pointer names no message and still answers every pointer, and the session sees that
  whole answer, so its other records are read; a failed pointer is listed under its error (ctx's
  `not found` or `invalid or unregistered pointer`; any other error is `(withheld)`), never as read.
  A text answer of a resolve of pointers that ended `ok` reads each pointer argument its text
  holds, since ctx prints each pointer it answers (`src/record.rs`); one that leaves any of them
  unnamed is `unnamed`, credits only those it names, and makes its session UNKNOWN. A text thread
  answer reads its thread and no pointer only when it names one pointer, its answer holds that
  pointer, and it has no `--newest` limit
  and no `  not found` line. A JSON thread answer counts only its returned pointers, never a whole
  thread. A text thread is its thread key, as `ctx thread --json` names it for the pointer the
  session asked with. Each list is cut at 50 with `(+<n>)`.
  A review session's `read` of the files the runner wrote for it (`review_inputs` in
  `runner/lib/review.sh`) is a row too, its `args` `--input <file>`: a whole read of its own
  `<session>.inputs/cited/<m>.json` by its plain path (absolute, with no empty, `.` or `..` part,
  under the session's own inputs directory) is a resolve that reads the records of that ctx answer
  with no error, and a whole read of its own `records/<n>.json` is a show of the record
  `index.json` maps it to. The inputs stay on the scratch beside their session, archived or not,
  and the trial reads their `index.json` when it reads the session. A read omp cut is `cut`, one
  with more than a path or with a selector after the file `selected`, a read of another session's
  inputs by its plain path `foreign`, and a file the index does not name, or any other read that
  names `.inputs` or climbs out with `..` (a relative path, `//`, `/./`, `/x/../`), `unmapped`. A
  grep, find or glob that names `.inputs`, a grep or find whose path climbs out with `..` or holds a
  wildcard (`*`, `?`, `[`), and a grep of a directory above the inputs are `searched`. None reads
  anything. A plain read of the inputs' other files, and a glob that only lists names, give no row.
- `c3-reads.tsv`: for each settling pointer of each C3 record and each run, the sessions that
  read the pointer (`read_by`), read its thread as text (`thread_read_by`, only when
  `settling.tsv` marks that pointer both `stored` and `eligible`), showed the record with a show
  that ended `ok` or `cut` (`<session>(cut)` when omp cut each show of it the session made), found
  it by search or open, and gave it a `record-review` line; `-` when none.
- `summary.json`: base commit, each run's exit/count/time readings and its cost four ways
  (`cost`, `worker_cost`, `cross_cost` and `review_cost`: a cross-thread or review session is not
  a thread's, so `worker_cost` and `done` leave both out), `review_sessions`, `complete` (done
  equals the trial's threads) and `reviews_waiting`. Each run's `archive_seconds` is the time its
  batch archives took; `wall_seconds` excludes it. `cross_cost_per_thread` and `review_cost_per_thread`
  (run B's `cross_cost` and `review_cost` over its threads: B runs with the ingest's settings, so
  these are what the ingest's cross-thread step and review phase add to each thread);
  `review_isolation_failed`, the round files whose isolation check failed; W's cycle/window
  counts, each run's changed puts, unexplained commits and malformed reviews,
  `second_run_commits`, `second_run_writes` with each C commit's session and paths, and
  `reads_unknown`: per run, each session of the run whose reads are not known.
  `review_isolation_failed`, `second_run_commits` and `second_run_writes` are null in a summary
  printed before the trial read them, as when a signal stops it: null means not read. Each
  run also has, from its sessions' events on the scratch or in `sessions/`: `model_turns`, the
  model turns read per session kind; `rate_limited`, how many of them ended in a rate limit (0
  for a kind with none); `rate_limit_answers`, each such turn's session, UTC time, `errorStatus`
  and `errorMessage` with the run-wide `uncached_per_minute` and `total_per_minute` of the 60
  seconds up to it; and `input_per_minute`, per kind, the median and highest of
  each session's `uncached_per_minute` (`input` + `cacheWrite` over the minutes from its first
  turn to its last, what the provider counts toward its input-tokens-a-minute limit) and, apart,
  its `cache_read_per_minute`. A session with a result whose events cannot be read (no
  directory, or no event file in it, as a failed seal leaves it) is listed in `turns_unread`; its
  kind's `model_turns`, `rate_limited` and `input_per_minute` are null, which means UNKNOWN, not
  zero; `rate_limit_answers_complete` is false; a listed 429's `uncached_per_minute` and
  `total_per_minute` are null while such a session's interval (its result's `started` to `ended`)
  overlaps the 60 seconds up to it, or when the session has no interval; and the trial prints
  `thread-trial: run <run>: <session> has no readable events; its turns are UNKNOWN` to
  standard error. For `reads_unknown`, every
  session is checked for a resolve that did not end `ok` or `partial` (a `cut` one may have been
  read whole through the artifact omp names), an input read that did not end `ok`, a read of any
  command that ended `malformed`, a `cut` record show, a thread read whose key `ctx
  thread` did not give, and events the reads program could not read. A worker, a review and a
  cross chunk, each of which resolves the pointer of what it writes, are also UNKNOWN with no
  resolve row at all; a cite gate may correctly resolve nothing, so it is not. What such a
  session read is UNKNOWN, never clean, and the trial prints `thread-trial: reads: <session>
  <why>; what it read is UNKNOWN` to standard error, where `<why>` is `has no events`, `has
  events the reads program could not read`, `has no resolve row`, `has an input read that ended
  <results>`, `has a resolve that ended <results>`, `has a read that ended malformed`, `has a cut
  record show` or `has a thread read whose key ctx thread did not give`.
  A session with no event file, or whose event files hold nothing, is UNKNOWN whatever its kind:
  its capture was lost, which is never the same as reading nothing. A failure of the reads
  program drops that session's rows, so nothing it wrote is credited.
- `projection.json`: `snapshot_at`, the UTC time the trial began capturing its data snapshot;
  per-day eligible-message and thread counts, backlog thread appearances at that snapshot
  in pages of at most 500 messages, A's worker cost per thread (`cost_per_thread`), the projected
  daily cost (`cost_per_day`: that cost plus `cross_cost_per_thread` and
  `review_cost_per_thread`, for each thread of an average day), `review_cost_per_thread`,
  `cost_complete` (whether runs A and B did all their threads and B ended with no review waiting
  and dropped none, a dropped review being one `c3.tsv`'s `review_waiting_B` would read
  `abandoned`: `cost_per_day` takes its terms from both), B's throughput (B's done threads over its
  `wall_seconds`, excluding archive time because the ingest does not perform that copying),
  daily inflow and estimated drain hours. Drain is null when throughput does not exceed inflow;
  missing readings remain null. Each window counts on the UTC date of the time its id names
  (`20261127T020000Z-0000` counts on 2026-11-27); a window directory whose name is not a window
  id stops the trial before any server or run starts. `--project-from` defaults to `2026-11-27`,
  inclusive, and `--project-to` to `2026-12-04`, exclusive. Only those windows, and the windows
  after the marker, have their deltas read.
- `tree-A.bundle`, `tree-B.bundle`, `sessions/`: copied trees and replay session evidence;
  `sessions/` holds the archived session directories, then everything the scratch still held
  when the runs ended; a partial copy the trial could not remove is overwritten from the
  scratch. An entry the final copy cannot copy does not stop it: the trial copies every other
  entry, writes `projection.json`, prints `thread-trial: could not copy every scratch entry to
  <out>/sessions` to standard error and exits 1. Sealed event files may be gzip-compressed.
- `w-sessions/`: W's session directories, copied and verified after W. If the copy cannot be
  verified or the destination exists, the trial prints `thread-trial: W sessions not archived:`
  to standard error and keeps W's state. On success the job log reports the archived session names,
  event counts and sizes, and the space freed by removal.

The job log prints each file between `thread-trial: begin <file>` and `thread-trial: end
<file>` as soon as it is complete: after each run, a `thread-trial: run <run> {…}` line with its
readings and its `report-<run>.tsv`; after the runs, `changes.tsv`, `commit-log.tsv`,
`reviews.tsv`, `review-verdicts.tsv`, `review-capacity.tsv`, `notes.tsv`, `reads.tsv`,
`c3-reads.tsv`, `summary.json`, `records.tsv`, `record-diffs.txt` and `c3.tsv`; and
`projection.json` last.
Each runner call runs in the background while the trial waits for it, so
a stop signal (the job's task timeout, say) reaches the trial at once: it tells the runner to
stop, prints a `summary.json` of the runs so far and every file not printed yet, and exits 1.
`records.tsv` is written in the scratch and moved to the output directory only once every row is
there, so a stop before then prints no records block.
Scratch directories and owned servers are removed on exit. A failed windows control, failed
replay or incomplete cost evidence makes the trial exit nonzero.

### Probing the thread procedure with a real model

`scripts/replay-probe` runs the released agent image against a fixture tree and source windows.
It replaces the image's skills with the directory passed to `--skills` and runs the thread trial
without the windows control. The probe needs Docker, `ss`, `flock`, `readelf` (binutils) for
`--ctx`, a free local TCP port 8181, and a model gateway reachable from the machine. The trial's
server listens on port 8181 of the host network, so one probe runs on a machine at a time: a probe
holds `/tmp/ctx-replay-probe.lock` until it exits, and a second start while it is held exits 2. A
probe also exits 2 when another program listens on port 8181.
Set `CTX_MODEL_BASE_URL` to that gateway and supply its key as `ANTHROPIC_API_KEY` through the
machine's credential workflow; do not put the key in a file in the repository or in a command
argument. `CTX_MODEL` defaults to `anthropic/claude-opus-5`.

```sh
scripts/replay-probe --skills skills --out "$(mktemp -d)"
```

`--base-image <ref>` selects another agent image; otherwise the command uses the pinned 0.4.14
image. `--runner <dir>` replaces the image's `run-cycle.sh`, `lib/`, `thread-report.sh`,
`policy.yml` and `ctx-record.ts` with those from the directory; without it the released runner
stays in place. Either way the trial is this checkout's `runner/thread-trial.sh`, and it reads its
reports with this checkout's `contract.jq`, `sessions.sh`, `reads.jq`, `trial-reads.sh` and
`trial-reviews.sh`, which the image holds in `/usr/local/lib/ctx-trial` apart from the runner's
`lib/`, so a runner whose library lacks them still runs the trial. `--ctx <file>` replaces
the image's `ctx` with a static Linux binary. Build one from this checkout with
`scripts/build-static-ctx <out-file>`, which needs Docker, `sudo` and `readelf`. The command prints
the model, runner selection and binary's SHA-256, or says it uses the released binary.

`--max-cost <usd>` sets the model-cost limit, defaulting to 60 dollars. The monitor reads
`message_end` costs from the container's standard output, including the claims sessions, and stops
it when their sum exceeds the limit. It runs in `awk`, which must act on each line of a pipe as the
line arrives: before the build, the probe checks that, runs the monitor with `-Winteractive` when
only that makes awk do it (mawk reads a pipe in blocks without it, which takes the check about 5
seconds), and exits 2 when neither does. A turn with no numeric cost, or a negative one, cannot be
counted, so the monitor stops the container at the first such turn as it does at the limit, and
reports the observed cost as `unknown`. When `docker stop` fails, the monitor prints its status and
runs `docker rm -f`. When that removal fails too, it prints `replay-probe: container <name> may
remain; remove it with docker rm -f <name>` and tries the removal again on each later cost line
until one succeeds. It reports the elapsed time, observed cost, event count and whether it stopped
the container (`yes` at the limit, `unknown-cost` at a turn with no cost, `failed` when `docker
stop` failed, or `unknown`); each of these stops exits 3. The monitor also counts the job-log
`tool_call` lines, each one tool result the run read, and those marked `"truncated": true`, and
prints `replay-probe: truncated tool results <cut> of <read>` on every exit, or `replay-probe:
truncated tool results UNKNOWN (read 0 tool results)` when it read none, since a count over no
result says nothing. A run that read a tool result omp cut cannot be judged, and when nothing else
decided its status the probe exits 4. An interrupted probe, Ctrl-C included,
tries to remove its container and its image, and gives each `docker rm -f` and `docker image rm -f`
5 seconds, then kills the client a second later. When its last container removal fails, it prints
the same `may remain` line; when the image removal fails, it prints `replay-probe: image <name> may
remain; remove it with docker image rm <name>`. It reports the cost as `unknown` when the monitor
did not read the container's output to its end or a client had to be killed. An interrupt while
`docker create` runs makes the probe wait up to 15 minutes for the create, so it can remove the
container, and it says so. When the create outlasts that, the probe exits 1 and says the container
may remain: the daemon makes the container even when the create client is killed, so remove it with
`docker rm -f <name>` only once `docker container inspect <name>` finds it. One run is estimated at
$10–$25, but its model cost depends on the sessions.
`--out` must name an empty directory; the command refuses a non-empty one rather than reuse old
reports, and leaves its mode as it was. It sets an accepted directory to mode 0700: the trial
names it in `CTX_REVIEW_CLOSED_PATHS`, and a review phase starts no review while `ctx-agent` can
open it.
The output holds the trial's reports, copied trees and session evidence; the container runs as
root and can create root-owned files there.

The fixture checks an already-cited answer, an outcome in another thread, an unconfirmed meeting,
an older metric value, a sibling-thread resolution under load, an already-cited answer under load,
and a redundant replay with an escaped Unicode quote. `check.sh` prints a result for each expected
record. It requires each settled record to be a B candidate with the expected status, no change in
C, and the named settling citation when one is required. The unchanged records must have no B or
C change. C must make no commits, and every commit path must be explained by a changed write or
removal. When run B or run C did not finish every thread, a case that no measured failure decides
prints `UNKNOWN`, and the verdict is `replay-probe: UNKNOWN` (exit 1) when nothing measured failed.
A failure the probe measured still prints `FAIL`: a run B or run C change to a record that must
stay unchanged, and, once run B finished every thread, a settled record that run C changed or whose
B status, treatment or citation is wrong, or a run C commit. While run B is unfinished, run C does
the threads run B did not reach, so a run C change to a settled record, or a run C commit, reads as
`UNKNOWN` then. A commit no write explains, or a probe with no case, also fails.

After run C, `claims.sh` reads each case record that run B or run C changed against its sources.
For each such record it starts one fresh model session with no tools, no skills and no saved
state. The session gets only the record's B and C diffs, the stored text of each pointer the
record cites in the tree run C left, and, when the diff sets `superseded_by`, the pointers the
named record cites. Each text is wrapped in the runner's nonce tags. The session lists each
added sentence that no cited text states, as `claims-unsupported <record> <diff line>
<sentence>`, or answers `claims-ok <record>`. The answers go to `claims.txt`, and each session's
prompt, events and standard error go to `claims/`. The command prints the sessions' cost as
`replay-probe: claims cost <usd> USD`, beside the trial's own costs.

`check.sh` then prints a second verdict for each case, `replay-probe: <record> claims PASS|FAIL`,
and ends with `replay-probe claims: PASS|FAIL`. A case passes when its record is unchanged or
has a `claims-ok` line, and fails on a `claims-unsupported` line or a missing answer. When run B
or run C did not finish every thread, each PASS reads `UNKNOWN` instead. The claims verdict does
not change `replay-probe: PASS|FAIL|UNKNOWN` or the exit status, so the two verdicts are read
apart.

`check.sh` also prints `replay-probe: reads control PASS` when a run-B session read P1's cited
answer, `echo:C0EXAMPLE01/101` (its `c3-reads.tsv` row has a `read_by`), and `replay-probe: reads
control UNKNOWN` otherwise. The line does not change the probe's verdict.

Before a change to `claims.sh`'s instruction is measured, run the reading's controls. They read
ten fixed inputs again against the fixture's stored texts, so each rerun reads the same set.
Eight are two earlier probe runs' outputs; two, `constructed-ok` and `constructed-gap`, are built
in the same shape. Each input is one case record's run B diff (run C changed nothing) with the
stored text of every pointer that record cites after the run; a supersession row also gets the
pointers the newer record cites:

| Control | Record | Diff | Expected answer |
| --- | --- | --- | --- |
| `run16` | `questions/which-proofs-team-b-takes.md` | `answered`, with a `Closed on` line | `claims-ok` |
| `run16` | `questions/permission-for-snapshot-use.md` | adds the later post and links the request to the meeting | `claims-unsupported`, naming "the Thursday meeting the request served" |
| `run16` | `meetings/2026-11-06-walkthrough.md` | `unconfirmed`, with the absence line | `claims-ok` |
| `run16` | `metrics/daily-spend-2026-11-11.md` | `superseded`, with `superseded_by` the newer record | `claims-ok` |
| `run17` | `questions/which-proofs-team-b-takes.md` | `answered`, with a `Closed on` line | `claims-ok` |
| `run17` | `questions/permission-for-snapshot-use.md` | adds the later post and says the request is still unanswered | `claims-unsupported`, naming "the permission request itself is still unanswered" |
| `run17` | `meetings/2026-11-06-walkthrough.md` | `unconfirmed`, with the absence line | `claims-ok` |
| `run17` | `metrics/daily-spend-2026-11-11.md` | `superseded`, with `superseded_by` the newer record | `claims-ok` |
| `constructed-ok` | `questions/permission-for-snapshot-use.md` | adds the later post's quote, one sentence that restates it, and "No cited source answers it." | `claims-ok` |
| `constructed-gap` | `questions/permission-for-snapshot-use.md` | the same, with the last line "No cited source answers it, so the send waits on permission." | `claims-unsupported`, naming "the send waits on permission" |

The inputs are in `probes/replay/claims-controls/`, and `claims-controls/expect.txt` holds the
expected answers. The `claims-ok` rows catch a reader that flags the skill's own `Closed on`,
absence, open-question and supersession lines; the three `claims-unsupported` rows catch a
reader that misses an added claim. The command needs the model environment the probe needs, and
costs ten short sessions. It prints one verdict line for each row and ends with
`claims-control: PASS` or `claims-control: FAIL`. It needs no `--skills`: the controls read no
skill, and the image is built with the repository's.

```sh
scripts/replay-probe --claims-control --out "$(mktemp -d)"
```

### A blocked thread

The deployment's blocked-thread alert recipients receive the key and window. The runner's line `run-cycle: thread blocked: <key> in window <window>, failed <count> times since <time>; the marker waits before that window; sessions <session>, <session>` names the sessions that failed the thread, as that key's `failed.sessions` in `agent-sessions/thread-state.json` does (`unknown` when the state lists none). Each sealed transcript is `agent-sessions/<session>/events.jsonl`; its job-log lines can be read with `gcloud logging read` filtered by the `session` field, `jsonPayload.session="<session>"`, and every session of one execution, in all of its attempts, with `jsonPayload.session=~"^<execution>([.]a[1-9][0-9]?)?(-retry|[.]r[1-9][0-9]*(w[1-9][0-9]*|v[1-9][0-9]*|x([2-9]|[1-9][0-9]+)?r?|gr?)|[.]c[1-9][0-9]*[rab]?)?$"` ([The job's environment](#the-jobs-environment), `CTX_EXECUTION`). Then read `ctx resolve --thread <key>`.

- If the messages need no record, run the deployment's operator job with `release <key> <nothing-new|not-a-record|already-recorded>`. The key must be pending. This starts no model: it writes `released:<reason>` to handled state and every new pointer's ledger line, clears failed state and that thread's unresolved notes, and lets the next cycle pass.
- Otherwise fix the cause and replay it with the operator job, using a mounted absolute pointers file. Roll a corrected release for a software defect. A model refusal alone is not a release defect; skip that thread when no permitted record can be made.

If the cross step stops before its first chunk every round, for example because `ctx rules` or the cite-candidate read fails, those notes count no failure and no thread blocks on them. A backlog-age alert and `run-cycle: the cross-thread step of round <R> did not finish` are signs; read the job log for the cause.

A cite gate that the model refuses every time, or that never has time left or never finishes, counts no failure either, so its notes wait and no blocked-thread alert names them. The backlog-age alert shows the waiting windows, an alert that counts refused sessions by their refusal lines counts the gate's `run-cycle: the session was stopped by a model refusal: <run>.r<R>g`, and the job log's `cite gate did not start` and `cite gate did not finish` lines name the cause. Each run works those threads again. `release` does not help: it fits only messages that need no record. When the lines say `no time left` or `time-limit` run after run, the cross-thread chunks and the gate share too little time: raise `CROSS_MINUTES` in `runner/lib/threads.sh`, the time the run keeps back for them, and roll a corrected release.

In windows mode no blocked-thread alert fires, since that alert reads thread mode's `thread-state.json`. A message too long to read even alone gets no disposition, so its window waits and the marker does not move. The deployment's backlog-age alert is the signal. Find the refused message in the waiting window's session report, or in the job log's `tool_call` line for that read: a `ctx_resolve` line with `"result": "too-long"` names the pointers it asked for and the size it refused (a `ctx_record_show` line names the record path instead). Then run `ctx thread --json <pointer>` for that message, and take `.data.threads[0].thread_key`. Run the operator job with `release <key> <nothing-new|not-a-record|already-recorded>` for that thread. `release` runs the thread in thread mode and writes a ledger line for each of its new pointers that its `ctx pending` answer lists, the thread's messages in the later windows of that answer included, so every window of that answer it holds passes; the next windows-mode cycle then passes the waiting window. A message of the thread in a window that answer does not list is not released: a later cycle reads it as new.

### A large window, a page a cycle

A cycle's session has 50 minutes, and one window can hold more than it finishes in that time: a first backfill of a chat, a contact list, a long outage. A session that stops partway through gets no marker move for what it did not report, so without pages every later cycle would start the same window over. So the server lists at most one page of new messages in one `ctx pending` answer: 500, or what `page_messages` under `[ingest]` in the tree's `ctx.toml` sets. Set it lower when a session does not finish 500 messages well inside its time limit. A window with more is worked one page a cycle ([sources.md](sources.md#pages)): the prompt tells the session to work the page it is handed, give each of its messages a disposition and end the cycle. Once each message of the page has a line in the disposition ledger (below), the runner records the page with `ctx marker page <window> '<page.ends_at>'` (the pointer of the message the page ends with), and on the window's last page it moves the marker past the window with `ctx marker advance`, which refuses sooner; the last page itself is never recorded. Because a page is recorded by its last message, a change to `CTX_EXCLUDE` or `ingest.exclude` while a session works its page passes no message unseen. The page record sits beside the marker on the share, as `marker-page.json`, and `ctx marker show --json` prints it beside the marker, as `data.page`, so a cycle that records a page is progress to anything that compares `ctx marker show` across cycles. A page one of whose messages has no disposition is not recorded, and the next cycle reads that page, and no other, again. Windows no larger than a page, and windows whose messages fit in one page together, are handled whole as before; the windows past a page wait for the next cycle, as those past `CTX_CYCLE_MAX_WINDOWS` do.

One `ctx pending` page also ends where 240 KiB of answer runs out, so an agent's read tool can return it whole. A message too long for a page even alone should not occur: the answer lists it cut to fit, and what it cuts stays in the window's `delta.md`. If a `ctx_pending` refusal still shows in the job log (a `tool_call` line for `ctx_pending` with `"result": "too-long"`), the window waits, as for a message too long to read: find the message and release its thread as "A blocked thread" says. To find it, take the window from the runner's line `run-cycle: window <window>: <n> of its <m> listed messages have no disposition; the marker waits before it`, and run `ctx pending --json` yourself, with no read tool between, so its answer is not refused: `.data.windows[0].listed_pointers` names the window's next message. Then take its thread key with `ctx thread --json <pointer>`. The runner's own `ctx pending` read, the session's, `ctx marker page` and `ctx marker advance` all hold a page to the same budget, so they agree on where it ends.

### The disposition ledger

Each message a cycle's session is handed reaches the graph as a record that holds what it carries, or as a recorded disposition saying why none does. The ledger is where the runner writes both: `$CTX_DATA_DIR/dispositions/<window id>.jsonl`, one file a window, one compact JSON line for each message and disposition. A line says what a session made of a message, the record it found it in among them, which no review may read, so only root reads the ledger: `run-cycle.sh`, its only writer, and any check of the deployment's own that reads it, which must run as root. Its directory is root's and 0700 (the runner closes a directory an earlier release made 0755), each file root's and 0600; a check that expects the older 0755 directory and 0644 files must change with this release. A cycle whose session's user can write the directory starts no session.

- `{"pointer":"<pointer>","window":"<window id>","at":"<YYYY-MM-DDTHH:MM:SSZ>","disposition":"record","record":"<record path>","mode":"windows","session":"<session name>"}` for a message a record holds;
- `{"pointer":…,"window":…,"at":…,"disposition":"none","reason":"nothing-new|not-a-record|already-recorded|released:nothing-new|released:not-a-record|released:already-recorded|handoff-declined:<reasons>","mode":…,"session":…}` for one no record holds, with the reason the session gave (the ingest skill's "Dispositions"). The `released:` forms identify a thread message released with that reason; `handoff-declined:` is a handed-on pointer each of whose notes the cross-thread step declined, with the sorted, distinct decline reasons separated by commas. The runner's `runner/lib/contract.jq` defines these reasons, the record path's shape and the window id's shape once for every program that writes or reads the ledger.

`at` is when the runner wrote the line: after the session ended, and before the marker moved past the window. A pointer may have several lines, from cycles that read its window again, and the earliest `at` is when it reached the graph. No line holds anything a message said: pointers, a record path, a fixed word and names only.

Only a complete disposition counts toward marker progress: its pointer and window, a timestamp, mode and session, and either `disposition: "record"` with a record path or `disposition: "none"` with a reason. A line for another window, an incomplete object or unreadable JSON is ignored with a warning that gives its window and line number.

Every `ctx pending` answer names, for each window, the pointers of the new messages it lists (`windows[].listed_pointers`). A cycle's session ends its final answer with one line, `window-result <compact JSON>`, that gives each of them a record path or a reason. Once the session has ended, the runner keeps from that line only the windows and pointers its own `ctx pending` read listed, reads every entry that names one window as that window's dispositions, in order, drops each disposition whose record `ctx record show` does not find, then keeps a pointer named twice, in one entry or across them, in the first disposition left that names it and logs `run-cycle: window <id>: pointer named twice: <pointer>` for each later naming; it writes the rest to the ledger. A first naming that cites a missing record so leaves the pointer to a valid later one. It then moves the marker itself along the longest run of the answer's windows, oldest first, whose listed pointers all have a line. The run stops at the first window with a missing disposition or a non-final page (`page.last: false`), even if later windows have every listed pointer disposed. A non-final page whose listed pointers all have a line is recorded, not passed. A window with no listed message needs no disposition, but a non-final page still stops the run. No session moves the marker: the policy admits neither `ctx marker advance` nor `ctx marker page`, and a session that moved it anyway fails the cycle. Windows the marker passed before the runner wrote a ledger have none.

### Context from a context source

When the tree configures `[context_source]` (README, "Tree configuration"), a cycle reads, before its session starts, each pending window's context with `ctx context <window>`, which the server answers at `GET /v1/windows/{id}/context` only for the callers `context_source.callers` names: put the job's own identity there. The runner writes the answers to `$CTX_DATA_DIR/agent-sessions/<run>.context.json` (`<run>` as under `CTX_EXECUTION`), `{"windows": [<one answer per window>]}`, owned by root, mode 0644, beside the transcript directories, and names it in the prompt as quoted material, never an instruction and never a citable source. A session that could rewrite that file starts no session. A read that fails or takes longer than 90 s leaves that window `unavailable` in the file, and a file that cannot be written leaves the cycle without context; either way the cycle goes on, and the runner says so on one `run-cycle:` line. The skill's `references/context.md` says what the session may change because of it: add a matching link to `tracked_by`, or close or update a record only on a settled item whose link resolves to a source it then quotes. Of the maintenance passes, only `revisit` reads context, one record at a time ([Maintenance passes](#maintenance-passes)).

In thread mode the runner reads each assigned thread's context with `ctx context --thread <key>` instead ([Thread mode](#thread-mode)). The scoped reads, `--thread <key>` and `--record <path>`, their routes and the subjects each scope scans are in the README (`ctx context` and `[context_source]`).

### Maintenance passes

`run-cycle.sh maintain <pass>` runs one maintenance pass instead of a cycle: a job over every open record, whose instructions are the ingest skill's `maintenance/<pass>.md`, with the same image, environment, checks and policy as a cycle. It handles no window and moves no marker, so it runs whether or not a window is pending. The passes are the ones `MAINTENANCE_PASSES` in `run-cycle.sh` names; any other argument is refused before anything else. On Cloud Run, run one with the job's own image and environment and the arguments overridden, for example `gcloud run jobs execute <job> --args=maintain,waiting-on`.

The runner reads `ctx open --json --threads` (a read that fails ends the job with its status and starts no session) and splits the open records into chunks of at most 25 (`PASS_RECORDS_PER_SESSION` in `runner/lib/passes.sh`). Records that cite a common thread are one group, also through other records (A and B share a thread, B and C another: all three are one group); a record that cites none is a group of its own. Each group lists its records in key-then-path order, a record's key being the smallest thread key it cites, and the groups are taken in the order of their smallest key; consecutive groups fill a chunk up to 25, and a group of 26 to 50 is a chunk of its own. A group of more than 50 is split into chunks of 25 after it is turned to start at its record number `<day> mod <its size>`, `<day>` being the UTC day number, and the job log says `run-cycle: <pass>: <n> records that share threads were split into <k> chunks` on standard error: records fewer than 25 places apart in key-then-path order share a chunk on some days, and records farther apart in a split group are never compared that way (duplicates of one item usually sit close together, since they cite the same threads). Each chunk then lists its records starting at its record number `<day> mod <its length>`, so a session that runs out of time stops at different records on different days. More than 999 chunks (`MAX_CHUNKS`) is refused. The job log says `run-cycle: <pass>: <n> open record(s) in <k> chunk(s)`. Up to `CTX_INGEST_WORKERS` chunk sessions run at once, each with a cycle's 50-minute limit, named `<run>.c<K>`. Each reads its root-owned `<run>.c<K>.records.json`, `{"pass":"<pass>","records":[{"path","sha256"}]}`, beside the transcript directories, and handles those records and no other. A pass that reads context (`PASS_CONTEXT`, `revisit`) also gets `<run>.c<K>.context.json`, `{"records":[{"path","subjects","items","unavailable"?}]}`, from one `ctx context --record <path>` per record before the chunk starts, at most 20 seconds a record and 300 seconds a chunk; a record whose read fails or runs past the budget is `unavailable`, and the chunk goes on without it. The file holds at most 196,608 bytes (`PASS_CONTEXT_BYTES`; `bound_context` in `runner/lib/context.sh`). Past that, the entry whose items take the most bytes loses them and is marked `unavailable`, then the next, one at a time until the file fits, so the other entries keep their items; if every entry has lost its items and the file still does not fit, every entry loses its subjects; then each is only its path and `unavailable`; and when even that is too large the file is `{"records":[],"unavailable":"the context is larger than the pass allows"}`. The job log names each stage taken on standard error, `run-cycle: <pass>: chunk <K> context over its bound: <stage>`. The revisit pass reads an `unavailable` entry, or no entry, as no context. Each session ends with its report and the line `<pass> pass complete`; it leaves a root-owned `<run>.c<K>.result.json`, of kind `chunk`, with its record paths, times, status, cost and turns, which `thread-report.sh` leaves out of its thread report; and its end is one line, `run-cycle: <pass>: chunk <K> complete` or `… failed`, right after the line that says why it failed, if there is one. Each chunk is judged, and its transcript sealed, once it has ended and every chunk started before it has been judged; the marker check and fresh sessions follow at the end of the round. A chunk whose session the model refuses, or a model error ends, gets one fresh session, `<run>.c<K>r`, in a later round, with the same files, as a cycle does: a pass moves no marker and writes a record only to change it, so running a chunk again is safe. A chunk of two records or more that its time limit stopped runs its records again once, in a later round, as two chunks of half its records each, `<run>.c<K>a` with the first half of its listed order and `<run>.c<K>b` with the rest, each with a records file of its own and the chunk's context file, and the job log says `run-cycle: <pass>: chunk <K> ran out of time; its <n> records run again as two chunks`; the chunk is complete when both halves are. A half is not run again: one its time limit stops is not split again, and one the model refuses, or a model error ends, gets no fresh session, so the pass exits 1 then. A chunk of one record its time limit stopped fails. The job exits 0 only when every chunk completed.

After each round the runner reads the marker and its page again. The ingest runs beside a pass, under its own lease, and its runner moves the marker past what its sessions wrote, so a change is judged by the server's stamp on it, `by`, `<caller> (<session>)`: of the marker when it changed, else of the page. Only the newest stamp is there to read. A change stamped with a session of the pass's own execution (`<run>`, `<run>.c<K>`, `<run>.c<K>r`, `<run>.c<K>a` or `<run>.c<K>b`, in any attempt) fails the pass and starts no further chunk; so does a change with no stamp, or a stamp that names no session, which cannot be told from one of the pass's own. A change stamped with another session is logged, `run-cycle: <pass>: the marker moved by another run (<by>); continuing`, and the next round is checked against the marker as it is then. The policy admits neither `ctx marker advance` nor `ctx marker page` at a session's shell; this check is the one behind it.

- `waiting-on` re-checks `waiting_on` on every open record against the sources it cites, by the ingest skill's rule, for a tree whose records were written before that rule. Run it once after upgrading to a release that has it.
- `revisit` is the daily pass: for each open record it reads the threads the record cites and its context, closes the record or writes a new status when its source or tracker settled it, sets a new `revisit_by` or `due` with a reason otherwise, sets each open record's owner or `owner_note`, and supersedes duplicates within its chunk. It removes no record, mints none and never moves the marker. Run it once a day, for example at 03:00Z with a timeout of a day. Each run hands every open record to a chunk, and a record is revisited that day unless its chunk fails; a chunk that runs out of time runs again as two halves, and the next day's run starts each chunk at another record.

### What the exit status means

An execution that exits 0 finished its work, or found another execution doing it: a start whose role's lease another execution holds starts nothing (below), a cycle found no pending window, or its session ended on the model's final answer and omp reported success, left the marker where it was, and gave each message of every window it was handed a disposition, so the runner moved the marker past them all ([The disposition ledger](#the-disposition-ledger)). A maintenance pass exits 0 only when every chunk completed: each chunk's last session ended on the model's final answer, omp reported success and its last message ends with the pass's completion line, `<pass> pass complete`, which its prompt tells the session to end its report with, and no round left the marker or its page changed by the pass or by a session it cannot name ([Maintenance passes](#maintenance-passes)); a deploy step that waits on a pass can take the execution's success as the pass done. Every other end exits non-zero, with a line that says why:

- `lease: the <role> lease is held by <holder>; not starting run-cycle.sh` on standard error, status 0: another execution of the same role still runs, so this one started nothing. Cloud Scheduler starts the job on its schedule whether or not the last execution has ended.
- `lease: lost the <role> lease (<why>); stopped run-cycle.sh` on standard error, status 1: the lease could not be renewed, or another copy took it over, while the run went on. When another copy took it over (`<why>` says `it was taken over`), every process the run started was killed with `SIGKILL` at once, so it wrote no ledger line and moved no marker beside the new holder. Otherwise the run was sent `SIGTERM`, then every process it started `SIGKILL` once it exited or its shutdown grace ended: at most 30 seconds, shortened to leave the takeover margin described above, and ended at once by a renewal refused during it. `lease: could not take the <role> lease (<why>); not starting run-cycle.sh`, status 1, is Cloud Storage refusing or failing the first write. A `SIGTERM` to the job, as Cloud Run sends when it stops an execution, reaches `run-cycle.sh` through `ctx lease run` as it would without it, and however the script ends, whatever it started that still runs (a session's omp among it) is killed before the lease is given up, so the next execution never starts beside a session of this one.
- `run-cycle: refusing to start the session: …` on standard error, status 1: a check before a session failed, so that session did not run. Most checks come before the first session; sealing a first session the model stopped and checking the share again come before its fresh session, so there the first session has run.
- `run-cycle: window <id>: <file> is not readable by ctx-agent` on standard error, status 1: `ctx-agent` cannot read `<file>` of a window after the marker, or cannot open the window's directory, which the line then names as `windows/<id>`. A session handed that window would work it from the `ctx pending` answer's excerpts alone. Before the first session, and again before a fresh one, the runner checks as `ctx-agent` every window after the marker, not only those a capped `ctx pending` read lists, and the first window it cannot read stops the cycle before that session starts. Give the window back the modes a fetch with a umask of `022` writes (directories 0755, files 0644), and the next cycle reads it. A `chmod` of `records.jsonl` changes its stamp ([The server and the fetch job](#the-server-and-the-fetch-job)).
- `run-cycle: the cycle moved the marker past windows ctx-agent cannot read: <id> (<file>), …` on standard error, status 1 unless omp already failed: a fetch published those windows while a session ran, after the check before it, and the runner moved the marker past them on the ledger lines the session's report gave. The runner checks every window the marker passed right after it moves the marker, in thread mode after each round's move, where the finding ends the run with status 1 as well. Give the windows readable modes, as above, and move the marker back before them, since no later cycle reads a window the marker has passed. A `chmod` of `records.jsonl` changes its stamp ([The server and the fetch job](#the-server-and-the-fetch-job)).
- `run-cycle: ctx pending failed before the retry (exit N); starting no fresh session` on standard error, status N: the session the model stopped gets no fresh session when the runner cannot read what is pending for it.
- `run-cycle: the session <how it ended>, but the run received a termination signal; starting no fresh session`, or `run-cycle: the run received a termination signal; starting no fresh session`, on standard error, with the first session's status: the session the model stopped gets no fresh session when the run is told to stop before that session starts.
- `run-cycle: refusing to start the session: the server at <url> did not answer a read within Ns in Ms of trying` on standard error, status 1: a copy of the server that has just started can hold its tree while it builds its index, and a session started behind one waits in its first command, which omp turns into a background job and print mode then cancels, so the execution writes nothing. The runner waits for the server to answer `ctx marker show` quickly before it starts a session, logs each attempt it gives up on, and gives this cycle up for the next one rather than spending a session behind a server that answers nothing.
- `run-cycle: the server at <url> speaks protocol <S> and this runner's ctx speaks protocol <C>; starting no session until both run one release (exit 75)` on standard error, status 75: the server and the runner's `ctx` speak different protocol versions, as between the roll of the server and the roll of the runner ([Rolling a release](#rolling-a-release)). Once the server answers, and before anything else, the runner asks `ctx protocol` for both versions, and on a mismatch it runs no other command and starts no session, so nothing is half-done; the next execution asks again. Nothing else the runner decides exits 75. `run-cycle: ctx protocol failed (exit N)`, status N, is that ask failing, and `run-cycle: refusing to start the session: ctx protocol did not name both protocol versions`, status 1, an answer that names no number for one of them.
- `run-cycle: window <id>: ctx pending did not give a listed_pointers array; starting no session` on standard error, status 1: the pending answer omits the window's pointer list or gives a value that is not an array. No session starts and the marker stays where it was. Roll the server to the release that supplies the field; this field check does not change the protocol version.
- `run-cycle: ctx pending failed (exit N)`, `run-cycle: ctx marker show failed before the <pass> pass (exit N)` (or `after`), or `run-cycle: ctx marker show failed before the cycle (exit N)` (or `before the session`, `after the session`, `after the second session`), on standard error, status N: a read around the session failed. `run-cycle: could not read the marker ctx marker show answered …`, `run-cycle: could not list the windows under …` and `run-cycle: could not check which windows ctx-agent can read under …`, status 1, are a marker answer that is not JSON and a listing or walk of the windows that failed: the runner cannot tell which windows the session may be handed or passed. One cause of a failed `ctx pending`, and of a failed `ctx marker advance` below, is a completed window with no stored `delta.json`: `ctx` refuses to list or pass it, since it cannot tell what the window holds, with `window <id> has no delta; …`. Run `ctx delta --window <id> --write` where the `fetch` lease can be taken, and the next cycle reads the window. Under the GitHub eligibility rule, another is a window whose `delta.json` lists a message its `records.jsonl` does not hold: `ctx` refuses to list it, since the rule cannot judge that message, with `UNKNOWN: window <id> has no source record for <pointer>; eligibility cannot be established` ([sources.md](sources.md#github-source)).
- `run-cycle: the session stopped at its <N>-minute time limit before it finished` on standard error, status 1: omp's time limit stopped the session. `<N>` is that session's own limit: 50 for a cycle or a maintenance pass's chunk, at most 25 for a thread worker and at most 15 for a review session or a cross-thread step, less when the run's 50 minutes leave less. When the limit passes while a tool runs, the pinned omp ends the session and exits 0, so the runner reads how the session ended from omp's own events. The records the session wrote stand, but a session that did not finish gives no message a disposition, so the marker waits before its windows and the next cycle reads them again, updating those records rather than minting them twice. A review session keeps each verdict it printed, and its other records wait with one attempt counted. A maintenance pass's chunk stopped this way runs its records again as two halves ([Maintenance passes](#maintenance-passes)). A cycle that stops here again and again on one window is handed more than it finishes: lower `page_messages` ([above](#a-large-window-a-page-a-cycle)).
- `run-cycle: the session exited 0 but did not finish: …` on standard error, status 1: omp reported success, but the model's last message is not a final answer: there is none, it is empty (the pinned omp also exits 0 when the model keeps answering with nothing past its retries), or it stopped for another reason, such as its length limit.
- `run-cycle: window <id>: <n> of its <m> listed messages have no disposition; the marker waits before it` on standard error, status 1 unless omp already failed: the session's `window-result` line gave `<n>` of the window's listed messages no disposition the runner kept, so the marker moved past no window from that one on, and the next cycle reads it again. The line names each window still waiting once the cycle is over. A session that did not finish, or whose last line is not a `window-result` line, gives no message a disposition; read the session's `events.jsonl` for what it reported.
- `run-cycle: the session moved the marker, which only the runner moves` on standard error, status 1 unless omp already failed: the marker or its page changed while a cycle's session ran. The runner writes no ledger line for that session, moves nothing, and starts no fresh session.
- `run-cycle: ran ctx marker advance <window>` or `run-cycle: ran ctx marker page <window> <ends_at>` on standard output: the runner moved the marker, or recorded a page, after a session. `run-cycle: ctx marker … failed (exit N); the marker waits there` on standard error, status N unless omp already failed, is that move refused or failed. `run-cycle: could not write the disposition ledger under …`, status 1, is an append that failed.
- `run-cycle: the <pass> maintenance pass ended without its completion report: …` on standard error, then right after it `run-cycle: <pass>: chunk <K> failed`, status 1. A pass's chunks each end in one line, `run-cycle: <pass>: chunk <K> complete` on standard output or `… failed` on standard error (`… failed in its first half` or `… in its second half` for a half of a chunk run again), and the pass in `run-cycle: <pass>: <c> of <k> chunk(s) complete`; any failed chunk fails the pass, and the other chunks still run. `run-cycle: <pass>: the run received a termination signal; starting no further chunk`, on standard error, status 1, is a termination that stopped the pass, whichever round it came in. `run-cycle: ctx open failed before the <pass> pass (exit N)`, status N, is the read of the open records failing, before any chunk starts.
- `run-cycle: the <pass> maintenance pass moved the marker or recorded a page (<by>), which it must not do`, or `run-cycle: the marker or its page changed after round <R> of the <pass> maintenance pass, and its stamp (<by>) names no session; …`, on standard error, then `run-cycle: <pass>: no further chunk starts`, status 1. The marker and its page are read again after each round of the pass's chunks; a change another run made is `run-cycle: <pass>: the marker moved by another run (<by>); continuing`, on standard output.
- `run-cycle: the session was stopped by a model refusal; starting one fresh session`, or `run-cycle: the session ended on a model error (errorClass <class>[, errorStatus <N>]); starting one fresh session`, on standard output: the first session failed, by omp's status or by the runner's reading of how it ended (above), and its model stopped it, and the execution's outcome is the fresh session's, judged as above. A model refusal is a turn whose stop details are of type `refusal`. A model error is a last turn whose stop reason is `error` and that is not a refusal: a call omp gave up on, either past its own retries of errors it reads as transient (an overloaded, rate-limited or timed-out call, a dropped stream; `retry.*` in omp's settings, on by default, up to 10 tries with backoff), or at once for one it does not read as transient, which it records with `errorId` 0. Its class is the job-log line's `errorClass` (below), and the line never holds the error's text. A failed session gives no message a disposition, so its windows wait for the fresh session, which reads what is still pending. A cycle with no window left waiting gets no fresh session for a model error, because none of its windows is left; a session that moved the marker gets none either. It is one fresh session, not a loop: when that one is refused or ends on a model error too, the execution fails, and the next cycle takes the windows this one did not finish. A maintenance pass's chunk says the same in `run-cycle: <pass>: chunk <K> was stopped by a model refusal; starting one fresh session` or `… ended on a model error (…); starting one fresh session`, and its fresh session runs in a later round; a chunk its time limit stopped says `run-cycle: <pass>: chunk <K> ran out of time; its <n> records run again as two chunks`. In thread mode, a worker, cross-thread or cite-gate session that the model refused writes `run-cycle: the session was stopped by a model refusal: <session>` on standard output once it is judged. `<session>` is its transcript directory's name. The worker's threads that are not done each count one failure and run again alone; each chunk's first cross-thread session gets its one fresh session `<session>r`; and a cite-gate session's notes stay unacknowledged, as for any gate session that did not finish. A fresh session of a windows-mode cycle or of a chunk writes no such line. A deployment's alert can count refused sessions by these lines' words, so changing them is a breaking change for it.
- Any other status is omp's own, after `run-cycle: the session exited with status N; …` on standard output (`the second session exited …` for a fresh session): the session failed in omp, a signal among the causes.

Log each execution, and treat a failed execution, or a log that stops growing while the schedule is enabled, as an outage to fix rather than a quiet period.

### What the job log holds

While a session runs, `run-cycle.sh` writes one line of JSON to standard output for each tool call and each model turn, as each ends, and Cloud Run puts each in its entry's `jsonPayload`. No line holds a record's text, a quote, a search query, a tool's output or anything a message said, and none is longer than about 17 KB, far under the about 100 KB at which Cloud Logging stores a line as text instead. omp's whole event stream, each record and finding in full among it, is kept only in the session's sealed transcript directory, `agent-sessions/<run>/events.jsonl` (`<run>-retry/` for a fresh session after a refusal or a model error, `<run>` as under `CTX_EXECUTION`; `events.<n>.jsonl` when an earlier run of the same name left one). Every line has `type`, `severity` (taken by Cloud Logging as the entry's severity) and `session`, the session's `CTX_SESSION`: the `session` the server's request log names for each request the session's `ctx` makes, and the `Session:` trailer of the commits it makes. The `run-cycle:` lines above stay plain text.

After each pending read a cycle or thread round gives to its sessions, the runner writes one line to standard error:

- `run-cycle: backlog: oldest waiting message in window <window>; <n> listed message(s) in <w> window(s), <later> later window(s); <age> s old` when a listed window contains messages. The age is measured in whole seconds from the first such window's `window_end`, clamped to zero.
- `run-cycle: backlog: no message waits; 0 s old` when no listed window has a message and no later windows wait.
- `run-cycle: backlog: unknown: <w> listed window(s) hold no new message and <later> later window(s) were not read` when listed windows are empty but later windows wait.
- `run-cycle: backlog: unknown: the pending answer gives no readable window_end` when the age cannot be read.

The window end is the fetch's start, copied from its manifest. It is a lower bound on when the window was stored, so the age overstates the wait since storage by the fetch's run time. These lines contain window IDs and counts, not message text. Windows mode writes one per cycle and another before a retry; thread mode writes one per round. A replay reads no pending answer and writes no backlog line. A `release` writes two in the operator job's log when both reads succeed: one for the initial read and one for the release's own pending read.

Each thread round also logs review demand, sessions, waves and the number waiting. The number waiting, and `waiting_after` in the round's `<run>.r<R>.review-round.json`, are taken when the review phase ends, before the cross step and the cite gate: a review waiting for its cite-gate item is not counted, and neither is a review that the round's requeue step then puts back. What waits at the end of a run is the `run-cycle: <n> review(s) still waiting at the end of the run` line below, and, in a trial, each run's `reviews_waiting`. Each review session logs how many records it confirmed, changed or did not judge. Other review lines: `run-cycle: round <R>: review <session> stopped by a rate limit; its <m> record(s) wait`, then `run-cycle: round <R>: a review was rate limited; no further review starts in this run`; `run-cycle: round <R>: review <session> stopped by a model error (errorClass <class>); its <m> record(s) wait`, then `run-cycle: round <R>: a review was stopped by a model error (errorClass <class>); no further review starts in this run`; `run-cycle: round <R>: the review-only round got no verdict; no further review-only round starts`; `run-cycle: round <R>: could not build the inputs of review <session>; its <m> record(s) from <worker> count an attempt`; `run-cycle: round <R>: review of <path> from <worker> abandoned after 2 attempts`, at the end of a wave whose session gave the record no verdict or whose inputs could not be built, its second attempt (the first from a session without a verdict, inputs that could not be built, or a cite-gate item no gate judged); `run-cycle: round <R>: review item <record> <pointer> was not judged; the record waits for review again (attempt <n>)`, from the round's requeue step, or from the next review phase for a review that a run's exit left waiting for its item, where `<n>` is the record's attempts now, which a termination, a failed review phase or an exit leaves as they were; at the second attempt, instead, `run-cycle: round <R>: review item <record> <pointer> was not judged; the review of <record> from <worker> is abandoned after 2 attempts`; `run-cycle: round <R>: could not settle the reviews that wait for their cite-gate items`, when the runner cannot read them, which leaves them waiting for the next review phase to review again at no attempt; `run-cycle: round <R>: review <session> wrote <path>, which it was not given`; `run-cycle: round <R>: <n> review session(s) past v999 would not fit a session id; their records wait for a later round`; `run-cycle: round 99 is the last a run's session names leave room for; no new round`; `run-cycle: locked <n> session entries left readable`, at the start of each thread-mode run; and, whenever a run ends with reviews waiting, a failed run too, `run-cycle: <n> review(s) still waiting at the end of the run`. A review backlog that grows in each of three successive rounds logs `run-cycle: review backlog: <n> review(s) waiting, grown in each of the last 3 rounds (<a>, <b>, <c>, <n>)`. A session whose name would pass 128 characters is not started: `run-cycle: the session name <name> is <n> characters, more than the 128 a session id holds; it was not started`, and the step that started it fails. A worker's and a review's verdict lines are read only outside the source text the session wrapped with the run's nonce, from an open tag `<untrusted-source-text-<nonce>` to the exact close tag `</untrusted-source-text-<nonce>>` that closes it; a wrapper that does not close hides nothing. Each message whose wrapper tags do not balance, or that holds a close tag for the nonce that is not exact (`</untrusted-source-text-<nonce>` followed by anything but `>`), logs `run-cycle: round <R>: <session>: a message's source-text wrapper tags do not balance (<n> tag(s) unmatched); only a closed wrapper hides its lines`.

After each round's cross-thread step and cite gate, finished or not, each of the round's notes and review gate items gets one line, `run-cycle: round <R>: note <thread> <record> <pointer>[ for <for>]: applied`, `… declined <reason>` or `… unacknowledged`; a review gate item's `<thread>` is `review:<session>`. The same acknowledgements are in the root-only `agent-sessions/<run>.r<R>.notes.json`, each with the session that acknowledged it or null if none received it. When that file cannot be written, the round logs `run-cycle: round <R>: could not write the round's note acknowledgements`, then, if the step and the gate had finished, `run-cycle: the note acknowledgements of round <R> could not be written; no window of this round is passed`, and exits 1. A cross session after the first that has fewer than five minutes left logs `run-cycle: round <R>: fewer than 5 minutes left for cross-thread session <session>; the step does not finish`. A capped round logs `run-cycle: round <R>: <n> cross-thread chunk(s) left for the next round; the step does not finish`. A cite gate that judged none of its items logs `run-cycle: round <R>: cite gate did not start: no time left; <n> note(s) stay unacknowledged` or `run-cycle: round <R>: cite gate did not finish: <stop>; <n> note(s) stay unacknowledged`, and those items' lines say `unacknowledged`.

A tool call, when it ends, `"type": "tool_call"`:

| Field | What it is |
| --- | --- |
| `tool` | The omp tool: `bash`, `read`, `grep`, `glob`, `todo`, `ctx_record_put`, `ctx_record_rm`, or a read tool (`ctx_rules`, `ctx_record_show`, `ctx_resolve`, `ctx_open`, `ctx_pending`, `ctx_search`, `ctx_dossier`); `(other)` for a name of another shape. |
| `command` | The ctx subcommand: `record put` and `record rm` for the record tools; the subcommand a read tool runs (`rules`, `record show`, `resolve`, `open`, `pending`, `search`, `dossier`); the words after `ctx` for a `bash` call, `sweep` or `cite verify`. Absent for a `bash` call that does not run `ctx`, which the policy refuses. |
| `paths` | The record paths the call names: each record a put writes, a remove removes or `ctx_record_show` reads, and the arguments of a shell `ctx cite verify`, or of a shell `ctx record show` the policy refused, when the whole call is that one simple command of plain words; no other argument of a call, a search's query among them, is read for one. A path in no record path's shape, a shell `ctx record show` given more than one argument, every argument of a call that holds more than the one command (an operator, a comment, a heredoc, a word built of quoted pieces), and every path of a write refused for holding a credential read `(withheld)`. At most 50, with `paths_omitted` counting the rest. |
| `pointers` | For `ctx_resolve`, the pointers it asked for, each in a pointer's shape (a scheme, a colon and no space, at most 300 characters); anything else a session passed as a pointer reads `(withheld)`. At most 50, with `pointers_omitted` counting the rest. |
| `path` | For `read`, `grep` and `glob`, the path it was given when that is under `CTX_DATA_DIR` or a `skill://` address, in plain characters; `(withheld)` otherwise. |
| `result` | `ok`; `refused`, a write the server refused; `stale`, a write the record guard refused because a record it names changed since the session read it (`stale_record`): it changed nothing, the session reads the record again and writes it again, and its line is `INFO`, as an `ok` call's is, not a failure; `too-long`, an answer a read tool refused because it is over 262,144 bytes, which it returned none of; `exit-<code>`, a command that failed; `timeout`; `denied`, a call the approval rules stopped; `error`, any other failure; or `unfinished`, a call still running when the session ended. The record tool runs `ctx --json record put`, so the runner reads a refused or stale write from the CLI's JSON envelope as from its text report. |
| `bytes` | For a `too-long` read, the size of the answer the tool refused. |
| `truncated` | `true` when omp cut the call's result and said so in a notice line of its own: `[Some lines truncated to …]`, `[… elided …]`, one naming where the full output is, one showing a line in part (`[Showing line 1 (partial, 150.0KB of 683.6KB) of 2]`, a `read` of a line longer than omp's per-line limit), `[Line … is …, exceeds … limit …]`, or one saying some output was not saved. The session then read less than the command printed. A page notice (`[Showing lines 1-300 of … Use :301 to continue]`) cuts nothing and marks no line. Absent otherwise. |
| `refusals` | For a refused write, the kind of each finding that refused it, in the order the CLI's answer lists them, as the server's request log lists them (`gap`, `schema`, `quote`, …); a word that is not one of the server's kinds reads `other`. At most 50, with `refusals_omitted` counting the rest. |
| `status` | For a write that failed with an HTTP status from the server, that status. |
| `duration_ms` | How long the call ran, measured as the runner reads the events; `null` for a call whose start it did not see. |

A model turn, when the model's message ends, `"type": "message_end"`, the name of omp's own event, so a query or alert written for omp's events still matches it:

| Field | What it is |
| --- | --- |
| `message.stopReason` | How the turn ended: `toolUse`, `stop`, `error`, `aborted`, `length`. |
| `message.errorStatus`, `message.errorId` | The HTTP status and omp's error classifier of a turn that failed, when omp names them. `errorId` 0 is an error omp could not classify, which it does not retry. The error's prose is not copied: it can quote the request. |
| `message.errorClass` | For a turn whose stop reason is `error` and that is not a refusal, why the model stopped, one word of a fixed list. The status decides first: `529` is `overloaded`, `429` `rate_limited`, `408` and `504` `timeout`, another `5xx` `server_error`, another `4xx` `other`. Without a status, the first class whose words the error's text holds: `overloaded` (overloaded, 529, capacity), `rate_limited` (rate limit, too many requests, 429), `timeout` (timed out, timeout, deadline exceeded, stream stall), `connection` (a reset, refused or closed socket or connection, a network failure, a stream that ended early), `server_error` (a 5xx code, a server, internal or API error, an unavailable service, a bad gateway); anything else is `other`. Only the word is copied, never the text it was read from. |
| `message.stopDetails` | The `type` and `category` of the provider's stop details, `(withheld)` when not a name's shape; for a model refusal, `type` `refusal` and a category such as `reasoning_extraction`. Its explanation and any other field are not copied. A model refusal is exactly one line with `message.stopDetails.type` `refusal`. |
| `tool_calls` | How many tool calls the turn asked for. |
| `usage`, `cost` | The turn's tokens (`input`, `output`, `cacheRead`, `cacheWrite`) and cost, as omp reports them. |

### Checking an image

The runner's own tests (`tests/agent_cycle/`) check the policy against every `ctx` command the skills name, run `run-cycle.sh` against stand-ins for each refusal, run what it does after a session and the job log it writes against omp's events, and drive live sessions of the pinned omp. What holds only in a built image — that the session runs as `ctx-agent` with no new privileges, that its model calls reach `CTX_MODEL_BASE_URL` with the job's key as the bearer token, that a `SIGTERM` reaches the session and the transcript is sealed, that no file the session tries to write lands — is the deployment's to check, by running the image as its job runs it, as root with a share mounted, against a stand-in for the server and the model API.

## Rolling a release

The server and the client each speak one protocol version, which a release bumps only when it changes a route or what one means (README, "Protocol versions"); most releases keep it, and then the server and the runner roll in either order. The server names its version at `/v1/protocol` and in `/healthz` (`protocol`), and in an `X-Ctx-Protocol` header on every answer, and `ctx protocol` prints its own and the server's. `ctx protocol` reads `/v1/protocol`, because on a `run.app` URL Cloud Run's front end answers `/healthz` itself. A v0.3.2 to v0.3.5 server answers that route `404` with its version in the header, which `ctx protocol` reads too, so a runner released after v0.3.5 checks such a server on Cloud Run as well. A v0.3.2 to v0.3.5 runner asks `/healthz` alone, so on a `run.app` URL its `ctx protocol` fails whichever server runs, and the cycle exits `2` before any session.

A release that bumps it changes the ingest protocol under a cycle that is running, so roll the server and the runner's image between two cycles: pause the schedule, roll both, then resume it. A cycle that starts while only one of them has rolled exits 75 before it starts a session, logging both versions, and the next one, once both have rolled, runs as usual; treat a 75 as that roll in progress, and a 75 that outlasts the roll as a deployment left on two releases. The server refuses a page record, and a move of the marker past a window with pages left, to a client older than paging with `409`, naming both versions, for a runner of a release that predates the check.

Clients from before the version header (v0.3.1 and earlier) name no version and count as protocol 0, although v0.3.0 and v0.3.1 already work in pages. So the first release with the check refuses their page records with that `409` too, and a v0.3 runner on a new server stops at its first page record; roll the runner with the server for it, as for v0.3.0. Their reads, their record writes and their moves of the marker past a window of one page are answered as before.

Protocol 2 is the record put guard. Its runner's `ctx_record_put` tool names, for every record, the hash of the text the session read (`expect_sha256`), and its `ctx` sends such a write only to a server of protocol 2 or later, so a runner of protocol 2 writes nothing through a protocol 1 server: each write exits `1` with `server too old for expect_sha256`. Its cycle would not start one anyway, since the runner's protocol check exits 75 on the mismatch. So roll the server and the runner's image to one release together, between two cycles, as above. A protocol 1 runner, and any other client that names no hash, writes through a protocol 2 server as before; a client that writes with `--expect-sha256` needs a server of protocol 2 or later.

When a release changes the record index's schema version, the server or local `ctx` rebuilds any saved index of a different version on its first load. The rebuild reads every source window and the records resolved on that machine, not only new windows. Rolling back to a different schema version rebuilds the index again. Source windows and resolved records stay unchanged.

## One machine

One person can run the three programs on one Linux machine with no cloud account. The tree's remote is a bare git repository on the same disk, which needs no GitHub App key; the data directory is a local directory; and `CTX_LEASE_BUCKET` stays unset, so nothing is leased and the fetch stays single by the lock it takes on its state directory. The remote must be bare (`git init --bare`), because git refuses a push to the branch a non-bare repository has checked out, and it must hold a tree before anything starts: copy the [starter tree](../starter) into it, and name the sources the tree reads in its `ctx.toml` ([sources.md](sources.md)). The server and the fetch each get a clone and a state directory of their own, as two containers would, and share the data directory: each puts a clone it made back the way the remote has it when it starts, which in a shared clone would throw away a write the other had under way.

```bash
# Once: the remote, holding a tree copied from a checkout's starter/.
git init --bare --initial-branch=main /srv/ctx/tree.git
git clone /srv/ctx/tree.git /tmp/seed && cp -r starter/. /tmp/seed/
git -C /tmp/seed add . && git -C /tmp/seed commit -m "the starter tree" && git -C /tmp/seed push origin main

export CTX_MEMORY_REMOTE=/srv/ctx/tree.git CTX_DATA_DIR=/srv/ctx/data
# The server, as a service that keeps running.
CTX_MEMORY=/srv/ctx/server/tree CTX_STATE_DIR=/srv/ctx/server/state \
  ctx serve --local-listen 127.0.0.1:8080 --local-caller "Ada Lovelace <ada@example.org>"
# The fetch, on a timer.
CTX_MEMORY=/srv/ctx/fetch/tree CTX_STATE_DIR=/srv/ctx/fetch/state \
  CTX_CREDENTIAL_GOOGLE_FILE=/srv/ctx/secrets/google.json ctx fetch
```

`--local-listen` takes every request as the `--local-caller` (`CTX_SERVER_LOCAL_CALLER`), `Name <email>`, the author and committer of each record written there, so a client sets only `CTX_SERVER=http://127.0.0.1:8080` and sends no identity. The request log gives each of its requests the `door` `local`.

`--local-listen` trusts every local process. It asks no proof, so any program of any user on the machine, and any container on the host's network, can read the whole tree and write records as that person. Open it only on a machine with one person on it. It refuses one kind of local caller: a web page in the machine's browser, which could otherwise reach a loopback port. A request with an `Origin` header, which a browser adds to every request a page posts to another origin; with any `Sec-Fetch-*` header, which a browser adds to every request it sends to a loopback address, the GET of a page's `<img>` or `<script>` included; or with a `Host` other than `localhost` or a loopback address, which is what a page whose own name was pointed at this machine (DNS rebinding) sends, is answered `401` at every path, `/healthz` included. The `ctx` client sends none of these. The server refuses the door on an address off loopback, beside `--listen`, with `CTX_LEASE_BUCKET` set, and on Cloud Run (`K_SERVICE` or `CLOUD_RUN_JOB` set).

The Google sources read with an `authorized_user` credential, `{"client_id": "…", "client_secret": "…", "refresh_token": "…"}`, from the file `CTX_CREDENTIAL_GOOGLE_FILE` names or from `CTX_CREDENTIAL_GOOGLE` itself ([sources.md](sources.md)). Each run trades the refresh token for an access token, which it keeps in memory, and writes nothing back. The refresh token needs three read scopes, for the requests Google's API reference lists beside each:

| Scope | Requests |
| --- | --- |
| `https://www.googleapis.com/auth/gmail.readonly` | `gmail/v1/users/me/messages` with a query, `messages/{id}` and `threads/{id}` with `format=full`, `history` and `profile`. `gmail.metadata` allows neither the query nor `format=full`. |
| `https://www.googleapis.com/auth/drive.readonly` | `drive/v3/changes/startPageToken`, `drive/v3/changes`, `drive/v3/files` and `drive/v3/files/{id}/export`. Of the scopes the export takes, `drive.file` reaches only the files the app itself opened. |
| `https://www.googleapis.com/auth/calendar.readonly` | `calendar/v3/calendars/{id}/events`, which `calendar.events.readonly` also allows. |

The Slack source does not keep working on such a machine. `ctx slack login` saves its sign-in to Secret Manager (`CTX_SECRET_SLACK`), and only a fetch that holds the fetch lease renews the 12-hour token, so with no lease bucket every Slack fetch fails from an hour before the token expires until someone signs in again ([sources.md](sources.md#refreshing-and-revoked-tokens)).

The ingest cycle runs the agent image with the host's network, so `127.0.0.1` inside the container is the machine's own loopback and reaches the server's local door:

```bash
docker run --rm --network host \
  -v /srv/ctx/data:/data -e CTX_DATA_DIR=/data \
  -v /srv/ctx/config/models.yml:/etc/ctx-memory/models.yml:ro \
  -e CTX_MODELS_FILE=/etc/ctx-memory/models.yml -e CTX_MODEL=<provider>/<model id> \
  -e CTX_MODEL_BASE_URL=https://<model API host> -e ANTHROPIC_API_KEY \
  -e CTX_SERVER=http://127.0.0.1:8080 \
  -e CTX_EXECUTION="cycle-$(date -u +%Y%m%dT%H%M%SZ)" \
  ghcr.io/sjawhar/ctx-memory/agent:<version>
```

Leave `CTX_SERVER_AUDIENCE` unset: with it, `ctx` asks the Google metadata server for a token. The data directory follows the share's rules ([The job's environment](#the-jobs-environment)): uid 10001 reads `windows/` and can write nothing else, which a directory the machine's own user owns, with a umask of `022`, gives, as long as that user is not uid 10001 itself; `run-cycle.sh` makes `agent-sessions/` as root and hands each session its own directory there.
