# H2 `TestDiskFull` fails with `Chunk N not found` — an H2 recovery race, not a CratonVM defect

## Status

Non-bug divergence. HotSpot fails the same way; CratonVM only reaches it more
often.

## Symptom

`org.h2.test.synth.TestDiskFull` fails in both `--real-jdk` and `--compatible`:

```
MVStoreException: Chunk 3 not found [2.4.249/9]
  at org.h2.mvstore.FileStore.getChunk
  at org.h2.mvstore.MVStore.openMetaMap
```

raised when the database is reopened after a simulated disk-full error. A
single HotSpot run of the class usually passes.

## Why it is not a VM defect

The test first counts every write the scenario performs, then repeats the
scenario once per write position, injecting a disk-full `IOException` there,
and reopens the database each time.

1. **The write count depends on elapsed time, not on the VM.** MVStore chunk
   metadata carries the milliseconds since store creation in hex, so a slower
   run writes slightly longer metadata and some chunks spill into an extra
   4 KiB block. With the background writer off, a HotSpot run that sleeps
   50 ms before each statement reproduces CratonVM's file sizes and write
   counts exactly (229 writes versus 218 unslowed). With partial writes and
   the test's `WRITE_DELAY=10`, CratonVM counts 450–745 positions per run and
   HotSpot 155–236.
2. **The failure needs H2's background writer.** With `WRITE_DELAY=0` neither
   VM produces `Chunk N not found`, and both produce the identical 471
   expected recovery errors.
3. **HotSpot hits the same race.** A sweep variant of the test that records
   every failing position instead of stopping at the first produced
   `Chunk N not found` in 3 of 15 HotSpot runs (`-Xint` included). CratonVM
   produces one or two per run because it sweeps two to four times as many
   positions.

H2's own test says the scenario is non-repeatable because of thread
scheduling, and caps the sweep for that reason.

## Reproducing

Copy `TestDiskFull` with its sweep loop wrapped in a per-position
`try`/`catch` that prints the position and exception, then run the copy
repeatedly on HotSpot and on CratonVM and count the `Chunk N not found` lines.
