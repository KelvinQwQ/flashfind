//! In-process search-latency probe.
//!
//! The CLI benchmark (`scripts/benchmark_search.py`) measures the full
//! start-to-finish path, where process startup dominates. This example isolates
//! the search layer itself so algorithmic changes can be compared directly.
//!
//! ```text
//! cargo run --release --example search_bench -- /path/to/corpus
//! ```

use flashfind::{Index, SortKey};
use std::hint::black_box;
use std::time::Instant;

const CASES: &[(&str, &str, usize, usize)] = &[
    ("hero", "needle", 50, 0),
    ("substring-all", "entry", 50, 0),
    ("one-token", "alpha", 50, 0),
    ("and", "alpha & beta", 50, 0),
    ("or", "alpha | beta", 50, 0),
    ("glob", "entry-000*", 50, 0),
    ("page-0", "alpha", 50, 0),
    ("page-1000", "alpha", 50, 1000),
    ("page-3000", "alpha", 50, 3000),
    ("page-5000", "alpha", 50, 5000),
    ("page-9000", "alpha", 50, 9000),
];

const ITERATIONS: usize = 50;

fn main() -> anyhow::Result<()> {
    let root = std::env::args()
        .nth(1)
        .expect("usage: search_bench <corpus-root>");
    let mut index = Index::open(":memory:")?;
    let stats = index.index_root(&root)?;
    println!("indexed {} entries from {root}", stats.indexed);

    println!("\ncase            query                 cold   warm-median    p95 (ms)");
    println!("{}", "-".repeat(68));
    // A query that matches nothing, used to evict the target query from the
    // one-entry page cache so each cold sample is a real recomputation.
    const FLUSH: &str = "cache-flush-sentinel-zzz";
    const COLD_ITERATIONS: usize = 20;
    for (label, query, limit, offset) in CASES {
        let mut cold = Vec::with_capacity(COLD_ITERATIONS);
        for _ in 0..COLD_ITERATIONS {
            black_box(index.search_expression_page(FLUSH, 0, 1, SortKey::Relevance)?);
            let start = Instant::now();
            let page = index.search_expression_page(query, *offset, *limit, SortKey::Relevance)?;
            black_box(&page);
            cold.push(start.elapsed().as_secs_f64() * 1_000.0);
        }
        cold.sort_by(f64::total_cmp);
        let cold_median = cold[cold.len() / 2];

        // Repeated identical pages reuse the memoized ranking: this is what
        // scrolling and re-typing the same query actually cost.
        black_box(index.search_expression_page(query, *offset, *limit, SortKey::Relevance)?);
        let mut warm = Vec::with_capacity(ITERATIONS);
        for _ in 0..ITERATIONS {
            let start = Instant::now();
            black_box(index.search_expression_page(query, *offset, *limit, SortKey::Relevance)?);
            warm.push(start.elapsed().as_secs_f64() * 1_000.0);
        }
        warm.sort_by(f64::total_cmp);
        let warm_median = warm[warm.len() / 2];
        let p95 = warm[(warm.len() as f64 * 0.95) as usize % warm.len()];
        let described = if *offset > 0 {
            format!("{query} @{offset}")
        } else {
            (*query).to_owned()
        };
        println!("{label:15} {described:20} {cold_median:>6.3}  {warm_median:>10.4}  {p95:>7.4}");
    }

    // Sequential scroll: pages of 200 rows requested in order, which is the
    // access pattern a TUI produces. The first page is cheap; the first page
    // beyond it fills the window once; every later page is a slice.
    println!("\nscroll 'alpha' in 200-row pages (cold start)");
    black_box(index.search_expression_page(FLUSH, 0, 1, SortKey::Relevance)?);
    let mut offset = 0;
    let mut total = 0.0_f64;
    while offset <= 4000 {
        let start = Instant::now();
        let page = index.search_expression_page("alpha", offset, 200, SortKey::Relevance)?;
        let elapsed = start.elapsed().as_secs_f64() * 1_000.0;
        total += elapsed;
        print!("{offset:>5}:{elapsed:>7.3}  ");
        if !page.has_more || page.results.is_empty() {
            break;
        }
        offset += page.results.len();
    }
    println!("\nscroll total: {total:.3} ms");
    Ok(())
}
