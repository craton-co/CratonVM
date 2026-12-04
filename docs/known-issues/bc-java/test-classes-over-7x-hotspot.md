# BouncyCastle `oer.test.AllTests` over 7x HotSpot in `--compatible`: OPEN

| | |
|---|---|
| **Opened** | 2026-11-25 for eight classes; narrowed 2026-12-02 to this one (the other seven are under 7x in both modes, write-up in `docs/internal/defects-and-fixes/fixed-suite-bugs/bc-java/test-classes-over-7x-hotspot-FIXED.md`) |
| **Scope** | `--compatible`. `--real-jdk` is under 7x on the median. |
| **Repro** | Run `org.bouncycastle.oer.test.AllTests` alone the way Gradle's `:util:test` does (`forkEvery=1`, `-Xmx1536m`), HotSpot then CratonVM back to back. Times are JUnit's `Time:` line. |

## Measured

Three back-to-back runs on 2026-12-02 (Windows 11, i7-8550U, HotSpot 25.0.3+9, LTO release build):

| run | HotSpot | `--real-jdk` | `--compatible` |
|---|---|---|---|
| 1 | 118.2 s | 621.7 s (5.3x) | 670.4 s (5.7x) |
| 2 | 67.3 s | 558.2 s (8.3x) | 577.2 s (8.6x) |
| 3 | 69.9 s | 447.8 s (6.4x) | 648.5 s (9.3x) |
| median | | 6.4x | 8.6x |

HotSpot's own time swings 65-118 s between runs, so a single run can land
either side of 7x.

## What is known

- Almost all of the time is `testASN1` (`ExpansionTest`): for every OER
  template it expands sample values, calls the type's `getInstance` by
  reflection, encodes with `OEROutputStream`, decodes with `OERInputStream`.
- A phase probe of that loop (steady state, same data in both VMs) splits it
  as: expand ~2.5x, reflective `getInstance` 14x (`--real-jdk`) and **40x
  (`--compatible`)**, write ~6x, parse ~3.5x, equals ~3x.
- The reflective phase is `OEROptional.getObject`, which does
  `Class.getMethod("getInstance", Object.class)` and `Method.invoke` for every
  optional field. Microbenchmarks: `Method.invoke` costs ~1-3 us per call (the
  JDK `DirectMethodHandleAccessor` path reaches the target through
  `reflect_accessor_link_redirect` and a full compiled-to-runtime-to-compiled
  transition), against tens of nanoseconds on HotSpot; `getMethod` ~300 ns
  against ~22 ns.
- `--compatible` spends about 3x longer in that phase than `--real-jdk`
  (32-35 s against 11 s per probe round), so the compatible-mode reflection
  route is the first thing to look at.

## Next steps

1. Compare the `--compatible` and `--real-jdk` routes for `Method.invoke` /
   `Class.getMethod` on the same probe (which natives each mode registers and
   which one wins), and close the gap.
2. Cut the per-call transition cost of the reflective door
   (`enter_jit_dispatch` / `call_compiled_then_route`, the SATB flush and the
   JIT-chain push per call).
