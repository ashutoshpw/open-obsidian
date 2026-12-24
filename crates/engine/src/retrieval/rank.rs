//! Okapi BM25 ranking of passages.

use super::Passage;
use super::passages::Document;
use super::tokens::tokenize;
use std::collections::{BTreeSet, HashMap};

const SATURATION: f64 = 1.2;
const LENGTH_WEIGHT: f64 = 0.75;

/// Scores every document against the query and returns the matches, best first.
pub(super) fn rank(documents: Vec<Document>, query: &str) -> Vec<Passage> {
    let query: BTreeSet<String> = tokenize(query).into_iter().collect();
    let counts: Vec<HashMap<&str, usize>> = documents
        .iter()
        .map(|document| {
            let mut counts = HashMap::new();
            for term in document.terms.iter().filter(|term| query.contains(*term)) {
                *counts.entry(term.as_str()).or_insert(0) += 1;
            }
            counts
        })
        .collect();
    let total = documents.len() as f64;
    let average = documents
        .iter()
        .map(|document| document.terms.len())
        .sum::<usize>() as f64
        / total.max(1.0);
    let rarity: HashMap<&str, f64> = query
        .iter()
        .map(|term| {
            let matching = counts
                .iter()
                .filter(|counts| counts.contains_key(term.as_str()))
                .count() as f64;
            let rarity = (1.0 + (total - matching + 0.5) / (matching + 0.5)).ln();
            (term.as_str(), rarity)
        })
        .collect();
    let scores: Vec<f64> = documents
        .iter()
        .zip(&counts)
        .map(|(document, counts)| {
            let length = document.terms.len() as f64 / average.max(1.0);
            let norm = SATURATION * (1.0 - LENGTH_WEIGHT + LENGTH_WEIGHT * length);
            // Summed in query order so that equal inputs give bit-equal scores.
            query
                .iter()
                .filter_map(|term| {
                    let frequency = *counts.get(term.as_str())? as f64;
                    let rarity = rarity.get(term.as_str())?;
                    Some(rarity * frequency * (SATURATION + 1.0) / (frequency + norm))
                })
                .sum()
        })
        .collect();
    let mut passages: Vec<Passage> = documents
        .into_iter()
        .zip(scores)
        .filter(|(_, score)| *score > 0.0)
        .map(|(document, score)| Passage {
            path: document.path,
            revision_sha256: document.revision_sha256,
            heading: document.heading,
            line_start: document.line_start,
            line_end: document.line_end,
            text: document.text,
            score,
            clipped: false,
            trust: document.untrusted.then_some("untrusted"),
        })
        .collect();
    passages.sort_by(|left, right| {
        right
            .score
            .total_cmp(&left.score)
            .then_with(|| left.path.cmp(&right.path))
            .then_with(|| left.line_start.cmp(&right.line_start))
    });
    passages
}
