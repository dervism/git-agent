//! What a commit or a push publishes, read for the secret checks: the changes a commit would
//! record, and the commits a push sends with their patches, whatever the user's settings say.

use super::Repo;
use super::commit_id::object_hash;
use super::diff::Scope;
use super::log::LogMarks;
use super::run::{Git, readable};
use crate::temp::PrivateDir;
use anyhow::{Context, Result};
use std::fs;
use std::io::BufRead;

/// How a read for the secret checks prints: a blank context line as git prints it by default, so
/// that line numbers come out right, and git's default size above which a file counts as binary.
const PUBLISHED_SETTINGS: [&str; 4] = [
    "-c",
    "diff.suppressBlankEmpty=false",
    "-c",
    "core.bigFileThreshold=512m",
];

impl Repo {
    /// git with `args` for a read for the secret checks, of history as it is stored.
    pub(super) fn published_command(&self, args: &[&str]) -> Git {
        self.stored_command(&readable(&PUBLISHED_SETTINGS), args)
    }

    /// Runs a read for the secret checks, as [`Repo::published_command`] sets it up, and gives
    /// `read` git's output as git writes it, so that none of it is held whole.
    fn stream_published<T>(
        &self,
        args: &[&str],
        read: impl FnOnce(&mut dyn BufRead) -> Result<T>,
    ) -> Result<T> {
        self.published_command(args).stream(None, read)
    }

    /// What a commit in `scope` will hold, read for the secret checks rather than for the
    /// model: every file, whatever `exclude` says, with git's settings that change a diff
    /// pinned. The Tracked scope is staged first in a private copy of the index, as
    /// `git commit --all` stages it, so what's staged meanwhile is read too, a clean filter
    /// applies as it will at the commit, and every new blob exists. `read` is given the diff as
    /// git writes it.
    pub fn changes_to_publish<T>(
        &self,
        scope: Scope,
        read: impl FnOnce(&mut dyn BufRead) -> Result<T>,
    ) -> Result<T> {
        let mut args = vec!["diff", "--cached"];
        args.extend(PUBLISHED_DIFF);
        args.extend(["--", ":/"]);
        match scope {
            Scope::Staged => self.stream_published(&args, read),
            Scope::Tracked => {
                let folder = PrivateDir::create("check")?;
                self.staged_as_commit_all(&folder)?
                    .stream_published(&args, read)
            }
        }
    }

    /// This repository with a copy of its index in `folder`, where every change to a tracked
    /// file is staged, as `git commit --all` stages them. That writes the blobs the commit
    /// would write.
    fn staged_as_commit_all(&self, folder: &PrivateDir) -> Result<Repo> {
        let index = folder.path().join("index");
        let real = self.git_path("index")?;
        if real.exists() {
            fs::copy(&real, &index)
                .with_context(|| format!("failed to copy the index {}", real.display()))?;
        }
        let staged = self.with_index(index).without_hooks();
        staged.git(&["add", "--update", "--", ":/"])?;
        Ok(staged)
    }

    /// The commits `range` (`git log` arguments) publishes, with their patches, read for the
    /// secret checks: every commit and every file, what a merge adds itself, and the root
    /// commit's diff, whatever the user's settings, replacements and grafts say. `read` is given
    /// the log as git writes it, in [`LogMarks::stream_format`], with the marks to read it by.
    pub fn published_commits<T>(
        &self,
        range: &[&str],
        read: impl FnOnce(&mut dyn BufRead, &LogMarks) -> Result<T>,
    ) -> Result<T> {
        self.published_log(range, None, read)
    }

    /// The commits a push of `commit` publishes, read as [`Repo::published_commits`] reads a
    /// range: `commit` and its history, but none of the commits `published` names, the branches
    /// the destination has, nor their history. git takes them on its standard input, so a remote
    /// with many branches can't make the command too long.
    pub fn outgoing_commits<T>(
        &self,
        commit: &str,
        published: &[String],
        read: impl FnOnce(&mut dyn BufRead, &LogMarks) -> Result<T>,
    ) -> Result<T> {
        let mut revisions = format!("{}\n", object_hash(commit)?);
        for tip in published {
            revisions.push_str(&format!("^{}\n", object_hash(tip)?));
        }
        self.published_log(&["--stdin"], Some(revisions.as_bytes()), read)
    }

    /// The log of [`Repo::published_commits`] for `revisions`, with `input` on git's stdin.
    pub(super) fn published_log<T>(
        &self,
        revisions: &[&str],
        input: Option<&[u8]>,
        read: impl FnOnce(&mut dyn BufRead, &LogMarks) -> Result<T>,
    ) -> Result<T> {
        let marks = LogMarks::new();
        let format = marks.stream_format();
        let mut args = vec![
            "log",
            "--patch",
            "--cc",
            "--root",
            "--no-show-signature",
            &format,
        ];
        args.extend(PUBLISHED_DIFF);
        args.extend_from_slice(revisions);
        args.push("--");
        self.published_command(&args)
            .stream(input, |output| read(output, &marks))
    }
}

/// The options of a diff read for the secret checks: no textconv, a submodule as the commit it
/// points to, and the settings that change
/// what a diff shows pinned to git's defaults.
const PUBLISHED_DIFF: [&str; 10] = [
    "--no-color",
    "--no-ext-diff",
    "--no-textconv",
    "--irreversible-delete",
    "--find-renames",
    "--unified=3",
    "--full-index",
    "--src-prefix=a/",
    "--dst-prefix=b/",
    "--submodule=short",
];

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::LogLine;
    #[cfg(unix)]
    use crate::git::test_support::hook;
    use crate::git::test_support::{isolated_repo, run};
    use std::io;

    /// The published commits go to git on its standard input, so there can be more of them than a
    /// command line can hold.
    #[test]
    fn reads_the_outgoing_commits_past_any_number_of_published_ones() {
        let (dir, repo) = isolated_repo();
        let first = repo.head_commit().unwrap().unwrap();
        fs::write(dir.path().join("lib.rs"), "fn b() {}\n").unwrap();
        run(dir.path(), &["commit", "-q", "-am", "feat: b"]);
        let second = repo.head_commit().unwrap().unwrap();
        let published = vec![first; 50_000];

        let count = repo
            .outgoing_commits(&second, &published, |output, marks| {
                let lines = output.split(b'\n').collect::<io::Result<Vec<_>>>()?;
                let commits = lines
                    .iter()
                    .filter(|line| matches!(marks.line(line), Ok(LogLine::Commit(_))));
                Ok(commits.count())
            })
            .unwrap();

        assert_eq!(count, 1);
    }

    /// What `git commit --all` would commit is staged in a private copy of the index with the
    /// user's hooks off: a hook that watches the index sees only the real one, which stays as it
    /// was.
    #[cfg(unix)]
    #[test]
    fn stages_what_a_commit_with_all_holds_without_the_users_hooks() {
        let (dir, repo) = isolated_repo();
        let script = "printf '%s\\n' \"${GIT_INDEX_FILE:-index}\" >> .git/indexes-seen\n";
        hook(dir.path(), "post-index-change", script);
        fs::write(dir.path().join("lib.rs"), "fn b() {}\n").unwrap();

        let diff = repo
            .changes_to_publish(Scope::Tracked, |diff| {
                let mut text = String::new();
                diff.read_to_string(&mut text)?;
                Ok(text)
            })
            .unwrap();
        let staged = run(dir.path(), &["diff", "--cached", "--name-only"]);
        run(dir.path(), &["add", "lib.rs"]);

        assert!(diff.contains("+fn b() {}"), "{diff}");
        assert_eq!(staged, "");
        let seen = fs::read_to_string(dir.path().join(".git/indexes-seen")).unwrap();
        assert!(!seen.is_empty(), "the hook never ran");
        assert!(seen.lines().all(|index| index == "index"), "{seen}");
    }
}
