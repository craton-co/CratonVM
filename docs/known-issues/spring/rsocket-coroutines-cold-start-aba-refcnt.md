# `RSocketClientToServerCoroutinesIntegrationTests` cold first suspend dispatch can hit Spring `MessagingRSocket` ABA `refCnt` race

**Status:** open, cold-start timing divergence exposing an upstream ABA check. **Modes:** both (Real-JDK and `--compatible`). **First seen:** 2026-12-01, Spring Framework interleaved suite.

## Symptom

`org.springframework.messaging.rsocket.RSocketClientToServerCoroutinesIntegrationTests` passes ~9 of 10 standalone runs in Real-JDK mode (~5.8 s) and ~6 of 10 in `--compatible` (~5.6 s). When a run fails, `fireAndForgetAsync()` and subsequent tests on the shared connection time out in `StepVerifier` after the server logs:

```text
io.netty.util.IllegalReferenceCountException: refCnt: 0, decrement: 1
  at io.netty.util.internal.RefCnt.throwIllegalRefCountOnRelease(RefCnt.java:239)
  at io.netty.util.internal.RefCnt$VarHandleRefCnt.release0(RefCnt.java:367)
  ...
  at reactor.netty.channel.FluxReceive.drainReceiver(FluxReceive.java:338)
```

## Cause

Two factors combine:

1. **Upstream ABA check in `MessagingRSocket.handle` (`MessagingRSocket.java:136-146`):**
   `MessagingRSocket.handle` snapshots `int refCount = refCount(dataBuffer)` (`2`: the inbound RSocket frame plus the retained `NettyDataBuffer` slice) and registers `.doFinally(s -> { if (refCount(dataBuffer) == refCount) DataBufferUtils.release(dataBuffer); })`. With `PayloadDecoder.ZERO_COPY` and Netty 4.2's `AdaptivePoolingAllocator`, once `AbstractCharSequenceDecoder` releases `dataBuffer` #1 and `FluxReceive` releases frame #1, the underlying `AdaptiveByteBuf` is returned to the pool and immediately reused for frame #2 (bringing its `RefCnt` back to `2`). If `receiveAsync` #1's `doFinally` executes on `kotlinx.coroutines.DefaultExecutor` while frame #2 is at `refCnt == 2`, `refCount(dataBuffer) == refCount` evaluates true on the recycled parent buffer and double-releases frame #2. Stock HotSpot 25 reproduces the identical `IllegalReferenceCountException` immediately when `receive-async` frames are sent without a 10 ms gap.

2. **Cold first-call reflection/JIT latency vs. 10 ms `delayElements` window:**
   `fireAndForgetAsync` paces its three `receive-async` frames with `delayElements(Duration.ofMillis(10))`, assuming `ServerController#receiveAsync` (`delay(1)`) finishes well under 10 ms. After fixing Windows per-VM 1 ms timer resolution (`win_park::VmTimerPeriod`), warm `CoroutinesUtils.invokeSuspendingFunction(receiveAsync)` takes ~0.9-1.3 ms on CratonVM, but the cold first invocation for `receiveAsync` (`ReflectJvmMapping.getKotlinFunction` + `KCallables.callSuspendBy` + synchronous JIT compilation) takes ~18-19 ms vs. ~2.1 ms on HotSpot, allowing frame #2 to arrive while `receiveAsync` #1's `delay(1)` is still completing.

## Next step

Reduce cold first-call Kotlin `KCallable` reflection and synchronous mutator-thread JIT compile latency so cold `invokeSuspendingFunction` stays well below 10 ms, alongside the cold-pool path tracked in [concurrency-limit-cold-start-misses-10ms-window.md](./concurrency-limit-cold-start-misses-10ms-window.md).
