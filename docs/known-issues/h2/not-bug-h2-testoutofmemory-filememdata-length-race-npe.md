# H2 `TestOutOfMemory` fails with an NPE in `FileMemData.expand` — an H2 publication race, not a CratonVM defect

## Status

Non-bug divergence. The test fails on HotSpot too; CratonVM reaches a
different failure inside H2's in-memory file system.

## Symptom

`org.h2.test.db.TestOutOfMemory.testMVStoreUsingInMemoryFileSystem` fails with

```
java.lang.NullPointerException: Cannot read the array length because "d" is null
  at org.h2.store.fs.mem.FileMemData.expand(FileMemData.java:208)
  at org.h2.store.fs.mem.FileMemData.readWrite(FileMemData.java:320)
  at org.h2.store.fs.mem.FileMem.read
  ...
  at org.h2.mvstore.MVMap.put
```

It appears in one-process runs of the whole suite at `-Xmx2g` in both modes,
and in a run of the class alone at `-Xmx900m` in `--real-jdk`. HotSpot fails
the same test with `AssertionError: Failure` (the expected
`OutOfMemoryError` never reaches the main thread).

## Why it is not a VM defect

The test fills an `memFS:` store with 1 GB of random data to provoke an
`OutOfMemoryError`, and H2's background writer runs concurrently.

`FileMemData.changeLength` publishes the new size before the storage that
backs it:

```java
length = len;                       // volatile
...
data = Arrays.copyOf(data, blocks); // plain field, assigned afterwards
```

`readWrite` bounds a read by `length` and then indexes `data`. Two legal
outcomes leave `getPage` returning `null` for a page below `length`:

1. A reader on another thread sees the new `length` and the old, shorter
   `data` array. `data` is not volatile and is written after `length`, so the
   memory model allows it.
2. The `OutOfMemoryError` the test provokes is thrown by `Arrays.copyOf` or
   `new AtomicReference` inside `changeLength`, after `length` was updated.
   The file then stays longer than its page array.

Which allocation runs out of memory first depends on heap layout and
collection timing, so HotSpot typically fails in the writer's
`WriteBuffer` instead (`OutOfMemoryError: Capacity: ...`).

## Reproducing

Run the class alone with `-Xmx900m` on `--real-jdk` and on HotSpot. Both
fail; `--real-jdk` reports the NPE above and HotSpot `AssertionError:
Failure`.
