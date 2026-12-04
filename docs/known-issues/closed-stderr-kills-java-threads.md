# Writing VM output to a closed stderr kills the Java thread

Seen 2026-12-04, Linux x86_64, `--real-jdk`.

A JVM run as `CRATONVM_DBG=jitc cratonvm ... 2>&1 | head -c 60000000` hung once `head`
exited. Two ForkJoin workers no longer existed as OS threads, while `jcmd Thread.print`
still listed them as `RUNNABLE`. `main` waited on their task forever, and the process
ignored `SIGTERM` (it needed `SIGKILL`).

Likely cause, not traced: `eprintln!` panics when the write fails with `EPIPE`, and
the panic ends the thread without completing its Java-level exit. HotSpot ignores
failed writes to its output. Any VM message printed from a Java thread could trigger
it, not only debug logging.
