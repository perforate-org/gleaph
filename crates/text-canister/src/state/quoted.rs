//! The query syntax of `text_score`: double quotes mark phrases.
//!
//! A query string such as `"quick brown" fox` asks for the documents holding the phrase
//! `quick brown`, every quoted phrase of the query, ranked with the other words adding to
//! the score. Only ASCII double quotes count. A quote left unclosed is punctuation, as every
//! quote was before, so text typed into a search box never fails to parse.

/// A query string split at its double quotes.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Quoted<'q> {
    /// The quoted runs, in order, as written (a run may analyze to nothing).
    phrases: Vec<&'q str>,
    /// Everything outside the quotes, runs joined by spaces.
    free: String,
}

impl<'q> Quoted<'q> {
    /// Splits `query` at its double quotes: runs between a quote and the next are phrases,
    /// and the run after an unclosed quote is free text.
    pub(crate) fn parse(query: &'q str) -> Self {
        let runs: Vec<&str> = query.split('"').collect();
        // `n` runs hold `n - 1` quotes; an odd count leaves the last one unclosed.
        let closed = runs.len() % 2 == 1;
        let mut phrases = Vec::new();
        let mut free: Vec<&str> = Vec::new();
        for (at, run) in runs.iter().enumerate() {
            let inside = at % 2 == 1 && (closed || at + 1 < runs.len());
            if inside {
                phrases.push(*run);
            } else {
                free.push(run);
            }
        }
        Self {
            phrases,
            free: free.join(" "),
        }
    }

    /// The quoted runs.
    pub(crate) fn phrases(&self) -> &[&'q str] {
        &self.phrases
    }

    /// The text outside the quotes.
    pub(crate) fn free(&self) -> &str {
        &self.free
    }
}

#[cfg(test)]
mod tests {
    use super::Quoted;

    fn parse(query: &str) -> (Vec<&str>, String) {
        let quoted = Quoted::parse(query);
        (quoted.phrases().to_vec(), quoted.free().to_owned())
    }

    #[test]
    fn quotes_mark_phrases_and_the_rest_is_free() {
        assert_eq!(parse("fox"), (vec![], "fox".to_owned()));
        assert_eq!(
            parse("\"quick brown\" fox"),
            (vec!["quick brown"], "  fox".to_owned())
        );
        assert_eq!(
            parse("a \"b c\" d \"e\""),
            (vec!["b c", "e"], "a   d  ".to_owned())
        );
        assert_eq!(parse("\"\""), (vec![""], " ".to_owned()));
    }

    #[test]
    fn an_unclosed_quote_is_punctuation() {
        assert_eq!(parse("a \"b c"), (vec![], "a  b c".to_owned()));
        assert_eq!(parse("\"x\" a \"b"), (vec!["x"], "  a  b".to_owned()));
        assert_eq!(parse("\""), (vec![], " ".to_owned()));
    }
}
