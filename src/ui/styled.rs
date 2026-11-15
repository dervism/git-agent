//! Text to show, in pieces that each have one style. git-agent's styles live in the pieces, not in
//! the text, so a style that text from a model, a repository or a server holds is escaped like
//! any other sequence.

use crate::safe_text;
use std::fmt::{self, Display};

/// A style git-agent shows a piece of text in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Style {
    Plain,
    Bold,
    Dim,
    Red,
    Green,
    Yellow,
}

impl Style {
    /// The escape sequence that starts the style; none for plain text.
    fn start(self) -> &'static str {
        match self {
            Self::Plain => "",
            Self::Bold => "\x1b[1m",
            Self::Dim => "\x1b[2m",
            Self::Red => "\x1b[31m",
            Self::Green => "\x1b[32m",
            Self::Yellow => "\x1b[33m",
        }
    }
}

/// The escape sequence that ends a style.
const RESET: &str = "\x1b[0m";

#[derive(Debug, Clone, PartialEq, Eq)]
struct Piece {
    style: Style,
    text: String,
}

/// Text to show, in pieces that each have one style. [`plain`] or `From` makes plain text, the
/// functions [`bold`], [`dim`], [`red`], [`green`] and [`yellow`] make a styled one, and
/// [`Styled::then`] joins them. It has no `Display`: the only way out is [`Styled::for_terminal`],
/// which escapes every piece's text.
#[must_use]
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Styled(Vec<Piece>);

impl Styled {
    fn piece(style: Style, text: impl Into<String>) -> Self {
        Self(::std::vec![Piece {
            style,
            text: text.into(),
        }])
    }

    /// This text followed by `more`.
    pub fn then(mut self, more: impl Into<Self>) -> Self {
        self.0.extend(more.into().0);
        self
    }

    /// `parts` in order, with `separator` between each two.
    pub fn joined(parts: impl IntoIterator<Item = Self>, separator: &str) -> Self {
        parts
            .into_iter()
            .reduce(|joined, part| joined.then(separator).then(part))
            .unwrap_or_default()
    }

    /// The pieces' text, joined, without styles and as it is: what tests check a message by.
    #[cfg(test)]
    pub fn text(&self) -> String {
        self.0.iter().map(|piece| piece.text.as_str()).collect()
    }

    /// The text as the terminal gets it: every piece's text escaped, so that nothing in it can
    /// change the terminal, and with `color` each styled piece between its style and a reset.
    pub(super) fn for_terminal(&self, color: bool) -> Shown {
        let shown = self.0.iter().map(|piece| {
            let text = safe_text::escaped(&piece.text);
            match piece.style {
                Style::Plain => text,
                _ if !color => text,
                style => ::std::format!("{}{text}{RESET}", style.start()),
            }
        });
        Shown(shown.collect())
    }
}

impl From<&str> for Styled {
    fn from(text: &str) -> Self {
        plain(text)
    }
}

impl From<String> for Styled {
    fn from(text: String) -> Self {
        plain(text)
    }
}

impl From<&String> for Styled {
    fn from(text: &String) -> Self {
        plain(text.as_str())
    }
}

pub fn plain(text: impl Into<String>) -> Styled {
    Styled::piece(Style::Plain, text)
}

/// `text`, which asks something, followed by the `keys` that answer it, dimmed.
pub fn question(text: impl Into<String>, keys: &str) -> Styled {
    plain(text).then(" ").then(dim(keys))
}

pub fn bold(text: impl Into<String>) -> Styled {
    Styled::piece(Style::Bold, text)
}

pub fn dim(text: impl Into<String>) -> Styled {
    Styled::piece(Style::Dim, text)
}

pub fn red(text: impl Into<String>) -> Styled {
    Styled::piece(Style::Red, text)
}

pub fn green(text: impl Into<String>) -> Styled {
    Styled::piece(Style::Green, text)
}

pub fn yellow(text: impl Into<String>) -> Styled {
    Styled::piece(Style::Yellow, text)
}

/// Text that [`Styled::for_terminal`] made safe, ready to be written. It isn't a `&str`, so it
/// can't be passed on as text by mistake and made safe a second time, which would show its styles
/// as text.
pub(super) struct Shown(String);

impl Shown {
    /// `self` from the start of the line the cursor is on, over what was there.
    pub(super) fn over_the_line(self) -> Self {
        Self(::std::format!("\r{}", self.0))
    }

    /// What clears the line the cursor is on.
    pub(super) fn clearing_the_line() -> Self {
        Self("\r\x1b[2K".to_owned())
    }
}

impl Display for Shown {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What the terminal gets for `styled`.
    fn shown(styled: impl Into<Styled>, color: bool) -> String {
        styled.into().for_terminal(color).to_string()
    }

    /// Each style comes out around its piece with color, and not at all without it.
    #[test]
    fn shows_each_piece_in_its_style_with_color_and_plainly_without() {
        let styles = [
            (bold("x"), "\x1b[1m"),
            (dim("x"), "\x1b[2m"),
            (red("x"), "\x1b[31m"),
            (green("x"), "\x1b[32m"),
            (yellow("x"), "\x1b[33m"),
        ];
        for (styled, start) in styles {
            assert_eq!(shown(styled.clone(), true), format!("{start}x{RESET}"));
            assert_eq!(shown(styled, false), "x");
        }
        assert_eq!(shown("x", true), "x");
    }

    /// Pieces join in order, each in its own style.
    #[test]
    fn joins_pieces_in_order() {
        let joined = yellow("warning:")
            .then(" ")
            .then("text")
            .then(dim(" (hint)"));
        assert_eq!(
            shown(joined.clone(), true),
            "\x1b[33mwarning:\x1b[0m text\x1b[2m (hint)\x1b[0m"
        );
        assert_eq!(shown(joined, false), "warning: text (hint)");
        assert_eq!(shown(Styled::default(), true), "");
    }

    /// Parts join with the separator between each two, and not before the first or after the last.
    #[test]
    fn joins_parts_with_a_separator_between_each_two() {
        let joined = |parts: Vec<Styled>| shown(Styled::joined(parts, ", "), true);
        assert_eq!(joined(vec![]), "");
        assert_eq!(joined(vec![bold("a")]), "\x1b[1ma\x1b[0m");
        assert_eq!(
            joined(vec![bold("a"), plain("b"), dim("c")]),
            "\x1b[1ma\x1b[0m, b, \x1b[2mc\x1b[0m"
        );
        assert_eq!(
            shown(Styled::joined([plain("a\x1b[2J")], "\x1b"), true),
            "a\\033[2J"
        );
        assert_eq!(
            shown(Styled::joined([plain("a"), plain("b")], "\x1b"), true),
            "a\\033b"
        );
    }

    /// A question is plain, and its keys follow after a space, dimmed.
    #[test]
    fn shows_a_question_plainly_and_its_keys_dimmed() {
        let asked = question("Go on?", "[Y/n] ›");
        assert_eq!(shown(asked.clone(), true), "Go on? \x1b[2m[Y/n] ›\x1b[0m");
        assert_eq!(shown(asked, false), "Go on? [Y/n] ›");
        assert_eq!(plain("x"), Styled::from("x"));
        assert_eq!(shown(plain("\x1b[31mx"), true), "\\033[31mx");
    }

    /// A style inside a piece's text is escaped even with color on, whatever piece holds it: only
    /// the pieces' own styles reach the terminal.
    #[test]
    fn escapes_a_style_inside_a_piece_s_text_even_with_color() {
        let styles = [
            "\x1b[1m", "\x1b[2m", "\x1b[31m", "\x1b[32m", "\x1b[33m", RESET,
        ];
        for style in styles {
            let text = format!("{style}x");
            let wanted = safe_text::escaped(&text);
            assert!(wanted.starts_with("\\033"), "{wanted}");
            for color in [true, false] {
                assert_eq!(shown(text.as_str(), color), wanted);
                let in_dim = shown(dim(text.as_str()), color);
                let raw = in_dim.matches('\x1b').count();
                assert_eq!(raw, if color { 2 } else { 0 }, "{in_dim:?}");
            }
        }
    }

    /// The spinner's line starts at the start of the line the cursor is on, and its clearing
    /// clears that line: the only control characters git-agent writes besides its styles.
    #[test]
    fn rewrites_and_clears_the_line_the_cursor_is_on() {
        let line = Styled::from("⠋ ").then(dim("1s")).for_terminal(true);
        assert_eq!(line.over_the_line().to_string(), "\r⠋ \x1b[2m1s\x1b[0m");
        assert_eq!(Shown::clearing_the_line().to_string(), "\r\x1b[2K");
    }

    /// Every other sequence is escaped as before, with or without color.
    #[test]
    fn escapes_every_other_sequence_with_or_without_color() {
        for color in [true, false] {
            for (text, wanted) in [
                ("\x1b[2Jx", "\\033[2Jx"),
                ("\x1b[8mhidden", "\\033[8mhidden"),
                ("\x1b[1;31mx", "\\033[1;31mx"),
                ("\x1b]0;title\x07", "\\033]0;title\\a"),
                ("\u{9b}2J", "\\302\\2332J"),
                ("end\x1b", "end\\033"),
                ("over\rwrite", "over\\rwrite"),
                ("rev\u{202e}x", "rev\\342\\200\\256x"),
            ] {
                assert_eq!(shown(text, color), wanted, "{text:?}");
            }
        }
    }

    #[test]
    fn keeps_text_that_is_safe_already_with_or_without_color() {
        for color in [true, false] {
            for text in [
                "æøå\nline\tfour",
                "feat: add a greeting\n\nSays hei 👋🏽, and \\033 as text.",
                "",
            ] {
                assert_eq!(shown(text, color), text, "{text:?}");
            }
        }
    }
}
