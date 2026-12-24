//! Unicode-aware tokenizer shared by queries and passages.

const STOP_WORDS: [&str; 45] = [
    "a", "about", "an", "and", "are", "as", "at", "be", "by", "can", "did", "do", "does", "for",
    "from", "how", "i", "in", "is", "it", "me", "my", "of", "on", "or", "our", "should", "that",
    "the", "their", "there", "this", "to", "was", "we", "were", "what", "when", "where", "which",
    "who", "why", "will", "with", "you",
];

/// Lowercased words without stop words. Runs of Chinese and Japanese characters, which are
/// written without spaces, become overlapping pairs.
pub(super) fn tokenize(text: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut word = String::new();
    let mut unspaced = Vec::new();
    for character in text.chars().flat_map(char::to_lowercase) {
        if is_unspaced(character) {
            push_word(&mut word, &mut tokens);
            unspaced.push(character);
        } else if character.is_alphanumeric() || is_combining_mark(character) {
            push_unspaced(&mut unspaced, &mut tokens);
            word.push(character);
        } else {
            push_word(&mut word, &mut tokens);
            push_unspaced(&mut unspaced, &mut tokens);
        }
    }
    push_word(&mut word, &mut tokens);
    push_unspaced(&mut unspaced, &mut tokens);
    tokens
}

fn is_unspaced(character: char) -> bool {
    matches!(character,
        '\u{3040}'..='\u{30ff}' | '\u{3400}'..='\u{4dbf}' | '\u{4e00}'..='\u{9fff}'
        | '\u{f900}'..='\u{faff}' | '\u{20000}'..='\u{3ffff}')
}

/// Marks that belong to the word around them although they are not alphabetic.
fn is_combining_mark(character: char) -> bool {
    matches!(character,
        '\u{0300}'..='\u{036f}' | '\u{0900}'..='\u{0963}' | '\u{0971}'..='\u{0dff}'
        | '\u{200c}' | '\u{200d}')
}

fn push_word(word: &mut String, tokens: &mut Vec<String>) {
    if !word.is_empty() && !STOP_WORDS.contains(&word.as_str()) {
        tokens.push(singular(word));
    }
    word.clear();
}

fn push_unspaced(run: &mut Vec<char>, tokens: &mut Vec<String>) {
    if run.len() == 1 {
        tokens.push(run.iter().collect());
    }
    tokens.extend(run.windows(2).map(|pair| pair.iter().collect()));
    run.clear();
}

/// Folds common English plurals so "releases" finds "release".
fn singular(word: &str) -> String {
    if word.len() > 4
        && let Some(stem) = word.strip_suffix("ies")
    {
        return format!("{stem}y");
    }
    match word.strip_suffix('s') {
        Some(stem) if word.len() > 3 && !stem.ends_with(['s', 'u', 'i']) => stem.to_owned(),
        _ => word.to_owned(),
    }
}
