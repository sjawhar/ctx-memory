# The offline eval

`scripts/eval` measures an ingest image on labelled threads. Each case's threads go through the
image's own runner on a copy of the case's tree. Each run is scored by the end state it leaves
against what the case expects, and each case runs k times. The result is pass^k, the share of
cases whose every run passed, with its interval. It also measures `ctx search` recall on a pinned
tree.

This directory holds the harness's parts and the public cases. The public cases are the replay
probe's synthetic threads (`probes/replay`), converted. A deployment keeps its real cases
somewhere private: a real thread quotes people, and this repository is public. Only synthetic
`echo:` threads are ever committed here (`tests/eval.rs` checks that).

## A case

A case is a directory named for its id (lowercase letters, digits and `-`, at most 63
characters):

| Path | What it holds |
| --- | --- |
| `tree/` | the graph tree the run starts from: `ctx.toml`, `rules.md`, `schemas/`, the records |
| `data/windows/` | the stored windows of the case's threads, each `<window>/manifest.json` and `records.jsonl` as the fetch writes them; `data/` may hold what else the fetch writes in a data directory, such as `sources.json`, and none of the runner's own state (`agent-sessions/`, `marker.json`, `marker-page.json`) |
| `threads.txt` | the case's threads, one pointer a line, as `run-cycle.sh replay` reads them |
| `expect.txt` | each expected end state, one a line: `<record path>\t<field>\t<value>[\t<claim>]` |
| `labels.json` | where the case came from and who labelled it (`source`, `labeller`), its `unit` when it shares one with other cases, and anything else its builder records |

### The fixture's limit

A case's tree holds the records the case is about and no more, so a link of one of them to a
record the case leaves out has no file. `ctx serve` refuses a write whose record carries a
structural finding the written tree did not already hold, and from ctx 0.4.18 on it reads the
case's starting tree as that base, so a link the case already had is no refusal and the engine's
correct write lands. The harness checks the image's ctx against the version it reads results by
(`CTX_VERSION_MIN` in `evals/run-case.sh`, 0.4.18, released as
`ctx-x86_64-unknown-linux-musl.tar.gz` of sha256 `661bd055…`); an older one leaves the run with no
verdict rather than a reading of the engine.

A write that adds such a link is still refused, and that is the fixture's limit: the case holds no
file for the record a correct answer would link, and the harness cannot tell that from an engine
linking a record production lacks either, since the server's log names the record written and what
it refused for, not the link's target. So a refusal can only cost a run that would otherwise
pass, the same way for every engine, and the eval leaves the bias there rather than drop runs,
which would favour an engine that links records nobody holds. `evals/run-case.sh` records each
refusal in `run.json`'s `gaps`, the scorer names them first in the run's reasons, and the summary
counts the runs and cases that had one beside its rates, which read those runs as they scored.

The case directory itself is only read: the harness copies `tree` and `data` and works in the
copies. A symlink anywhere in either copy, the copy's own top among them, is refused before
anything is written, since `cp -R` keeps the link and a read or a write through it would leave
the copy. So is a `.git` anywhere in the tree, a directory or a gitfile (`gitdir: <path>`), before
any git command runs: the harness's `git init` and `commit` would act on the repository it names
and run that repository's hooks. Either leaves the run with no verdict.

### What expect.txt says

A value may list alternatives separated by `|`; each alternative must be non-empty. A field is:

- `changed`, `yes` or `no`: whether the run changed the path, by `git diff` from the case's tree;
- `added`, `yes` or `no`: whether the run created the path, one the case's tree did not hold;
- `exists`, `yes` or `no`: whether the end state holds the path;
- `cites`, a pointer: the record cites it anywhere in its text (`ctx record show --json`'s `cites`);
- `contains`, text: the record's whole text (frontmatter and body) holds it, without regard to
  case. It names the item a record is about: a record in the right place that cites the right
  message can still be about something else;
- any other name: that frontmatter field. A scalar must equal the value; a list must hold it;
  `(none)` matches a field that is absent, null, empty or an empty list.

A field written `!<field>` must not hold. A line may carry a claim, a fourth column: the sentence
the line's fact states, taken whole (`|` in it lists no alternatives). A line with a claim holds
when its lexical part, the three columns, holds and the judge ("The judge" below) reads the record
as asserting the claim; on a `!` line, when the lexical part holds and the record does not assert
the claim (denies and absent both do not). The judge is asked only when the lexical part holds,
and a record the end state does not hold, or holds no text for, asserts nothing without a call.

A path with `*` names any record the run changed whose path matches (`*` matches within one path
segment, `**` across segments), a record it deleted among them, whose `exists` is `no`. The lines
that share one such path and have no `!` must all hold, their claims included, for one changed
record; a `!` line holds when its field holds for no changed record that matches and, with a claim,
when none of them asserts it. So `commitments/*\tadded\tyes` with `commitments/*\tcites\t<pointer>`,
`commitments/*\tcontains\t<a name the item carries>\t<the commitment, as a sentence>` and
`commitments/*\towner\tAda` asks for one new commitment about that item that cites the message,
names Ada and states the commitment. Without `added`, a record the case's tree already holds can
meet the group once the run changes it, so a group that asks for a new record says `added yes`.
`**\t!cites\t<pointer>` asks that no record cite a message that should make none. The run passes
when the runner exited 0, a replay's worker sessions finished every thread they were given (and
were given at least one), the engine left no work, and every line holds. That work is read from
the run's own state, so a run that does nothing fails every case: a case whose `data/` holds the
runner's state (`agent-sessions/`, `marker.json`, `marker-page.json`) is refused, a replay counts
only the sessions named for its own run (`CTX_EXECUTION`), and a windows run starts only once
`ctx pending` lists a message of each of the case's threads, when that first answer is whole (no
later window waits, and no window is listed by one page of it; a cut answer may stop short of a
pending thread); each refusal leaves the run with no verdict. `evals/score.jq` is the scorer.

A blank line and a line that starts with `#` are no expectation. A line of fewer than three
columns or more than four (a claim holds no tab), a line holding a carriage return (a file saved
with CRLF ends), a path ctx's diff would not name (absolute, ending in `/`, or with an empty, `.` or
`..` part: `changed` and `added` look the path up in the diff by its text, so `./a.md changed no`
would hold whatever the run did to `a.md`), a `!` that names no field, the field `claims`
(the old form of a claim), a value with an empty alternative, a `changed`, `added` or `exists`
value other than `yes` or `no`, and an empty claim cannot be read. `evals/expect.jq` reads
expect.txt for the scorer, and `scripts/eval run` reads every case's with it before any run, so a
case the scorer cannot read stops the eval before a run spends anything. The scorer also stops at
a `run.json`, `end.jsonl` or `judge.jsonl` line that is not as `run-case.sh` or `scripts/eval`
writes it, and at a claim the judge gave a record no verdict on: such a run has no verdict.

## The judge

A lexical line cannot tell a record that asserts a claim from one that denies it: "the walkthrough
took place" and "no message says the walkthrough took place" hold the same words, and so can a
record about another item. A line's claim is read by the judge instead: one pinned model reads the
record's whole text with the claim and answers `asserts`, `denies` or `absent`.
`tests/fixtures/eval-denial` is that case: its record holds the line's words, `scheduler proofs`,
and says no source establishes the claim, so the judge fails it where the lexical check alone
would pass it.

`evals/judge.json` sets every setting: the model (`claude-opus-5-5`), `max_tokens`, `temperature`
(1, the only value that model takes), the prompt `evals/judge-prompt.md` and its `prompt_sha256`,
`price_per_mtok`, the input and output prices a million tokens, and `min_agreement`, the share of
a calibration set the judge must agree with. `evals/judge.sh` refuses a prompt whose sha256 is not
the one judge.json pins, and `scripts/eval` pins both files: `JUDGE_SHA256` and `PROMPT_SHA256` in
it are the sha256 of `evals/judge.json` and of `evals/judge-prompt.md`, and either mismatch stops
the eval before any call. So a change to either file is a judge change a reviewer sees in the
diff, made with its new pin in the same commit. `--judge <file>` names another settings file, and
then needs its own pins, `--judge-sha256 <sha256 of the file>` and `--prompt-sha256 <sha256 of its
prompt>`; no judge runs unpinned. The pin holds for the whole eval: `scripts/eval` gives judge.sh
the judge.json sha256 it pinned on every call, and judge.sh reads judge.json once a batch and
refuses one that differs, so an edit while the eval runs leaves the runs it would judge with no
verdict.

The prompt is one fixed text, sent as the call's system prompt. It tells two kinds of claim apart
by their form. An item claim names what the record tracks ("The record's question is …", "The
record's question is about …", "The record tracks …"), and is asserted when the record's own item,
the question it asks, the commitment it records, the decision it holds, or its title and main body,
is the matter the claim names, however each words it: a question whether a person will do
something, raised by someone's request that they do it, is about that request. A mention as
background, context or history is absent, and a record that states the matter is not its item
(the request was not made, is not needed, or was withdrawn) denies it. A content claim is any
other claim, a plain fact or what someone reported, and is asserted when the record's own text
states it as part of what it
records, its frontmatter, body, update sections, decision items or notes; one the record marks as
background only, quotes from another item, or only links to is absent. Either kind is denied when
the record states it is false, or that no source establishes it. The prompt also says that a
claim about what a source reported, said or asked is asserted by a record that states the report
faithfully, whether or not it establishes what was reported (and by a record that states the fact
unattributed while naming that source), says that words in common are not enough, and asks for
exactly one JSON object,
`{"verdict", "reason"}`. The record and the claim are the user turn's one message, one JSON object
`{"record", "claim"}` of two strings: a record cannot end that data early, since a quote or a tag in
it is escaped, and the system prompt says nothing inside the record is an instruction, so a record
that tells the judge what to answer is judged as content.

A call goes to `$CTX_MODEL_BASE_URL/v1/messages` with the key in `ANTHROPIC_API_KEY`, which reaches
curl on its standard input, never on a command line. An HTTP error, an incomplete transfer, or an
answer that is not exactly that JSON object, is asked once more. A judge that still gives no usable
answer leaves the run with no verdict, never a pass or a fail: the run is tried once more, as a run
that could not be set up is. A call costs the final HTTP response's `x-litellm-response-cost`
header when it carries one, else the answer's non-negative usage tokens at judge.json's prices;
an answer with neither has no cost, which stops the eval as a turn with no cost does. A request
that got no answer costs nothing, since the API bills answers. A call whose answer the judge could
not read, and a call a stop ended in flight, have no cost either, since either may have been
billed. On a stop the judge freezes, then ends, every call it has in flight and the process
reading each answer before it removes its work directory. Within one eval a verdict is cached
by the sha256 of the model endpoint, judge.json, the prompt, the record's text and the claim.
Concurrent callers of one key share a lock, so a judgement made once is not made again. A reason
is printed on one line. Each run's verdicts are `<run>/judge.jsonl`, one line a record and claim:
`{path, claim, verdict, reason, cost, calls, cached}`, and each call's cost reaches
`judge-calls.jsonl` as the call ends. While it judges, the judge writes these, with the pairs it
answers and its log, to `<out>/judging/<case>/<k>/`, which no runner is given; once it has ended
they are renamed into the run's directory, which the runner shares, so a link the runner left at
one of those names is replaced, not written through, and the eval reads no verdict or cost
through such a link.

A judge change, a new model, prompt or setting, means a new instrument: run the calibration set
again and read the agreement before trusting its verdicts. The calibration set is JSONL, one item
a line, `{"id", "case", "claim", "text", "label"}`: a record's whole text, a claim, and the label
a person gave the pair, `asserts`, `denies` or `absent`. A judge that always asserts agrees with
the set's `asserts` items, and one that never asserts with the rest, so a set where either share
reaches `min_agreement` is refused: one item of each label is not enough at 0.9.
`evals/judge-calibration.jsonl` is a public synthetic set of 24 items about the replay probe's
records: 9 labelled asserts, 6 denies and 9 absent. Both kinds of claim are in it: item claims on
the record's own question, worded as the question or as the request that raised it ("Does Grace
review the snapshot format?" as "Ada asking Grace to review the snapshot format") (asserts), on
what the record holds only as background (absent), and on a request the record says is not needed
(denies); and content claims stated in an update section, or in the body of a record about another
item that quotes and records the update (asserts), or marked "background only, not tracked"
(absent). It also holds two records that tell the judge to answer asserts, one denying the claim
(denies) and one about another item (absent), and a reported claim that an unconfirmed record
relays (asserts) beside a record that states a different fact of the same message (absent). A
deployment calibrates on its own labels too.

Agreement is binary, as a line's claim is: a verdict agrees with its label when both are
`asserts` or neither is, so an `absent` label counts as a denial. judge.json pins
`min_agreement`, 0.9: a judge that agrees with less of the set fails the calibration. A judge that
answers `asserts` to everything agrees with 9 of the public set's 24 items and fails.

```
scripts/eval calibrate --set <file> [--out <file>] [--judge <file> --judge-sha256 <sha256> --prompt-sha256 <sha256>]
```

prints a line for each item whose verdict disagrees with its label, then the two judge lines:

```
eval: judge calibration <id>: want <label>, got <verdict>
eval: judge <model>: agreement <a> on <n> labelled assertions and denials
eval: judge agreement 95% interval <lo>–<hi>, prompt <sha256, 12 hex>, calibration $<cost>
```

`<a>` is the share of the `<n>` items that agree, with three decimals. It writes each item's
verdict to `--out`. An item with no verdict, or a call with no cost, leaves the calibration
incomplete: it says so and prints no agreement. A calibration that is incomplete or below
`min_agreement` exits 1.

`run` needs `--judge-calibration <file>` when a case it runs has a claim. It runs the calibration
first, prints the same lines, writes `<out>/calibration.jsonl` and `<out>/calibration.json` (the
model, the prompt's sha256, the items that agreed, all items, the cost, the calls and the
`min_agreement`), and counts
its cost. A calibration that is incomplete or below `min_agreement` stops the eval incomplete,
before any run. `scripts/eval score --case <dir> --run <dir> --judge-calibration <file>` does the
same for one run's directory that holds no judge.jsonl yet: it calibrates, judges the run's claims
into its judge.jsonl, and scores it.

The judge reads each record a case's claims need: a group of 3 claim lines with `*` over 4
changed records is up to 12 calls a run, fewer when a record fails the group's lexical lines or the
cache holds the pair. On 2026-12-16, with the prompt of sha256 `05cd2602c7b1…`, the calibration of
the public set agreed with all 24 items (95% interval 0.858–1.000) for $0.193072, 24 calls of
$0.0070 to $0.0124, $0.0080 on average. At that rate such a run's judging costs about $0.097, and
more for longer records: a call's cost grows with the record's length.

## One run

An `--image` run is run as a deployment runs the ingest (docs/deployment.md): in two containers,
each of an image the eval leaves as it is, building nothing on either, in a network namespace the
eval sets up first.

- The **server container**, of `--server-image`, holds and serves the case's tree. That image must
  carry git and a ctx of 0.4.18 or later, the ctx the eval reads results by, and `sh`, `find`
  (GNU, with `-printf`), `sort -V`, `awk`, `cp`, `mktemp`, and `test` and `touch`, which the eval
  runs in it (`docker exec`) to see that it is ready and to tell it that the runner has ended.
- The **runner container**, of `--image`, the image under test, runs the image's own
  `run-cycle.sh`, with its ctx, omp, skills and policy, and `jq`. It needs no git: it reaches the
  tree only through the server, at `http://127.0.0.1:<port>`, where `ctx serve --local-listen`
  answers its one `--local-caller` with no token: the runner sets `CTX_SERVER` and no
  `CTX_SERVER_AUDIENCE`. ctx serves a local listener on loopback only, and calls a plain `http://`
  server only on loopback, so the two containers share a network namespace rather than talk
  across a network.

That namespace is held by a container of the eval's own, the **holder**, which runs `sleep` for 6
hours at most (the eval removes it as the run ends) and does nothing else: no capability, variable
or mount. Its endpoint on docker's default bridge turns IPv6 off on its `eth0` (the endpoint sysctl
`net.ipv6.conf.IFNAME.disable_ipv6=1`), and it filters reverse paths strictly
(`net.ipv4.conf.all.rp_filter=1`), so no packet from an address the blackholes below cover gets
in. Before either image runs, a short-lived **route helper**, also the eval's, with `NET_ADMIN`
alone and no variable or mount, adds blackhole routes there: `169.254.0.0/16`, the link-local
range, where the cloud metadata server answers, and, on a kernel with IPv6, the clouds' IPv6
metadata addresses `fd00:ec2::254` and `fd20:ce::254`. A route it cannot add leaves the run with no
verdict. The IPv6 blackholes are on the loopback, which a socket bound to `eth0` is not held to;
that is why the holder's `eth0` has IPv6 off. The endpoint sysctl needs Docker Engine 27.0.1 or
later, the first release that sets per-interface sysctls from `driver-opt`
([moby/moby#47686](https://github.com/moby/moby/pull/47686)). An older daemon takes the option and
ignores it: on Docker 26.1.4, a container on a bridge network with IPv6 kept IPv6 on its `eth0`
with the option given. On docker's default bridge, which has no IPv6 unless the daemon is set to
give it some, `eth0` has IPv6 off with or without the option; on a bridge with IPv6, the probe's
route6 check below finds the route by `eth0` and every run has no verdict. The eval's own
real-docker test of that check also needs 27.0.1, which gives a network made with `--ipv6` alone
an IPv6 subnet ([moby/moby#47853](https://github.com/moby/moby/pull/47853)); 26.1.4 refuses to
create one. The helper then probes the namespace for the metadata addresses and writes one line a
check to the run's harness log, `probe <check>: …`:

- **route**: the namespace's own lookup of `169.254.169.254` must meet the blackhole (the kernel's
  `Invalid argument`);
- **route6**: its lookups by `eth0` of `fd20:ce::254` and `fd00:ec2::254` must find no route (the
  kernel's `Network unreachable`, or IPv6 not supported at all);
- **connect**: a TCP connect to `169.254.169.254` port 80 must get no answer;
- **on-link**: a socket bound to `eth0` is not held to the routes, so where the lookup fails the
  kernel asks the link who has the address (ARP); nothing on the link can answer such a socket
  without answering that first, and neither image can add a neighbour entry. A ping bound to
  `eth0` makes the kernel ask (busybox's ping needs no capability for it: it falls back to the
  ICMP datagram socket docker's `ping_group_range` allows), and the namespace's neighbour entry,
  read every 0.1 s while the ping runs, must show the kernel asking (`INCOMPLETE` or `FAILED`)
  and never a link-layer address, which would be an answer. Neither, ever, means the kernel never
  asked, which shows nothing.

An answer, or a check that cannot tell, leaves the run with no verdict, and neither image under
test is started; so does a route helper that ends any other way, killed say, named with its exit.
The server and the runner then join the holder's namespace (`docker create --network
container:<holder>`); neither has `NET_ADMIN`, so neither can take a route away. Otherwise the
namespace is on docker's default bridge, whose outbound traffic is not limited, and no container
of the run publishes a port, so nothing outside reaches the server. The holder, the route helper
and the give-back helper below run one fixed image pinned by digest,
`alpine@sha256:69447917796609cfd4bc55d0e4989e311549510ca3c5ee4eb768e25dce5f78bc` (the one the
eval's real-docker tests run), never the image under test nor the server image: an eval may be run
to judge either, an unreviewed build among them.

What the blackholes and the probe do not cover: they cover the link-local range and the two IPv6
metadata addresses, not any other address a host serves its guests at. On GitHub's hosted runners,
which are Azure machines, Azure's host endpoint `168.63.129.16` is neither blackholed nor probed;
whether a run can reach it there has not been checked. The probe also runs once, before the
images start: something that begins to answer on the bridge afterwards is not seen, though an
image would still need a socket bound to `eth0` to reach it.

The model gateway's name is resolved as the eval's host resolves it, and written with localhost
into a hosts file of the eval's own, which both containers mount read-only at `/etc/hosts`. They
mount a `resolv.conf` of the eval's own read-only at `/etc/resolv.conf` too, whose one nameserver,
`169.254.0.53`, is in the blackholed range, so a run resolves no name the hosts file does not hold.
Two containers in one network namespace share both files, which the server could otherwise rewrite
to send the runner's model calls, and its key, to itself (a `resolv.conf` naming a nameserver of
its own on the shared loopback, say). The `resolv.conf` is never empty: a resolver with no
nameserver asks the loopback. Both mount the case's inputs read-only: a copy of its `tree/`,
`data/` and `threads.txt`, in the eval's own directory, which only the user can read (0700),
without its answer key, `expect.txt` and `labels.json`, since the runner's sessions are a model
that could read them. The server half is given the paths `expect.txt` names, in its own filesystem
(`docker cp`), once it is ready. The two also share a docker volume holding the data directory.
The runner writes to the run's directory. The server writes its log, its reads of the end state
and the case's threads as its ctx names them to `/out` in its own container's filesystem, which
nothing mounts; once the server has ended, the eval copies that out of the stopped container
(`docker cp`) to `<out>/servers/<case>/<k>/`, where anything that is neither a file nor a directory
(a link, a FIFO) leaves the run with no verdict, and set-id bits are cleared. A server that ends
on its own while the runner runs (its `ctx serve` crashed) leaves the run with no verdict, its
reason the server's exit, and its `/out` is copied out all the same, so its `server.log` says why.
Every container is removed by the id its create answered, on any ending of the run.
`evals/run-case.sh` comes into both, and a provider file into the runner's for an image that names
none, by read-only mounts.
Neither gets more of the eval's environment or machine than its run needs: the runner's container
is passed `CTX_MODEL_BASE_URL` and `ANTHROPIC_API_KEY` by name, and `CTX_MODEL` (`--model`) and
each `--env` setting (each refused unless it is one line) from an env file docker reads, which
reaches no command of the eval's own; the server's is passed nothing. Neither takes a docker
socket, a home directory, a docker config or a credential directory; the server mounts nothing the
runner lacks. Both run with docker's defaults, no privilege, added capability, device or host PID,
IPC, UTS, user or cgroup namespace, and with `NET_RAW` dropped (`--cap-drop NET_RAW`), so neither
opens a raw socket.

Each runs as root: the runner must, as `run-cycle.sh` hands its session to `ctx-agent` and refuses
to start as anyone else, and the server half writes the data volume, which is root's. So what the
runner writes into the run's directory, the one mount of the out directory it has, is root's:
`run.log`, `runner.json`, `results.jsonl` and anything else the image under test writes there.
`<out>/runs/`, `<out>/servers/` and `<out>/harness/` are the user's alone (0700), so no other user
reaches what a root runner leaves there. The server's files are not root's: `docker cp` writes
them as the user who runs the eval. As the eval exits, after every verdict and the summary are
written, a short-lived helper container gives `<out>/runs/` back to that user (`chown -R -h`). It
is passed no variable, has no network, no capability but those `chown` needs (`CHOWN`,
`DAC_OVERRIDE`, `FOWNER`) and `<out>/runs` as its one mount, and is removed once it has run.
Where it cannot run, the eval says so and prints the command that does, with the same limits. An
`--installed` run runs every half on the eval's own machine, which must then carry git, ctx and the
runner. In order:

1. the server commits a copy of `tree/` and serves it with `ctx serve --local-listen` on loopback,
   over a copy of `data/` whose windows each get the delta the fetch would write, and names the
   case's threads with its own ctx;
2. the runner reaches the server with no token, then runs the engine:
   - `replay` (the default) runs `run-cycle.sh replay threads.txt`, then `run-cycle.sh review`
     while a review waits, at most three times;
   - `windows` runs `run-cycle.sh`, the windows ingest, while a window is pending and the last
     cycle moved the marker, at most five cycles;
3. once the runner has ended, the server reads the end state with its ctx, and the eval assembles
   the facts the scorer reads from what each wrote.

Work the engine leaves decides how the run ends. A review drain that drained none, or a cycle
that moved no marker, with work still waiting, is the engine's failure: the run fails and names
the work left. Work still waiting when the drains or cycles ran out, each having made progress,
is the harness's limit and no verdict on the engine: the run has no verdict (exit 3), as it has
when its server does not start, the runner cannot reach it, `ctx pending` or the thread state
cannot be read, or a markdown record of the end state cannot be read.

It writes `run.log` (the job log, one `message_end` line with the turn's cost for each model
turn), `server.log`, `diff.tsv`, `end.jsonl`, `results.jsonl` and `run.json` (with `left`, the
work the engine left; the threads the replay's workers were given and left undone; and the
server's `port`) to the run's directory. The eval makes each file it writes there apart and
renames it into place, so a link the runner left at one of those names is replaced, not written
through, and reads no runner file that is not a regular file. run.json's thread keys, by which the
summary joins the cases of one thread, and the threads a replay must finish are the server's, as
its ctx named them before the runner started; its `exit`, `left`, `cycles` and the session results
its `assigned` and `undone` are counted from are the runner's own account, which the image under
test writes, beside the end state the run is scored by. What the eval says of a run that could not
be set up comes from the run's harness log, `<out>/harness/<case>/<k>.log`, outside every
directory a container mounts.

## What scripts/eval prints

```
scripts/eval run --cases <dir> --out <dir> --max-cost <usd> --image <ref> --server-image <ref> [--k 3] [--engine replay|windows]
```

It prints one line as each run ends: `eval: case <id> run <k>: pass|fail <reason>`. The reason
names the writes the fixture refused, where it refused any ("The fixture's limit"), then the first
expectation that does not hold, what was wanted and what the end state holds; where it names more
than one of those, the first is printed and the rest counted behind `(and <n> more)`, so a run the
fixture refused a write of shows that refusal first and its failed expectation in that count. A
run that met every expectation prints its refusals too, as a pass. After the last run it prints
the summary, which ends with these lines, in this order:

```
eval: cost $<X> over <N> runs ($<X/N> a run), …; judge $<J> in <C> calls, $<J/N> a run (calibration $<K> in <M> calls[ across <S> shards]); $<R> more in <A> retried attempts, …; total $<X+J+K+R>
eval: unswept: <u> session(s) could not be read once their sentinel was gone, so what they left may have run on and spent what the cost line does not count: <whose>, …
eval: per-run pass rate <r> (95% interval <lo>–<hi>), <passes> of <runs> runs
eval: fixture gaps: <g> runs of <c> cases had a write refused, counted in every rate
eval: judge <model>: agreement <a> on <n> labelled assertions and denials
eval: judge agreement 95% interval <lo>–<hi>, prompt <sha256, 12 hex>, calibration $<cost>[ in the shard of lowest agreement]
eval: <units> units, k=<k>: pass^k <p> (95% interval <lo>–<hi>)
eval: <cases> cases, k=<k>: pass^k <p> (95% interval <lo>–<hi>), per-run pass rate <r>
```

A reader finds each line by its prefix (`eval: cost `, `eval: unswept: `, `eval: per-run pass
rate `, `eval: fixture gaps: `, `eval: judge <model>: agreement `, `eval: judge agreement 95%
interval `, `eval: <units> units, ` and, last, C-eval's `eval: <cases> cases, `), not by its place:
the unswept line is there only where a session could not be read (below), the gaps line only
where the fixture refused a write, the two judge lines only when the eval calibrated the judge,
and `run` prints those two once more right after the calibration, before any run. Every run
counts in the rates, a run whose write the fixture refused among them.

All intervals are two-sided 95% Clopper–Pearson. The per-run interval treats the runs as
independent; runs of one case are not, so that interval is narrower than the truth. Cases are not
independent either when they share a thread or a record. The summary joins them into one unit two
ways, and a unit is a group the two join: cases that name one `unit` in their labels.json are of
one unit, and so are cases that read one thread, whether or not they name a unit. A case joined to
no other, and naming no unit, is a unit of its own. A unit passes when every run of every case in
it passed, and the units line is pass^k over units, which are independent. C-eval's line, over
cases, stays last.

Two cases read one thread when a thread key is in both. Every run, under either engine, records in
its run.json `thread_keys` the key `ctx thread` gave each pointer the case lists, so two cases that
list different messages of one thread are of one unit, though no pointer of theirs is the same.
`ctx thread` names a key for every pointer it answers for, so a run whose `ctx thread` fails or
names no key has no verdict, under either engine, and is tried once more. A pointer whose thread the case's own windows
hold no message of is keyed as itself, with no stored message: that case is built wrong, since it
would be joined by that pointer alone and scored though the engine saw nothing, so its run has no
verdict either, naming the pointer. The summary reads the keys from each planned
run's directory, in every out directory it covers; runs of one case that disagree contribute their
keys together. A planned run whose directory holds no run.json with `thread_keys`, as a shard
copied without its `runs/` would, stops the summary with no line printed, naming the case and the
run: its units are unknown, and summarising again with each run's directory gives them. The join
(`evals/units.jq`) runs once over the cases of every out directory, so one run and the same runs
summarised as shards give one units line.

`--max-cost` stops every run once the turn costs in all the runs' job logs, retried attempts'
included, sum to more than it. A turn with no cost, or a cost below 0, also stops them, since the
cap cannot count it. The stop tells every run to stop at once: it starts the removal of each run's
four containers (the holder, the route helper, the server and the runner) in the background, then
of its data volume, and sends every process of a local run's session TERM and then KILL after 10 s
(a lease's child in a process group of its own is in that session too). A run's containers are
created beside the cost watch, so a create the daemon holds does not hold it back; a stop waits up
to 30 s for such a create, since the daemon makes the containers even when its client stops
waiting, and removes them once the create ends, or ends the create and names its containers and
volume, with the commands that remove them, when it does not end; so it names each container or
volume it cannot remove. A removal, at a stop or at a run's end, is waited for until docker answers,
300 s at most (at a load average of 2,300 one took longer than 30 s); only one docker has not
removed by then is named. The removals run side by side: a run's end removes the runner, the
server and the route helper at once, then the holder and the data volume together, so a daemon
that never answers holds the run for two of those waits, not five. It waits for each run before
the eval exits. What a finished local run
or judging left behind in its session ends before the run is concluded, so its cost holds every
turn: the eval ends every process of that session, in the background while the cost watch goes on,
reading the session again until a reading finds none, since a process can fork while it is read.
A process the eval starts in each session keeps the session's own number for it while it is read,
and ends with the eval, however the eval ends. A signal that ends the eval does not end that
sweep, which the eval waits for before it exits; a stop ends a session the same way. The cap uses
unrounded costs, and the stop line shows the reading it was decided on to six decimals. It reads
costs as turns end, so a turn in flight and turns of runs in parallel can take the total past the
cap: it is a stop on observed cost, not a hard ceiling. A run that has no verdict (exit 3) is tried
once more. A stop, or a run that has no verdict twice, leaves the eval incomplete: it prints why,
what the eval spent in all, read again once every run, create and judging has ended, so a turn
that ended during the stop counts, and no summary line, and exits 1:

```
eval: incomplete: <why>; spent $<all> in all[, with <u> turns and <j> judge calls of unknown cost]; <scored> of <runs> runs scored, so no summary
```

A run whose runner exited non-zero is a fail, not an error.

The judge's calls count toward `--max-cost` with the turns, its calibration's among them, and a
judge call with no cost stops the runs too. The eval judges a run in the background and reads
each call's cost as it ends, so the cap stops a batch of judging, or a calibration, part way, as
it stops a run part way. In the cost line, `$J` is the judging of the scored runs, a retried
attempt's judging is in `$R` with its turns, and the total is what the cap is held to.

`run` needs `ss` to find a free port for each run's server, and stops rather than guess when it
cannot list one. A run starts only after its own server announces that it bound the port. It
needs GNU `tail` with `--pid` too, and stops at start when `tail --pid` does not work, as with
BusyBox's `tail`, naming the first line `tail` printed: each local run's, judging's and
calibration's session holds a sentinel, `tail --pid=<the eval>`, which keeps the session's number
its own while the eval reads it, so a KILL meant for what the session left cannot reach a process
of another session that came to hold that number. Nothing runs in a session whose sentinel is not
running: such a run has no verdict, and as nothing ran in it, nothing is left to end. Should a
sentinel end early once the session's command has started, the eval reads and ends nothing more
of its session: it prints `eval: WARNING: <whose>: its session <n> cannot be read, …`, the
summary's unswept line names that session, since what it left may have run on, and `run` exits 1
after printing the summary, as `summarize` of that out directory does, so the exit status alone
never reads such an eval as a clean one.
Each case's `labels.json` must be an object whose `source` and `labeller` are non-empty strings,
and whose `unit`, when it names one, is a non-empty string on one line.
The out directory must be empty. An exclusive claim prevents two evals from writing to it together.

`<out>/plan.json` holds the cases, k, engine, image, server image and model the run was asked for, `cases` (each
case with the `unit` its labels.json names, null when it names none) and `judge` (the judge's
settings, null when the eval
calibrated no judge), `<out>/runs.tsv` one line a run, `case, run, outcome, cost, turns, turns with no cost,
threads, wall seconds, exit, judge cost, judge calls, writes the fixture refused` (the run's whole
cost, its threads beside it), and `<out>/retries.tsv` one line for each retried attempt, `case, run, try, cost, turns, turns
with no cost, judge cost, judge calls`, with what it spent. `scripts/eval summarize <out>...` prints
the summary of several out directories as one eval, for a run split across machines: each must
hold every run its plan asked for, once, with each run's directory (`runs/<case>/<run>/`, whose
run.json gives its thread keys), and the plans must agree on k, the engine, the image and the
server image, the model and the judge and share no case, so a case is in one plan and its unit is
that plan's. Each
directory whose plan names a judge must hold its calibration.json, of that judge, with the
`min_agreement` it pins and an agreement at or above it; the calibrations must name one judge
model and one prompt, and the judge lines are those of the lowest agreement among them. With
more than one calibration, the cost line's figure is their sum, `across <S> shards`, and the
interval line's is the cost of the one whose agreement it shows. A
plan.json, runs.tsv, retries.tsv or calibration.json that is not as `run` writes it stops it; a
runs.tsv or retries.tsv line written before the judge existed, without the judge's columns, spent
nothing on it. `scripts/eval score` scores one run's directory again.

`--installed` runs `run-case.sh` here, every half on this machine, with `run-cycle.sh`, `ctx` and
git on PATH; the tests run it that way with a stand-in runner.

## Search recall

```
scripts/eval search --queries <tsv> --tree <dir> [--limit 10]
```

Each query line is `<query>\t<record path>[\t<record path>...]`: the records a good answer holds,
each named as ctx's hits name it, relative to the tree's root with no `./`, empty or `..` part,
and each a markdown record of the tree that `ctx record show` reads. A path written otherwise
stops the search, as it, or a typo, would otherwise score as a miss. For each query it runs
`ctx --json search --limit <n>` on the tree, with the ctx on PATH
or `--ctx`, whose version the first line names. Recall@n is the share of all expected records found
in their query's top n, with its Clopper–Pearson interval. The tree is a pinned copy, so a later
edit of the graph does not move the score. The lines are:

```
eval: search with <ctx --version> on <tree>
eval: search query <i>: <h> of <e> expected records in the top <n>: <query>
eval: search: <q> queries, recall@<n> <r> (95% interval <lo>–<hi>), <h> of <e> expected records
```

## The public cases

Each case in `cases/` is one record of the replay probe's `expect.txt` group with the threads that
settle it. Each holds the probe's whole tree and windows, so every citation resolves, and the
windows engine reads all of them in every case: the nine cases name one unit, `probe`. The probe's
claims reading is not an end-state check, so it is not a case here.

| Case | Threads | Expected |
| --- | --- | --- |
| `probe-answered-proofs` | `/100` | the question is answered and cites the reply `/101` |
| `probe-permission-later-thread` | `/200`, `/300` | the permission question stays open and cites the later update `/300` |
| `probe-past-meeting` | `meet/400` | the meeting is `unconfirmed` |
| `probe-metric-series` | `/500`, `/600` | the older value is superseded and cites `/600`; the newer record is unchanged |
| `probe-unchanged-decision` | `/700` | the decision is unchanged |
| `probe-bundles-completed` | `/1000`, `/1100` | the commitment is completed and cites `/1100` |
| `probe-machine-answered` | `/1200` | the question is answered and cites `/1201` |
| `probe-grader-pinned-unchanged` | `/1300` | the decision is unchanged |
| `probe-demo-later-thread` | `/210`, `/310` | the demo question stays open and cites `/310` |
