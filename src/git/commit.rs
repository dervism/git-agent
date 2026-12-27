//! Making a commit: git's commit of a scope with a message, what git and its hooks say passed on,
//! the commit HEAD is at, and a commit undone while its branch is still at it.

use super::diff::Scope;
use super::run::Git;
use super::{Repo, lossless};
use crate::safe_text::without_styles;
use crate::ui;
use anyhow::{Context, Result, bail};
use std::ffi::OsString;
use std::fs;
use std::path::Path;
use std::process::{ExitStatus, Stdio};

impl Repo {
    /// Commits with `message`. If git fails (e.g. a hook rejects the commit), the message is
    /// left on disk so it isn't lost. git's stdout, with its summary of the commit, is passed
    /// on to the user's stderr through `ui`, which doesn't mind a reader that has gone away:
    /// written by git itself, with that reader gone, the summary would kill git after the
    /// commit exists, and a commit that was made would be reported as failed. git's own stderr
    /// and the hooks' output still go straight to the user, as they come.
    pub fn commit(
        &self,
        message: &str,
        scope: Scope,
        extra_args: &[String],
        leave_out: &[String],
    ) -> Result<()> {
        let path = self.git_path("GIT_AGENT_MSG")?;
        fs::write(&path, format!("{message}\n"))
            .with_context(|| format!("failed to write {}", path.display()))?;

        let command = self.commit_command(&path, scope, extra_args, leave_out);
        let run = run_commit(command, Stdio::inherit())?;
        run.said.iter().for_each(ui::info);
        if !run.status.success() {
            bail!(
                "git commit failed ({}); the message was saved, reuse it with:\n  git commit --file {}",
                run.status,
                path.display()
            );
        }
        let _ = fs::remove_file(&path);
        Ok(())
    }

    /// The `git commit` that commits the message in `message_file`, with the scope and
    /// arguments of [`Repo::commit`].
    fn commit_command(
        &self,
        message_file: &Path,
        scope: Scope,
        extra_args: &[String],
        leave_out: &[String],
    ) -> Git {
        let mut command = self.command(&["commit", "--file"]).arg(message_file);
        if scope == Scope::Tracked {
            // What `--all` commits, apart from the work-tree changes in `leave_out`:
            // `--include` adds the work-tree contents of the paths given to what's
            // staged, so a version of a left-out path the user staged is committed.
            command = command.arg(if leave_out.is_empty() {
                "--all"
            } else {
                "--include"
            });
        }
        command = command.args(extra_args);
        if scope == Scope::Tracked && !leave_out.is_empty() {
            command = command
                .args(["--", ":/"])
                .args(leave_out.iter().map(|path| {
                    let mut pathspec = OsString::from(":(top,exclude,literal)");
                    pathspec.push(lossless::to_path(path));
                    pathspec
                }));
        }
        command
    }

    /// Undoes the commit `made`: moves `branch`, or a detached HEAD when it's `None`, back to
    /// `before`, or deletes the branch when `before` is `None`, as it was before its first commit.
    /// Moves nothing, and fails, unless it's still at `made`. The index is left as it is.
    pub fn undo_commit(
        &self,
        made: &str,
        before: Option<&str>,
        branch: Option<&str>,
    ) -> Result<()> {
        const REASON: &str = "git-agent: undo a commit that adds what look like secrets";
        match (branch, before) {
            (Some(branch), Some(before)) => {
                self.git(&["update-ref", "-m", REASON, branch, before, made])
            }
            (None, Some(before)) => self.git(&[
                "update-ref",
                "--no-deref",
                "-m",
                REASON,
                "HEAD",
                before,
                made,
            ]),
            (Some(branch), None) => self.git(&["update-ref", "-m", REASON, "-d", branch, made]),
            (None, None) => bail!("a first commit on a detached HEAD can't be undone"),
        }
        .map(drop)
    }

    /// The commit HEAD is at, or `None` on a branch without commits yet. Fails when git can't
    /// tell which, rather than take the failure for a branch without commits.
    pub fn head_commit(&self) -> Result<Option<String>> {
        if let Some(hash) = self.resolve("HEAD")? {
            return Ok(Some(hash));
        }
        let branch = self
            .head_branch()?
            .context("HEAD names neither a commit nor a branch")?;
        let found = self
            .command(&["show-ref", "--verify", "--quiet", &branch])
            .answer()?;
        if found.is_some() {
            bail!("git couldn't read the commit {branch} is at");
        }
        Ok(None)
    }
}

/// How a `git commit` ended, and the lines it wrote to stdout without their styles: its summary of
/// the commit, or why it made none.
struct CommitRun {
    status: ExitStatus,
    said: Vec<String>,
}

/// Runs `command`, a `git commit`, with `stderr` for git's errors and the hooks' output. git's
/// stdout is a pipe that is read whole, so a reader of git-agent's output that has gone away
/// can't kill git once the commit exists.
fn run_commit(command: Git, stderr: Stdio) -> Result<CommitRun> {
    let output = command.stdout_with_stderr_to(stderr)?;
    let said = String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(without_styles)
        .collect();
    Ok(CommitRun {
        status: output.status,
        said,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::shell_quote;
    use crate::git::test_support::{self, hook, isolated_repo, run};
    use tempfile::TempDir;

    #[test]
    #[cfg(unix)]
    fn leaves_the_quoting_setting_alone_for_commit_hooks() {
        let (dir, repo) = isolated_repo();
        let hooks = dir.path().join("hooks");
        fs::create_dir(&hooks).unwrap();
        let seen = dir.path().join("seen.txt");
        let script = format!(
            "#!/bin/sh\nprintf '%s' \"$GIT_CONFIG_PARAMETERS\" > {}\n",
            shell_quote(&seen.to_string_lossy())
        );
        let hook = hooks.join("pre-commit");
        fs::write(&hook, script).unwrap();
        let executable = std::os::unix::fs::PermissionsExt::from_mode(0o755);
        fs::set_permissions(&hook, executable).unwrap();
        run(dir.path(), &["config", "core.hooksPath", "hooks"]);
        fs::write(dir.path().join("lib.rs"), "fn b() {}\n").unwrap();
        run(dir.path(), &["add", "lib.rs"]);
        repo.commit("change", Scope::Staged, &[], &[]).unwrap();
        assert!(!fs::read_to_string(seen).unwrap().contains("quotePath"));
    }

    /// The `git commit` of `scope` in `repo` with `message`, as `Repo::commit` builds it, in the
    /// C locale, so that git says what the tests expect.
    fn commit_of(repo: &Repo, scope: Scope, message: &str) -> Git {
        let file = repo.git_path("TEST_MESSAGE").unwrap();
        fs::write(&file, format!("{message}\n")).unwrap();
        repo.commit_command(&file, scope, &[], &[])
            .env("LC_ALL", "C")
    }

    /// Runs `command` as `Repo::commit` does, with a pipe for git's stderr that a thread reads as
    /// git writes, so that a hook that prints a lot can't make git wait, and gives how git ended
    /// and what it wrote to stderr.
    fn run_with_output(command: Git) -> (CommitRun, String) {
        let (reader, writer) = std::io::pipe().unwrap();
        let stderr = std::thread::spawn(move || std::io::read_to_string(reader).unwrap());
        let run = run_commit(command, Stdio::from(writer)).unwrap();
        (run, stderr.join().unwrap())
    }

    /// What a hook prints goes to git's stderr, which is the user's, so they see why it stopped
    /// the commit; none of it is taken for git's summary.
    #[cfg(unix)]
    #[test]
    fn leaves_what_a_hook_prints_to_git_s_stderr() {
        let (dir, repo) = isolated_repo();
        let lint = "echo 'lint: to stdout'\necho 'lint: to stderr' >&2\nexit 1\n";
        hook(dir.path(), "pre-commit", lint);
        fs::write(dir.path().join("lib.rs"), "fn b() {}\n").unwrap();

        let (run, stderr) = run_with_output(commit_of(&repo, Scope::Tracked, "feat: b"));

        assert!(!run.status.success());
        assert!(run.said.is_empty(), "{:?}", run.said);
        assert!(
            stderr.contains("lint: to stdout\nlint: to stderr\n"),
            "{stderr}"
        );
    }

    /// git's summary of the commit it made is passed on, line by line, and not left to git's
    /// stdout.
    #[test]
    fn passes_on_git_s_summary_of_the_commit() {
        let (dir, repo) = isolated_repo();
        fs::write(dir.path().join("lib.rs"), "fn b() {}\n").unwrap();

        let (made, stderr) = run_with_output(commit_of(&repo, Scope::Tracked, "feat: b"));

        assert!(made.status.success(), "{}: {stderr}", made.status);
        let short = run(dir.path(), &["rev-parse", "--short", "HEAD"]);
        let counts = " 1 file changed, 1 insertion(+), 1 deletion(-)";
        assert_eq!(
            made.said,
            [
                format!("[main {}] feat: b", short.trim()),
                counts.to_owned()
            ]
        );
    }

    /// With git's colors forced on, what it says about nothing to commit is passed on without
    /// them.
    #[test]
    fn passes_on_what_git_says_without_its_colors() {
        let (dir, repo) = isolated_repo();
        let dir = dir.path();
        run(dir, &["config", "status.showUntrackedFiles", "normal"]);
        run(dir, &["config", "color.status", "always"]);
        fs::write(dir.join("new.txt"), "new\n").unwrap();

        let (run, _) = run_with_output(commit_of(&repo, Scope::Staged, "c"));

        assert!(!run.status.success());
        assert!(
            run.said.iter().any(|line| line == "\tnew.txt"),
            "{:?}",
            run.said
        );
        let said = run.said.join("\n");
        assert!(said.contains("nothing added to commit"), "{said}");
        assert!(!said.contains('\x1b'), "{said}");
    }

    /// With the reader of git's stderr gone, as with `2>&1 | head`, nothing kills git once it has
    /// made the commit, so the commit isn't reported as failed.
    #[test]
    fn commits_when_the_reader_of_git_s_stderr_has_gone_away() {
        let (dir, repo) = isolated_repo();
        fs::write(dir.path().join("lib.rs"), "fn b() {}\n").unwrap();
        let (reader, writer) = std::io::pipe().unwrap();
        drop(reader);

        let command = commit_of(&repo, Scope::Tracked, "feat: b");
        let made = run_commit(command, Stdio::from(writer)).unwrap();

        assert!(made.status.success(), "{}", made.status);
        let subject = run(dir.path(), &["log", "-1", "--format=%s"]);
        assert_eq!(subject.trim(), "feat: b");
    }

    #[test]
    fn failed_commit_keeps_message() {
        let (dir, repo) = isolated_repo();
        fs::write(dir.path().join("lib.rs"), "fn b() {}\n").unwrap();
        let err = repo
            .commit("feat: x", Scope::Tracked, &["--no-such-flag".into()], &[])
            .unwrap_err();
        let saved = repo.git_path("GIT_AGENT_MSG").unwrap();
        assert!(err.to_string().contains("GIT_AGENT_MSG"));
        assert_eq!(fs::read_to_string(saved).unwrap(), "feat: x\n");
    }

    #[test]
    fn commits_tracked_changes_without_a_pointer_it_leaves_out() {
        let (dir, repo, _library, moved) = test_support::with_submodule();
        run(dir.path(), &["config", "submodule.library.ignore", "all"]);
        fs::write(dir.path().join("gone.txt"), "x\n").unwrap();
        run(dir.path(), &["add", "gone.txt"]);
        run(dir.path(), &["commit", "-q", "-m", "add gone"]);
        test_support::move_pointer(dir.path(), &moved);
        fs::write(dir.path().join("lib.rs"), "fn b() {}\n").unwrap();
        fs::remove_file(dir.path().join("gone.txt")).unwrap();
        fs::create_dir(dir.path().join("sub")).unwrap();
        let from_sub = Repo::open(dir.path().join("sub")).unwrap();

        from_sub
            .commit("feat: b", Scope::Tracked, &[], &["library".to_owned()])
            .unwrap();
        assert_eq!(
            repo.changed_between("HEAD~", "HEAD").unwrap(),
            ["gone.txt", "lib.rs"]
        );
        assert_eq!(repo.hidden_changed_pointers().unwrap(), ["library"]);
    }

    /// A repository with a moved submodule pointer under `ignore=all` and an edited lib.rs.
    fn with_a_hidden_pointer() -> (TempDir, Repo, TempDir) {
        let (dir, repo, library, moved) = test_support::with_submodule();
        run(dir.path(), &["config", "submodule.library.ignore", "all"]);
        test_support::move_pointer(dir.path(), &moved);
        fs::write(dir.path().join("lib.rs"), "fn b() {}\n").unwrap();
        (dir, repo, library)
    }

    #[test]
    #[cfg(unix)]
    fn leaving_a_pointer_out_keeps_what_a_formatting_hook_did() {
        let (dir, repo, _library) = with_a_hidden_pointer();
        let hooks = dir.path().join("hooks");
        fs::create_dir(&hooks).unwrap();
        fs::write(
            hooks.join("pre-commit"),
            "#!/bin/sh\nprintf 'fn b() { }\\n' > lib.rs\ngit add lib.rs\n",
        )
        .unwrap();
        let executable = std::os::unix::fs::PermissionsExt::from_mode(0o755);
        fs::set_permissions(hooks.join("pre-commit"), executable).unwrap();
        run(dir.path(), &["config", "core.hooksPath", "hooks"]);

        repo.commit("feat: b", Scope::Tracked, &[], &["library".to_owned()])
            .unwrap();
        assert_eq!(run(dir.path(), &["show", "HEAD:lib.rs"]), "fn b() { }\n");
        assert!(repo.staged_against("HEAD").unwrap().is_empty());
    }

    #[test]
    fn leaving_a_pointer_out_doesnt_commit_an_assume_unchanged_file() {
        let (dir, repo, _library) = with_a_hidden_pointer();
        fs::write(dir.path().join("quiet.txt"), "one\n").unwrap();
        run(dir.path(), &["add", "quiet.txt"]);
        run(dir.path(), &["commit", "-q", "-m", "add quiet"]);
        run(
            dir.path(),
            &["update-index", "--assume-unchanged", "quiet.txt"],
        );
        fs::write(dir.path().join("quiet.txt"), "two\n").unwrap();
        fs::write(dir.path().join("lib.rs"), "fn c() {}\n").unwrap();

        repo.commit("feat: c", Scope::Tracked, &[], &["library".to_owned()])
            .unwrap();
        assert_eq!(run(dir.path(), &["show", "HEAD:quiet.txt"]), "one\n");
        assert_eq!(run(dir.path(), &["show", "HEAD:lib.rs"]), "fn c() {}\n");
    }

    #[test]
    fn commits_the_version_of_a_pointer_the_user_staged_and_not_a_later_one() {
        let (dir, repo, library, moved) = test_support::with_submodule();
        run(dir.path(), &["config", "submodule.library.ignore", "all"]);
        test_support::move_pointer(dir.path(), &moved);
        run(dir.path(), &["add", "library"]);
        run(
            library.path(),
            &["commit", "-q", "--allow-empty", "-m", "three"],
        );
        let later = run(library.path(), &["rev-parse", "HEAD"])
            .trim()
            .to_owned();
        test_support::move_pointer(dir.path(), &later);
        fs::write(dir.path().join("lib.rs"), "fn b() {}\n").unwrap();
        assert_eq!(repo.hidden_changed_pointers().unwrap(), ["library"]);

        repo.commit("feat: b", Scope::Tracked, &[], &["library".to_owned()])
            .unwrap();
        assert_eq!(
            run(dir.path(), &["rev-parse", "HEAD:library"]).trim(),
            moved
        );
        assert_eq!(run(dir.path(), &["show", "HEAD:lib.rs"]), "fn b() {}\n");
        assert_eq!(repo.hidden_changed_pointers().unwrap(), ["library"]);
    }

    /// A branch at an object that's gone, or at one that isn't a commit, isn't one without commits.
    #[test]
    fn fails_on_a_branch_whose_commit_git_cant_read() {
        let (dir, repo) = isolated_repo();
        let blob = run(dir.path(), &["rev-parse", "HEAD:lib.rs"]);
        let branch = dir.path().join(".git/refs/heads/main");
        let error_at = |hash: &str| {
            fs::write(&branch, format!("{hash}\n")).unwrap();
            repo.head_commit().unwrap_err().to_string()
        };

        let gone = error_at(&"f".repeat(40));
        let command = "`git show-ref --verify --quiet refs/heads/main` failed";
        assert!(gone.starts_with(command), "{gone}");
        assert_eq!(
            error_at(blob.trim()),
            "git couldn't read the commit refs/heads/main is at"
        );
    }

    /// An undo moves a branch, or a detached HEAD, back only while it's still at the commit, and
    /// deletes a branch whose first commit it was.
    #[test]
    fn undoes_a_commit_only_while_head_is_at_it() {
        let (dir, repo) = isolated_repo();
        let dir = dir.path();
        let first = run(dir, &["rev-parse", "HEAD"]).trim().to_owned();
        run(dir, &["commit", "-q", "--allow-empty", "-m", "second"]);
        let second = run(dir, &["rev-parse", "HEAD"]).trim().to_owned();
        let branch = Some("refs/heads/main");

        assert!(repo.undo_commit(&first, Some(&first), branch).is_err());
        assert_eq!(run(dir, &["rev-parse", "main"]).trim(), second);
        repo.undo_commit(&second, Some(&first), branch).unwrap();
        assert_eq!(run(dir, &["rev-parse", "main"]).trim(), first);

        run(dir, &["checkout", "-q", "--detach"]);
        run(dir, &["commit", "-q", "--allow-empty", "-m", "detached"]);
        let detached = run(dir, &["rev-parse", "HEAD"]).trim().to_owned();
        repo.undo_commit(&detached, Some(&first), None).unwrap();
        assert_eq!(run(dir, &["rev-parse", "HEAD"]).trim(), first);
        assert_eq!(repo.head_branch().unwrap(), None);

        run(dir, &["checkout", "-q", "--orphan", "fresh"]);
        run(dir, &["commit", "-q", "--allow-empty", "-m", "root"]);
        let root = run(dir, &["rev-parse", "HEAD"]).trim().to_owned();
        assert!(
            repo.undo_commit(&first, None, Some("refs/heads/fresh"))
                .is_err()
        );
        repo.undo_commit(&root, None, Some("refs/heads/fresh"))
            .unwrap();
        assert_eq!(repo.head_commit().unwrap(), None);
        assert_eq!(
            repo.head_branch().unwrap().as_deref(),
            Some("refs/heads/fresh")
        );
    }
}
