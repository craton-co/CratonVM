# `ConcurrencyLimitTests` rejection tests miss a 10 ms start window (both modes)

**Status:** open, timing divergence (not wrong results). **Modes:** both.
**Platform seen:** Linux x86_64. **First seen:** 2026-11-30, Spring Framework interleaved suite.

## Symptom

`org.springframework.resilience.ConcurrencyLimitTests` fails 1-2 of 12 tests
in 5 of 12 CratonVM runs (both modes), and in 0 of 3 HotSpot runs:

```
withPostProcessorForMethodWithRejection() :: CompletionException:
  InvocationRejectedException: Concurrency limit reached: 2 - not allowed to enter
  ...ConcurrencyLimitTests$AnnotatedMethodBean.rejectingOperation
```

The class-level variant, `withPostProcessorForClassWithRejection`, fails the
same way.

## Cause

The test submits two `CompletableFuture.runAsync(proxy::rejectingOperation)`
tasks, sleeps 10 ms, then submits two more tasks that it expects to be
rejected. It assumes the first two have entered the throttle within 10 ms.
On CratonVM the first call through the fresh CGLIB proxy, on a common-pool
worker, sometimes takes longer than that. A later task then enters first, and
one of the first two is the call that gets rejected.

The VM's sleep is accurate. Only the cold start is slower:

| (Linux host, `SleepProbe`) | CratonVM `--real-jdk` | `--compatible` | HotSpot |
|---|---|---|---|
| `Thread.sleep(10)` | 10.1-11.0 ms | 10.2-10.9 ms | 10.1-10.4 ms |
| first `supplyAsync` task start (cold pool) | 11.1 ms | 11.7 ms | 5.7 ms |
| warm `supplyAsync` task start | 0.6-1.5 ms | 0.6-1.6 ms | 0.25-0.75 ms |

## Next step

Profile the cold path (pool worker start plus the first proxy call) to find
where the time goes compared with HotSpot. Probe: `runs/probe/sleep` in the
interleaved run directory.
