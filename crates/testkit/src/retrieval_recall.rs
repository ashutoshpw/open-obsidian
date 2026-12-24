//! Recall of passage search over a fixed vault and query set in `corpus/`.

use openobsidian_engine::{SearchOptions, VaultReader};
use serde_json::Value;
use std::path::Path;

const QUERIES: &str = include_str!("../corpus/retrieval-queries.json");
/// Corpus notes that memory metadata hides from every search.
const HIDDEN: [&str; 4] = [
    "work/release-process-2024.md",
    "work/pricing-old.md",
    "home/passwords.md",
    "projects/dropped-idea.md",
];

#[test]
fn the_fixed_query_set_meets_the_recall_floor() {
    let corpus = Path::new(env!("CARGO_MANIFEST_DIR")).join("corpus/retrieval");
    let reader = VaultReader::open(corpus).expect("corpus opens");
    let queries: Vec<Value> = serde_json::from_str(QUERIES).expect("queries parse");
    assert!(queries.len() >= 30, "{}", queries.len());
    let options = SearchOptions {
        limit: 5,
        ..SearchOptions::default()
    };

    let (mut first, mut top_five) = (0_u32, 0_u32);
    let mut misses = Vec::new();
    for case in &queries {
        let query = case["query"].as_str().expect("query text");
        let expected: Vec<&str> = case["expect"]
            .as_array()
            .expect("expected paths")
            .iter()
            .map(|path| path.as_str().expect("expected path"))
            .collect();
        let search = reader.search(query, &options).expect("search runs");
        assert!(search.skipped.is_empty(), "{:?}", search.skipped);
        let found: Vec<&str> = search.passages.iter().map(|p| p.path.as_str()).collect();
        for path in &found {
            assert!(!HIDDEN.contains(path), "{query}: {path}");
        }
        let rank = found.iter().position(|path| expected.contains(path));
        first += u32::from(rank == Some(0));
        top_five += u32::from(rank.is_some());
        if rank != Some(0) {
            misses.push(format!("{query}: {found:?}"));
        }
    }

    // Queries worded after the hidden notes themselves must not surface them either.
    for query in [
        "archived windows installer certificate file",
        "nine dollars per seat",
        "recovery codes router password",
        "offline map marketplace",
    ] {
        let search = reader.search(query, &options).expect("search runs");
        for passage in &search.passages {
            assert!(!HIDDEN.contains(&passage.path.as_str()), "{query}");
        }
    }

    let total = queries.len() as f64;
    let at_one = f64::from(first) / total;
    let at_five = f64::from(top_five) / total;
    println!(
        "Recall@1 {at_one:.3}, Recall@5 {at_five:.3} over {total} queries; not first: {misses:#?}"
    );
    assert!(at_five >= 0.95, "Recall@5 {at_five:.3}: {misses:#?}");
    assert!(at_one >= 0.75, "Recall@1 {at_one:.3}: {misses:#?}");
}
