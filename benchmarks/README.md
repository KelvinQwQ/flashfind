# Benchmark baselines

JSON files record reproducible local performance baselines. They are not universal SLA values: filesystem, CPU cache, kernel, and root shape affect results.

Regenerate event measurements with:

```bash
./scripts/benchmark_event_updates.py --iterations 5
./scripts/integration_test.py
```

Search latency has two probes:

```bash
# End-to-end CLI path; process startup dominates, useful for regressions.
./scripts/benchmark_search.py --iterations 7

# In-process search layer only; use this to compare algorithmic changes.
cargo run --release --example search_bench -- <corpus-root>
```

For a performance change, record the command, root shape, sample count, and before/after median, p95, and maximum before updating a baseline.
