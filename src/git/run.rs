//! Running git: its command for this repository, and the runners on it, for git's output as
//! text or bytes, a list of names, input on its standard input, or its output as it streams.

use super::{
    NO_HOOKS, PATHSPEC_SETTINGS, READABLE_NAMES, Repo, UTF8_LOGS, WHOLE_TREE, failure, lossless,
};
use anyhow::{Context, Result, anyhow, bail};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::process::{Command, Stdio};

impl Repo {
    pub(super) fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new("git");
        command.current_dir(&self.workdir);
        if self.hooks_off {
            command.args(["-c", NO_HOOKS]);
        }
        if let Some(attributes) = &self.attributes {
            command
                .arg("-c")
                .arg(format!("core.attributesFile={}", attributes.display()));
        }
        command.args(args);
        for name in PATHSPEC_SETTINGS {
            command.env_remove(name);
        }
        if let Some(index) = &self.index {
            command.env("GIT_INDEX_FILE", index);
        }
        command
    }

    /// Runs git and returns its stdout, failing with its stderr.
    pub(super) fn git(&self, args: &[&str]) -> Result<String> {
        let output = self.git_bytes(args)?;
        Ok(String::from_utf8_lossy(&output).into_owned())
    }

    /// Runs git and returns its stdout as it is, failing with its stderr.
    pub(super) fn git_bytes(&self, args: &[&str]) -> Result<Vec<u8>> {
        stdout_of(self.command(args), args)
    }

    /// Runs git for a `-z` list, whose names are in the form [`lossless`] describes, so
    /// that they can reach git again unchanged.
    pub(super) fn nul_list(&self, args: &[&str]) -> Result<Vec<String>> {
        Ok(self
            .git_bytes(args)?
            .split(|byte| *byte == 0)
            .filter(|name| !name.is_empty())
            .map(lossless::to_text)
            .collect())
    }

    /// Runs git with `input` on its standard input, failing with its stderr.
    pub(super) fn git_with_input(&self, args: &[&str], input: &[u8]) -> Result<()> {
        self.git_with_input_and_output(args, input, &[0]).map(drop)
    }

    /// Runs git with `input` on its standard input and returns its stdout. An exit code
    /// outside `success` fails with its stderr.
    pub(super) fn git_with_input_and_output(
        &self,
        args: &[&str],
        input: &[u8],
        success: &[i32],
    ) -> Result<Vec<u8>> {
        let mut child = self
            .command(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .context("failed to run git; is it installed?")?;
        // A thread writes the input, so git can't block on a full stdout meanwhile.
        let mut stdin = child.stdin.take().context("git has no input")?;
        let input = input.to_vec();
        let writer = std::thread::spawn(move || stdin.write_all(&input));
        let output = child.wait_with_output().context("failed to wait for git")?;
        let written = writer
            .join()
            .map_err(|_| anyhow::anyhow!("writing to git panicked"))?;
        if !output
            .status
            .code()
            .is_some_and(|code| success.contains(&code))
        {
            bail!(failure(args, &output.stderr));
        }
        written.context("failed to send git its input")?;
        Ok(output.stdout)
    }

    /// Runs git like [`Repo::git`], for output that names files to people or models.
    pub(super) fn git_readable(&self, args: &[&str]) -> Result<String> {
        self.git(&readable(args))
    }
}

/// `args` with the settings of a read whose output names files to people or models.
pub(super) fn readable<'a>(args: &[&'a str]) -> Vec<&'a str> {
    [&READABLE_NAMES[..], &WHOLE_TREE, &UTF8_LOGS, args].concat()
}

/// Runs `command`, git with `args` and `input` on its stdin, and gives `read` its stdout as git
/// writes it, failing with its stderr when git fails, before or after `read` does. git is stopped
/// when `read` fails first, and what `read` leaves of the output is read to the end, so that git
/// can finish. git is judged before its output is closed, so that a git the closed pipe ends isn't
/// taken for one that failed.
pub(super) fn stream_of<T>(
    command: Command,
    args: &[&str],
    input: Option<&[u8]>,
    read: impl FnOnce(&mut dyn BufRead) -> Result<T>,
) -> Result<T> {
    let mut child = spawned(command, input)?;
    let (Some(stdout), Some(mut stderr)) = (child.stdout.take(), child.stderr.take()) else {
        bail!("git was started without its output");
    };
    let stdin = child.stdin.take();
    std::thread::scope(|scope| {
        if let (Some(mut stdin), Some(input)) = (stdin, input) {
            scope.spawn(move || stdin.write_all(input));
        }
        let said = scope.spawn(move || {
            let mut said = Vec::new();
            stderr.read_to_end(&mut said).map(|_| said)
        });
        let mut output = BufReader::new(stdout);
        let outcome = read(&mut output).and_then(|read| {
            io::copy(&mut output, &mut io::sink())?;
            Ok(read)
        });
        let git_failed_first =
            outcome.is_err() && matches!(child.try_wait(), Ok(Some(status)) if !status.success());
        let stopped = outcome.is_err() && !git_failed_first && child.kill().is_ok();
        drop(output);
        let status = child.wait().context("failed to wait for git")?;
        let said = said.join().ok().and_then(Result::ok).unwrap_or_default();
        let git_failed = !status.success() && !stopped;
        settled(outcome, git_failed.then(|| failure(args, &said)))
    })
}

/// `command` started with its output piped, and its input piped too when there's `input` for it.
/// A write to git that fails shows as git's own failure.
pub(super) fn spawned(mut command: Command, input: Option<&[u8]>) -> Result<std::process::Child> {
    let stdin = if input.is_some() {
        Stdio::piped()
    } else {
        Stdio::null()
    };
    command
        .stdin(stdin)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("failed to run git; is it installed?")
}

/// The `outcome` of a read of git's output, unless git `failed`: then git's failure, with the
/// read's error under it.
pub(super) fn settled<T>(outcome: Result<T>, failed: Option<String>) -> Result<T> {
    match (outcome, failed) {
        (Err(error), Some(failed)) => Err(error.context(failed)),
        (Ok(_), Some(failed)) => Err(anyhow!(failed)),
        (outcome, None) => outcome,
    }
}

/// Runs `command`, git with `args`, and returns its stdout as it is, failing with its stderr.
pub(super) fn stdout_of(mut command: Command, args: &[&str]) -> Result<Vec<u8>> {
    let output = command
        .output()
        .context("failed to run git; is it installed?")?;
    if !output.status.success() {
        bail!(failure(args, &output.stderr));
    }
    Ok(output.stdout)
}
