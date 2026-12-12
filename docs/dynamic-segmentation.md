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
