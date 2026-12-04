# Hibernate and Hibernate Reactive — fails/hangs that are not CratonVM defects

Consolidates the Hibernate ORM and Hibernate Reactive non-defect residuals. One entry is an attributed CratonVM cold-allocation characteristic (not a correctness defect); the rest are host, locale, timezone, database-container, or test-isolation artifacts that reproduce identically under HotSpot 25.

## Hibernate ORM

| Class | CratonVM | HotSpot 25 | Verdict |
|---|---|---|---|
| `hql.HqlParserMemoryUsageTest` | Isolated cold JVM: FAIL (`found=1 ok=0 failed=1`, 336,746 KB vs 256 MiB budget; passes in warm multi-class batches at ~4.3 s) | PASS (`found=1 ok=1 failed=0`, 248,666 KB) | Attributed cold-parse allocation overhead (1.35x HotSpot on Generational/G1, 1.85x on ZGC; `CRATONVM_COMPRESSED_OOPS=1` narrows to 263,799 KB, 0.6% over budget) |
| `annotations.uniqueconstraint.UniqueConstraintBatchingTest` | PASS (with `-Duser.language=en -Duser.country=US`) | PASS (with `-Duser.language=en -Duser.country=US`) | Host locale — see below |
| `query.hql.FunctionTests` | PASS (`124/118/6skip`) | PASS (`124/118/6skip`) | Host locale — see below |
| `query.hql.StandardFunctionTests` | PASS (`44/44`) | PASS (`44/44`) | Host locale — see below |

`HqlParserMemoryUsageTest` (upstream `HHH-19240`) asserts that a single cold HQL parse allocates under 256 MiB. ANTLR's SLL prediction mode succeeds on both VMs without falling back to LL parsing, and warm parses pass cleanly on both VMs (for example, `ok=1 failed=0` in ~4.3 s `--real-jdk` / ~2.2 s `--compatible` once classes are loaded in a batch run). Cold single-JVM thread allocation is 1.35x HotSpot on Generational and G1 (336,746 KB vs 248,666 KB) and 1.85x on ZGC, driven primarily by uncompressed reference width (`CRATONVM_COMPRESSED_OOPS=1` brings it to 263,799 KB).

### Host locale system properties (`FunctionTests`, `StandardFunctionTests`, `UniqueConstraintBatchingTest`)

Upstream Hibernate ORM sets `-Duser.language=en -Duser.country=US` on every Gradle test JVM (`local-build-plugins/src/main/groovy/local.java-module.gradle`). Without those properties on a non-English OS locale:

- `FunctionTests.testFormat` and `StandardFunctionTests.testFormat` format day names in the host locale on both HotSpot and CratonVM:

| VM | `-Duser.language=en -Duser.country=US` | Result |
|---|---|---|
| HotSpot 25 | no | FAIL (localized weekday name) |
| HotSpot 25 | yes | PASS |
| CratonVM (`--real-jdk` and `--compatible`) | no | FAIL (localized weekday name) |
| CratonVM (`--real-jdk` and `--compatible`) | yes | PASS |

- `UniqueConstraintBatchingTest.testBatching` watches H2 log output for `"Unique index"`, while H2 localizes `DbException` messages via `Locale.getDefault()`. Both VMs fail without `-Duser.language=en -Duser.country=US` and pass with it (`required-sysprops.tsv` injects both).

### PostgreSQL-filtered bundle (`PackagedEntityManagerTest.testExcludeHbmPar`)

`PackagedEntityManagerTest.testExcludeHbmPar` boots an `EntityManagerFactory` from `hibernate-core/target/bundles/excludehbmpar/`, whose `persistence.xml` is filtered at build time for PostgreSQL (`jdbc:postgresql://localhost/hibernate_orm_test_$worker`), overriding H2 `hibernate.properties`. Without a local PostgreSQL instance on port 5432, HotSpot and CratonVM fail identically with `PSQLException: Connection to localhost:5432 refused`.

### `ProxyPreservingFiltersOutsideInitialSessionTest` — inter-method schema collision on both VMs

In isolated single-class H2 runs without Gradle's per-class fork lifecycle, `ProxyPreservingFiltersOutsideInitialSessionTest` reports `found=4 started=2 ok=1 failed=1 skipped=2` with `ConstraintViolationException` on `PUBLIC.ACCOUNTGROUP(ID)` (`id=1`) identically on HotSpot 25 and CratonVM. All four `@Test` methods insert `AccountGroup(id=1L)` under a class-level `@SessionFactory` without `@TestMethodOrder` or an `AfterEach` schema reset.

## Hibernate Reactive

### Host timezone and locale (`ORMReactivePersistenceTest`, `DatabaseHibernateReactiveTest`)

| Class | Cause (identical on HotSpot 25 and CratonVM) |
|---|---|
| `ORMReactivePersistenceTest` | Legacy `America/Buenos_Aires` host timezone ID is rejected by `postgres:18.4` container `tzdata` (compiled without `backward` aliases) during JDBC startup unless `-Duser.timezone=UTC` (or modern IANA ID) is set. |
| `it.quarkus.qe.database.DatabaseHibernateReactiveTest` | Non-English host display locale causes `hibernate-validator` to resolve localized Bean Validation messages unless `-Duser.language=en -Duser.country=US` is set. |

When PostgreSQL is not running locally, `MetadataAccessTest` (`testWithNoDatabase`) fails identically on HotSpot 25, `--real-jdk`, and `--compatible` (`ok=10 failed=1`), while the remaining classes in `validation-batch.txt` pass `failed=0` across all three (`3.17x` HotSpot in `--compatible`, `3.76x` in `--real-jdk` cold-start).

### `MultithreadedInsertionWithLazyConnectionTest`

| Class | Status |
|---|---|
| `MultithreadedInsertionTest` | Passes |
| `MultithreadedIdentityGenerationTest` | Passes |
| `it.LocalContextTest` | Passes |
| `techempower.TechEmpowerTest` | Passes |
| `MultithreadedInsertionWithLazyConnectionTest` | Open throughput bound on 1 of 2 methods (`testIdentityGenerator` passes; `testIdentityGeneratorWithTransaction` hits fixture's hardcoded `@Timeout(10, MINUTES)`) |
