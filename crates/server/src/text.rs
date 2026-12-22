//! Preparing text for Piper and splitting long texts across peers.
//!
//! Piper speaks sentence by sentence. A blank line always starts a new utterance;
//! the peers rely on that too.

/// Longest sentence handed to Piper. Memory and time grow with the sentence, and
/// text without punctuation would otherwise become a single endless one.
const MAX_SENTENCE_CHARS: usize = 600;

const UTTERANCE_BREAK: &str = "\n\n";

fn ends_sentence(c: char) -> bool {
    matches!(c, '.' | '!' | '?' | '…' | '。' | '！' | '？' | '؟' | '।')
}

fn is_closing(c: char) -> bool {
    matches!(c, '"' | '\'' | ')' | ']' | '”' | '’' | '»' | '«' | '」')
}

/// Cleans up a text: no control characters, blank lines only between utterances,
/// and no endless sentences. Returns an empty string if there is nothing to say.
pub fn prepare(text: &str) -> String {
    if !text.chars().any(char::is_alphanumeric) {
        return String::new();
    }
    let text = text.replace("\r\n", "\n").replace('\r', "\n");
    let mut utterances = Vec::new();
    let mut current = String::new();
    for line in text.lines() {
        let line: String = line
            .chars()
            .map(|c| if c.is_control() { ' ' } else { c })
            .collect::<String>();
        let line = line.trim();
        if line.is_empty() {
            utterances.push(std::mem::take(&mut current));
        } else {
            if !current.is_empty() {
                current.push('\n');
            }
            current.push_str(line);
        }
    }
    utterances.push(current);
    utterances
        .iter()
        .filter(|u| u.chars().any(char::is_alphanumeric))
        .flat_map(|u| break_long_sentences(u))
        .collect::<Vec<_>>()
        .join(UTTERANCE_BREAK)
}

/// Cuts an utterance wherever a sentence gets too long, at the last comma or space.
fn break_long_sentences(utterance: &str) -> Vec<String> {
    let mut pieces = Vec::new();
    let mut piece_start = 0;
    let mut sentence_chars = 0;
    let mut last_comma = None;
    let mut last_space = None;
    for (i, c) in utterance.char_indices() {
        let end = i + c.len_utf8();
        sentence_chars += 1;
        if ends_sentence(c) {
            (sentence_chars, last_comma, last_space) = (0, None, None);
        } else if matches!(c, ',' | ';' | ':' | '，' | '、' | '；') {
            last_comma = Some(end);
        } else if c.is_whitespace() {
            last_space = Some(end);
        }
        if sentence_chars >= MAX_SENTENCE_CHARS {
            let cut = last_comma.or(last_space).unwrap_or(end);
            pieces.push(utterance[piece_start..cut].trim().to_string());
            piece_start = cut;
            sentence_chars = utterance[cut..end].chars().count();
            (last_comma, last_space) = (None, None);
        }
    }
    pieces.push(utterance[piece_start..].trim().to_string());
    pieces.retain(|p| !p.is_empty());
    pieces
}

/// Whether a full stop after this word rather belongs to an abbreviation: "Dr.", "e.g.", "bzw.".
fn is_abbreviation(word: &str) -> bool {
    const KNOWN: [&str; 12] = [
        "bzw", "ca", "cf", "eg", "etc", "ie", "inc", "nr", "prof", "sr", "usw", "vs",
    ];
    let chars = word.chars().count();
    chars == 1 || (chars <= 3 && word.starts_with(char::is_uppercase)) || KNOWN.contains(&word.to_lowercase().as_str())
}

/// Byte positions where a prepared text can be cut without changing how it sounds.
fn boundaries(text: &str) -> Vec<usize> {
    let mut result = Vec::new();
    let chars: Vec<(usize, char)> = text.char_indices().collect();
    let mut word_start = 0;
    for (n, &(i, c)) in chars.iter().enumerate() {
        if c == '\n' && text[i..].starts_with(UTTERANCE_BREAK) {
            result.push(i + UTTERANCE_BREAK.len());
        }
        if !ends_sentence(c) {
            if !c.is_alphabetic() {
                word_start = i + c.len_utf8();
            }
            continue;
        }
        // "Dr. Who" and "e.g. this" do not end a sentence.
        let abbreviation = c == '.' && is_abbreviation(&text[word_start..i]);
        word_start = i + c.len_utf8();
        let mut rest = chars[n + 1..].iter().skip_while(|(_, c)| is_closing(*c)).peekable();
        let spaced = rest.peek().is_some_and(|(_, c)| c.is_whitespace());
        let next = rest.find(|(_, c)| !c.is_whitespace());
        if let Some(&(at, next)) = next
            && !abbreviation
            && !next.is_lowercase()
            && !ends_sentence(next)
            && (spaced || matches!(c, '。' | '！' | '？'))
        {
            result.push(at);
        }
    }
    result.sort_unstable();
    result.dedup();
    result.retain(|b| *b < text.len());
    result
}

/// Splits a prepared text into at most `parts` pieces of similar length, only
/// between sentences and none shorter than `min_chars`.
pub fn split(text: &str, parts: usize, min_chars: usize) -> Vec<String> {
    let total = text.len();
    let boundaries = boundaries(text);
    let mut cuts = vec![0];
    for i in 1..parts {
        let target = total * i / parts;
        let previous = *cuts.last().expect("starts with 0");
        let best = boundaries
            .iter()
            .copied()
            .filter(|b| *b > previous)
            .min_by_key(|b| b.abs_diff(target));
        if let Some(best) = best
            && text[previous..best].chars().count() >= min_chars
            && text[best..].chars().count() >= min_chars
        {
            cuts.push(best);
        }
    }
    cuts.push(total);
    cuts.windows(2)
        .map(|w| text[w[0]..w[1]].trim().to_string())
        .filter(|p| !p.is_empty())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prepares_text() {
        assert_eq!(
            prepare("  Hello\tthere.\r\nHow are you? \r\n\r\n\n Fine.\u{0}"),
            "Hello there.\nHow are you?\n\nFine."
        );
        assert_eq!(prepare("... !!"), "");
        assert_eq!(prepare("One.\n\n---\n\nTwo."), "One.\n\nTwo.");
    }

    #[test]
    fn endless_sentences_are_broken() {
        let text = "word ".repeat(1000);
        let prepared = prepare(&text);
        for piece in prepared.split(UTTERANCE_BREAK) {
            assert!(piece.chars().count() <= MAX_SENTENCE_CHARS, "{}", piece.len());
            assert!(piece.starts_with("word") && piece.ends_with("word"));
        }
        assert_eq!(prepared.split_whitespace().count(), 1000);
        // Without any space, at a fixed length and never inside a character.
        let prepared = prepare(&"ü".repeat(1500));
        assert_eq!(prepared.split(UTTERANCE_BREAK).count(), 3);
        // Sentences of normal length stay together.
        let normal = "This is a sentence. ".repeat(200);
        assert!(!prepare(&normal).contains(UTTERANCE_BREAK));
    }

    #[test]
    fn splits_between_sentences_only() {
        let text = "Dr. Who met Mr. Smith at 3.5 degrees. They talked, e.g. about time! \"Really?\" asked Smith. The end came quickly.";
        let parts = split(text, 10, 1);
        assert_eq!(
            parts,
            [
                "Dr. Who met Mr. Smith at 3.5 degrees.",
                "They talked, e.g. about time!",
                "\"Really?\" asked Smith.",
                "The end came quickly."
            ]
        );
    }

    #[test]
    fn parts_are_balanced_and_nothing_is_lost() {
        let text = prepare(&"The quick brown fox jumps over the lazy dog. ".repeat(100));
        let parts = split(&text, 4, 100);
        assert_eq!(parts.len(), 4);
        assert_eq!(parts.join(" "), text);
        for p in &parts {
            assert!(p.len() > text.len() / 5, "{}", p.len());
        }
        // Too short to split.
        assert_eq!(split("One. Two.", 2, 100), ["One. Two."]);
        // Nowhere to split.
        assert_eq!(split("one two three", 3, 1), ["one two three"]);
    }
}
