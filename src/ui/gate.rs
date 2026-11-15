//! The gate: git-agent's own writer to its stdout and stderr. A [`Gate`] writes only
//! [`Shown`] text, which only `styled` makes, and its stream is private to this module, which has
//! no submodules, so nothing else in `ui` can write to the stream past it.

use super::styled::Shown;
use std::io::{self, IsTerminal, Write};
use std::os::fd::{AsFd, BorrowedFd};
use std::process::Stdio;

/// The process's stdout, behind the gate. The one place outside tests where git-agent takes it.
#[allow(clippy::disallowed_methods)]
pub(super) fn stdout() -> Gate<io::Stdout> {
    Gate(io::stdout())
}

/// The process's stderr, behind the gate, taken here only, as [`stdout`] is.
#[allow(clippy::disallowed_methods)]
pub(super) fn stderr() -> Gate<io::Stderr> {
    Gate(io::stderr())
}

/// A stream to the terminal that writes only [`Shown`] text.
pub(super) struct Gate<W>(W);

impl<W: Write> Gate<W> {
    /// Writes `shown` and ends the line.
    pub(super) fn line(&mut self, shown: &Shown) -> io::Result<()> {
        ::std::writeln!(self.0, "{shown}")
    }

    /// Writes `shown` without ending the line, and flushes it out.
    pub(super) fn put(&mut self, shown: &Shown) -> io::Result<()> {
        ::std::write!(self.0, "{shown}").and_then(|()| self.0.flush())
    }
}

impl<W: IsTerminal> Gate<W> {
    pub(super) fn is_terminal(&self) -> bool {
        self.0.is_terminal()
    }
}

impl Gate<io::Stdout> {
    pub(super) fn lock(&self) -> Gate<io::StdoutLock<'static>> {
        Gate(self.0.lock())
    }
}

impl Gate<io::Stderr> {
    /// A [`Stdio`] for a child process that writes to this stream, which stays open here too.
    pub(super) fn for_a_child(&self) -> io::Result<Stdio> {
        stdio_cloned_from(self.0.as_fd())
    }
}

/// A [`Stdio`] that writes to `stream`, which stays open for the caller too.
fn stdio_cloned_from(stream: BorrowedFd<'_>) -> io::Result<Stdio> {
    stream.try_clone_to_owned().map(Stdio::from)
}

#[cfg(test)]
impl<W> Gate<W> {
    /// A gate to `stream`, so that a test can read what went through it.
    pub(super) fn to(stream: W) -> Self {
        Self(stream)
    }

    /// The stream, with what went through the gate.
    pub(super) fn stream(&self) -> &W {
        &self.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gives_a_child_the_stream_it_clones_and_keeps_that_stream_open() {
        let (mut reader, mut writer) = io::pipe().unwrap();
        let stdout = stdio_cloned_from(writer.as_fd()).unwrap();

        let status = std::process::Command::new("sh")
            .args(["-c", "echo from the child"])
            .stdout(stdout)
            .status()
            .unwrap();
        writeln!(writer, "from the owner").unwrap();
        drop(writer);

        assert!(status.success());
        let mut read = String::new();
        io::Read::read_to_string(&mut reader, &mut read).unwrap();
        assert_eq!(read, "from the child\nfrom the owner\n");
    }

    #[test]
    fn writes_shown_text_whole_or_on_a_line_of_its_own() {
        let shown = || super::super::plain("x").for_terminal(false);
        let mut gate = Gate::to(Vec::new());
        gate.put(&shown()).unwrap();
        gate.line(&shown()).unwrap();
        assert_eq!(gate.stream(), b"xx\n");
    }
}
