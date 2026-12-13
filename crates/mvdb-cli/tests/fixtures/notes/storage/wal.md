---
tags: [storage, recovery]
---
# Write-ahead log

The write-ahead log (WAL) makes commits durable without rewriting the
database file on every transaction.

## Frames

Each commit appends full 4 KiB page images to the log, followed by a
commit frame. Every frame carries a checksum that chains to the previous
frame and starts from a random salt stored in the WAL header. A torn
write at the end of the log breaks the chain, so recovery knows exactly
where valid data stops.

## Recovery

Recovery is redo-only: on open we scan the log from the start, keep the
page images of every transaction whose commit frame is valid, and ignore
the rest. The database file is never touched by uncommitted data, so
there is nothing to undo.

## Checkpoints

A checkpoint copies the newest version of each page from the log into the
database file, calls fsync, then starts a new log with a fresh salt. Old
frames from the previous log can never be mistaken for new ones because
their checksums were computed with the old salt.
