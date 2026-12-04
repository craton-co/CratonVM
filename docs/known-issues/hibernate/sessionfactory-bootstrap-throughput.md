# Repeated SessionFactory bootstraps run 1.5-7x slower than HotSpot

| | |
|---|---|
| **Status** | **OPEN**, measured 2026-12-01 (Windows 11, H2, the Hibernate ORM suite runner's `common.args`), after the template tier-up fix (`method_wide_sync`). |
| **Affected** | Classes that bootstrap many SessionFactories or parse much HQL. All pass; under a 300 s per-class cap on a loaded host the first two time out. |

| class | HotSpot 25 | CratonVM default | CratonVM `--compatible` |
|---|---|---|---|
| `boot.database.qualfiedTableNaming.DefaultCatalogAndSchemaTest` (198 bootstraps) | 204-225 s | 356 s | 222 s |
| `type.temporal.ZonedDateTimeTest` | 33 s | 214 s | 168 s |
| `type.temporal.OffsetDateTimeTest` | 30 s | 182 s | 145 s |
| `hql.ASTParserLoadingTest` | 28 s | 117 s | 96 s |
| `batch.BatchTest` | 17 s | 65 s | 66 s |

Before the tier-up fix the first three exceeded 1200 s / 300 s: a static callee first
reached from compiled code was never offered for compilation.

## Where the time goes

RIP samples of the busiest thread of `DefaultCatalogAndSchemaTest` (`--real-jdk`), 15 s
after 90 s of warm-up:

| frame | share |
|---|---|
| JIT code | 19.2% |
| `NtCreateFile` | 11.5% |
| `memrchr` / `memchr` | 6.8% |
| `JitPICSlot::invalidate_targets` + `CompiledMethod::invalidate_cached_targets` | 3.6% |
| `drain_deferred_jit_owners` + `enqueue_retired_batch` | 3.3% |

* File opens and reverse string scans per bootstrap are the largest non-JIT share; their
  callers were not traced (resource lookups are the likely source).
* Every code withdrawal (`verdict_stamp.rs`) walks the inline caches of **all** IC-bearing
  compiled bodies (`reverse_callers.ic_bearing`) and every superseded body. Bootstraps keep
  withdrawing code (cache generations reach several thousand per process), so this grows with
  live bodies times withdrawals. A reverse index from a published entry to the IC slots that
  hold it would make a withdrawal proportional to its callers; it has to cover every IC
  publication path, or a slot keeps a stale target.
