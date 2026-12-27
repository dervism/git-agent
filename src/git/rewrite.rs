//! Rewriting commits: a rebase from a todo list of only `pick`, `fixup` and message-amending
//! `exec` lines, run in a temporary worktree so the user's work tree, index and branches are left
//! alone, the git a fold needs, and moving HEAD to the new tip.

use super::failure::{failure, reason};
use super::run::Git;
use super::worktree::TempWorktree;
use super::{Repo, shell_quote};
use anyhow::{Context, Result, anyhow, bail};
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Output;

impl Repo {
    /// Replays the commits from `head` back to `base` (or to the first commit
    /// if `base` is `None`) as the `git rebase -i` list `todo` says, and
    /// returns the new tip. The rebase runs in a temporary worktree without
    /// hooks, so this repository's work tree, index and branches are left alone.
    /// A `todo` that folds commits is refused on a git older than
    /// [`FOLDS_KEEP_MESSAGES`].
    pub fn rewrite(&self, head: &str, base: Option<&str>, todo: &str) -> Result<String> {
        refuse_todo(todo, || self.git(&["version"]))?;
        let todo_path = std::path::absolute(self.git_path("GIT_AGENT_TODO")?)?;
        fs::write(&todo_path, todo)
            .with_context(|| format!("failed to write {}", todo_path.display()))?;
        let result =
            TempWorktree::add(self, head).and_then(|worktree| rebase(&worktree, base, &todo_path));
        let _ = fs::remove_file(&todo_path);
        result
    }

    /// Fails unless this git keeps a folded commit's message as it is
    /// ([`FOLDS_KEEP_MESSAGES`]), so that tidy can refuse before it reads any
    /// commit for the model.
    pub fn refuse_a_git_too_old_to_fold(&self) -> Result<()> {
        refuse_folds_on(&self.git(&["version"])?)
    }

    /// Moves the current branch, or a detached HEAD, from `old` to `new`,
    /// failing if it has moved from `old` meanwhile.
    pub fn move_head(&self, old: &str, new: &str, reason: &str) -> Result<()> {
        let moved = match self.current_branch() {
            Ok(branch) => self.git(&[
                "update-ref",
                "-m",
                reason,
                &format!("refs/heads/{branch}"),
                new,
                old,
            ]),
            Err(_) => self.git(&["update-ref", "-m", reason, "--no-deref", "HEAD", new, old]),
        };
        moved.map(drop)
    }
}

/// Fails on a line of `todo` that tidy doesn't write: anything but `pick`, `fixup` without `-c` or
/// `-C`, and an `exec` that is exactly a line of [`amend_message_line`]. The rebase runs without an editor and keeps
/// messages as they are, so a line that asks git for a message would have it commit its whole
/// template, with the todo's paths in it; and git ends a rebase that a line stops, such as `break`
/// or `edit`, as if it had finished.
fn refuse_todo_lines_tidy_doesnt_write(todo: &str) -> Result<()> {
    let foreign = todo.lines().find(|line| {
        let mut words = line.split_whitespace();
        match (words.next(), words.next()) {
            (None, _) | (Some("pick"), _) => false,
            (Some("exec"), _) => amend_message_path(line).is_none(),
            (Some("fixup"), Some(commit)) => commit.starts_with('-'),
            _ => true,
        }
    });
    match foreign {
        Some(line) => bail!("git-agent won't rebase with the todo line {line:?}"),
        None => Ok(()),
    }
}

/// Fails on a `todo` git-agent won't rebase with: one with a line tidy doesn't write, or one that
/// folds commits on a git whose folds change messages. `version` gives what `git version` prints,
/// and is asked only for a todo whose lines pass and that folds.
fn refuse_todo(todo: &str, version: impl FnOnce() -> Result<String>) -> Result<()> {
    refuse_todo_lines_tidy_doesnt_write(todo)?;
    if folds(todo) {
        refuse_folds_on(&version()?)?;
    }
    Ok(())
}

/// The oldest git whose folds keep the message of the commit they fold into as it is stored.
/// Before 2.31, the last `fixup` of a fold commits with `--cleanup=strip`, whatever
/// `commit.cleanup` says, and drops the message's `#` lines.
const FOLDS_KEEP_MESSAGES: GitVersion = GitVersion {
    major: 2,
    minor: 31,
};

/// A git release by its first two numbers, which are all git-agent compares.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct GitVersion {
    pub(super) major: u32,
    pub(super) minor: u32,
}

impl GitVersion {
    /// The release in what `git version` printed, such as `git version 2.31.8` or
    /// `git version 2.54.0 (Apple Git-157)`, or `None` when it names none.
    pub(super) fn parse(printed: &str) -> Option<Self> {
        let release = printed.trim().strip_prefix("git version ")?;
        let mut numbers = release.split_whitespace().next()?.split('.');
        let major = release_number(numbers.next()?)?;
        let minor = release_number(numbers.next()?)?;
        Some(Self { major, minor })
    }
}

impl fmt::Display for GitVersion {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}.{}", self.major, self.minor)
    }
}

/// A number of a release, in digits only.
fn release_number(text: &str) -> Option<u32> {
    if text.is_empty() || !text.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    text.parse().ok()
}

/// The commands of a rebase's todo that fold a commit into the one before it.
const FOLD_COMMANDS: [&str; 4] = ["fixup", "f", "squash", "s"];

/// Whether `todo` folds a commit into the one before it, by any of [`FOLD_COMMANDS`].
fn folds(todo: &str) -> bool {
    todo.lines().any(|line| {
        line.split_whitespace()
            .next()
            .is_some_and(|command| FOLD_COMMANDS.contains(&command))
    })
}

/// Fails unless `printed`, what `git version` printed, names a git whose folds keep messages
/// whole ([`FOLDS_KEEP_MESSAGES`]).
fn refuse_folds_on(printed: &str) -> Result<()> {
    let shown = printed.trim();
    match GitVersion::parse(printed) {
        Some(version) if version >= FOLDS_KEEP_MESSAGES => Ok(()),
        Some(_) => bail!(
            "git-agent tidies commits only with git {FOLDS_KEEP_MESSAGES} or newer, whose folds \
             keep each message as it is; this is {shown}, so update git first"
        ),
        None => bail!(
            "git-agent couldn't tell which git this is from {shown:?}; it tidies commits only \
             with git {FOLDS_KEEP_MESSAGES} or newer"
        ),
    }
}

/// Runs the interactive rebase in `worktree` with `todo_path` as its list, and returns the new
/// HEAD. Each git command it runs is the worktree's, without hooks and without the variables that
/// tie git-agent to the user's repository, such as `GIT_DIR`, so that the rebase stays in the
/// worktree. A rebase that fails, or stops before the end of the list, is aborted.
fn rebase(worktree: &TempWorktree, base: Option<&str>, todo_path: &Path) -> Result<String> {
    let output = rebase_command(worktree, base, todo_path).captured()?;
    if !output.status.success() {
        abort_rebase(worktree);
        return Err(rebase_failure(&output, |conflicts| {
            format!("moving the commits as planned runs into conflicts:\n  {conflicts}")
        }));
    }
    if rebase_in_progress(worktree)? {
        abort_rebase(worktree);
        bail!("`git rebase` stopped before the end of git-agent's list");
    }
    worktree.head()
}

/// The `git rebase -i` in `worktree` onto `base`, or from the first commit, with the
/// list at `todo_path` in place of the one git writes. It reads the list with `#` for comments and
/// keeps the messages of the commits it makes again as they are stored
/// (`commit.cleanup=verbatim`), which is safe since [`Repo::rewrite`] lets no line through that
/// asks git for a message.
fn rebase_command(worktree: &TempWorktree, base: Option<&str>, todo_path: &Path) -> Git {
    let command = worktree.git_in_foreground(&[
        "-c",
        "rebase.updateRefs=false",
        "-c",
        "rebase.missingCommitsCheck=error",
        "-c",
        "core.commentChar=#",
        "-c",
        "commit.cleanup=verbatim",
        "rebase",
        "--interactive",
        "--empty=keep",
        base.unwrap_or("--root"),
    ]);
    // The "editor" puts git-agent's list in place of the one git wrote.
    let editor = format!("cp {}", shell_quote(&todo_path.to_string_lossy()));
    command
        .env("GIT_SEQUENCE_EDITOR", editor)
        .env("GIT_EDITOR", "true")
}

/// Ends the rebase in progress in `worktree`, if there is one, as it was before.
fn abort_rebase(worktree: &TempWorktree) {
    let _ = worktree
        .git_in_foreground(&["rebase", "--abort"])
        .captured();
}

/// Why the rebase whose `output` this is failed: the conflicts it ran into, a line each, as
/// `on_conflicts` tells of them, or git's error.
pub(super) fn rebase_failure(
    output: &Output,
    on_conflicts: impl FnOnce(&str) -> String,
) -> anyhow::Error {
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let conflicts: Vec<&str> = stdout
        .lines()
        .chain(stderr.lines())
        .filter(|line| line.starts_with("CONFLICT"))
        .collect();
    if conflicts.is_empty() {
        anyhow!(failure(&["rebase"], &reason(output.status, &output.stderr)))
    } else {
        anyhow!(on_conflicts(&conflicts.join("\n  ")))
    }
}

/// Whether a rebase is still in progress in `worktree`, as one is after a line that stops it,
/// though git exits as if it had finished.
fn rebase_in_progress(worktree: &TempWorktree) -> Result<bool> {
    Ok(worktree.git_path("rebase-merge")?.exists())
}

/// The start of the rebase todo line that gives the commit just made a new message from a file.
const AMEND_MESSAGE: &str =
    "exec git commit --amend --quiet --no-verify --allow-empty --cleanup=whitespace --file";

/// The rebase todo line that gives the commit just made the message in the file at `path`, as
/// written apart from whitespace.
pub fn amend_message_line(path: &Path) -> String {
    format!("{AMEND_MESSAGE} {}", shell_quote(&path.to_string_lossy()))
}

/// The path of the message file in `line`, if `line` is exactly what [`amend_message_line`] writes
/// for it: the shell then reads the path as one word, and nothing runs after it.
fn amend_message_path(line: &str) -> Option<PathBuf> {
    let quoted = line.strip_prefix(AMEND_MESSAGE)?.strip_prefix(' ')?;
    let inside = quoted.strip_prefix('\'')?.strip_suffix('\'')?;
    let path = PathBuf::from(inside.replace(r"'\''", "'"));
    (amend_message_line(&path) == line).then_some(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::test_support::{self, add_remote, git_is_at_least, isolated_repo, run};
    use crate::git::{NO_HOOKS, Scope};
    use std::cell::Cell;
    use std::process::Command;

    #[test]
    fn rewrites_commits_without_touching_the_work_tree() {
        let (dir, repo) = isolated_repo();
        let _remote = add_remote(&repo);
        let write = |name: &str, content: &str| fs::write(dir.path().join(name), content).unwrap();
        write("lib.rs", "fn a() {}\nfn b() {}\n");
        repo.commit("feat: add b", Scope::Tracked, &[], &[])
            .unwrap();
        write("notes.md", "notes\n");
        repo.stage_all_except(&[]).unwrap();
        repo.commit("wip", Scope::Staged, &[], &[]).unwrap();
        write("lib.rs", "fn a() {}\nfn b() { }\n");
        repo.commit("fix typo", Scope::Tracked, &[], &[]).unwrap();
        // Uncommitted work that the rewrite must leave alone.
        write("lib.rs", "fn a() {}\nfn b() { }\nfn c() {}\n");
        write("draft.txt", "draft\n");

        let unpushed = repo.unpushed().unwrap();
        assert_eq!(unpushed.len(), 3);
        assert_eq!(repo.commits_after("HEAD~3").unwrap(), unpushed);
        assert!(repo.has_remotes().unwrap());
        assert!(!repo.has_merges("HEAD~3..HEAD").unwrap());
        let old = repo.resolve("HEAD").unwrap().unwrap();
        let base = repo.resolve("HEAD~3").unwrap().unwrap();

        let message = std::path::absolute(dir.path().join("message.txt")).unwrap();
        fs::write(&message, "docs: add notes\n").unwrap();
        let todo = format!(
            "pick {} feat: add b\nfixup {} fix typo\npick {} wip\n{}\n",
            unpushed[0],
            unpushed[2],
            unpushed[1],
            amend_message_line(&message)
        );
        let new = repo.rewrite(&old, Some(&base), &todo).unwrap();
        assert_eq!(repo.tree(&new).unwrap(), repo.tree(&old).unwrap());
        // Nothing moved yet.
        assert_eq!(repo.resolve("HEAD").unwrap().unwrap(), old);
        repo.move_head(&old, &new, "git-agent tidy").unwrap();
        let log = repo.git(&["log", "--format=%s", "-3"]).unwrap();
        assert_eq!(log, "docs: add notes\nfeat: add b\ninit\n");
        assert!(repo.has_uncommitted_changes().unwrap());
        assert_eq!(
            fs::read_to_string(dir.path().join("lib.rs")).unwrap(),
            "fn a() {}\nfn b() { }\nfn c() {}\n"
        );
        assert!(dir.path().join("draft.txt").exists());
        assert!(repo.git(&["worktree", "list"]).unwrap().lines().count() == 1);
        // A stale `old` doesn't move the branch.
        assert!(repo.move_head(&old, &new, "again").is_err());

        // A plan that conflicts leaves everything as it was: renaming c
        // before adding it can't work.
        let head = repo.resolve("HEAD").unwrap().unwrap();
        repo.commit("feat: c", Scope::Tracked, &[], &[]).unwrap();
        write("lib.rs", "fn a() {}\nfn b() { }\nfn c2() {}\n");
        repo.commit("refactor: rename c", Scope::Tracked, &[], &[])
            .unwrap();
        let commits = repo.commits_after(&head).unwrap();
        let tip = repo.resolve("HEAD").unwrap().unwrap();
        let swapped = format!("pick {}\npick {}\n", commits[1], commits[0]);
        let err = repo.rewrite(&tip, Some(&head), &swapped).unwrap_err();
        assert!(err.to_string().contains("conflicts"), "{err}");
        assert_eq!(repo.resolve("HEAD").unwrap().unwrap(), tip);
        assert!(repo.git(&["worktree", "list"]).unwrap().lines().count() == 1);
    }

    /// The rebase reads git-agent's todo with `#` for comments, whatever `core.commentChar` says,
    /// so a line that starts with the user's comment character still runs.
    #[test]
    fn rewrites_whatever_comment_character_the_user_set() {
        let (dir, repo) = isolated_repo();
        let dir = dir.path();
        let base = repo.resolve("HEAD").unwrap().unwrap();
        fs::write(dir.join("a.rs"), "fn a() {}\n").unwrap();
        run(dir, &["add", "a.rs"]);
        run(dir, &["commit", "-q", "-m", "wip"]);
        let old = repo.resolve("HEAD").unwrap().unwrap();
        let message = std::path::absolute(dir.join("message.txt")).unwrap();
        fs::write(&message, "feat: add a\n").unwrap();
        let todo = format!("pick {old} wip\n{}\n", amend_message_line(&message));

        for comment in ["e", "p"] {
            run(dir, &["config", "core.commentChar", comment]);
            let new = repo.rewrite(&old, Some(&base), &todo).unwrap();
            let subject = repo.git(&["log", "--format=%s", "-1", &new]).unwrap();
            assert_eq!(subject, "feat: add a\n", "{comment}");
        }
        run(dir, &["config", "--unset", "core.commentChar"]);
        run(dir, &["config", "core.commentString", "e"]);
        let new = repo.rewrite(&old, Some(&base), &todo).unwrap();
        let subject = repo.git(&["log", "--format=%s", "-1", &new]).unwrap();
        assert_eq!(subject, "feat: add a\n", "commentString");
    }

    /// A todo line that would have git ask for a message is refused before the rebase runs.
    #[test]
    fn refuses_a_todo_line_tidy_doesnt_write() {
        let (dir, repo) = isolated_repo();
        let head = repo.resolve("HEAD").unwrap().unwrap();
        let message = dir.path().join("message.txt");
        let asking = [
            format!("squash {head} x"),
            format!("s {head} x"),
            format!("\tsquash {head} x"),
            format!("reword {head} x"),
            format!("fixup -c {head} x"),
            format!("fixup -C {head} x"),
            format!("f -c {head} x"),
            format!("fixup\t-c {head} x"),
            format!("fixup -c{head} x"),
            format!(" fixup -c {head} x"),
            format!("edit {head} x"),
            "fixup".to_owned(),
            "break".to_owned(),
            "exec true".to_owned(),
            "exec git commit --amend --allow-empty".to_owned(),
            format!("exec {}", amend_message_line(&message)),
            format!("{} && touch pwned", amend_message_line(&message)),
            "# a comment".to_owned(),
        ];
        for line in asking {
            let todo = format!("pick {head} x\n{line}\n");
            let error = repo.rewrite(&head, None, &todo).unwrap_err().to_string();
            assert!(error.contains("won't rebase"), "{line}: {error}");
        }
        let fine = format!(
            "pick {head} x\n\nfixup {head} y\n{}\n",
            amend_message_line(&message)
        );
        assert!(refuse_todo_lines_tidy_doesnt_write(&fine).is_ok());
    }

    /// A release is read from what `git version` prints on each platform, by its first two
    /// numbers, and nothing else passes for one.
    #[test]
    fn reads_the_release_git_version_prints() {
        let cases = [
            ("git version 2.31.8", Some((2, 31))),
            ("git version 2.31.8\n", Some((2, 31))),
            ("git version 2.54.0 (Apple Git-157)", Some((2, 54))),
            ("git version 2.44.0.windows.1", Some((2, 44))),
            ("git version 2.30.2", Some((2, 30))),
            ("git version 3.0", Some((3, 0))),
            ("git version 10.1.0-rc0", Some((10, 1))),
            ("git version 2.32.0-rc1", Some((2, 32))),
            ("  git version 2.26.0  ", Some((2, 26))),
            ("git version 2", None),
            ("git version 2.", None),
            ("git version .31", None),
            ("git version 2.x.1", None),
            ("git version +2.31", None),
            ("git version 2.-31", None),
            ("git version 99999999999.1", None),
            ("version 2.31.8", None),
            ("git version", None),
            ("", None),
        ];
        for (printed, expected) in cases {
            let read = GitVersion::parse(printed).map(|version| (version.major, version.minor));
            assert_eq!(read, expected, "{printed:?}");
        }
    }

    /// Releases compare by their major number first, so 3.0 is newer than 2.31 and 2.4 older.
    #[test]
    fn orders_releases_by_their_numbers() {
        let release = |major, minor| GitVersion { major, minor };
        assert!(release(2, 30) < FOLDS_KEEP_MESSAGES);
        assert!(release(2, 4) < FOLDS_KEEP_MESSAGES);
        assert!(release(1, 99) < FOLDS_KEEP_MESSAGES);
        assert_eq!(release(2, 31), FOLDS_KEEP_MESSAGES);
        assert_eq!(FOLDS_KEEP_MESSAGES.to_string(), "2.31");
        assert_eq!(release(10, 0).to_string(), "10.0");
        assert!(release(2, 32) > FOLDS_KEEP_MESSAGES);
        assert!(release(3, 0) > FOLDS_KEEP_MESSAGES);
    }

    /// A `fixup` or `squash` line folds, by its name or its letter. A `pick` of a commit whose
    /// subject says fixup doesn't, nor a comment, nor a word that only starts like one.
    #[test]
    fn tells_a_todo_that_folds() {
        let folding = [
            "pick a x\nfixup b y\n",
            " fixup b y",
            "pick a x\n\tfixup b y",
            "f b y",
            "squash b y",
            "pick a x\ns b y\n",
        ];
        for todo in folding {
            assert!(folds(todo), "{todo:?}");
        }
        let not_folding = [
            "",
            "pick a fixup the typo\n",
            "# fixup b y\n",
            "pick a x\nexec git commit --amend\n",
            "fixups b y",
            "sq b y",
            "pick a x\nexec f\n",
        ];
        for todo in not_folding {
            assert!(!folds(todo), "{todo:?}");
        }
    }

    /// git 2.31 and newer fold; an older git, or one whose release can't be read, is refused
    /// with the version it printed.
    #[test]
    fn refuses_to_fold_with_a_git_older_than_2_31() {
        for printed in [
            "git version 2.31.0",
            "git version 2.31.8\n",
            "git version 2.54.0 (Apple Git-157)",
            "git version 3.0.0",
        ] {
            assert!(refuse_folds_on(printed).is_ok(), "{printed:?}");
        }
        for printed in [
            "git version 2.30.2",
            "git version 2.26.0",
            "git version 1.9.5",
        ] {
            let error = refuse_folds_on(printed).unwrap_err().to_string();
            assert!(
                error.contains("2.31 or newer") && error.contains(printed),
                "{error}"
            );
        }
        for printed in ["", "git version 2", "something else\n"] {
            let error = refuse_folds_on(printed).unwrap_err().to_string();
            assert!(
                error.contains("couldn't tell") && error.contains("2.31 or newer"),
                "{error}"
            );
        }
    }

    /// The version is asked only for a todo whose lines pass and that folds, and an old git, an
    /// unreadable version or a failure to ask refuses the todo.
    #[test]
    fn asks_for_git_s_version_only_to_fold() {
        let asked = Cell::new(0);
        let answer = |printed: &str| {
            let printed = printed.to_owned();
            let asked = &asked;
            move || {
                asked.set(asked.get() + 1);
                Ok::<_, anyhow::Error>(printed)
            }
        };
        let folding = "pick a x\nfixup b y\n";

        assert!(refuse_todo("pick a x\npick b y\n", answer("git version 2.30.2")).is_ok());
        assert!(refuse_todo("break\nfixup b y\n", answer("git version 2.54.0")).is_err());
        assert_eq!(asked.get(), 0);

        assert!(refuse_todo(folding, answer("git version 2.54.0")).is_ok());
        assert_eq!(asked.get(), 1);
        let old = refuse_todo(folding, answer("git version 2.30.2")).unwrap_err();
        assert!(
            old.to_string().contains("this is git version 2.30.2"),
            "{old}"
        );
        let unread = refuse_todo(folding, answer("")).unwrap_err();
        assert!(unread.to_string().contains("couldn't tell"), "{unread}");
        assert_eq!(asked.get(), 3);

        let failed = refuse_todo(folding, || Err(anyhow!("`git version` failed"))).unwrap_err();
        assert!(
            failed.to_string().contains("`git version` failed"),
            "{failed}"
        );
    }

    /// The tests' helper reads the release of the git they run: that release and every older one,
    /// down to the oldest git-agent supports, and no newer one.
    #[test]
    fn tells_the_release_of_the_git_the_tests_run() {
        let (_dir, repo) = isolated_repo();
        let printed = repo.git(&["version"]).unwrap();
        let own = GitVersion::parse(&printed).unwrap();
        assert!(git_is_at_least(own.major, own.minor), "{printed}");
        assert!(git_is_at_least(own.major, 0), "{printed}");
        assert!(
            git_is_at_least(FOLDS_KEEP_MESSAGES.major, FOLDS_KEEP_MESSAGES.minor),
            "{printed}"
        );
        assert!(!git_is_at_least(own.major, own.minor + 1), "{printed}");
        assert!(!git_is_at_least(own.major + 1, 0), "{printed}");
    }

    /// The git the tests run folds, so a rewrite with a `fixup` line still goes through it.
    #[test]
    fn the_git_the_tests_run_folds() {
        let (_dir, repo) = isolated_repo();
        let printed = repo.git(&["version"]).unwrap();
        assert!(refuse_folds_on(&printed).is_ok(), "{printed}");
        assert!(repo.refuse_a_git_too_old_to_fold().is_ok());
    }

    /// An `exec` line passes only when it is exactly the amend line of one path, so nothing can
    /// run after the path; a path with quotes and spaces is read back whole.
    #[test]
    fn reads_the_message_path_only_from_an_exact_amend_line() {
        let tails = [
            "'/p'; touch pwned",
            "'/p' && touch pwned",
            "$(touch pwned)",
            "/p",
            "'/p",
            "'/p' more",
            "'/p''",
        ];
        for tail in tails {
            let line = format!("{AMEND_MESSAGE} {tail}");
            assert_eq!(amend_message_path(&line), None, "{tail}");
        }
        for path in ["/tmp/it's a dir/m.txt", "/tmp/'", "/plain/m.txt", ""] {
            let line = amend_message_line(Path::new(path));
            assert_eq!(
                amend_message_path(&line),
                Some(PathBuf::from(path)),
                "{path}"
            );
        }
    }

    /// A message file whose path holds a quote and a space still rewords the commit.
    #[test]
    fn rewords_with_a_message_whose_path_has_a_quote_and_a_space() {
        let (dir, repo) = isolated_repo();
        let dir = dir.path();
        let base = repo.resolve("HEAD").unwrap().unwrap();
        fs::write(dir.join("a.rs"), "fn a() {}\n").unwrap();
        run(dir, &["add", "a.rs"]);
        run(dir, &["commit", "-q", "-m", "wip"]);
        let old = repo.resolve("HEAD").unwrap().unwrap();
        let folder = std::path::absolute(dir.join("it's a folder")).unwrap();
        fs::create_dir(&folder).unwrap();
        let message = folder.join("message.txt");
        fs::write(&message, "feat: add a\n").unwrap();
        let todo = format!("pick {old} wip\n{}\n", amend_message_line(&message));

        let new = repo.rewrite(&old, Some(&base), &todo).unwrap();

        let subject = repo.git(&["log", "--format=%s", "-1", &new]).unwrap();
        assert_eq!(subject, "feat: add a\n");
    }

    /// A rebase that a line stops, though git exits as if it had finished, fails and is aborted,
    /// leaving the branch as it was.
    #[test]
    fn fails_a_rebase_that_stops_before_the_end_of_the_list() {
        let (dir, repo) = isolated_repo();
        let dir = dir.path();
        let base = repo.resolve("HEAD").unwrap().unwrap();
        for file in ["a.rs", "b.rs"] {
            fs::write(dir.join(file), "// a file\n").unwrap();
            run(dir, &["add", file]);
            run(dir, &["commit", "-q", "-m", &format!("add {file}")]);
        }
        let head = repo.resolve("HEAD").unwrap().unwrap();
        let first = repo.resolve("HEAD~1").unwrap().unwrap();
        let todo = dir.join(".git/stopping-todo");
        fs::write(&todo, format!("pick {first} a\nbreak\npick {head} b\n")).unwrap();

        let worktree = TempWorktree::add(&repo, &head).unwrap();

        let error = rebase(&worktree, Some(&base), &todo)
            .unwrap_err()
            .to_string();

        assert!(error.contains("stopped before the end"), "{error}");
        assert!(!rebase_in_progress(&worktree).unwrap());
        assert_eq!(worktree.head().unwrap(), head);
        assert_eq!(repo.resolve("HEAD").unwrap().unwrap(), head);
    }

    /// A failed rebase tells of its conflicts, on whichever stream git named them, and otherwise
    /// says what git said.
    #[cfg(unix)]
    #[test]
    fn tells_a_rebases_conflicts_from_its_other_failures() {
        let failed = |stdout: &str, stderr: &str| {
            let output = Output {
                status: std::os::unix::process::ExitStatusExt::from_raw(1 << 8),
                stdout: stdout.into(),
                stderr: stderr.into(),
            };
            rebase_failure(&output, |conflicts| format!("conflicts: {conflicts}")).to_string()
        };

        assert_eq!(
            failed(
                "Rebasing (1/2)\nCONFLICT (content): a\n",
                "CONFLICT b\nhint: c\n"
            ),
            "conflicts: CONFLICT (content): a\n  CONFLICT b"
        );
        assert_eq!(
            failed("Rebasing (1/2)\n", "fatal: no such commit\n"),
            "`git rebase` failed: fatal: no such commit"
        );
        assert_eq!(failed("", ""), "`git rebase` failed: exit status: 1");
    }

    /// The rebase's git runs in its checkout without hooks, whatever `GIT_DIR`, `GIT_WORK_TREE` and
    /// `GIT_INDEX_FILE` say, and with the settings the user gave as `git -c`.
    #[test]
    fn rebases_without_the_variables_of_the_users_repository() {
        let (dir, repo) = isolated_repo();
        let worktree = TempWorktree::add(&repo, "HEAD").unwrap();
        let command = rebase_command(&worktree, None, &dir.path().join("todo"));
        test_support::assert_runs_apart_in(&worktree, command.inner());
        let args: Vec<_> = command.inner().get_args().collect();
        assert_eq!(args[..2], ["-c", NO_HOOKS]);
        assert_eq!(args.last().unwrap().to_str(), Some("--root"));
    }

    const REWRITE_HELPER: &str = "GIT_AGENT_TEST_REWRITE_HELPER";

    /// The run of `rewrites_in_its_worktree_with_git_dir_and_work_tree_set`, in a process that has
    /// `GIT_DIR` and `GIT_WORK_TREE` set. Does nothing without its variable, which names the
    /// repository.
    #[test]
    #[ignore = "run by rewrites_in_its_worktree_with_git_dir_and_work_tree_set"]
    fn rewrite_helper() {
        let Some(dir) = std::env::var_os(REWRITE_HELPER) else {
            return;
        };
        let repo = Repo::open(PathBuf::from(dir)).unwrap();
        let head = repo.resolve("HEAD").unwrap().unwrap();
        let first = repo.resolve("HEAD~1").unwrap().unwrap();
        let base = repo.resolve("HEAD~2").unwrap().unwrap();
        let todo = format!("pick {first} one\nfixup {head} two\n");
        let rewritten = repo.rewrite(&head, Some(&base), &todo).unwrap();
        assert_ne!(rewritten, head);

        let worktree = TempWorktree::add(&repo, &head).unwrap();
        let stopping = worktree.folder().join("stopping-todo");
        fs::write(&stopping, format!("pick {first} a\nbreak\npick {head} b\n")).unwrap();
        let error = rebase(&worktree, Some(&base), &stopping).unwrap_err();
        assert!(
            error.to_string().contains("stopped before the end"),
            "{error}"
        );
        assert!(!rebase_in_progress(&worktree).unwrap());
        assert_eq!(worktree.head().unwrap(), head);
    }

    /// `git --git-dir=… --work-tree=… agent tidy`, as a bare repository of dotfiles is used, runs
    /// git-agent with `GIT_DIR` and `GIT_WORK_TREE` set. The rewrite runs in the temporary
    /// worktree whatever they say, and a rebase that stops is ended there. A setting given as
    /// `git -c` gives it reaches the rebase: here the repository signs its commits with a program
    /// that always fails, and the process turns signing off. The variables only reach the code
    /// through the process, so this runs `rewrite_helper` in a copy of the test binary, which
    /// Gatekeeper on macOS can stall at its start; CI runs it on Linux.
    #[test]
    #[cfg_attr(
        target_os = "macos",
        ignore = "starts a copy of the test binary, which Gatekeeper on macOS can stall"
    )]
    fn rewrites_in_its_worktree_with_git_dir_and_work_tree_set() {
        let (dir, repo) = isolated_repo();
        let dir = dir.path();
        for file in ["a.rs", "b.rs"] {
            fs::write(dir.join(file), "// a file\n").unwrap();
            run(dir, &["add", file]);
            run(dir, &["commit", "-q", "-m", &format!("add {file}")]);
        }
        run(dir, &["config", "commit.gpgsign", "true"]);
        run(dir, &["config", "gpg.program", "false"]);
        let tip = repo.resolve("HEAD").unwrap().unwrap();
        let status = run(dir, &["status", "--porcelain"]);

        let output = Command::new(std::env::current_exe().unwrap())
            .args([
                "--ignored",
                "--exact",
                "--nocapture",
                "git::rewrite::tests::rewrite_helper",
            ])
            .env(REWRITE_HELPER, dir)
            .env("GIT_DIR", dir.join(".git"))
            .env("GIT_WORK_TREE", dir)
            .env("GIT_CONFIG_PARAMETERS", "'commit.gpgsign=false'")
            .output()
            .unwrap();

        let text = String::from_utf8_lossy(&output.stdout);
        let errors = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{text}\n{errors}");
        assert!(text.contains("1 passed"), "{text}");
        assert_eq!(repo.resolve("HEAD").unwrap().unwrap(), tip);
        assert_eq!(run(dir, &["status", "--porcelain"]), status);
        assert!(!repo.git_path("rebase-merge").unwrap().exists());
    }

    /// The rebase keeps every line of the messages it re-creates or rewords, whatever
    /// `commit.cleanup` and the comment character say: a body line such as `#5` stays.
    #[test]
    fn keeps_every_line_of_the_messages_it_rewrites() {
        let (dir, repo) = isolated_repo();
        let dir = dir.path();
        let base = repo.resolve("HEAD").unwrap().unwrap();
        let commit = |file: &str, message: &str| {
            fs::write(dir.join(file), format!("{file}\n")).unwrap();
            run(dir, &["add", file]);
            run(dir, &["commit", "-q", "--cleanup=verbatim", "-m", message]);
            repo.resolve("HEAD").unwrap().unwrap()
        };
        let a = commit("a.rs", "feat: add a\n\n#5 is the issue");
        let b = commit("b.rs", "fix: add b");
        let c = commit("c.rs", "feat: add c\n\n#6 stays too");
        let d = commit("d.rs", "wip");
        run(dir, &["config", "core.commentChar", ";"]);
        run(dir, &["config", "commit.cleanup", "strip"]);
        let message = std::path::absolute(dir.join("message.txt")).unwrap();
        fs::write(&message, "feat: add d\n\n#7 is kept\n").unwrap();
        let todo = format!(
            "pick {a} feat: add a\nfixup {b} fix: add b\npick {c} feat: add c\npick {d} wip\n{}\n",
            amend_message_line(&message)
        );

        let new = repo.rewrite(&d, Some(&base), &todo).unwrap();

        let messages = run(dir, &["log", "--format=%B", &format!("{base}..{new}")]);
        for line in ["#5 is the issue", "#6 stays too", "#7 is kept"] {
            assert!(messages.contains(line), "{line}: {messages}");
        }
    }

    /// A todo that leaves a commit out fails, rather than drop the commit while the tree stays
    /// the same.
    #[test]
    fn refuses_a_rewrite_that_leaves_a_commit_out() {
        let (dir, repo) = isolated_repo();
        let base = repo.resolve("HEAD").unwrap().unwrap();
        run(
            dir.path(),
            &["commit", "-q", "--allow-empty", "-m", "empty"],
        );
        fs::write(dir.path().join("lib.rs"), "fn b() {}\n").unwrap();
        run(dir.path(), &["commit", "-q", "-am", "feat: b"]);
        let commits = repo.commits_after(&base).unwrap();
        let tip = repo.resolve("HEAD").unwrap().unwrap();

        let todo = format!("pick {} feat: b\n", commits[1]);
        let error = repo.rewrite(&tip, Some(&base), &todo).unwrap_err();

        assert!(error.to_string().contains("rebase"), "{error}");
        assert_eq!(repo.resolve("HEAD").unwrap().unwrap(), tip);
        assert_eq!(repo.git(&["worktree", "list"]).unwrap().lines().count(), 1);
        let whole = format!("pick {}\npick {}\n", commits[0], commits[1]);
        assert!(repo.rewrite(&tip, Some(&base), &whole).is_ok());
    }
}
