//! Syntax highlighting of code blocks, with grammars loaded on first use.

use crate::screen::Span;
use crate::theme::{Hue, Style};
use std::sync::OnceLock;
use syntect::parsing::{ParseState, ScopeStack, SyntaxSet};

const MAX_LINE_BYTES: usize = 4_000;

/// Finds the grammar of a code block's language and loads every grammar the first time one
/// is needed, so a session without code pays nothing.
#[derive(Default)]
pub struct Highlighter {
    syntaxes: OnceLock<SyntaxSet>,
}

/// The parser state of one code block, carried from line to line.
#[derive(Clone)]
pub struct CodeState {
    parse: ParseState,
    stack: ScopeStack,
}

fn hue_of(stack: &ScopeStack) -> Hue {
    for scope in stack.as_slice().iter().rev() {
        let name = scope.build_string();
        let hue = if name.starts_with("comment") {
            Hue::Comment
        } else if name.starts_with("string") {
            Hue::String
        } else if name.starts_with("constant.numeric")
            || name.starts_with("constant.language")
            || name.starts_with("constant.character")
        {
            Hue::Number
        } else if name.starts_with("keyword") || name.starts_with("storage") {
            Hue::Keyword
        } else if name.starts_with("entity.name.function")
            || name.starts_with("support.function")
            || name.starts_with("variable.function")
        {
            Hue::Function
        } else if name.starts_with("entity.name.type")
            || name.starts_with("entity.name.class")
            || name.starts_with("entity.name.struct")
            || name.starts_with("support.type")
            || name.starts_with("support.class")
        {
            Hue::Type
        } else {
            continue;
        };
        return hue;
    }
    Hue::Default
}

impl Highlighter {
    /// A highlighter that has loaded nothing yet.
    pub fn new() -> Self {
        Self::default()
    }

    fn set(&self) -> &SyntaxSet {
        self.syntaxes.get_or_init(SyntaxSet::load_defaults_newlines)
    }

    /// Starts a block in `lang`, such as `rust` or `py`, or `None` when no grammar knows it.
    pub fn start(&self, lang: &str) -> Option<CodeState> {
        if lang.is_empty() {
            return None;
        }
        let set = self.set();
        let syntax = set
            .find_syntax_by_token(lang)
            .or_else(|| set.find_syntax_by_extension(lang))?;
        Some(CodeState {
            parse: ParseState::new(syntax),
            stack: ScopeStack::new(),
        })
    }

    /// Highlights the next line of the block, which must not contain a newline. A line too
    /// long to be written by hand is left as it is, because reading it takes too long.
    pub fn line(&self, state: &mut CodeState, line: &str) -> Vec<Span> {
        if line.len() > MAX_LINE_BYTES {
            return vec![Span::new(line, Style::default())];
        }
        let text = format!("{line}\n");
        let Ok(ops) = state.parse.parse_line(&text, self.set()) else {
            return vec![Span::new(line, Style::default())];
        };
        let mut spans: Vec<Span> = Vec::new();
        let mut at = 0;
        let push = |spans: &mut Vec<Span>, piece: &str, hue: Hue| {
            if piece.is_empty() {
                return;
            }
            match spans.last_mut() {
                Some(last) if last.style.hue == hue => last.text.push_str(piece),
                _ => spans.push(Span::new(piece, Style::hue(hue))),
            }
        };
        for (pos, op) in ops {
            let pos = pos.min(line.len());
            if pos > at {
                push(&mut spans, &line[at..pos], hue_of(&state.stack));
                at = pos;
            }
            if state.stack.apply(&op).is_err() {
                break;
            }
        }
        if at < line.len() {
            push(&mut spans, &line[at..], hue_of(&state.stack));
        }
        spans
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keywords_strings_and_comments_get_their_hues_across_lines() {
        let hl = Highlighter::new();
        assert!(hl.start("no-such-language").is_none());
        let mut state = hl.start("rust").unwrap();
        let spans = hl.line(&mut state, "fn main() { let s = \"hi\"; } // done");
        let hue = |text: &str| {
            spans
                .iter()
                .find(|s| s.text.contains(text))
                .unwrap()
                .style
                .hue
        };
        assert_eq!(hue("fn"), Hue::Keyword);
        assert_eq!(hue("hi"), Hue::String);
        assert_eq!(hue("done"), Hue::Comment);
        let text: String = spans.iter().map(|s| s.text.as_str()).collect();
        assert_eq!(text, "fn main() { let s = \"hi\"; } // done");
        let mut state = hl.start("py").unwrap();
        hl.line(&mut state, "x = \"\"\"start");
        let inside = hl.line(&mut state, "still a string");
        assert_eq!(inside[0].style.hue, Hue::String);
    }
}
