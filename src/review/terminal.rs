//! The person at the terminal, behind the ports that reviews and discussions ask through.

use super::{Person, Told};
use crate::conversation::Discussant;
use crate::ui;
use anyhow::Result;
use std::io::{self, IsTerminal};

/// The person at the terminal: what they type comes from stdin, and what they read goes out
/// through `ui`.
pub struct Terminal;

impl Discussant for Terminal {
    fn is_interactive(&self) -> bool {
        io::stdin().is_terminal() && ui::stdout_is_terminal()
    }

    fn show_answer(&self, heading: &str, answer: &str) -> Result<()> {
        ui::show_answer(heading, answer)
    }

    fn ask_follow_up(&self) -> Result<Option<String>> {
        ui::ask_follow_up()
    }
}

impl Person for Terminal {
    fn typed_at(&self, prompt: &ui::Styled) -> Result<Option<String>> {
        ui::read_line(prompt)
    }

    fn tell(&self, told: Told<'_>) -> Result<()> {
        match told {
            Told::Proposal { heading, text } => return ui::show_framed(heading, text),
            Told::Note(note) => ui::info(note),
            Told::Warning(warning) => ui::warn(warning),
            Told::Error(err) => ui::error(err),
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::test_support::listen;

    /// A note, a warning and an error reach the terminal through `ui`, each with its label, and
    /// what they hold escaped.
    #[test]
    fn tells_notes_warnings_and_errors_through_ui() {
        let said = listen();
        let err = anyhow::anyhow!("inner").context("outer\x1b[2J");
        Terminal.tell(Told::Note(ui::dim("a note"))).unwrap();
        Terminal
            .tell(Told::Warning("a warning\x1b]0;x\x07".into()))
            .unwrap();
        Terminal.tell(Told::Error(&err)).unwrap();
        let heard = [
            "a note",
            "warning: a warning\\033]0;x\\a",
            "error: outer\\033[2J: inner",
        ];
        assert_eq!(said.lines(), heard);
    }
}
