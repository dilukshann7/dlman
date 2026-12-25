# Dynamic segmentation implementation record

The approved plan enables automatic splitting of the largest unfinished HTTP(S)
range when a connection slot becomes available. Initial fan-out and the existing
connection setting remain. Splits leave at least 1 MiB on either side.

## Constraints and decisions

- Implementation used the existing checkout on `codex/dynamic-segmentation`,
  without a separate worktree or new dependencies. The user subsequently
  authorized focused commits, pushing the branch, and merging into the fork's
  `main` branch. The source-only verification boundary remains in effect.
- The user's source-only verification boundary overrides skill instructions to
  run red/green tests, baseline builds, fixture servers, and full test suites.
  Tests are written before the corresponding implementation where practical,
  but their execution and Rust type/runtime verification remain deferred.
- Split acknowledgements follow durable donor checkpointing and an atomic SQLite
  update. Segment IDs remain stable and independent of connection slots.
- The donor keeps its original response and stops writing at its shortened end.
  A split advances its rollback checkpoint to preserve committed bytes.

## Progress

- Implemented the continuously scheduled worker pool, acknowledged tail splits,
  atomic persistence, durable rollback boundary, and saved-file reconciliation.
- Resume and restart paths use the configured connection limit rather than the
  number of stored ranges. Ranges retain stable IDs across repeated splits.
- Desktop progress finds segments by ID and renders them in byte order, with
  bar widths proportional to their byte ranges.
- Assembly validates coverage and exact lengths, publishes a synced staging
  file, and retains all partials until completion has been persisted.
- Authored 24 regression tests: 5 range-planning tests, 3 worker-control tests,
  14 persistence/transfer/assembly tests, and 2 desktop store tests.

## In-place scratch file and streaming start

A fresh multi-range transfer now writes every range into one preallocated
`{id}.part` file at the range's own offset, instead of one `_segment_{n}.part`
file per range. Splits need no new file, a resume seeks to `start + downloaded`
(bytes past the checkpoint are rewritten), and publication hard-links the
finished file into place, so there is no assembly copy. The file is created
only where preallocation is cheap and does not consume the whole size up front
on sparse-capable filesystems: NTFS sparse files (`FSCTL_SET_SPARSE`), Linux
`fallocate`, and APFS. Elsewhere, and for jobs that already have part files,
the per-range layout and assembly remain. Refresh verification samples bytes at
absolute offsets in the in-place file.

Transfers open with `GET Range: bytes=0-`. The response's headers replace the
HEAD probe; its body is handed to the first range's worker, which continues
reading it. A `206` that does not start at byte 0 and cover the whole file, or
a refusal such as `416` for an empty file, falls back to the HEAD probe. A `200`
means ranges are unsupported and the response is the single stream. A pause or
cancel during the opening request stops it immediately.

Measured with the ignored `throughput_benchmark` (local keep-alive server,
release build, 1 GiB):

| Connections | Before | After |
|---|---|---|
| 1 | 2.11 s | 1.88 s |
| 8 | 2.72 s (2.96 s assembly) | 1.17 s (no assembly) |
| 16 | 5.61 s | 1.37 s |

With 8 MiB/s per connection and a 40 ms round trip, 256 MiB over 8 connections
went from 5.21 s to 4.46 s (the ideal is about 4.1 s). Small files now need one
request each instead of a probe plus a transfer: 40 files of 512 KiB took
122 ms each through one shared client. (The earlier 269 ms figure used a new
client per file, so the two are not directly comparable.)

## Hosts that refuse, stall or slow down connections

A download with several connections must never be slower than one plain stream.
The rules below exist for servers that do not treat all connections alike.

**Connection allowance** (`host_gate.rs`). Many hosts cap the connections of one
client and answer the excess with 429, 503, 403, a closed socket, an HTML page
or something else. While the host is serving other connections, no such answer
to a request that was not accepted yet is a failure of the download: it lowers
the number of connections used for that host, shared by all downloads, and the
refused range waits for a free connection without using up its retries. This
also covers hosts whose nodes label the same file differently: a range that
reaches the wrong node is left to the connections that were accepted. One more
connection is tried after 5 s, and later each time that trial is refused (at
most every 120 s). The allowance is forgotten 10 minutes after the last download
has left the host. The other ranges and downloads have the following limits:

- When a download has more connections than it may use, it closes the one that
  matters least: only an accepted one, the slowest first, and last of all one
  whose response goes on beyond its range. Requests that are still unanswered may
  be refused anyway.
- A 401 is always reported as a login problem, and so is a 403 with nothing
  being served. While the host serves another download, a 403 is repeated three
  times within 6 s first. If the host is known to deny connections that are too
  many, the download waits for the others.
- A `Retry-After` counts for at most 10 minutes. A host that has just served us
  may still count the closed connection, so it is asked again after 1, 4 and
  16 s, whatever it demands.
- A 403 for one download takes no connections away from another one, unless the
  host is known to deny connections that are too many. Links of the same age
  expire together, and the other download could not open its connections again.
- Connections that are accepted and then cut do not end a download while others
  move on. The retry budget is for outages: it ends a download that has stopped
  arriving. Only data counts as a sign of life. Answers without data do not, and
  refusals that go on for the length of the budget (at least 20 s) are charged to
  it although other requests are still open.

**Supervision** (`supervision.rs`). Every 500 ms the coordinator compares the
connections of a download and requests a range again, after the bytes it already
has, when its connection

- has delivered nothing for 8 s although others deliver,
- has not been answered for 15 s (or three times the slowest answer so far), or
- is far slower than expected: below a quarter of that rate with more than
  3 s left when nothing else is waiting, or below a tenth with more than 30 s
  left otherwise. At most four such replacements are made per range, each after
  a longer wait. Expected is the best rate of one connection, or an equal share
  of the best total if that is less; both fade within about a minute. Connections
that have finished count with their average. When nothing else is left to do, one
that has delivered nothing for 2 s counts as stopped.

A slow connection still delivers. Before it is closed, a request for one byte
checks that the server accepts new ones; a signed link may have expired in the
meantime. If that is refused, slow connections are kept for a minute. A speed
limit suspends the comparison of rates, but not the replacement of connections
that deliver nothing.

A download's only connection has nothing to be compared with. It is replaced
after 30 s without data.

**Continuing an open response.** The first request asks for the whole file, so
its response goes on past the first range, and so does that of a range that was
split. At the end of its range the worker asks the coordinator how to go on
(`at_end`, answered by `Extend` or `Finish`). The response continues into the
next range if that has no connection, if its request has not been answered yet,
or if its connection is more than four times slower and would take more than
twice as long. What the next range had is then received again. A host that
allows one connection therefore serves the file in one stream, and one that
favours the first connection keeps it busy until the end.

**One connection against several** (`trial.rs`). Hard disks and hosts that slow
down clients with many connections may send less in total over several
connections than over one. All of them are then equally slow, which comparing
them does not show. A download with more than a minute left therefore tries once
what one connection achieves, for about 3 s, and stays with it if that is at
least 1.3 times faster. The others only pause reading meanwhile, because a server
may not accept them again (a signed link may have expired). The one that goes on
is always the first, whose response reaches the end of the file, so it can
deliver the rest without a new request. Resumed downloads have no such response
and are not tried. The result is remembered for the host as long as its
allowance. This does not detect servers that count open connections, whether they
are read from or not.

**Number of ranges.** A new download starts with one range per 2 MiB, up to the
configured connections; further ranges are split off while it runs. Both sides
of a split keep 1 MiB, or 128 KiB when the rest would take 4 s or longer. A
range is split only if its rest takes longer than a new connection needs to
become useful: three times what the server takes to answer, and at least 0.5 s.
Before its rate has settled, at least 4 MiB must be left.

**Redirects.** The address a link redirects to is resolved once and shared by
all ranges, and resolved again when it stops working or has answered three
times in a row that it is busy. Cookies and logins are sent only to the origin
they belong to. Cookies set by a redirect are returned to the site that set
them. If the site a redirect leads to asks for a login, the one saved or entered
for that site is used; without encryption, only one saved for `http`.

**Unusual answers.** A server whose range answers are invalid is asked for the
whole file without a range. `text/html` is accepted for a response marked as an
attachment, since scripts often leave the content type at its default.

**Reusing connections.** Reading a link's details and starting the download use
the same HTTP client, so the transfer continues on the open connection.

The tests in `adverse_tests.rs` run a local server with each of these faults.
`adverse_bench` downloads 24 MiB with 8 connections over a link of 12 MiB/s in
total, which one plain stream fills in 2.0 s (debug build). "Before" is the
engine of version 1.16.0:

| Server | Before | After |
|---|---|---|
| Refuses extra connections with 403 | failed | 2.0 s |
| Refuses extra connections with 429 or 503, or closes them | about 33 s | 2.0 s |
| Redirects to mirrors with different validators | failed | 2.0 s |
| One connection is very slow | 48.6 s | 2.0-3.5 s |
| One connection delivers nothing | failed after 75 s | 3.4-4.1 s |

```text
cargo test -p dlman-core --lib adverse_bench -- --ignored --nocapture
```

On a link that one stream already fills, more connections cannot help: a
download then takes about as long as one plain stream, not less.

## Where partial files are kept

With temporary storage set to "auto", partial data goes to a hidden
`.dlman-cache` folder next to the destination when the destination is a local
SSD on another volume than the application's data, so publishing the file is a
hard link instead of a copy across drives. Otherwise the application's folder is
used if it has room, and the hidden folder if not. A saved download keeps the folder it started with. The hidden
folder is removed once no download uses it.

## Source review and follow-up fixes

An independent read-only review identified four issues. The implementation now
uses metadata-only updates for live speed, queue, category, and destination
edits; ordinary progress checkpoints do not advance the response rollback
boundary; observing pause marks the manager handle as stopping; unsuccessful
assembly removes staging files after closing their handles.

Deletion waits for worker drainage under the manager mutation guard, reloads the
latest split map, and removes every partial and any interrupted staging file.
Completion writes only transfer-owned fields, preserving concurrent user edits.
Range-map events reload current user metadata before publication.

Changing an ordinary active download's destination now requires its workers to
stop first, because the task owns its destination and scratch paths for the
duration of the transfer. This prevents metadata from pointing to a different
location than the output being assembled.

## Verification

- `pnpm --filter @dlman/desktop exec tsc --noEmit`: passed.
- `git diff --check`: passed.
- Rust sources parsed with `rustfmt --edition 2021 --config
  skip_children=true,disable_all_formatting=true --emit stdout`; no Rust
  compilation or type checking was performed.
- `node --check apps/desktop/tests/segmentation.test.mjs`: syntax check passed;
  the tests were not executed.

Rust tests, HTTP fixtures, builds, app launches, and native UI validation remain
unrun under the approved source-only verification boundary. The authored tests
have not been compiled or executed; runtime correctness is not claimed.
