---
api: 1
name: performance-review
description: Review a performance PR for real bottleneck fixes, algorithmic and I/O regressions, cache/concurrency correctness, and measured proof.
---

# Performance pull request review

Verify that performance changes fix the real bottleneck, introduce no correctness or memory regressions, and rest on evidence rather than guesswork.

## Steps

1. **Verify the bottleneck and complexity.**
   - Check algorithmic complexity on realistic input sizes (quadratic loops, repeated linear scans, regex backtracking, redundant parsing/serialization).
   - Check I/O, database, and network patterns (N+1 queries, unbatched calls, missing pagination/limits, blocking operations on hot paths).
2. **Memory, concurrency, and caching hazards.**
   - Flag unbounded caches, retained closures/listeners, large buffer copies, or missing eviction/TTL bounds.
   - Audit cache keys and invalidation paths: can stale or cross-tenant data be served after a write?
   - Check parallelization or batching for race conditions, partial failure handling, and backpressure.
3. **Evidence over claims.**
   - Look for benchmarks, timing measurements, or query-plan proof in the PR or runnable tests.
   - If a performance optimization adds complexity without measurable gain or introduces a correctness risk, flag it explicitly.
4. **Blast Radius.**
   - Follow `blast-radius` to confirm the optimization preserves output equivalence, ordering, and error semantics for downstream callers.
