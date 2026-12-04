# A missing class surfaces when a method runs, not when its class is linked

**Status:** open, accepted for now. **Modes:** both. **Platforms:** all.
**Reachable only with an incomplete classpath.**

## Symptom

Spring Boot `GraphQlQuerydslAutoConfigurationTests`,
`GraphQlReactiveQueryByExampleAutoConfigurationTests` and
`GraphQlReactiveQuerydslAutoConfigurationTests` fail in every arm on the Windows
box. Their `spring-graphql 2.0.4-SNAPSHOT` jars are not on Maven Central and are
missing from the Gradle cache. The VMs fail differently:

| VM | where it fails | JUnit report |
|---|---|---|
| HotSpot | `Class.getMethods()` during discovery: `NoClassDefFoundError: org/springframework/graphql/test/tester/GraphQlTester` from `getDeclaredMethods0` | 0 tests, 1 container failed |
| CratonVM | inside the test bodies: `NoClassDefFoundError: org/springframework/graphql/ExecutionGraphQlService` | 2 tests, 2 failed |

## Cause

HotSpot links a class before its first reflective member query. Its verifier
loads the classes it needs for assignability checks (here, passing an
`ExecutionGraphQlServiceTester` where a `GraphQlTester` is expected), so the
missing class fails the link. CratonVM does not load classes for those checks
at link time, so the failure moves to the first execution that needs them.
Plain reflection over a missing *signature* type already matches HotSpot
exactly (`getDeclaredFields`/`getMethods`/`getDeclaredMethods`/
`getDeclaredConstructors`, both modes).

## Why not fixed here

Matching it means loading verifier-referenced classes eagerly at link time. The
change is broad, and it only shows up with a broken classpath. The suite rows
are environment failures either way.
