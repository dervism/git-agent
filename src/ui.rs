//! Terminal output, and reading what the user types.
//!
//! The commit message goes to stdout; status, warnings and prompts go to stderr. Only `gate`
//! takes them (`clippy.toml`), and its `Gate` writes only text that [`Styled::for_terminal`]
//! made, which escapes everything but git-agent's own styles. Besides the gate, these write to
//! the terminal: the prompts in [`ask`], which `inquire` draws and which take only
//! [`crate::safe_text::Label`]s; child processes such as `git push`, which write as they do when
//! the user runs them; clap, for the help, the version and errors in the arguments; and Rust's
//! own messages for a panic or a fatal error.

pub mod ask;
mod gate;
mod styled;

use anyhow::{Context, Result};
use gate::{Gate, stderr, stdout};
use std::fmt;
use std::io::{self, BufRead, Write};
use std::process::Stdio;
use std::sync::OnceLock;
use std::time::{Duration, Instant};
use styled::Shown;
pub use styled::{Styled, bold, dim, green, plain, question, red, yellow};

/// Whether stdout is a terminal rather than a file or a pipe.
pub fn stdout_is_terminal() -> bool {
    stdout().is_terminal()
}

/// Whether stderr is a terminal rather than a file or a pipe.
pub fn stderr_is_terminal() -> bool {
    stderr().is_terminal()
}

fn color_enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| {
        std::env::var_os("NO_COLOR").is_none() && stderr().is_terminal() && stdout().is_terminal()
    })
}

/// A stdout for a child process that writes where the user reads status, and not to the
/// reader of git-agent's output. A child that inherits stdout dies of `SIGPIPE` once that
/// reader has gone, even after it has done its work.
pub fn child_stdout_on_stderr() -> io::Result<Stdio> {
    stderr().for_a_child()
}

/// The one way to stderr for everything the user reads there. Unlike `eprintln!`, it doesn't
/// panic when the terminal has gone away, so that a hangup can end the program properly.
fn to_stderr(line: impl Into<Styled>) {
    let line = line.into();
    if heard_by_a_test(&line) {
        return;
    }
    let _ = stderr().line(&line.for_terminal(color_enabled()));
}

/// Whether a test on this thread hears `line` rather than the terminal. It hears the text as it
/// shows without colors.
#[cfg(test)]
fn heard_by_a_test(line: &Styled) -> bool {
    test_support::kept(&line.for_terminal(false).to_string())
}

#[cfg(not(test))]
fn heard_by_a_test(_: &Styled) -> bool {
    false
}

/// The program that reads git-agent's output has closed it, as `head` does once it has read
/// enough. It is no failure to report: git-agent ends without a word, as git does.
#[derive(Debug, PartialEq, Eq)]
pub struct OutputClosed;

impl OutputClosed {
    /// What a shell reports for a program that `SIGPIPE` killed (128 and 13), which is how it
    /// reports git here. It is a status, and not a death by a signal.
    pub const EXIT_STATUS: u8 = 141;
}

impl fmt::Display for OutputClosed {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("the program reading the output has closed it")
    }
}

impl std::error::Error for OutputClosed {}

/// Writes a line to stdout, after making it safe for the terminal. Fails with
/// [`OutputClosed`] when the reader has gone away.
pub fn out(line: impl Into<Styled>) -> Result<()> {
    write_to_stdout(&mut stdout().lock(), &line.into(), color_enabled())
}

/// Writes text to stdout without styles, for what a pipeline reads: a model's cleaned
/// reply, or the user's own settings. Those are safe already, so escaping changes nothing
/// in them, and it keeps a new caller from printing what isn't. Fails with [`OutputClosed`]
/// when the reader has gone away.
pub fn plain_out(text: &str) -> Result<()> {
    write_to_stdout(&mut stdout().lock(), &plain(text), false)
}

/// Writes `line` to `stdout`, the one way to it. Only a broken pipe means that the reader has
/// gone away, and is [`OutputClosed`]: a search for that kind of error anywhere would also
/// catch a failed write to `gh` or to git, which is a failure to report.
fn write_to_stdout(stdout: &mut Gate<impl Write>, line: &Styled, color: bool) -> Result<()> {
    stdout
        .line(&line.for_terminal(color))
        .map_err(|err| match err.kind() {
            io::ErrorKind::BrokenPipe => OutputClosed.into(),
            _ => anyhow::Error::new(err).context("failed to write to stdout"),
        })
}

/// Formats a number with thousands separators, e.g. 131,072.
pub fn thousands(number: usize) -> String {
    let digits = number.to_string();
    let mut out = String::new();
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            out.push(',');
        }
        out.push(digit);
    }
    out
}

/// Formats a size in bytes, e.g. 220 MB.
pub fn bytes(count: u64) -> String {
    const UNITS: [&str; 4] = ["bytes", "KB", "MB", "GB"];
    let mut value = count as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    match unit {
        0 => format!("{count} bytes"),
        _ if value >= 10.0 => format!("{value:.0} {}", UNITS[unit]),
        _ => format!("{value:.1} {}", UNITS[unit]),
    }
}

pub fn info(message: impl Into<Styled>) {
    to_stderr(message);
}

pub fn warn(message: impl Into<Styled>) {
    to_stderr(yellow("warning:").then(" ").then(message));
}

pub fn error(err: &anyhow::Error) {
    to_stderr(red("error:").then(format!(" {err:#}")));
}

/// Prints `text` between two rules, the first titled `heading`. Fails with [`OutputClosed`]
/// when the reader has gone away.
pub fn show_framed(heading: &str, text: &str) -> Result<()> {
    write_framed(&mut stdout().lock(), heading, text, color_enabled())
}

/// Writes `text` between two rules to `stdout`, the first titled `heading`, and stops at the
/// first line that can't be written.
fn write_framed(
    stdout: &mut Gate<impl Write>,
    heading: &str,
    text: &str,
    color: bool,
) -> Result<()> {
    const WIDTH: usize = 64;
    let title = format!("── {heading} ");
    let title_rule = "─".repeat(WIDTH.saturating_sub(title.chars().count()));
    let top = plain("\n").then(dim(format!("{title}{title_rule}")));
    let bottom = dim("─".repeat(WIDTH));
    [top, plain(text), bottom]
        .iter()
        .try_for_each(|line| write_to_stdout(stdout, line, color))
}

/// Prints the model's answer: framed under `heading` in a terminal, and as it
/// is when the output goes to a file or a pipe. Fails with [`OutputClosed`] when the reader has
/// gone away.
pub fn show_answer(heading: &str, text: &str) -> Result<()> {
    if stdout().is_terminal() {
        show_framed(heading, text)
    } else {
        plain_out(text)
    }
}

/// Asks for a follow-up question, trimmed, or `None` at end of input. An empty one means the
/// user is done, which [`crate::conversation::discuss`] decides.
pub fn ask_follow_up() -> Result<Option<String>> {
    read_line(
        &plain("Follow-up question ")
            .then(dim("(Enter to finish)"))
            .then(" ›"),
    )
}

/// Shows an animated progress line on stderr until dropped.
///
/// Relies on a single-threaded runtime, so the animation cannot draw while it is being cleared.
pub struct Spinner(Option<tokio::task::JoinHandle<()>>);

impl Spinner {
    pub fn start(label: impl Into<Styled>) -> Self {
        let label = label.into();
        if !stderr().is_terminal() {
            info(label);
            return Self(None);
        }
        let color = color_enabled();
        let task = tokio::spawn(async move {
            const FRAMES: [char; 10] = ['⠋', '⠙', '⠹', '⠸', '⠼', '⠴', '⠦', '⠧', '⠇', '⠏'];
            let started = Instant::now();
            let mut ticks = tokio::time::interval(Duration::from_millis(100));
            for frame in FRAMES.iter().cycle() {
                ticks.tick().await;
                let elapsed = dim(format!("{}s", started.elapsed().as_secs()));
                let line = plain(format!("{frame} "))
                    .then(label.clone())
                    .then(" ")
                    .then(elapsed);
                let _ = stderr().put(&line.for_terminal(color).over_the_line());
            }
        });
        Self(Some(task))
    }
}

impl Drop for Spinner {
    fn drop(&mut self) {
        if let Some(task) = self.0.take() {
            task.abort();
            let _ = stderr().put(&Shown::clearing_the_line());
        }
    }
}

/// Prompts on stderr and reads a trimmed line, or `None` at end of input.
pub fn read_line(prompt: &Styled) -> Result<Option<String>> {
    let line = prompt_and_read(
        &mut stderr(),
        &mut io::stdin().lock(),
        prompt,
        color_enabled(),
    )?;
    if line.is_none() {
        to_stderr("");
    }
    Ok(line)
}

/// Writes `prompt` to `to`, then reads a trimmed line from `from`, or `None` at end of input.
/// A prompt that can't be written ends here with an error: nobody sees it, so nobody answers.
fn prompt_and_read(
    to: &mut Gate<impl Write>,
    from: &mut impl BufRead,
    prompt: &Styled,
    color: bool,
) -> Result<Option<String>> {
    to.put(&prompt.clone().then(" ").for_terminal(color))
        .context("failed to show the prompt")?;
    let mut line = String::new();
    let read = from.read_line(&mut line).context("failed to read input")?;
    Ok((read > 0).then(|| line.trim().to_owned()))
}

/// Asks a yes/no question. Enter means yes; end of input means no.
pub fn confirm(text: &str) -> Result<bool> {
    loop {
        let Some(answer) = read_line(&question(text, "[Y/n] ›"))? else {
            return Ok(false);
        };
        match answer.to_lowercase().as_str() {
            "" | "y" | "yes" => return Ok(true),
            "n" | "no" => return Ok(false),
            _ => to_stderr("Please answer y or n."),
        }
    }
}

/// What the tests use to read what a flow says on stderr.
#[cfg(test)]
pub mod test_support {
    use std::cell::RefCell;

    thread_local! {
        static SAID: RefCell<Option<Vec<String>>> = const { RefCell::new(None) };
    }

    /// Keeps `line` instead of writing it, while this thread is [`listen`]ing. Returns whether it
    /// kept it.
    pub(super) fn kept(line: &str) -> bool {
        SAID.with_borrow_mut(|said| said.as_mut().map(|lines| lines.push(line.to_owned())))
            .is_some()
    }

    /// Keeps what this thread says on stderr, line by line, until the guard is dropped. Panics
    /// when the thread listens already, since the inner guard would end what the outer one hears.
    pub fn listen() -> Said {
        SAID.with_borrow_mut(|said| {
            assert!(said.is_none(), "this thread listens already");
            *said = Some(Vec::new());
        });
        Said
    }

    /// Hears what this thread says on stderr while it lives.
    pub struct Said;

    impl Said {
        /// What was said since [`listen`], each call to the gate as one entry.
        pub fn lines(&self) -> Vec<String> {
            SAID.with_borrow(|said| said.clone().unwrap_or_default())
        }

        /// The warnings said, without their `warning:` label.
        pub fn warnings(&self) -> Vec<String> {
            self.lines()
                .iter()
                .filter_map(|line| line.strip_prefix("warning: ").map(str::to_owned))
                .collect()
        }
    }

    impl Drop for Said {
        fn drop(&mut self) {
            SAID.set(None);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// While a test listens, what goes to stderr is kept, each warning also without its label;
    /// once it stops, nothing is.
    #[test]
    fn a_test_hears_what_is_said_on_stderr_while_it_listens() {
        info("before");
        let said = test_support::listen();
        info("one");
        warn("two\nlines");
        assert_eq!(said.lines(), ["one", "warning: two\nlines"]);
        assert_eq!(said.warnings(), ["two\nlines"]);
        drop(said);
        info("after");
        let again = test_support::listen();
        assert!(again.lines().is_empty());
    }

    #[test]
    #[should_panic(expected = "this thread listens already")]
    fn a_test_listens_once_at_a_time() {
        let _outer = test_support::listen();
        let _inner = test_support::listen();
    }

    /// What the gate writes for `line`, as a whole line.
    fn written(line: impl Into<Styled>, color: bool) -> String {
        let mut to = Gate::to(Vec::new());
        to.line(&line.into().for_terminal(color))
            .expect("a Vec takes any write");
        String::from_utf8(to.stream().clone()).expect("for_terminal writes UTF-8")
    }

    #[test]
    fn writes_its_own_styles_once_with_color() {
        let rule = dim("── Proposed commit message ──");
        assert_eq!(
            written(rule, true),
            "\x1b[2m── Proposed commit message ──\x1b[0m\n"
        );
        let row = plain("* fake  ").then(dim("loaded, 4,096 tokens of context"));
        assert_eq!(
            written(row, true),
            "* fake  \x1b[2mloaded, 4,096 tokens of context\x1b[0m\n"
        );
    }

    #[test]
    fn adds_one_line_end() {
        for color in [true, false] {
            assert_eq!(written("", color), "\n");
            assert_eq!(written("one", color), "one\n");
            assert_eq!(written("one\ntwo", color), "one\ntwo\n");
            assert_eq!(written("one\n", color), "one\n\n");
        }
    }

    /// A writer that takes `room` bytes, and then fails every write with `kind`.
    struct Closing {
        kind: io::ErrorKind,
        room: usize,
        taken: Vec<u8>,
        failures: usize,
    }

    impl Closing {
        fn after(room: usize, kind: io::ErrorKind) -> Self {
            Self {
                kind,
                room,
                taken: Vec::new(),
                failures: 0,
            }
        }

        fn at_once(kind: io::ErrorKind) -> Self {
            Self::after(0, kind)
        }
    }

    impl Write for Closing {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            if self.room == 0 {
                self.failures += 1;
                return Err(io::Error::from(self.kind));
            }
            let taken = bytes.len().min(self.room);
            self.taken.extend_from_slice(&bytes[..taken]);
            self.room -= taken;
            Ok(taken)
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    /// A writer that takes everything, and fails to flush it.
    struct FlushFails;

    impl Write for FlushFails {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Err(io::Error::from(io::ErrorKind::BrokenPipe))
        }
    }

    const OTHER_FAILURES: [io::ErrorKind; 8] = [
        io::ErrorKind::PermissionDenied,
        io::ErrorKind::WriteZero,
        io::ErrorKind::StorageFull,
        io::ErrorKind::ConnectionReset,
        io::ErrorKind::ConnectionAborted,
        io::ErrorKind::NotConnected,
        io::ErrorKind::TimedOut,
        io::ErrorKind::Other,
    ];

    #[test]
    fn writes_a_line_to_a_reader_that_is_there() {
        let mut stdout = Gate::to(Vec::new());
        write_to_stdout(&mut stdout, &plain("one\ntwo"), false).unwrap();
        assert_eq!(stdout.stream(), b"one\ntwo\n");
    }

    #[test]
    fn a_broken_pipe_means_the_reader_has_gone_away() {
        let err = write_to_stdout(
            &mut Gate::to(Closing::at_once(io::ErrorKind::BrokenPipe)),
            &plain("x"),
            true,
        )
        .unwrap_err();
        assert_eq!(err.downcast_ref::<OutputClosed>(), Some(&OutputClosed));
    }

    #[test]
    fn a_broken_pipe_in_the_middle_of_a_line_means_the_same() {
        let mut stdout = Gate::to(Closing::after(3, io::ErrorKind::BrokenPipe));
        let err = write_to_stdout(&mut stdout, &plain("a long line"), false).unwrap_err();
        assert!(err.is::<OutputClosed>());
        assert_eq!(stdout.stream().taken, b"a l");
    }

    #[test]
    fn no_other_failure_means_the_reader_has_gone_away() {
        for kind in OTHER_FAILURES {
            let err = write_to_stdout(&mut Gate::to(Closing::at_once(kind)), &plain("x"), false)
                .unwrap_err();
            assert!(!err.is::<OutputClosed>(), "{kind}");
            assert_eq!(err.to_string(), "failed to write to stdout", "{kind}");
            let cause = err
                .downcast_ref::<io::Error>()
                .expect("the failure is kept");
            assert_eq!(cause.kind(), kind);
        }
    }

    #[test]
    fn a_closed_output_stays_one_with_context_around_it() {
        let err = write_to_stdout(
            &mut Gate::to(Closing::at_once(io::ErrorKind::BrokenPipe)),
            &plain("x"),
            false,
        )
        .context("nothing was changed")
        .unwrap_err();
        assert!(err.is::<OutputClosed>());
    }

    /// What [`write_framed`] writes for the frame of "text" under "Head".
    fn frame() -> String {
        let mut stdout = Gate::to(Vec::new());
        write_framed(&mut stdout, "Head", "text", false).unwrap();
        String::from_utf8(stdout.stream().clone()).unwrap()
    }

    #[test]
    fn frames_text_between_two_rules_with_the_heading_in_the_first() {
        let top = format!("── Head {}", "─".repeat(64 - "── Head ".chars().count()));
        let rule = "─".repeat(64);
        assert_eq!(frame(), format!("\n{top}\ntext\n{rule}\n"));
    }

    #[test]
    fn dims_the_rules_of_a_frame_with_color_and_only_then() {
        let top = format!("── Head {}", "─".repeat(64 - "── Head ".chars().count()));
        let rule = "─".repeat(64);
        let mut stdout = Gate::to(Vec::new());
        write_framed(&mut stdout, "Head", "text", true).unwrap();
        assert_eq!(
            String::from_utf8(stdout.stream().clone()).unwrap(),
            format!("\n\x1b[2m{top}\x1b[0m\ntext\n\x1b[2m{rule}\x1b[0m\n")
        );
    }

    #[test]
    fn stops_a_frame_at_the_first_line_that_cant_be_written() {
        let whole = frame().len();
        for room in 0..whole {
            let mut stdout = Gate::to(Closing::after(room, io::ErrorKind::BrokenPipe));
            let err = write_framed(&mut stdout, "Head", "text", false).unwrap_err();
            assert!(err.is::<OutputClosed>(), "room for {room} of {whole} bytes");
            assert_eq!(
                stdout.stream().failures,
                1,
                "room for {room} of {whole} bytes"
            );
        }
        let mut stdout = Gate::to(Closing::after(whole, io::ErrorKind::BrokenPipe));
        write_framed(&mut stdout, "Head", "text", false).unwrap();
        assert_eq!(stdout.stream().failures, 0);
    }

    #[test]
    fn a_frame_fails_for_other_reasons_too_without_saying_the_reader_is_gone() {
        let mut stdout = Gate::to(Closing::at_once(io::ErrorKind::PermissionDenied));
        let err = write_framed(&mut stdout, "Head", "text", false).unwrap_err();
        assert!(!err.is::<OutputClosed>());
    }

    #[test]
    fn exits_with_the_status_a_shell_reports_for_git_killed_by_sigpipe() {
        assert_eq!(OutputClosed::EXIT_STATUS, 128 + 13);
    }

    #[test]
    fn can_give_a_child_stderr_for_its_stdout() {
        assert!(child_stdout_on_stderr().is_ok());
    }

    #[test]
    fn asks_and_reads_a_trimmed_line() {
        for (typed, answer) in [
            ("  yes \n", "yes"),
            ("\n", ""),
            ("no", "no"),
            (" é ø\r\n", "é ø"),
        ] {
            let mut asked = Gate::to(Vec::new());
            let line =
                prompt_and_read(&mut asked, &mut typed.as_bytes(), &plain("Go?"), false).unwrap();
            assert_eq!(line.as_deref(), Some(answer), "{typed:?}");
            assert_eq!(asked.stream(), b"Go? ");
        }
    }

    #[test]
    fn reads_nothing_at_the_end_of_input() {
        let mut asked = Gate::to(Vec::new());
        let line = prompt_and_read(&mut asked, &mut "".as_bytes(), &plain("Go?"), false).unwrap();
        assert_eq!(line, None);
        assert_eq!(asked.stream(), b"Go? ");
    }

    #[test]
    fn escapes_the_prompt_it_shows() {
        let mut asked = Gate::to(Vec::new());
        prompt_and_read(&mut asked, &mut "\n".as_bytes(), &plain("x\x1b[2J"), true).unwrap();
        assert_eq!(asked.stream(), b"x\\033[2J ");
    }

    #[test]
    fn ends_with_an_error_when_the_prompt_cant_be_written_and_reads_nothing() {
        let kinds = OTHER_FAILURES
            .into_iter()
            .chain([io::ErrorKind::BrokenPipe]);
        for kind in kinds {
            let mut typed = io::Cursor::new("yes\n");
            let err = prompt_and_read(
                &mut Gate::to(Closing::at_once(kind)),
                &mut typed,
                &plain("Go?"),
                false,
            )
            .unwrap_err();
            assert_eq!(err.to_string(), "failed to show the prompt", "{kind}");
            assert_eq!(typed.position(), 0, "{kind}: the answer was waited for");
        }
    }

    #[test]
    fn ends_with_an_error_when_the_prompt_cant_be_flushed() {
        let mut typed = io::Cursor::new("yes\n");
        let err = prompt_and_read(&mut Gate::to(FlushFails), &mut typed, &plain("Go?"), false)
            .unwrap_err();
        assert_eq!(err.to_string(), "failed to show the prompt");
        assert_eq!(typed.position(), 0);
    }

    #[test]
    fn ends_with_an_error_when_the_input_cant_be_read() {
        let mut asked = Gate::to(Vec::new());
        let err = prompt_and_read(
            &mut asked,
            &mut [0xff, b'\n'].as_slice(),
            &plain("Go?"),
            false,
        )
        .unwrap_err();
        assert_eq!(err.to_string(), "failed to read input");
    }

    #[test]
    fn separates_thousands() {
        assert_eq!(thousands(0), "0");
        assert_eq!(thousands(999), "999");
        assert_eq!(thousands(4096), "4,096");
        assert_eq!(thousands(131072), "131,072");
        assert_eq!(thousands(1234567), "1,234,567");
    }

    #[test]
    fn formats_sizes() {
        assert_eq!(bytes(40), "40 bytes");
        assert_eq!(bytes(1536), "1.5 KB");
        assert_eq!(bytes(220 * 1024 * 1024), "220 MB");
        assert_eq!(bytes(3 * 1024 * 1024 * 1024 / 2), "1.5 GB");
    }
}
