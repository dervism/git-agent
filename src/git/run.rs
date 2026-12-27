//! Running git, which only this module starts: [`Git`], a git command that callers add to and run
//! without starting anything themselves, and what `Repo` runs with it, for git's output as text or
//! bytes, a list of names, input on its standard input, its output as it streams, or whether
//! `git diff` finds a difference.

use super::failure::{failure, failure_in_worktree, reason};
use super::{NO_HOOKS, Repo, lossless};
use anyhow::{Context, Result, anyhow, bail};
use std::ffi::OsStr;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::Path;
use std::process::{Child, Command, ExitStatus, Output, Stdio};

/// Why git didn't start, most likely.
const NOT_STARTED: &str = "failed to run git; is it installed?";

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

/// A graft file that can't exist on Unix, where `/dev/null` is no folder, so git reads no grafts
/// and doesn't warn about a missing file. Elsewhere the reads and the push still read the same one.
const NO_GRAFTS: &str = "/dev/null/no-grafts";

/// A git command that this module alone starts, by the runner that fits what's needed of it.
#[must_use]
pub(super) struct Git {
    command: Command,
    /// How many of its arguments come before the caller's, which are those a failure names.
    settings: usize,
    failure: fn(&[&str], &[u8]) -> String,
}

/// The commands themselves, and what callers add to them.
impl Git {
    /// git with `args` in the folder git-agent runs in, in a repository or not.
    pub(super) fn anywhere(args: &[&str]) -> Self {
        Self::new(Command::new("git"), args, failure)
    }

    /// git with `args` in the temporary checkout at `path`, without hooks and without `variables`,
    /// which would tie it to the user's repository.
    pub(super) fn in_checkout(path: &Path, variables: &[String], args: &[&str]) -> Self {
        let mut command = Command::new("git");
        command.current_dir(path).args(["-c", NO_HOOKS]);
        for variable in variables {
            command.env_remove(variable);
        }
        Self::new(command, args, failure_in_worktree)
    }

    fn new(mut command: Command, args: &[&str], failure: fn(&[&str], &[u8]) -> String) -> Self {
        let settings = command.get_args().len();
        command.args(args);
        Self {
            command,
            settings,
            failure,
        }
    }

    pub(super) fn arg(mut self, arg: impl AsRef<OsStr>) -> Self {
        self.command.arg(arg);
        self
    }

    pub(super) fn args<A: AsRef<OsStr>>(self, args: impl IntoIterator<Item = A>) -> Self {
        args.into_iter().fold(self, Self::arg)
    }

    pub(super) fn env(mut self, name: &str, value: impl AsRef<OsStr>) -> Self {
        self.command.env(name, value);
        self
    }

    /// The command, seeing each commit with the parents it records, not those a graft gives it, as
    /// the reads for the secret checks and the push both do. A shallow clone's history still ends
    /// where the clone cut it, for both.
    pub(super) fn without_grafts(self) -> Self {
        self.env("GIT_GRAFT_FILE", NO_GRAFTS)
    }

    /// The command in a process group of its own, which Ctrl-C at git-agent doesn't reach.
    pub(super) fn in_own_group(mut self) -> Self {
        #[cfg(unix)]
        std::os::unix::process::CommandExt::process_group(&mut self.command, 0);
        self
    }

    #[cfg(test)]
    pub(super) fn inner(&self) -> &Command {
        &self.command
    }
}

/// The runners. Each fails when git can't be started.
impl Git {
    /// Runs git without input, and returns how it ended with all it wrote.
    pub(super) fn captured(mut self) -> Result<Output> {
        self.command.output().context(NOT_STARTED)
    }

    /// Runs git without input, and returns its stdout as it is, failing with its stderr.
    pub(super) fn stdout(mut self) -> Result<Vec<u8>> {
        let output = self.command.output().context(NOT_STARTED)?;
        if !output.status.success() {
            bail!(self.failed(output.status, &output.stderr));
        }
        Ok(output.stdout)
    }

    /// Runs a git that answers a question by how it exits: with 0 for yes, for which this returns
    /// its stdout, and with 1 for no. Any other status, or a signal, is a failure, with git's error.
    pub(super) fn answer(mut self) -> Result<Option<Vec<u8>>> {
        let output = self.command.output().context(NOT_STARTED)?;
        match output.status.code() {
            Some(0) => Ok(Some(output.stdout)),
            Some(1) => Ok(None),
            _ => bail!(self.failed(output.status, &output.stderr)),
        }
    }

    /// Runs git on the terminal, so that it can show its progress and errors and ask for
    /// credentials, and returns how it ended.
    pub(super) fn in_terminal(mut self) -> Result<ExitStatus> {
        self.command.status().context(NOT_STARTED)
    }

    /// Runs git as [`Git::in_terminal`] does, with `stdout` in place of git-agent's own.
    pub(super) fn in_terminal_with_stdout(mut self, stdout: Stdio) -> Result<ExitStatus> {
        self.command.stdout(stdout);
        self.in_terminal()
    }

    /// Runs git with git-agent's input and with `stderr` for its errors, and returns how it ended
    /// with its stdout, which is a pipe that is read whole.
    pub(super) fn stdout_with_stderr_to(mut self, stderr: Stdio) -> Result<Output> {
        self.command
            .stdout(Stdio::piped())
            .stderr(stderr)
            .spawn()
            .context(NOT_STARTED)?
            .wait_with_output()
            .context("failed to wait for git")
    }

    /// Starts git with `stdin`, for its stdout to be read as it comes. Its stderr is dropped, so
    /// that a reader that stops early can't leave git waiting to write there.
    pub(super) fn reader(mut self, stdin: Stdio) -> Result<Child> {
        self.command
            .stdin(stdin)
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .context(NOT_STARTED)
    }

    /// Runs git with `input` on its standard input and returns its stdout. An exit code outside
    /// `success` fails with its stderr.
    fn with_input(mut self, input: &[u8], success: &[i32]) -> Result<Vec<u8>> {
        let mut child = self.piped(Stdio::piped())?;
        // A thread writes the input, so git can't block on a full stdout meanwhile.
        let mut stdin = child.stdin.take().context("git has no input")?;
        let input = input.to_vec();
        let writer = std::thread::spawn(move || stdin.write_all(&input));
        let output = child.wait_with_output().context("failed to wait for git")?;
        let written = writer
            .join()
            .map_err(|_| anyhow!("writing to git panicked"))?;
        if !output
            .status
            .code()
            .is_some_and(|code| success.contains(&code))
        {
            bail!(self.failed(output.status, &output.stderr));
        }
        written.context("failed to send git its input")?;
        Ok(output.stdout)
    }

    /// Runs git with `input` on its stdin, and gives `read` its stdout as git writes it, failing
    /// with its stderr when git fails, before or after `read` does. git is stopped when `read`
    /// fails first, and what `read` leaves of the output is read to the end, so that git can
    /// finish. git is judged before its output is closed, so that a git the closed pipe ends isn't
    /// taken for one that failed. A write to git that fails shows as git's own failure.
    pub(super) fn stream<T>(
        mut self,
        input: Option<&[u8]>,
        read: impl FnOnce(&mut dyn BufRead) -> Result<T>,
    ) -> Result<T> {
        let mut child = self.piped(input.map_or_else(Stdio::null, |_| Stdio::piped()))?;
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
            let git_failed_first = outcome.is_err()
                && matches!(child.try_wait(), Ok(Some(status)) if !status.success());
            let stopped = outcome.is_err() && !git_failed_first && child.kill().is_ok();
            drop(output);
            let status = child.wait().context("failed to wait for git")?;
            let said = said.join().ok().and_then(Result::ok).unwrap_or_default();
            let git_failed = !status.success() && !stopped;
            settled(outcome, git_failed.then(|| self.failed(status, &said)))
        })
    }

    /// git started with `stdin`, and its stdout and stderr piped.
    fn piped(&mut self, stdin: Stdio) -> Result<Child> {
        self.command
            .stdin(stdin)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .context(NOT_STARTED)
    }

    /// What git that ended with `status` and wrote `said`, its error, says.
    fn failed(&self, status: ExitStatus, said: &[u8]) -> String {
        let args = self.command.get_args().skip(self.settings);
        let args: Vec<_> = args.map(OsStr::to_string_lossy).collect();
        let args: Vec<&str> = args.iter().map(AsRef::as_ref).collect();
        (self.failure)(&args, &reason(status, said))
    }
}

impl Repo {
    /// git with `args` for this repository: in its folder, with its index and attributes, and with
    /// its hooks unless they are off.
    pub(super) fn command(&self, args: &[&str]) -> Git {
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
        for name in PATHSPEC_SETTINGS {
            command.env_remove(name);
        }
        if let Some(index) = &self.index {
            command.env("GIT_INDEX_FILE", index);
        }
        Git::new(command, args, failure)
    }

    /// Runs git and returns its stdout, failing with its stderr.
    pub(super) fn git(&self, args: &[&str]) -> Result<String> {
        let output = self.git_bytes(args)?;
        Ok(String::from_utf8_lossy(&output).into_owned())
    }

    /// Runs git and returns its stdout as it is, failing with its stderr.
    pub(super) fn git_bytes(&self, args: &[&str]) -> Result<Vec<u8>> {
        self.command(args).stdout()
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
        self.command(args).with_input(input, success)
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

    /// git with `args` for a read for the secret checks.
    pub(super) fn published_command(&self, args: &[&str]) -> Git {
        self.command(&readable(&[&PUBLISHED_SETTINGS[..], args].concat()))
            .without_grafts()
    }

    /// Whether `git diff` with `args` finds a difference, by its exit status: 1 says it does and 0
    /// that it doesn't. Any other status is a failure, with git's error.
    pub(super) fn has_diff(&self, args: &[&str]) -> Result<bool> {
        let options = ["diff", "--quiet", "--no-ext-diff", "--no-textconv"];
        let same = self
            .command(&[&WHOLE_TREE[..], &options, args].concat())
            .answer()?;
        Ok(same.is_none())
    }
}

/// `args` with the settings of a read whose output names files to people or models.
fn readable<'a>(args: &[&'a str]) -> Vec<&'a str> {
    [&READABLE_NAMES[..], &WHOLE_TREE, &UTF8_LOGS, args].concat()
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
            let git = Git::new(command, &["log"], failure);
            let outcome = git.stream(None, |_| -> Result<()> { bail!("stop") });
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

        let git = Git::new(command, &["log"], failure);
        let error = git
            .stream(None, |output| -> Result<()> {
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

    /// `script` in place of a git command, to end the way a test needs.
    #[cfg(unix)]
    fn scripted(script: &str) -> Git {
        let mut command = Command::new("sh");
        command.args(["-c", script]);
        Git::new(command, &["ask"], failure)
    }

    /// Only an exit with 0 or 1 is an answer. Any other status, or a signal, is a failure that
    /// says what git said.
    #[cfg(unix)]
    #[test]
    fn takes_only_an_exit_with_0_or_1_for_an_answer() {
        let answer = |script: &str| scripted(script).answer().map_err(|error| error.to_string());

        assert_eq!(answer("printf yes"), Ok(Some(b"yes".to_vec())));
        assert_eq!(answer("printf no; exit 1"), Ok(None));
        for ending in ["exit 2", "exit 128", "kill -9 $$"] {
            assert_eq!(
                answer(&format!("echo broken >&2; {ending}")),
                Err("`git ask` failed: broken".to_owned()),
                "{ending}"
            );
        }
        assert_eq!(
            answer("exit 2"),
            Err("`git ask` failed: exit status: 2".to_owned())
        );
    }

    /// A `git diff` finds a difference, finds none, or fails and says why, which is neither.
    #[test]
    fn tells_a_difference_from_none_and_from_a_failure() {
        let (dir, repo) = isolated_repo();
        assert!(!repo.has_diff(&["HEAD"]).unwrap());
        fs::write(dir.path().join("lib.rs"), "fn changed() {}\n").unwrap();
        assert!(repo.has_diff(&["HEAD"]).unwrap());

        let error = repo.has_diff(&["no-such-revision"]).unwrap_err();
        let error = error.to_string();
        assert!(error.contains("diff --quiet"), "{error}");
        assert!(error.contains("failed: fatal:"), "{error}");
        assert!(error.contains("no-such-revision"), "{error}");
    }

    /// Every pathspec git-agent writes means what it does by git's default, whatever the
    /// environment says.
    #[test]
    fn runs_git_without_the_settings_that_change_what_a_pathspec_means() {
        let (_dir, repo) = isolated_repo();
        let command = repo.command(&["status"]);
        let mut expected = PATHSPEC_SETTINGS.map(str::to_owned);
        expected.sort();
        assert_eq!(test_support::removed_variables(command.inner()), expected);
    }

    /// git started for its output to be read takes input on a piped stdin and none on a null
    /// one, and gives its output on stdout, keeping no stderr, whether it succeeds or fails.
    #[test]
    fn starts_git_for_its_output_to_be_read() {
        let (dir, repo) = isolated_repo();
        fs::write(dir.path().join("text.txt"), "text\n").unwrap();
        fs::write(dir.path().join("empty.txt"), "").unwrap();
        let read = |args: &[&str], stdin: Stdio| {
            let mut child = repo.command(args).reader(stdin).unwrap();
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
