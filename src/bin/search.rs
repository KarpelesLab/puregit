//! Compile Git's fixed strings and basic or extended regular expressions
//! into reusable byte matchers. Matching never requires UTF-8 input.
use super::*;
use regex::bytes::{Regex, RegexBuilder};

#[derive(Clone, Copy, Default)]
pub(super) enum Syntax {
    #[default]
    Basic,
    Extended,
    Fixed,
}

impl Syntax {
    pub(super) fn compile(self, pattern: &str, insensitive: bool) -> Result<Regex, Fail> {
        self.compile_word(pattern, insensitive, false)
    }
    pub(super) fn compile_word(
        self,
        pattern: &str,
        insensitive: bool,
        word: bool,
    ) -> Result<Regex, Fail> {
        let mut source = match self {
            Self::Fixed => regex::escape(pattern),
            Self::Extended => pattern.to_string(),
            Self::Basic => basic(pattern),
        };
        if word {
            source = format!(r"\b(?:{source})\b");
        }
        RegexBuilder::new(&source)
            .unicode(false)
            .multi_line(true)
            .case_insensitive(insensitive)
            .build()
            .map_err(|e| format!("invalid pattern '{pattern}': {e}").into())
    }
}

// In BRE, escaping these operators makes them special. Leave bracket
// expressions and escapes for other characters alone.
fn basic(pattern: &str) -> String {
    let mut result = String::new();
    let mut class = false;
    let mut chars = pattern.chars();
    let extended = |c| matches!(c, '(' | ')' | '+' | '?' | '|' | '{' | '}');
    while let Some(c) = chars.next() {
        match c {
            '\\' => {
                if let Some(n) = chars.next() {
                    if class || !extended(n) {
                        result.push('\\');
                    }
                    result.push(n);
                } else {
                    result.push(c);
                }
                continue;
            }
            '[' => class = true,
            ']' => class = false,
            _ if !class && extended(c) => result.push('\\'),
            _ => (),
        }
        result.push(c);
    }
    result
}
