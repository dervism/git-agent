//! Running git: its command for this repository and for a read for the secret checks, and the
//! runners on it, for git's output as text or bytes, a list of names, input on its standard input,
//! its output as it streams, or whether `git diff` finds a difference.

use super::failure::failure;
use super::{NO_HOOKS, Repo, lossless, without_grafts};
use anyhow::{Context, Result, anyhow, bail};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::process::{Child, Command, Stdio};

/// For what people and models read: file names as they are, whatever the
/// user's setting is. It's passed per command, because `-c` values also reach
/// `git commit` hooks.
const READABLE_NAMES: [&str; 2] = ["-c", "core.quotePath=false"];

/// Makes `git diff` and `git log` cover the whole work tree, and name paths from its
/// top, whatever `diff.relative` says. Like [`READABLE_NAMES`], it's passed to each read
/// and not to `git commit`, because `-c` values reach the user's hooks.
pub(super) const WHOLE_TREE: [&str; 2] = ["-c", "diff.relative=false"];

/// Makes `git log` and its kin write messages in UTF-8, whatever `i18n.logOutputEncoding`
/// says: an encoding such as UTF-16 would split the marks that [`super::MarkedLog`] reads records
/// by.
const UTF8_LOGS: [&str; 2] = ["-c", "i18n.logOutputEncoding=UTF-8"];

/// Settings in the environment that change what a pathspec means. git-agent writes its
/// pathspecs for git's default meaning, with magic such as `:(top,exclude)`, which
/// `GIT_LITERAL_PATHSPECS` would turn into plain names.
const PATHSPEC_SETTINGS: [&str; 4] = [
    "GIT_LITERAL_PATHSPECS",
    "GIT_GLOB_PATHSPECS",
    "GIT_NOGLOB_PATHSPECS",
    "GIT_ICASE_PATHSPECS",
];

/// What the reads for the secret checks add to a readable read: the objects as they are,
/// rather than as `git replace` shows them, a blank context line as git prints it by default,
/// so that line numbers come out right, and git's default size above which a file counts as
/// binary.
const PUBLISHED_SETTINGS: [&str; 5] = [
    "--no-replace-objects",
    "-c",
    "diff.suppressBlankEmpty=false",
    "-c",
    "core.bigFileThreshold=512m",
];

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

    /// Runs a `git diff` for a `-z` list of names, as [`Repo::nul_list`] reads it. The
    /// names are from the top of the work tree, and include those outside the current
    /// folder, whatever `diff.relative` says.
    pub(super) fn diff_names(&self, args: &[&str]) -> Result<Vec<String>> {
        self.nul_list(&[&WHOLE_TREE[..], args].concat())
    }

    /// Starts git with `args` and `stdin`, for its stdout to be read as it comes. Its stderr is
    /// dropped, so that a reader that stops early can't leave git waiting to write there.
    pub(super) fn git_reader(&self, args: &[&str], stdin: Stdio) -> Result<Child> {
        self.command(args)
            .stdin(stdin)
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .context("failed to run git; is it installed?")
    }

    /// git with `args` for a read for the secret checks, and the arguments in full.
    pub(super) fn published_command<'a>(&self, args: &[&'a str]) -> (Command, Vec<&'a str>) {
        let args = readable(&[&PUBLISHED_SETTINGS[..], args].concat());
        let mut command = self.command(&args);
        without_grafts(&mut command);
        (command, args)
    }

    /// Whether `git diff` with `args` finds a difference, by its exit status: 1 says it does and 0
    /// that it doesn't. Any other status is a failure, with git's error.
    pub(super) fn has_diff(&self, args: &[&str]) -> Result<bool> {
        let output = self
            .command(
                &[
                    &WHOLE_TREE[..],
                    &["diff", "--quiet", "--no-ext-diff", "--no-textconv"],
                ]
                .concat(),
            )
            .args(args)
            .output()
            .context("failed to run git; is it installed?")?;
        match output.status.code() {
            Some(0) => Ok(false),
            Some(1) => Ok(true),
            _ => bail!(
                "`git diff` failed: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            ),
        }
    }
}

/// `args` with the settings of a read whose output names files to people or models.
fn readable<'a>(args: &[&'a str]) -> Vec<&'a str> {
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
fn spawned(mut command: Command, input: Option<&[u8]>) -> Result<std::process::Child> {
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
fn settled<T>(outcome: Result<T>, failed: Option<String>) -> Result<T> {
    match (outcome, failed) {
        (Err(error), Some(failed)) => Err(error.context(failed)),
        (Ok(_), Some(failed)) => Err(anyhow!(failed)),
        (outcome, None) => outcome,
    }
}

/// Runs `command`, git with `args`, and returns its stdout as it is, failing with its stderr.
fn stdout_of(mut command: Command, args: &[&str]) -> Result<Vec<u8>> {
    let output = command
        .output()
        .context("failed to run git; is it installed?")?;
    if !output.status.success() {
        bail!(failure(args, &output.stderr));
    }
    Ok(output.stdout)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::test_support::{self, isolated_repo, published_count, run};
    use std::fs;

    /// git is stopped when a reader of a large output fails at once, and the output is read to
    /// the end when a reader stops early, so that neither waits on git for good.
    #[test]
    fn stops_or_drains_git_whatever_the_reader_leaves() {
        let (dir, repo) = isolated_repo();
        fs::write(dir.path().join("big.txt"), "line\n".repeat(400_000)).unwrap();
        run(dir.path(), &["add", "big.txt"]);
        run(dir.path(), &["commit", "-qm", "add big"]);
        let (sent, got) = std::sync::mpsc::channel();

        std::thread::spawn(move || {
            let stopped = repo.published_commits(&["HEAD"], |_, _| -> Result<()> { bail!("stop") });
            let left = repo.published_commits(&["HEAD"], |_, _| Ok(()));
            sent.send((stopped.is_err(), left.is_ok())).unwrap();
        });

        let done = got.recv_timeout(std::time::Duration::from_secs(60));
        assert_eq!(
            done.expect("git was neither stopped nor drained"),
            (true, true)
        );
    }

    /// git is stopped when the reader fails while git is still busy and writes nothing, rather
    /// than waited for.
    #[test]
    fn stops_git_still_busy_when_the_reader_fails() {
        let (sent, got) = std::sync::mpsc::channel();

        std::thread::spawn(move || {
            let mut command = Command::new("sh");
            command.args(["-c", "exec sleep 30"]);
            let outcome = stream_of(command, &["log"], None, |_| -> Result<()> { bail!("stop") });
            sent.send(outcome.map_err(|error| error.to_string()))
                .unwrap();
        });

        let outcome = got.recv_timeout(std::time::Duration::from_secs(10));
        assert_eq!(outcome.expect("git was waited for"), Err("stop".to_owned()));
    }

    /// When git has failed by the time the reader fails, git's error comes first, with the
    /// reader's under it.
    #[test]
    fn reports_git_failing_before_the_reader() {
        let mut command = Command::new("sh");
        command.args(["-c", "printf partial; echo broken >&2; exit 3"]);

        let error = stream_of(command, &["log"], None, |output| -> Result<()> {
            io::copy(output, &mut io::sink())?;
            std::thread::sleep(std::time::Duration::from_millis(300));
            bail!("cut short")
        })
        .unwrap_err();

        assert_eq!(format!("{error:#}"), "`git log` failed: broken: cut short");
    }

    /// A streamed read fails with what git said when git fails, and with the reader's error,
    /// rather than git's, when the reader stops first.
    #[test]
    fn fails_a_streamed_read_with_git_or_with_the_reader() {
        let (dir, repo) = isolated_repo();
        fs::write(dir.path().join("a.txt"), "a\n").unwrap();
        run(dir.path(), &["add", "a.txt"]);
        run(dir.path(), &["commit", "-qm", "add a"]);

        let missing = repo
            .published_commits(&["no-such-revision"], |_, _| Ok(()))
            .unwrap_err()
            .to_string();
        let stopped = repo
            .published_commits(&["HEAD"], |_, _| -> Result<()> { bail!("stopped") })
            .unwrap_err()
            .to_string();

        assert!(missing.contains("failed: fatal:"), "{missing}");
        assert!(missing.contains("no-such-revision"), "{missing}");
        assert_eq!(stopped, "stopped");
        assert_eq!(published_count(&repo, &["HEAD~1..HEAD"]), 1);
    }

    /// Every pathspec git-agent writes means what it does by git's default, whatever the
    /// environment says.
    #[test]
    fn runs_git_without_the_settings_that_change_what_a_pathspec_means() {
        let (_dir, repo) = isolated_repo();
        let command = repo.command(&["status"]);
        let mut expected = PATHSPEC_SETTINGS.map(str::to_owned);
        expected.sort();
        assert_eq!(test_support::removed_variables(&command), expected);
    }

    /// git started for its output to be read takes input on a piped stdin and none on a null
    /// one, and gives its output on stdout, keeping no stderr, whether it succeeds or fails.
    #[test]
    fn starts_git_for_its_output_to_be_read() {
        let (dir, repo) = isolated_repo();
        fs::write(dir.path().join("text.txt"), "text\n").unwrap();
        fs::write(dir.path().join("empty.txt"), "").unwrap();
        let read = |args: &[&str], stdin: Stdio| {
            let mut child = repo.git_reader(args, stdin).unwrap();
            assert!(child.stderr.is_none());
            if let Some(mut input) = child.stdin.take() {
                input.write_all(b"text\n").unwrap();
            }
            let mut output = String::new();
            let mut stdout = child.stdout.take().unwrap();
            stdout.read_to_string(&mut output).unwrap();
            (child.wait().unwrap().success(), output)
        };
        let hash = ["hash-object", "--stdin"];
        let missing = "f".repeat(40);

        assert_eq!(
            read(&hash, Stdio::piped()),
            (true, run(dir.path(), &["hash-object", "text.txt"]))
        );
        assert_eq!(
            read(&hash, Stdio::null()),
            (true, run(dir.path(), &["hash-object", "empty.txt"]))
        );
        assert_eq!(
            read(&["cat-file", "blob", &missing], Stdio::null()),
            (false, String::new())
        );
    }
}
