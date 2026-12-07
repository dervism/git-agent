//! The wrapper around the `git` command line. `Repo` opens a repository and sets what each git
//! runs with: the index, the hooks and the attributes. The modules below hold what git-agent does
//! with git, one capability each, and this file the settings, pathspecs and revisions they share.

mod blame;
pub mod blob;
mod branches;
mod commit;
mod commit_id;
pub mod diff;
mod editor;
mod failure;
mod index;
mod log;
pub mod lossless;
pub mod names;
mod published;
mod push;
mod remote;
mod rewrite;
mod run;
mod settings;
mod status;
#[cfg(test)]
pub mod test_support;
mod tips;
pub mod worktree;

pub use commit_id::CommitId;
pub use diff::{Changes, Scope};
pub use editor::edit_file;
pub use index::IndexEntry;
pub use log::{Commit, CommitPatch, LogLine, LogMarks, MarkedLog, Summary, UNREADABLE_LOG};
pub use remote::Destination;
pub use rewrite::amend_message_line;
pub use tips::{CommitMade, MovedRef, Tips};

use anyhow::{Result, bail};
use failure::failure;
pub(crate) use failure::without_credentials;
use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hasher};
use std::path::{Path, PathBuf};
use std::process::Command;

/// For what people and models read: file names as they are, whatever the
/// user's setting is. It's passed per command, because `-c` values also reach
/// `git commit` hooks.
const READABLE_NAMES: [&str; 2] = ["-c", "core.quotePath=false"];

/// Makes `git diff` and `git log` cover the whole work tree, and name paths from its
/// top, whatever `diff.relative` says. Like [`READABLE_NAMES`], it's passed to each read
/// and not to `git commit`, because `-c` values reach the user's hooks.
const WHOLE_TREE: [&str; 2] = ["-c", "diff.relative=false"];

/// Makes `git log` and its kin write messages in UTF-8, whatever `i18n.logOutputEncoding`
/// says: an encoding such as UTF-16 would split the marks that [`MarkedLog`] reads records by.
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

/// A graft file that can't exist on Unix, where `/dev/null` is no folder, so git reads no grafts
/// and doesn't warn about a missing file. Elsewhere the reads and the push still read the same one.
const NO_GRAFTS: &str = "/dev/null/no-grafts";

/// Has `command` see each commit with the parents it records, not those a graft gives it, as the
/// reads for the secret checks and the push both do. A shallow clone's history still ends where
/// the clone cut it, for both.
fn without_grafts(command: &mut Command) -> &mut Command {
    command.env("GIT_GRAFT_FILE", NO_GRAFTS)
}

pub struct Repo {
    /// Directory git commands run in.
    workdir: PathBuf,
    /// An index file to use instead of the repository's own.
    index: Option<PathBuf>,
    /// An attributes file to use instead of the user's own.
    attributes: Option<PathBuf>,
    /// Whether git commands run without the user's hooks.
    hooks_off: bool,
}

impl Repo {
    pub fn open(workdir: impl Into<PathBuf>) -> Result<Self> {
        let repo = Self {
            workdir: workdir.into(),
            index: None,
            attributes: None,
            hooks_off: false,
        };
        let inside = repo.git(&["rev-parse", "--is-inside-work-tree"]);
        if !inside.is_ok_and(|out| out.trim() == "true") {
            bail!("not inside a git work tree");
        }
        Ok(repo)
    }

    /// The repository around `dir`, with git commands running at the top of its
    /// work tree. Commands that use another index need this, because git reads
    /// a relative index path from the top, and `git apply --cached` skips
    /// paths outside the folder it runs in.
    pub fn open_at_top(dir: impl Into<PathBuf>) -> Result<Self> {
        let repo = Self::open(dir)?;
        let workdir = repo.toplevel()?;
        Ok(Self { workdir, ..repo })
    }

    /// The same repository with git running at the top of the work tree, where the paths
    /// git reads mean the same as the paths it lists, whatever folder the user is in.
    pub fn at_top(&self) -> Result<Repo> {
        Ok(Repo {
            workdir: self.toplevel()?,
            index: self.index.clone(),
            attributes: self.attributes.clone(),
            hooks_off: self.hooks_off,
        })
    }

    /// The same repository with the index file at `index`, so commits can be
    /// built without touching the real index.
    pub fn with_index(&self, index: PathBuf) -> Repo {
        Repo {
            workdir: self.workdir.clone(),
            index: Some(index),
            attributes: self.attributes.clone(),
            hooks_off: self.hooks_off,
        }
    }

    /// The same repository for work the user shouldn't hear about from their
    /// hooks, such as on a temporary index.
    pub fn without_hooks(self) -> Repo {
        Repo {
            hooks_off: true,
            ..self
        }
    }

    /// The same repository with the attributes file at `attributes` in place
    /// of the user's own (see [`Repo::write_function_attributes`]).
    pub fn with_attributes(&self, attributes: PathBuf) -> Repo {
        Repo {
            workdir: self.workdir.clone(),
            index: self.index.clone(),
            attributes: Some(attributes),
            hooks_off: self.hooks_off,
        }
    }

    /// The top directory of the work tree.
    pub fn toplevel(&self) -> Result<PathBuf> {
        let top = self.git(&["rev-parse", "--show-toplevel"])?;
        Ok(PathBuf::from(top.trim_end_matches(['\n', '\r'])))
    }

    pub fn workdir(&self) -> &Path {
        &self.workdir
    }

    /// Path of a file inside the repository's git directory.
    pub fn git_path(&self, name: &str) -> Result<PathBuf> {
        let path = self.git(&["rev-parse", "--git-path", name])?;
        Ok(self.workdir.join(path.trim_end_matches(['\n', '\r'])))
    }

    /// Whether git reads and writes an index of git-agent's own here rather than the user's, as
    /// a split's commits do.
    pub fn uses_own_index(&self) -> bool {
        self.index.is_some()
    }
}

/// Turns hooks off for the commands git-agent runs on its own behalf, such as
/// a rebase in a temporary worktree; git passes it on to the commands those run.
const NO_HOOKS: &str = "core.hooksPath=/dev/null";

/// `text` quoted for a POSIX shell.
pub fn shell_quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', r"'\''"))
}

/// `patch` without what a commit can't hold: that a submodule has uncommitted work
/// of its own, which git writes as `-dirty` after its commit. The patch stays as
/// git wrote it otherwise, which respects the user's settings for submodules.
/// `paths` for git's standard input, each ended by a NUL.
fn nul_joined(paths: &[String]) -> Vec<u8> {
    paths
        .iter()
        .flat_map(|path| {
            let mut bytes = lossless::to_bytes(path);
            bytes.push(0);
            bytes
        })
        .collect()
}

/// 32 hex digits from the random keys the standard library draws for its hash maps, which it
/// seeds from the operating system's randomness; the marks rely on that.
fn random_hex() -> String {
    let state = RandomState::new();
    let half = |part: u8| {
        let mut hasher = state.build_hasher();
        hasher.write_u8(part);
        hasher.finish()
    };
    format!("{:016x}{:016x}", half(0), half(1))
}

/// The arguments of a git command that reads `revisions`: `options`, then the revisions between
/// `--end-of-options` and `--`, so that git takes none of them for an option or a file's name. Paths
/// can follow. Fails on a revision that starts with `-`, since `git diff` looks for `--no-index`
/// among its arguments before it honours the marker.
fn with_revisions<'a>(options: &[&'a str], revisions: &[&'a str]) -> Result<Vec<&'a str>> {
    if let Some(dashed) = revisions.iter().find(|revision| revision.starts_with('-')) {
        bail!("git-agent won't pass {dashed:?} to git as a revision");
    }
    Ok([options, &["--end-of-options"], revisions, &["--"]].concat())
}

/// Pathspecs that leave `patterns` out of a diff, matched from the repository root.
fn exclude_pathspecs(patterns: &[String]) -> Vec<String> {
    patterns
        .iter()
        .map(|pattern| {
            if pattern.contains('/') {
                format!(":(top,exclude,glob){pattern}")
            } else {
                format!(":(top,exclude,glob)**/{pattern}")
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::test_support::{
        add_remote, change_norwegian_file, commit_elsewhere, convert_text_files, isolated_repo,
        published_count, push, run,
    };
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    #[test]
    fn rejects_non_repository() {
        let dir = TempDir::new().unwrap();
        assert!(Repo::open(dir.path()).is_err());
    }

    #[test]
    fn describes_a_branch_since_it_left_the_remote_base() {
        let (dir, repo) = isolated_repo();
        let remote = add_remote(&repo);
        run(dir.path(), &["switch", "-q", "-c", "feature"]);
        fs::write(dir.path().join("lib.rs"), "fn b() {}\n").unwrap();
        repo.commit(
            "feat: add b\n\nb replaces a.\n\nIt is faster.",
            Scope::Tracked,
            &[],
            &[],
        )
        .unwrap();
        fs::write(dir.path().join("new.rs"), "fn c() {}\n").unwrap();
        repo.stage_all_except(&[]).unwrap();
        repo.commit("test: cover c", Scope::Staged, &[], &[])
            .unwrap();
        // The base moves on without the branch; its commit is not the branch's.
        commit_elsewhere(&remote, "LICENSE", "MIT\n", "docs: add license");

        assert_eq!(repo.current_branch().unwrap(), "feature");
        assert_eq!(repo.remote().unwrap(), "origin");
        let base = repo.fetch_branch("origin", "main").unwrap();
        assert_eq!(base, "origin/main");
        let commits = repo.commits_since(&base).unwrap();
        let messages: Vec<&str> = commits.iter().map(|c| c.message.as_str()).collect();
        assert_eq!(
            messages,
            [
                "- feat: add b\n  b replaces a.\n\n  It is faster.",
                "- test: cover c"
            ]
        );
        assert!(commits.iter().all(|c| c.id.short().len() >= 7));

        let changes = repo.branch_changes(&base, &[]).unwrap();
        assert!(changes.diff.contains("+fn b() {}") && changes.diff.contains("new.rs"));
        assert!(!changes.diff.contains("LICENSE"));
        assert!(changes.stat.contains("2 files changed"));

        let patches = repo
            .commit_patches(&[&format!("{base}..HEAD")], &[])
            .unwrap();
        let summary: Vec<_> = patches
            .iter()
            .map(|commit| (commit.message.as_str(), commit.patch.contains("+fn c() {}")))
            .collect();
        assert_eq!(
            summary,
            [
                ("test: cover c", true),
                ("feat: add b\n\nb replaces a.\n\nIt is faster.", false)
            ]
        );
        assert!(patches[1].patch.contains("diff --git a/lib.rs b/lib.rs"));
        let outgoing = ["HEAD", "--not", "--remotes"];
        assert_eq!(published_count(&repo, &outgoing), 2);

        assert!(repo.has_unpushed_commits().unwrap());
        push(&repo);
        assert!(!repo.has_unpushed_commits().unwrap());
        assert_eq!(published_count(&repo, &outgoing), 0);
        assert!(!repo.has_uncommitted_changes().unwrap());
        fs::write(dir.path().join("lib.rs"), "fn d() {}\n").unwrap();
        assert!(repo.has_uncommitted_changes().unwrap());
    }

    #[test]
    fn draws_a_new_random_value_for_each_read() {
        let (first, second) = (random_hex(), random_hex());
        for value in [&first, &second] {
            assert_eq!(value.len(), 32);
            assert!(
                value.bytes().all(|byte| byte.is_ascii_hexdigit()),
                "{value}"
            );
        }
        assert_ne!(first, second);
    }

    #[test]
    fn shows_file_names_as_they_are_whatever_the_setting_is() {
        for setting in [None, Some("true"), Some("false")] {
            let (dir, repo) = isolated_repo();
            if let Some(setting) = setting {
                run(dir.path(), &["config", "core.quotePath", setting]);
            }
            change_norwegian_file(dir.path());
            let (_, changes) = repo.changes(&[]).unwrap().unwrap();
            assert!(
                changes.diff.contains("a/Kjøre.txt b/Kjøre.txt"),
                "{setting:?}"
            );
            assert!(changes.stat.contains("Kjøre.txt"), "{setting:?}");
            assert!(!changes.stat.contains("303"), "{setting:?}");
            let hunks = repo.uncommitted_hunks("Kjøre.txt").unwrap();
            assert!(hunks.contains("a/Kjøre.txt b/Kjøre.txt"), "{setting:?}");
            run(dir.path(), &["add", "--all"]);
            run(dir.path(), &["commit", "-q", "-m", "change the file"]);
            let patches = repo.commit_patches(&["-1"], &[]).unwrap();
            assert!(
                patches[0].patch.contains("a/Kjøre.txt b/Kjøre.txt"),
                "{setting:?}"
            );
            let between = repo.changes_between(&["HEAD~1", "HEAD"], &[]).unwrap();
            assert!(
                between.diff.contains("a/Kjøre.txt b/Kjøre.txt"),
                "{setting:?}"
            );
            let history = repo.line_history("Kjøre.txt", "1,1", 1).unwrap();
            let history = history.text();
            assert!(history.contains("a/Kjøre.txt b/Kjøre.txt"), "{setting:?}");
        }
    }

    #[test]
    fn keeps_hooks_off_for_a_scratch_index() {
        let (dir, repo) = isolated_repo();
        let hooks = dir.path().join("hooks");
        fs::create_dir(&hooks).unwrap();
        let mark = dir.path().join("hook-ran");
        let hook = hooks.join("post-index-change");
        let script = format!(
            "#!/bin/sh\ntouch {}\n",
            shell_quote(&mark.to_string_lossy())
        );
        fs::write(&hook, script).unwrap();
        let executable = std::os::unix::fs::PermissionsExt::from_mode(0o755);
        fs::set_permissions(&hook, executable).unwrap();
        run(dir.path(), &["config", "core.hooksPath", "hooks"]);
        let scratch = repo
            .with_index(dir.path().join(".git/scratch"))
            .without_hooks();
        scratch.read_tree("HEAD").unwrap();
        assert!(!mark.exists());
        repo.with_index(dir.path().join(".git/other"))
            .read_tree("HEAD")
            .unwrap();
        assert!(mark.exists());
    }

    /// A command's arguments put the revisions between `--end-of-options` and `--`, and refuse one
    /// that starts with `-`.
    #[test]
    fn puts_the_revisions_after_the_end_of_options() {
        let args = with_revisions(&["log", "-p"], &["HEAD", "a..b"]).unwrap();
        assert_eq!(
            args,
            ["log", "-p", "--end-of-options", "HEAD", "a..b", "--"]
        );
        assert_eq!(
            with_revisions(&["diff"], &[]).unwrap(),
            ["diff", "--end-of-options", "--"]
        );
        for dashed in ["-p", "--no-index", "--output=x", "-", "--"] {
            let error = with_revisions(&["diff"], &["HEAD", dashed]).unwrap_err();
            assert!(error.to_string().contains("won't pass"), "{error}");
        }
    }

    /// A revision git-agent passes to git is never taken for an option: one that starts with `-`
    /// is refused before git runs, so an option that would write a file, or have `git diff` read
    /// files outside the repository, does nothing.
    #[test]
    fn never_takes_a_revision_for_an_option() {
        let (dir, repo) = isolated_repo();
        let written = dir.path().join("written.txt");
        let output = format!("--output={}", written.display());
        fs::write(dir.path().join("--no-index"), "inside\n").unwrap();

        for option in [output.as_str(), "--no-index", "-p"] {
            let refused = [
                repo.parents(option).is_err(),
                repo.summaries(&[option]).is_err(),
                repo.changes_between(&[option], &[]).is_err(),
                repo.changes_between(&["HEAD", option], &[]).is_err(),
                repo.commits_after(option).is_err(),
                repo.has_merges(option).is_err(),
                repo.branch_changes(option, &[]).is_err(),
            ];
            assert_eq!(refused, [true; 7], "{option}");
        }

        assert!(!written.exists());
        let head = repo.resolve("HEAD").unwrap().unwrap();
        assert!(repo.parents(&head).unwrap().is_empty());
        assert_eq!(repo.summaries(&[&head]).unwrap()[0].hash, head);
    }

    /// A repository's textconv driver changes nothing git-agent reads: not the diff the model
    /// gets, a commit's patch, blame, uncommitted hunks or a line's history. A stat shows no
    /// content to check.
    #[test]
    fn reads_past_a_textconv_driver() {
        let (dir, repo) = isolated_repo();
        let dir = dir.path();
        convert_text_files(dir, "sed 's/^/converted-by-the-driver /'");
        fs::write(dir.join("notes.txt"), "first\n").unwrap();
        run(dir, &["add", "--all"]);
        run(dir, &["commit", "-q", "-m", "add notes"]);
        fs::write(dir.join("notes.txt"), "first\nsecond\n").unwrap();
        assert!(run(dir, &["diff"]).contains("converted-by-the-driver"));

        let (_, changes) = repo.changes(&[]).unwrap().unwrap();
        run(dir, &["commit", "-q", "-am", "add a line"]);
        fs::write(dir.join("notes.txt"), "first\nsecond\nthird\n").unwrap();
        let reads = [
            changes.diff,
            repo.commit_patches(&["HEAD~1..HEAD"], &[]).unwrap()[0]
                .patch
                .clone(),
            repo.blame("notes.txt", "1,2").unwrap(),
            repo.uncommitted_hunks("notes.txt").unwrap(),
            repo.line_history("notes.txt", "1,2", 5)
                .unwrap()
                .text()
                .to_owned(),
        ];

        for read in &reads {
            assert!(!read.contains("converted-by-the-driver"), "{read}");
        }
        assert!(reads[0].contains("+second"), "{}", reads[0]);
    }
}
