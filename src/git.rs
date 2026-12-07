//! Wrapper around the `git` command line.

pub mod blob;
mod commit_id;
pub mod diff;
mod failure;
pub mod lossless;
pub mod names;
mod push;
mod settings;
mod tips;
pub mod worktree;

pub use commit_id::CommitId;
pub use push::Destination;
pub use tips::{CommitMade, MovedRef, Tips};

use crate::safe_text::{one_line, without_styles};
use crate::temp::PrivateDir;
use crate::ui;
use anyhow::{Context, Result, anyhow, bail};
use blob::{Blob, BlobBatch};
use failure::failure;
pub(crate) use failure::without_credentials;
use std::collections::hash_map::RandomState;
use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::fmt;
use std::fs;
use std::hash::{BuildHasher, Hasher};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use worktree::TempWorktree;

/// Which changes the message describes, and therefore what gets committed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scope {
    /// The index, committed with `git commit`.
    Staged,
    /// Nothing is staged: all changes to tracked files, committed with `git commit --all`.
    Tracked,
}

#[derive(Debug)]
pub struct Changes {
    /// `git diff --stat` for every changed file, including excluded ones.
    pub stat: String,
    /// The diff, without excluded files.
    pub diff: String,
}

/// A commit on a branch.
#[derive(Debug, Clone, PartialEq)]
pub struct Commit {
    pub id: CommitId,
    pub author: String,
    /// The author date, e.g. 2025-10-02.
    pub date: String,
    /// The subject, then the body indented: "- subject\n  body".
    pub message: String,
}

/// The short form of a commit, for naming it.
#[derive(Debug, Clone, PartialEq)]
pub struct Summary {
    pub hash: String,
    pub short: String,
    pub author: String,
    /// The author date, e.g. 2025-10-02.
    pub date: String,
    pub subject: String,
}

/// A `git pull` that changed the current branch, from the branch's reflog.
#[derive(Debug, Clone, PartialEq)]
pub struct Pull {
    /// The branch before the pull.
    pub before: String,
    /// The branch right after it.
    pub after: String,
    /// When it happened, e.g. "2 hours ago".
    pub when: String,
}

/// A path the index holds differently from `HEAD`, as `git diff --cached --raw` shows it: the
/// mode and object a commit would hold, or mode `000000` and a zero object for a removal.
#[derive(Debug, Clone, PartialEq)]
pub struct IndexEntry {
    pub mode: String,
    pub object: String,
    pub path: String,
}

impl IndexEntry {
    /// Whether the index holds no entry at the path: it's staged for removal.
    pub fn is_removal(&self) -> bool {
        self.mode.bytes().all(|digit| digit == b'0')
    }
}

/// A commit's message and patch, as pushing it would publish them.
#[derive(Debug)]
pub struct CommitPatch {
    pub id: CommitId,
    pub message: String,
    pub patch: String,
}

/// git's built-in diff drivers for common languages, by file extension. With
/// them, `git blame -L :name` and `git log -L` find functions inside classes
/// and impl blocks, and hunk headers name the enclosing function.
const FUNCTION_DRIVERS: &str = "\
*.rs diff=rust
*.py diff=python
*.go diff=golang
*.java diff=java
*.kt diff=kotlin
*.kts diff=kotlin
*.cs diff=csharp
*.c diff=cpp
*.h diff=cpp
*.cc diff=cpp
*.cpp diff=cpp
*.cxx diff=cpp
*.hpp diff=cpp
*.m diff=objc
*.mm diff=objc
*.rb diff=ruby
*.php diff=php
*.pl diff=perl
*.pm diff=perl
*.sh diff=bash
*.bash diff=bash
*.ex diff=elixir
*.exs diff=elixir
*.css diff=css
*.html diff=html
*.md diff=markdown
*.tex diff=tex
";

/// For what people and models read: file names as they are, whatever the
/// user's setting is. It's passed per command, because `-c` values also reach
/// `git commit` hooks.
const READABLE_NAMES: [&str; 2] = ["-c", "core.quotePath=false"];

/// For a patch that goes back to `git apply` after being read as text: a name
/// that isn't valid UTF-8 only survives that in git's ASCII quoting.
const QUOTED_NAMES: [&str; 2] = ["-c", "core.quotePath=true"];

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

    /// Writes an attributes file to `path` that sets git's built-in diff
    /// drivers for common languages, followed by the user's own attributes,
    /// which take precedence, as do the repository's `.gitattributes`.
    pub fn write_function_attributes(&self, path: &Path) -> Result<()> {
        let mut text = FUNCTION_DRIVERS.to_owned();
        if let Some(own) = self.user_attributes()
            && let Ok(own) = fs::read_to_string(own)
        {
            text.push_str(&own);
        }
        fs::write(path, text).with_context(|| format!("failed to write {}", path.display()))
    }

    /// Fetches `refspecs` from `remote`, all its branches by its own refspec when there are none,
    /// with `options`, through the terminal, so that git can show errors and ask for
    /// credentials.
    fn fetch_from(&self, remote: &str, options: &[&str], refspecs: &[&str]) -> Result<()> {
        let args = [
            &["fetch", "--quiet"][..],
            options,
            &["--", remote],
            refspecs,
        ]
        .concat();
        let status = self
            .command(&args)
            .status()
            .context("failed to run git fetch")?;
        if !status.success() {
            bail!(failure(&args, status.to_string().as_bytes()));
        }
        Ok(())
    }

    /// The user's attributes file: `core.attributesFile`, else git's default.
    fn user_attributes(&self) -> Option<PathBuf> {
        if let Ok(path) = self.git(&["config", "--path", "--get", "core.attributesFile"]) {
            return Some(PathBuf::from(path.trim()));
        }
        let config = std::env::var_os("XDG_CONFIG_HOME")
            .filter(|dir| !dir.is_empty())
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|home| Path::new(&home).join(".config")))?;
        Some(config.join("git/attributes"))
    }

    fn command(&self, args: &[&str]) -> Command {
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
    fn git(&self, args: &[&str]) -> Result<String> {
        let output = self.git_bytes(args)?;
        Ok(String::from_utf8_lossy(&output).into_owned())
    }

    /// Runs git and returns its stdout as it is, failing with its stderr.
    fn git_bytes(&self, args: &[&str]) -> Result<Vec<u8>> {
        stdout_of(self.command(args), args)
    }

    /// Runs git for a `-z` list, whose names are in the form [`lossless`] describes, so
    /// that they can reach git again unchanged.
    fn nul_list(&self, args: &[&str]) -> Result<Vec<String>> {
        Ok(self
            .git_bytes(args)?
            .split(|byte| *byte == 0)
            .filter(|name| !name.is_empty())
            .map(lossless::to_text)
            .collect())
    }

    /// Runs a `git diff` for a `-z` list of names, as [`Repo::nul_list`] reads it. The
    /// names are from the top of the work tree, and include those outside the current
    /// folder, whatever `diff.relative` says.
    fn diff_names(&self, args: &[&str]) -> Result<Vec<String>> {
        self.nul_list(&[&WHOLE_TREE[..], args].concat())
    }

    /// Runs git with `input` on its standard input, failing with its stderr.
    fn git_with_input(&self, args: &[&str], input: &[u8]) -> Result<()> {
        self.git_with_input_and_output(args, input, &[0]).map(drop)
    }

    /// Runs git with `input` on its standard input and returns its stdout. An exit code
    /// outside `success` fails with its stderr.
    fn git_with_input_and_output(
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

    /// Those of `paths` that git ignores, by every `.gitignore` and exclude file there is.
    pub fn ignored(&self, paths: &[String]) -> Result<Vec<String>> {
        if paths.is_empty() {
            return Ok(Vec::new());
        }
        // check-ignore reads paths from the current folder, and these are from the top.
        let output = self.at_top()?.git_with_input_and_output(
            &["check-ignore", "-z", "--stdin"],
            &nul_joined(paths),
            &[0, 1],
        )?;
        Ok(output
            .split(|byte| *byte == 0)
            .filter(|name| !name.is_empty())
            .map(lossless::to_text)
            .collect())
    }

    /// The paths that are staged, also before the first commit.
    pub fn staged_paths(&self) -> Result<Vec<String>> {
        self.diff_names(&["diff", "--cached", "--name-only", "-z", "--no-renames"])
    }

    /// Takes new files out of the index again, leaving them in the work tree. Only for
    /// files HEAD doesn't have: on a committed file, this would stage its deletion.
    pub fn unstage_new_files(&self, paths: &[String]) -> Result<()> {
        if paths.is_empty() {
            return Ok(());
        }
        // `git rm` refuses a pathspec file outside the top of the work tree.
        self.at_top()?.git_with_input(
            &[
                "rm",
                "--cached",
                // Only the index changes, so this can't lose work. Without it, git keeps an
                // entry whose content differs from both the file and HEAD.
                "--force",
                "--quiet",
                "--ignore-unmatch",
                "--pathspec-from-file=-",
                "--pathspec-file-nul",
            ],
            &top_literal_pathspecs(paths),
        )
    }

    /// Runs git like [`Repo::git`], for output that names files to people or models.
    fn git_readable(&self, args: &[&str]) -> Result<String> {
        self.git(&readable(args))
    }

    /// Runs a read for the secret checks, a readable read with [`PUBLISHED_SETTINGS`] and without
    /// grafts, and gives `read` git's output as git writes it, so that none of it is held whole.
    fn stream_published<T>(
        &self,
        args: &[&str],
        read: impl FnOnce(&mut dyn BufRead) -> Result<T>,
    ) -> Result<T> {
        let (command, args) = self.published_command(args);
        stream_of(command, &args, None, read)
    }

    /// git with `args` for a read for the secret checks, and the arguments in full.
    fn published_command<'a>(&self, args: &[&'a str]) -> (Command, Vec<&'a str>) {
        let args = readable(&[&PUBLISHED_SETTINGS[..], args].concat());
        let mut command = self.command(&args);
        without_grafts(&mut command);
        (command, args)
    }

    fn has_diff(&self, args: &[&str]) -> Result<bool> {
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

    /// Stages all changes, as `git add --all` does, except what the `exclude` pathspecs
    /// name.
    pub fn stage_all_except(&self, exclude: &[String]) -> Result<()> {
        let pathspecs: Vec<Vec<u8>> = std::iter::once(":/")
            .chain(exclude.iter().map(String::as_str))
            .map(lossless::to_bytes)
            .collect();
        self.git_with_input(
            &[
                "add",
                "--all",
                "--pathspec-from-file=-",
                "--pathspec-file-nul",
            ],
            &pathspecs.join(&0),
        )
    }

    /// The untracked files that no ignore rule covers, each file listed on its
    /// own and relative to the top of the work tree.
    pub fn untracked_files(&self) -> Result<Vec<String>> {
        let status = self.nul_list(&["status", "--porcelain", "-z", "--untracked-files=all"])?;
        let mut files = Vec::new();
        let mut entries = status.iter();
        while let Some(entry) = entries.next() {
            if let Some(path) = entry.strip_prefix("?? ") {
                files.push(path.to_owned());
            } else if entry.get(..2).is_some_and(|code| code.contains(['R', 'C'])) {
                // A rename or copy is followed by the path it came from.
                entries.next();
            }
        }
        Ok(files)
    }

    /// The top directory of the work tree.
    pub fn toplevel(&self) -> Result<PathBuf> {
        let top = self.git(&["rev-parse", "--show-toplevel"])?;
        Ok(PathBuf::from(top.trim_end_matches(['\n', '\r'])))
    }

    /// The changes to describe and how to commit them, or `None` if there are
    /// no staged or tracked changes.
    pub fn changes(&self, exclude: &[String]) -> Result<Option<(Scope, Changes)>> {
        let scope = if self.has_diff(&["--cached"])? {
            Scope::Staged
        } else if self.has_diff(&[])? {
            Scope::Tracked
        } else {
            return Ok(None);
        };
        let options: &[&str] = match scope {
            Scope::Staged => &["--cached"],
            Scope::Tracked => &[],
        };
        Ok(Some((scope, self.diff(options, &[], exclude)?)))
    }

    /// The changes in `scope` as a patch that `git apply` can replay: with
    /// binary files, and with fixed prefixes and context, whatever the user's
    /// diff settings are. Bytes that aren't valid UTF-8 stay in it, in the form
    /// [`lossless`] describes, which [`Repo::apply_to_index`] takes.
    pub fn patch(&self, scope: Scope) -> Result<String> {
        let mut args = [&QUOTED_NAMES[..], &WHOLE_TREE].concat();
        args.extend([
            "diff",
            "--no-color",
            "--no-ext-diff",
            "--no-textconv",
            "--binary",
            "--unified=3",
            "--find-renames",
            "--submodule=short",
            "--src-prefix=a/",
            "--dst-prefix=b/",
        ]);
        if scope == Scope::Staged {
            args.push("--cached");
        }
        let patch = lossless::to_text(&self.git_bytes(&args)?);
        Ok(without_dirty_submodules(&patch))
    }

    /// The paths in `scope` whose diffs aren't left out by `exclude`, in the
    /// form [`names::of_diff`] gives. A renamed file is named by its new path.
    pub fn included_paths(&self, scope: Scope, exclude: &[String]) -> Result<HashSet<String>> {
        let excludes = exclude_pathspecs(exclude);
        let mut args = [
            &WHOLE_TREE[..],
            &["diff", "--name-only", "--find-renames", "-z"],
        ]
        .concat();
        if scope == Scope::Staged {
            args.push("--cached");
        }
        args.extend(["--", ":/"]);
        args.extend(excludes.iter().map(String::as_str));
        let names = self.git(&args)?;
        Ok(names
            .split('\0')
            .filter(|name| !name.is_empty())
            .map(names::shown)
            .collect())
    }

    /// Which of `candidates`, names of files without their folders in the form
    /// [`names::shown`] gives, are names of files HEAD holds. Nothing is read when there are no
    /// candidates, and what is read isn't held: the names go by one at a time.
    pub fn names_in_head(&self, candidates: &HashSet<String>) -> Result<HashSet<String>> {
        if candidates.is_empty() {
            return Ok(HashSet::new());
        }
        let args = ["ls-tree", "-r", "--full-tree", "--name-only", "-z", "HEAD"];
        stream_of(self.command(&args), &args, None, |output| {
            let mut found = HashSet::new();
            let mut path = Vec::new();
            while output.read_until(0, &mut path)? > 0 {
                found.extend(names::candidate_in_listing(&path, candidates));
                path.clear();
            }
            Ok(found)
        })
    }

    /// Writes the index as a tree and returns its hash.
    pub fn write_tree(&self) -> Result<String> {
        Ok(self.git(&["write-tree"])?.trim().to_owned())
    }

    /// Whether the changes in `scope` differ from what they'd be if `tree` were
    /// committed: the index for staged changes, and the work tree for tracked
    /// ones. It goes by the same settings as the changes themselves, so a file
    /// marked to be left out counts as it does there.
    pub fn differs_from_tree(&self, scope: Scope, tree: &str) -> Result<bool> {
        match scope {
            Scope::Staged => self.has_diff(&["--cached", tree]),
            // The work tree can't show which commit a submodule should be at: only
            // the index says that, and a moved one isn't in the index yet.
            Scope::Tracked => self.has_diff(&["--ignore-submodules=all", tree]),
        }
    }

    /// The files in the index with conflicts that aren't resolved yet.
    pub fn unmerged_paths(&self) -> Result<Vec<String>> {
        self.diff_names(&["diff", "--name-only", "--diff-filter=U", "-z"])
    }

    /// The paths `commit` changes, with both paths of a rename: against its first parent, or
    /// all of them for a first commit.
    pub fn files_of(&self, commit: &CommitId) -> Result<Vec<String>> {
        let options = [
            "diff-tree",
            "-r",
            "-z",
            "--name-only",
            "--no-renames",
            "--no-commit-id",
            "--root",
        ];
        self.nul_list(&with_revisions(&options, &[commit.full()])?)
    }

    /// The changes of each of `commits`, one after another: its stat and its diff against its first
    /// parent, or against the empty tree for a first commit, without the diffs of files matching
    /// `exclude`.
    pub fn changes_of(&self, commits: &[&CommitId], exclude: &[String]) -> Result<Changes> {
        let empty = Changes {
            stat: String::new(),
            diff: String::new(),
        };
        commits.iter().try_fold(empty, |mut changes, commit| {
            let parent = match self.parents(commit.full())?.into_iter().next() {
                Some(parent) => parent,
                None => self.empty_tree()?,
            };
            let part = self.changes_between(&[&parent, commit.full()], exclude)?;
            changes.stat.push_str(&part.stat);
            changes.diff.push_str(&part.diff);
            Ok(changes)
        })
    }

    /// The paths that differ between two commits or trees, with both paths of a rename,
    /// and submodules whatever their `ignore` setting says.
    pub fn changed_between(&self, from: &str, to: &str) -> Result<Vec<String>> {
        self.nul_list(&[
            "diff-tree",
            "-r",
            "-z",
            "--name-only",
            "--no-renames",
            "--no-commit-id",
            "--ignore-submodules=none",
            from,
            to,
        ])
    }

    /// The paths at which the index differs from `commit`.
    pub fn staged_against(&self, commit: &str) -> Result<Vec<String>> {
        self.diff_names(&[
            "diff",
            "--cached",
            "--name-only",
            "-z",
            "--no-renames",
            "--ignore-submodules=none",
            commit,
        ])
    }

    /// Sets `paths` in the index to what `commit` holds, leaving the rest of the index and
    /// the work tree alone. No paths means nothing happens: `git reset` with an empty
    /// list of paths would reset everything.
    pub fn reset_paths(&self, commit: &str, paths: &[String]) -> Result<()> {
        if paths.is_empty() {
            return Ok(());
        }
        self.git_with_input(
            &[
                "reset",
                "--quiet",
                "--pathspec-from-file=-",
                "--pathspec-file-nul",
                commit,
            ],
            &top_literal_pathspecs(paths),
        )
    }

    /// Staged submodule pointers that `git diff --cached` doesn't show, because of an
    /// `ignore` setting. A plain `git commit` commits them all the same.
    pub fn hidden_staged_pointers(&self) -> Result<Vec<String>> {
        Ok(self
            .hidden_staged_entries()?
            .into_iter()
            .map(|entry| entry.path)
            .collect())
    }

    /// The index entries of the [hidden staged pointers](Repo::hidden_staged_pointers),
    /// so that they can be put back as they are.
    pub fn hidden_staged_entries(&self) -> Result<Vec<IndexEntry>> {
        let all = raw_entries(&self.diff_names(&[
            "diff",
            "--cached",
            "--raw",
            "--no-abbrev",
            "-z",
            "--no-renames",
            "--ignore-submodules=none",
        ])?)?;
        let shown = self.diff_names(&["diff", "--cached", "--name-only", "-z", "--no-renames"])?;
        Ok(all
            .into_iter()
            .filter(|entry| !shown.contains(&entry.path))
            .collect())
    }

    /// Puts `entries` into the index as they are: a pointer at its object, and a removal
    /// as no entry at all.
    pub fn restore_index_entries(&self, entries: &[IndexEntry]) -> Result<()> {
        if entries.is_empty() {
            return Ok(());
        }
        let records: Vec<u8> = entries
            .iter()
            .flat_map(|entry| {
                let record = format!("{} {}\t{}", entry.mode, entry.object, entry.path);
                lossless::to_bytes(&record).into_iter().chain([0])
            })
            .collect();
        self.git_with_input(&["update-index", "-z", "--index-info"], &records)
    }

    /// Paths whose work tree differs from the index, with a submodule whose checkout moved,
    /// whatever its `ignore` setting says, but not one that's only dirty.
    pub fn changed_in_work_tree(&self) -> Result<Vec<String>> {
        self.diff_names(&["diff", "--name-only", "-z", "--ignore-submodules=dirty"])
    }

    /// Paths whose work tree holds the same kind of thing as the index, but changed: a
    /// submodule whose checkout moved counts, one that's gone or only dirty doesn't.
    pub fn modified_in_work_tree(&self) -> Result<Vec<String>> {
        self.diff_names(&[
            "diff",
            "--name-only",
            "-z",
            "--ignore-submodules=dirty",
            "--diff-filter=M",
        ])
    }

    /// Moved submodule pointers in the work tree that `git commit --all` commits though
    /// `git diff` doesn't show them. That's so for `submodule.<name>.ignore=all`, and not
    /// for `diff.ignoreSubmodules=all`, under which `git commit --all` leaves them out.
    pub fn hidden_changed_pointers(&self) -> Result<Vec<String>> {
        let moved = self.changed_in_work_tree()?;
        let shown = self.diff_names(&[
            "-c",
            "diff.ignoreSubmodules=none",
            "diff",
            "--name-only",
            "-z",
        ])?;
        Ok(moved
            .into_iter()
            .filter(|path| !shown.contains(path))
            .collect())
    }

    /// Replaces the index with the tree of `tree_ish`, e.g. `HEAD`.
    pub fn read_tree(&self, tree_ish: &str) -> Result<()> {
        self.git(&["read-tree", tree_ish]).map(drop)
    }

    /// Applies `patch` to the index, leaving the work tree alone.
    pub fn apply_to_index(&self, patch: &str) -> Result<()> {
        self.git_with_input(
            &["apply", "--cached", "--whitespace=nowarn", "-"],
            &lossless::to_bytes(patch),
        )
    }

    pub fn has_staged_changes(&self) -> Result<bool> {
        self.has_diff(&["--cached"])
    }

    /// The merge, rebase, cherry-pick or revert that is in progress, if any.
    pub fn operation_in_progress(&self) -> Result<Option<&'static str>> {
        const OPERATIONS: [(&str, &str); 5] = [
            ("MERGE_HEAD", "a merge"),
            ("rebase-merge", "a rebase"),
            ("rebase-apply", "a rebase"),
            ("CHERRY_PICK_HEAD", "a cherry-pick"),
            ("REVERT_HEAD", "a revert"),
        ];
        for (name, operation) in OPERATIONS {
            if self.git_path(name)?.exists() {
                return Ok(Some(operation));
            }
        }
        Ok(None)
    }

    /// The last `count` commits as `<hash> <subject>` lines, newest first.
    pub fn recent_commits(&self, count: usize) -> Result<Vec<String>> {
        let log = self.git(&["log", "--format=%h %s", &format!("--max-count={count}")])?;
        Ok(log.lines().map(one_line).collect())
    }

    /// The changes HEAD makes since it branched off `base`.
    pub fn branch_changes(&self, base: &str, exclude: &[String]) -> Result<Changes> {
        self.diff(&[], &[&format!("{base}...HEAD")], exclude)
    }

    /// The changes `git diff` shows with `options` (e.g. `--cached`) for `revisions`, without the
    /// diffs of files matching `exclude`.
    fn diff(&self, options: &[&str], revisions: &[&str], exclude: &[String]) -> Result<Changes> {
        let base = ["diff", "--no-color", "--no-ext-diff", "--no-textconv"];
        let stat_options = [&base[..], options, &["--stat=120"]].concat();
        let stat = self.git_readable(&with_revisions(&stat_options, revisions)?)?;

        let excludes = exclude_pathspecs(exclude);
        // A deleted file's old content says little about the change; its name is enough.
        let diff_options = [&base[..], options, &["--irreversible-delete"]].concat();
        let mut diff_args = with_revisions(&diff_options, revisions)?;
        diff_args.push(":/");
        diff_args.extend(excludes.iter().map(String::as_str));
        let diff = self.git_readable(&diff_args)?;

        Ok(Changes { stat, diff })
    }

    /// The commits in `range` (`git log` arguments, e.g. `main..HEAD`) with
    /// their patches, without the diffs of files matching `exclude`. Every commit is there,
    /// whatever `log.follow` says, and one that changes only such files has an empty patch. A
    /// first commit shows its diff, and a submodule shows the commit it points to.
    pub fn commit_patches(&self, range: &[&str], exclude: &[String]) -> Result<Vec<CommitPatch>> {
        let excludes = exclude_pathspecs(exclude);
        let marks = LogMarks::new();
        let format = marks.patch_format();
        let mut args = vec![
            "-c",
            "log.follow=false",
            "log",
            "--full-history",
            "--sparse",
            "--root",
            "--patch",
            "--no-color",
            "--no-ext-diff",
            "--no-textconv",
            "--no-show-signature",
            "--irreversible-delete",
            "--ignore-submodules=none",
            "--submodule=short",
            &format,
        ];
        args.extend_from_slice(range);
        args.extend(["--", ":/"]);
        args.extend(excludes.iter().map(String::as_str));
        let log = MarkedLog {
            text: self.git_readable(&args)?,
            marks,
        };
        log.patches()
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
    fn published_log<T>(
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
        let (command, args) = self.published_command(&args);
        stream_of(command, &args, input, |output| read(output, &marks))
    }

    /// The commits on HEAD that `base` lacks, oldest first, without merges.
    pub fn commits_since(&self, base: &str) -> Result<Vec<Commit>> {
        self.commits(&[&format!("{base}..HEAD")])
    }

    /// The commits `git log` lists for `revisions` (e.g. `main..HEAD`), oldest
    /// first, without merges.
    pub fn commits(&self, revisions: &[&str]) -> Result<Vec<Commit>> {
        let marks = LogMarks::new();
        let format = format!("--format={}%H%n%h%n%an%n%as%n%s%n%b", marks.record_format());
        let mut args = vec![
            "log",
            "--reverse",
            "--no-merges",
            "--no-show-signature",
            &format,
        ];
        args.extend_from_slice(revisions);
        args.push("--");
        let log = MarkedLog {
            text: self.git_readable(&args)?,
            marks,
        };
        log.records(1)
            .iter()
            .filter_map(|parts| parts.first().map(|text| text.trim()))
            .filter(|text| !text.is_empty())
            .map(commit_of_record)
            .collect()
    }

    /// The changes between two commits, or what `git diff` shows for a range
    /// such as `main...feature`, without the diffs of files matching `exclude`.
    pub fn changes_between(&self, revisions: &[&str], exclude: &[String]) -> Result<Changes> {
        self.diff(&[], revisions, exclude)
    }

    /// The full hash of the commit `revision` names, or `None` if it names none.
    pub fn resolve(&self, revision: &str) -> Result<Option<String>> {
        if revision.starts_with('-') {
            return Ok(None);
        }
        let output = self
            .command(&["--no-replace-objects", "rev-parse", "--verify", "--quiet"])
            .arg(format!("{revision}^{{commit}}"))
            .output()
            .context("failed to run git; is it installed?")?;
        let hash = String::from_utf8_lossy(&output.stdout).trim().to_owned();
        Ok((output.status.success() && !hash.is_empty()).then_some(hash))
    }

    /// The parents of `commit`: none for a first commit, two or more for a merge.
    pub fn parents(&self, commit: &str) -> Result<Vec<String>> {
        let options = ["rev-list", "--parents", "--max-count=1"];
        let line = self.git(&with_revisions(&options, &[commit])?)?;
        Ok(line.split_whitespace().skip(1).map(str::to_owned).collect())
    }

    /// The sizes in bytes of the blobs `hashes`, as they are rather than as a replacement shows
    /// them, read by one `git cat-file`. Fails on one that is missing or isn't a blob.
    pub fn blob_sizes(&self, hashes: &[String]) -> Result<HashMap<String, u64>> {
        let input: String = hashes
            .iter()
            .map(|hash| object_hash(hash).map(|hash| format!("{hash}\n")))
            .collect::<Result<_>>()?;
        let args = ["--no-replace-objects", "cat-file", "--batch-check"];
        let output = self.git_with_input_and_output(&args, input.as_bytes(), &[0])?;
        let output = String::from_utf8_lossy(&output);
        let headers: Vec<&str> = output.lines().collect();
        anyhow::ensure!(
            headers.len() == hashes.len(),
            "git gave {} sizes for {} blobs",
            headers.len(),
            hashes.len()
        );
        hashes
            .iter()
            .zip(headers)
            .map(|(hash, header)| {
                let size = blob::size_in(hash, header)
                    .with_context(|| format!("git couldn't read the blob {hash}: {header}"))?;
                Ok((hash.clone(), size))
            })
            .collect()
    }

    /// A reader of whole blobs, one after another through one `git cat-file`, as they are rather
    /// than as a replacement shows them.
    pub fn blob_batch(&self) -> Result<BlobBatch> {
        let mark = random_hex();
        let format = format!("--batch=%(objectname) %(objecttype) %(objectsize) {mark}");
        let child = self
            .command(&[
                "-c",
                "core.bigFileThreshold=16m",
                "--no-replace-objects",
                "cat-file",
                &format,
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .context("failed to run git; is it installed?")?;
        Ok(BlobBatch::new(child, mark)?)
    }

    /// The content of the blob `hash`, as it is rather than as a replacement shows it, read as
    /// git writes it.
    pub fn open_blob(&self, hash: &str) -> Result<Blob> {
        let hash = object_hash(hash)?;
        // A blob over git's big-file threshold is streamed rather than inflated whole first.
        let child = self
            .command(&[
                "-c",
                "core.bigFileThreshold=16m",
                "--no-replace-objects",
                "cat-file",
                "blob",
                hash,
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .context("failed to run git; is it installed?")?;
        Ok(Blob::new(child, hash)?)
    }

    /// The hash of the empty tree, which a first commit is compared with.
    pub fn empty_tree(&self) -> Result<String> {
        // `output()` gives git an empty stdin.
        let hash = self.git(&["hash-object", "-t", "tree", "--stdin"])?;
        Ok(hash.trim().to_owned())
    }

    /// The short hash, author, date and subject of each of `hashes`.
    pub fn summaries(&self, hashes: &[&str]) -> Result<Vec<Summary>> {
        if hashes.is_empty() {
            return Ok(Vec::new());
        }
        let options = [
            "show",
            "--no-patch",
            "--format=%H%x1f%h%x1f%an%x1f%as%x1f%s",
        ];
        let shown = self.git(&with_revisions(&options, hashes)?)?;
        let summaries = shown.lines().filter_map(|line| {
            let mut parts = line.split('\x1f');
            let mut next = || parts.next().unwrap_or_default().to_owned();
            let summary = Summary {
                hash: next(),
                short: next(),
                author: next(),
                date: next(),
                subject: next(),
            };
            (!summary.hash.is_empty()).then_some(summary)
        });
        Ok(summaries.collect())
    }

    /// Whether `branch` is a local branch.
    pub fn is_branch(&self, branch: &str) -> bool {
        self.git(&[
            "rev-parse",
            "--verify",
            "--quiet",
            &format!("refs/heads/{branch}"),
        ])
        .is_ok()
    }

    /// The names of the local and remote branches, those committed to most
    /// recently first, each once and without the remote's name.
    pub fn branch_names(&self) -> Result<Vec<String>> {
        let remotes = self.git(&["remote"])?;
        let prefixes: Vec<String> = remotes
            .lines()
            .map(|remote| format!("refs/remotes/{remote}/"))
            .collect();
        let refs = self.git(&[
            "for-each-ref",
            "--sort=-committerdate",
            "--format=%(refname)",
            "refs/heads",
            "refs/remotes",
        ])?;
        let mut names: Vec<String> = Vec::new();
        for full in refs.lines() {
            let name = full.strip_prefix("refs/heads/").or_else(|| {
                prefixes
                    .iter()
                    .find_map(|prefix| full.strip_prefix(prefix.as_str()))
            });
            if let Some(name) = name
                && name != "HEAD"
                && !names.iter().any(|known| known == name)
            {
                names.push(name.to_owned());
            }
        }
        Ok(names)
    }

    /// Whether git accepts `name` as the name of a branch.
    pub fn is_valid_branch_name(&self, name: &str) -> bool {
        !name.starts_with('-') && self.git(&["check-ref-format", "--branch", name]).is_ok()
    }

    /// Creates the branch `name` at `start`, or at HEAD, and switches to it.
    /// Uncommitted changes come along. The branch doesn't track `start`, so
    /// its first push sets an upstream of its own name.
    pub fn create_branch(&self, name: &str, start: Option<&str>) -> Result<()> {
        let mut command = self.command(&["switch", "--no-track", "--create", name]);
        if let Some(start) = start {
            command.arg(start);
        }
        // Uses the terminal, so git reports the switch, or what stands in its way.
        let status = command.status().context("failed to run git switch")?;
        if !status.success() {
            bail!("`git switch --create {name}` failed ({status})");
        }
        Ok(())
    }

    /// The commits HEAD has that no remote-tracking branch has, oldest first.
    pub fn unpushed(&self) -> Result<Vec<String>> {
        let list = self.git(&["rev-list", "--reverse", "HEAD", "--not", "--remotes", "--"])?;
        Ok(list.lines().map(str::to_owned).collect())
    }

    /// The commits on HEAD after `base`, oldest first.
    pub fn commits_after(&self, base: &str) -> Result<Vec<String>> {
        let range = format!("{base}..HEAD");
        let list = self.git(&with_revisions(&["rev-list", "--reverse"], &[&range])?)?;
        Ok(list.lines().map(str::to_owned).collect())
    }

    pub fn has_remotes(&self) -> Result<bool> {
        Ok(!self.git(&["remote"])?.trim().is_empty())
    }

    /// Whether any commit in `range` is a merge.
    pub fn has_merges(&self, range: &str) -> Result<bool> {
        let options = ["rev-list", "--merges", "--max-count=1"];
        let merges = self.git(&with_revisions(&options, &[range])?)?;
        Ok(!merges.trim().is_empty())
    }

    /// The hash of the tree of `commit`.
    pub fn tree(&self, commit: &str) -> Result<String> {
        Ok(self
            .git(&["rev-parse", &format!("{commit}^{{tree}}")])?
            .trim()
            .to_owned())
    }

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

    /// The branch new branches most likely start from: the remote's default
    /// branch (e.g. `origin/main`), else `main` or `master`.
    pub fn default_base(&self) -> Result<String> {
        let remote = self.remote().or_else(|_| self.push_remote()).ok();
        let mut candidates = Vec::new();
        if let Some(remote) = &remote {
            let head = format!("refs/remotes/{remote}/HEAD");
            if let Ok(name) = self.git(&["symbolic-ref", "--quiet", "--short", &head]) {
                return Ok(name.trim().to_owned());
            }
            candidates.extend([format!("{remote}/main"), format!("{remote}/master")]);
        }
        candidates.extend(["main".to_owned(), "master".to_owned()]);
        candidates
            .into_iter()
            .find(|candidate| self.resolve(candidate).is_ok_and(|hash| hash.is_some()))
            .context("could not tell which branch to compare with; name it with --base")
    }

    /// The last `git pull` that changed `branch`, if its reflog has one.
    pub fn last_pull(&self, branch: &str) -> Result<Option<Pull>> {
        let reflog = self.git(&[
            "log",
            "--walk-reflogs",
            "--date=relative",
            "--format=%H%x1f%gd%x1f%gs",
            &format!("refs/heads/{branch}"),
            "--",
        ])?;
        let entries: Vec<Vec<&str>> = reflog
            .lines()
            .map(|line| line.split('\x1f').collect())
            .collect();
        let Some(index) = entries.iter().position(|entry| {
            entry
                .get(2)
                .is_some_and(|action| action.starts_with("pull"))
        }) else {
            return Ok(None);
        };
        let Some(before) = entries.get(index + 1) else {
            // The pull created the branch, so there is nothing to compare with.
            return Ok(None);
        };
        let selector = entries[index].get(1).copied().unwrap_or_default();
        let when = selector
            .split_once("@{")
            .map_or("", |(_, rest)| rest.trim_end_matches('}'));
        Ok(Some(Pull {
            before: before[0].to_owned(),
            after: entries[index][0].to_owned(),
            when: when.to_owned(),
        }))
    }

    /// The `filter` attribute of `path`, if one is set: the driver that turns the file in the
    /// work tree into what git stores, as git-crypt's encrypts it or Git LFS's swaps it for a
    /// pointer.
    pub fn filter_of(&self, path: &str) -> Result<Option<String>> {
        let output = self.git(&["check-attr", "-z", "filter", "--", path])?;
        let value = output.split('\0').nth(2).unwrap_or_default();
        Ok((!["", "unspecified", "unset"].contains(&value)).then(|| value.to_owned()))
    }

    /// Whether HEAD has a file at `path`, which may be absolute or relative
    /// to the directory git runs in.
    pub fn in_head(&self, path: &str) -> bool {
        self.git(&["ls-tree", "--name-only", "HEAD", "--", path])
            .is_ok_and(|listed| !listed.trim().is_empty())
    }

    /// `git blame --porcelain` for the lines `range` (a `-L` value such as
    /// `120,140` or `:name`) of `path` as it is in the work tree. Whitespace
    /// changes and moved or copied lines don't count as changes.
    pub fn blame(&self, path: &str, range: &str) -> Result<String> {
        self.git_readable(&[
            "blame",
            "--porcelain",
            "--no-textconv",
            "-w",
            "-M",
            "-C",
            "-L",
            range,
            "--",
            path,
        ])
    }

    /// The lines of `path` that differ from HEAD, as `git diff --unified=0` hunks.
    pub fn uncommitted_hunks(&self, path: &str) -> Result<String> {
        self.git_readable(&[
            "diff",
            "--no-color",
            "--no-ext-diff",
            "--no-textconv",
            "--unified=0",
            "HEAD",
            "--",
            path,
        ])
    }

    /// The newest `limit` commits that changed the lines `range` of `path` at
    /// HEAD (`git log -L`), each followed by its diff of those lines.
    pub fn line_history(&self, path: &str, range: &str, limit: usize) -> Result<MarkedLog> {
        let marks = LogMarks::new();
        let field = marks.field_format();
        let format = format!(
            "--format={}%H{field}%h{field}%an{field}%as{field}%B{field}",
            marks.record_format()
        );
        let text = self.git_readable(&[
            "log",
            "--no-color",
            "--no-ext-diff",
            "--no-textconv",
            "--no-show-signature",
            &format!("--max-count={limit}"),
            &format,
            &format!("-L{range}:{path}"),
        ])?;
        Ok(MarkedLog { text, marks })
    }

    /// The checked-out branch.
    pub fn current_branch(&self) -> Result<String> {
        let name = self
            .git(&["symbolic-ref", "--quiet", "--short", "HEAD"])
            .map_err(|_| anyhow!("HEAD is detached; check out a branch first"))?;
        Ok(name.trim().to_owned())
    }

    /// The remote the current branch pulls from, else the one it would push to.
    pub fn remote(&self) -> Result<String> {
        let branch = self.current_branch()?;
        match self.git(&["config", &format!("branch.{branch}.remote")]) {
            Ok(remote) if remote.trim() != "." => Ok(remote.trim().to_owned()),
            _ => self.push_remote(),
        }
    }

    /// Fetches `branch` from `remote` and returns its remote-tracking ref, e.g.
    /// `origin/main`, so HEAD can be compared with the remote's latest version.
    pub fn fetch_branch(&self, remote: &str, branch: &str) -> Result<String> {
        let tracking = format!("{remote}/{branch}");
        let refspec = format!("+refs/heads/{branch}:refs/remotes/{tracking}");
        self.fetch_from(remote, &[], &[&refspec])?;
        Ok(tracking)
    }

    /// Whether the current branch has no upstream, or commits its upstream lacks.
    pub fn has_unpushed_commits(&self) -> Result<bool> {
        if !self.has_upstream() {
            return Ok(true);
        }
        let ahead = self.git(&["rev-list", "--max-count=1", "@{upstream}..HEAD"])?;
        Ok(!ahead.trim().is_empty())
    }

    /// Whether tracked files have staged or unstaged changes.
    pub fn has_uncommitted_changes(&self) -> Result<bool> {
        Ok(self.has_diff(&["--cached"])? || self.has_diff(&[])?)
    }

    pub fn workdir(&self) -> &Path {
        &self.workdir
    }

    /// Number of untracked, non-ignored paths (directories count once).
    pub fn untracked_count(&self) -> Result<usize> {
        let status = self.git(&["status", "--porcelain"])?;
        Ok(status.lines().filter(|line| line.starts_with("??")).count())
    }

    /// Path of a file inside the repository's git directory.
    pub fn git_path(&self, name: &str) -> Result<PathBuf> {
        let path = self.git(&["rev-parse", "--git-path", name])?;
        Ok(self.workdir.join(path.trim_end_matches(['\n', '\r'])))
    }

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
    ) -> Command {
        let mut command = self.command(&["commit", "--file"]);
        command.arg(message_file);
        if scope == Scope::Tracked {
            // What `--all` commits, apart from the work-tree changes in `leave_out`:
            // `--include` adds the work-tree contents of the paths given to what's
            // staged, so a version of a left-out path the user staged is committed.
            command.arg(if leave_out.is_empty() {
                "--all"
            } else {
                "--include"
            });
        }
        command.args(extra_args);
        if scope == Scope::Tracked && !leave_out.is_empty() {
            command.args(["--", ":/"]);
            command.args(leave_out.iter().map(|path| {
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
            .status()
            .context("failed to run git; is it installed?")?;
        if found.success() {
            bail!("git couldn't read the commit {branch} is at");
        }
        Ok(None)
    }

    /// The branch HEAD is on, such as `refs/heads/main`, or `None` when HEAD is detached.
    pub fn head_branch(&self) -> Result<Option<String>> {
        let output = self
            .command(&["symbolic-ref", "--quiet", "HEAD"])
            .output()
            .context("failed to run git; is it installed?")?;
        match output.status.code() {
            Some(0) => Ok(Some(
                String::from_utf8_lossy(&output.stdout).trim().to_owned(),
            )),
            Some(1) => Ok(None),
            _ => bail!(
                "`git symbolic-ref HEAD` failed: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            ),
        }
    }

    /// Whether git reads and writes an index of git-agent's own here rather than the user's, as
    /// a split's commits do.
    pub fn uses_own_index(&self) -> bool {
        self.index.is_some()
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
fn run_commit(mut command: Command, stderr: Stdio) -> Result<CommitRun> {
    let output = command
        .stdout(Stdio::piped())
        .stderr(stderr)
        .spawn()
        .context("failed to run git commit")?
        .wait_with_output()
        .context("failed to run git commit")?;
    let said = String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(without_styles)
        .collect();
    Ok(CommitRun {
        status: output.status,
        said,
    })
}

/// Turns hooks off for the commands git-agent runs on its own behalf, such as
/// a rebase in a temporary worktree; git passes it on to the commands those run.
const NO_HOOKS: &str = "core.hooksPath=/dev/null";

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
struct GitVersion {
    major: u32,
    minor: u32,
}

impl GitVersion {
    /// The release in what `git version` printed, such as `git version 2.31.8` or
    /// `git version 2.54.0 (Apple Git-157)`, or `None` when it names none.
    fn parse(printed: &str) -> Option<Self> {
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
    let output = rebase_command(worktree, base, todo_path)
        .output()
        .context("failed to run git rebase")?;
    if !output.status.success() {
        abort_rebase(worktree);
        return Err(rebase_failure(&output));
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
fn rebase_command(worktree: &TempWorktree, base: Option<&str>, todo_path: &Path) -> Command {
    let mut command = worktree.git_in_foreground(&[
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
        .env("GIT_EDITOR", "true");
    command
}

/// Ends the rebase in progress in `worktree`, if there is one, as it was before.
fn abort_rebase(worktree: &TempWorktree) {
    let _ = worktree.git_in_foreground(&["rebase", "--abort"]).output();
}

/// Why the rebase whose `output` this is failed: the conflicts it ran into, or git's error.
fn rebase_failure(output: &std::process::Output) -> anyhow::Error {
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let conflicts: Vec<&str> = stdout
        .lines()
        .chain(stderr.lines())
        .filter(|line| line.starts_with("CONFLICT"))
        .collect();
    if conflicts.is_empty() {
        anyhow!("`git rebase` failed: {}", stderr.trim())
    } else {
        anyhow!(
            "moving the commits as planned runs into conflicts:\n  {}",
            conflicts.join("\n  ")
        )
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

/// `text` quoted for a POSIX shell.
pub fn shell_quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', r"'\''"))
}

/// Opens `path` in the editor git would use (GIT_EDITOR, core.editor, VISUAL, EDITOR).
/// Works outside a repository too, with the user's global git settings.
pub fn edit_file(path: &Path) -> Result<()> {
    let output = Command::new("git")
        .args(["var", "GIT_EDITOR"])
        .output()
        .context("failed to run git; is it installed?")?;
    if !output.status.success() {
        bail!(
            "`git var GIT_EDITOR` failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    let editor = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    // Launched the way git does it, so editors configured with arguments work.
    let status = Command::new("sh")
        .arg("-c")
        .arg(format!("{editor} \"$@\""))
        .arg(&editor)
        .arg(path)
        .status()
        .with_context(|| format!("failed to start editor `{editor}`"))?;
    if !status.success() {
        bail!("editor `{editor}` exited with {status}");
    }
    Ok(())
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

/// Reads `git diff --raw -z --no-renames`, split at its NULs, into entries: each is a header
/// such as `:160000 160000 <old> <new> M`, then the path.
fn raw_entries(fields: &[String]) -> Result<Vec<IndexEntry>> {
    fields
        .chunks(2)
        .map(|pair| match pair {
            [header, path] => raw_entry(header, path),
            _ => bail!("`git diff --raw` ended in the middle of an entry"),
        })
        .collect()
}

fn raw_entry(header: &str, path: &str) -> Result<IndexEntry> {
    let parts: Vec<&str> = header.strip_prefix(':').unwrap_or("").split(' ').collect();
    match parts[..] {
        [_, mode, _, object, _] => Ok(IndexEntry {
            mode: mode.to_owned(),
            object: object.to_owned(),
            path: path.to_owned(),
        }),
        _ => bail!("`git diff --raw` gave a line git-agent can't read: {header:?}"),
    }
}

/// `paths` as pathspecs that name exactly those paths from the top of the work tree,
/// wherever git runs, for git's standard input.
fn top_literal_pathspecs(paths: &[String]) -> Vec<u8> {
    let pathspecs: Vec<String> = paths
        .iter()
        .map(|path| format!(":(top,literal){path}"))
        .collect();
    nul_joined(&pathspecs)
}

fn without_dirty_submodules(patch: &str) -> String {
    diff::split_files(patch)
        .into_iter()
        .filter_map(without_dirty_submodule)
        .collect()
}

/// The part of a patch about one file, without `-dirty` if it's a submodule, or
/// `None` if that's all that changed.
fn without_dirty_submodule(file: &str) -> Option<String> {
    let line_after = |start: &str| file.lines().find_map(|line| line.strip_prefix(start));
    let is_submodule = line_after("index ").is_none_or(|index| index.ends_with(" 160000"));
    let new = line_after("+Subproject commit ").filter(|_| is_submodule);
    let Some((new, commit)) = new.and_then(|new| Some((new, new.strip_suffix("-dirty")?))) else {
        return Some(file.to_owned());
    };
    (line_after("-Subproject commit ") != Some(commit)).then(|| file.replace(new, commit))
}

/// The marks `git log` writes before each commit and between its fields: the bytes 0x1e and
/// 0x1f, each followed by a random value drawn for the read. A commit message can hold those
/// bytes, but not the value, so it can't forge a record or a field.
pub struct LogMarks {
    value: String,
    record: String,
    field: String,
}

/// What the read of a log says when a commit in it has no hash, as when its marks didn't come
/// out as written.
pub const UNREADABLE_LOG: &str =
    "git-agent couldn't read git's list of commits: a commit in it has no hash";

/// What a line of a log in [`LogMarks::stream_format`] is.
#[derive(Debug, PartialEq)]
pub enum LogLine {
    /// The start of a commit.
    Commit(CommitId),
    /// The end of the commit's message, after which its patch comes.
    MessageEnd,
    /// A line of a message or of a patch.
    Text,
}

/// `git log` output whose records and fields are set apart by [`LogMarks`].
pub struct MarkedLog {
    text: String,
    marks: LogMarks,
}

impl MarkedLog {
    /// Each record, split at its field marks into at most `fields` parts.
    pub fn records(&self, fields: usize) -> Vec<Vec<&str>> {
        let LogMarks { record, field, .. } = &self.marks;
        self.text
            .split(record.as_str())
            .map(|text| text.splitn(fields, field.as_str()).collect())
            .collect()
    }

    /// The commits of output in [`LogMarks::patch_format`], with their patches. Fails on a
    /// record that doesn't start with a commit's hash, as when the marks didn't come out as
    /// written, rather than read a commit as none.
    fn patches(&self) -> Result<Vec<CommitPatch>> {
        self.records(4)
            .into_iter()
            .filter(|parts| parts.iter().any(|part| !part.trim().is_empty()))
            .map(|parts| {
                let mut parts = parts.into_iter();
                let full = parts.next().unwrap_or_default().trim();
                let short = parts.next().unwrap_or_default();
                let id = CommitId::new(full, short).context(UNREADABLE_LOG)?;
                Ok(CommitPatch {
                    id,
                    message: parts.next().unwrap_or_default().trim().to_owned(),
                    patch: parts.next().unwrap_or_default().to_owned(),
                })
            })
            .collect()
    }

    /// The output as git wrote it.
    #[cfg(test)]
    pub fn text(&self) -> &str {
        &self.text
    }

    /// Output that uses git's separators as they are, as tests write it.
    #[cfg(test)]
    pub fn plain(text: &str) -> Self {
        Self {
            text: text.to_owned(),
            marks: LogMarks::plain(),
        }
    }
}

impl LogMarks {
    fn new() -> Self {
        Self::with_value(random_hex())
    }

    /// git's separators as they are, without a value, as tests write them.
    #[cfg(test)]
    pub fn plain() -> Self {
        Self::with_value(String::new())
    }

    fn with_value(value: String) -> Self {
        Self {
            record: format!("\u{1e}{value}"),
            field: format!("\u{1f}{value}"),
            value,
        }
    }

    /// What `line`, a line of a log in [`LogMarks::stream_format`], or the start of a long one,
    /// is. Fails on a commit's line without a commit's hash, as when the marks didn't come out
    /// as written, rather than read a commit as none.
    pub fn line(&self, line: &[u8]) -> Result<LogLine> {
        let line = line.strip_suffix(b"\n").unwrap_or(line);
        if let Some(hashes) = line.strip_prefix(self.record.as_bytes()) {
            let id = std::str::from_utf8(hashes)
                .ok()
                .and_then(|hashes| hashes.split_once(' '))
                .and_then(|(full, short)| CommitId::new(full, short))
                .context(UNREADABLE_LOG)?;
            return Ok(LogLine::Commit(id));
        }
        Ok(if line == self.field.as_bytes() {
            LogLine::MessageEnd
        } else {
            LogLine::Text
        })
    }

    /// The `--format` of a commit's hash and message for a log read a line at a time: each mark
    /// on a line of its own, the record's before the hash, and the field's after the message.
    fn stream_format(&self) -> String {
        format!(
            "--format={}%H %h%n%B%n{}",
            self.record_format(),
            self.field_format()
        )
    }

    /// The record's mark as `git log --format` writes it.
    fn record_format(&self) -> String {
        format!("%x1e{}", self.value)
    }

    /// The field's mark as `git log --format` writes it.
    fn field_format(&self) -> String {
        format!("%x1f{}", self.value)
    }

    /// The `--format` of a commit's hash and message, before its patch.
    fn patch_format(&self) -> String {
        let field = self.field_format();
        format!(
            "--format={}%H{field}%h{field}%B{field}",
            self.record_format()
        )
    }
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

/// `args` with the settings of a read whose output names files to people or models.
fn readable<'a>(args: &[&'a str]) -> Vec<&'a str> {
    [&READABLE_NAMES[..], &WHOLE_TREE, &UTF8_LOGS, args].concat()
}

/// Runs `command`, git with `args` and `input` on its stdin, and gives `read` its stdout as git
/// writes it, failing with its stderr when git fails, before or after `read` does. git is stopped
/// when `read` fails first, and what `read` leaves of the output is read to the end, so that git
/// can finish. git is judged before its output is closed, so that a git the closed pipe ends isn't
/// taken for one that failed.
fn stream_of<T>(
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

/// `hash`, if it is an object's full hash: 40 or 64 hex digits, so it can't be taken for an
/// option or a revision.
fn object_hash(hash: &str) -> Result<&str> {
    if [40, 64].contains(&hash.len()) && hash.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        Ok(hash)
    } else {
        bail!("git-agent read {hash:?} where a full object hash belongs")
    }
}

/// The commit a record of [`Repo::commits`]'s log holds: its hashes, author, date, subject and
/// body, each on lines of their own. Fails on a record without a commit's hashes, as when the marks
/// didn't come out as written, rather than read a commit as none.
fn commit_of_record(text: &str) -> Result<Commit> {
    let mut lines = text.lines();
    let id = lines
        .next()
        .zip(lines.next())
        .and_then(|(full, short)| CommitId::new(full, short))
        .context(UNREADABLE_LOG)?;
    let author = lines.next().unwrap_or_default();
    let date = lines.next().unwrap_or_default();
    let mut message = format!("- {}", lines.next().unwrap_or_default());
    for line in lines {
        message.push('\n');
        if !line.trim().is_empty() {
            message.push_str("  ");
            message.push_str(line.trim_end());
        }
    }
    Ok(Commit {
        id,
        author: author.to_owned(),
        date: date.to_owned(),
        message: message.trim_end().to_owned(),
    })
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

/// What the tests of this module and its submodules share.
#[cfg(test)]
pub mod test_support {
    pub use super::tips::test_support::tips_of;
    use super::*;
    use tempfile::TempDir;

    /// The variables `command` leaves out of what it inherits, by name, sorted.
    pub fn removed_variables(command: &Command) -> Vec<String> {
        let mut removed: Vec<String> = command
            .get_envs()
            .filter(|(_, value)| value.is_none())
            .map(|(name, _)| name.to_string_lossy().into_owned())
            .collect();
        removed.sort();
        removed
    }

    /// Checks that `command` runs in `worktree` without the variables that say where the user's
    /// repository is, and with the settings given to git as `git -c` gives them.
    pub fn assert_runs_apart_in(worktree: &TempWorktree, command: &Command) {
        let removed = removed_variables(command);
        for variable in ["GIT_DIR", "GIT_INDEX_FILE", "GIT_WORK_TREE"] {
            assert!(removed.iter().any(|known| known == variable), "{variable}");
        }
        for kept in ["GIT_CONFIG_PARAMETERS", "GIT_CONFIG_COUNT"] {
            assert!(!removed.iter().any(|known| known == kept), "{kept}");
        }
        assert_eq!(command.get_current_dir(), Some(worktree.path()));
    }

    /// The short hash of the commit HEAD is at in `dir`.
    pub fn short_head(dir: &Path) -> String {
        run(dir, &["rev-parse", "--short", "HEAD"])
            .trim()
            .to_owned()
    }

    /// Whether the git the tests run is release `major.minor` or newer, as `git version` says.
    pub fn git_is_at_least(major: u32, minor: u32) -> bool {
        let output = Command::new("git").arg("version").output().unwrap();
        let printed = String::from_utf8_lossy(&output.stdout);
        let Some(release) = GitVersion::parse(&printed) else {
            panic!("no release in {printed:?}");
        };
        release >= GitVersion { major, minor }
    }

    /// Runs git in `dir`, panicking on failure, and returns its stdout.
    pub fn run(dir: &Path, args: &[&str]) -> String {
        let output = Command::new("git")
            .current_dir(dir)
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).into_owned()
    }

    /// Moves the pointer of the submodule at `library` in the work tree of `dir` to `moved`.
    pub fn move_pointer(dir: &Path, moved: &str) {
        let library = dir.join("library");
        run(
            &library,
            &["-c", "protocol.file.allow=always", "fetch", "-q", "origin"],
        );
        run(&library, &["checkout", "-q", moved]);
    }

    /// A text of `count` numbered lines.
    pub fn numbered_lines(count: usize) -> String {
        (1..=count).map(|n| format!("line {n}\n")).collect()
    }

    /// Installs `script` as the hook `name`, from a folder of hooks of the test's own.
    #[cfg(unix)]
    pub fn hook(dir: &Path, name: &str, script: &str) {
        use std::os::unix::fs::PermissionsExt;
        let hook = dir.join("hooks").join(name);
        fs::create_dir_all(hook.parent().unwrap()).unwrap();
        fs::write(&hook, format!("#!/bin/sh\n{script}")).unwrap();
        fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
        run(dir, &["config", "core.hooksPath", "hooks"]);
    }

    /// Keeps the user's global settings (signing, hooks) out of the tests.
    pub fn isolate(dir: &Path) {
        run(dir, &["config", "user.name", "Test"]);
        run(dir, &["config", "user.email", "test@example.com"]);
        run(dir, &["config", "commit.gpgsign", "false"]);
        run(dir, &["config", "core.hooksPath", "no-hooks"]);
    }

    /// Adds a bare repository as `origin` and pushes to it, setting the upstream.
    pub fn add_remote(repo: &Repo) -> TempDir {
        let remote = TempDir::new().unwrap();
        run(
            remote.path(),
            &["init", "--bare", "-q", "--initial-branch", "main"],
        );
        repo.git(&["remote", "add", "origin", remote.path().to_str().unwrap()])
            .unwrap();
        push(repo);
        remote
    }

    /// Pushes the current branch where git-agent would, as `delivery::push` does without its
    /// checks of secrets.
    pub fn push(repo: &Repo) {
        let destination = repo.push_destination().unwrap();
        repo.fetch_for_push(&destination).unwrap();
        let commit = repo.head_commit().unwrap().unwrap();
        repo.push_commit(&commit, &destination).unwrap();
        if destination.sets_upstream() {
            repo.set_upstream(&destination).unwrap();
        }
    }

    /// Pushes a commit to `remote` from another clone, like an edit made on GitHub.
    pub fn commit_elsewhere(remote: &TempDir, file: &str, content: &str, subject: &str) {
        let clone = TempDir::new().unwrap();
        run(
            clone.path(),
            &["clone", "-q", remote.path().to_str().unwrap(), "."],
        );
        isolate(clone.path());
        fs::write(clone.path().join(file), content).unwrap();
        run(clone.path(), &["add", "--all"]);
        run(clone.path(), &["commit", "-q", "-m", subject]);
        run(clone.path(), &["push", "-q"]);
    }

    /// A commit with no parent that no branch holds, whose tree has `file` with `content`. HEAD
    /// must be on a branch, with a clean work tree; both are left as they were, though the commit
    /// stays in HEAD's reflog.
    pub fn commit_on_no_branch(dir: &Path, file: &str, content: &str) -> String {
        let branch = run(dir, &["branch", "--show-current"]);
        run(dir, &["switch", "-q", "--orphan", "no-branch"]);
        fs::write(dir.join(file), content).unwrap();
        run(dir, &["add", "--", file]);
        run(dir, &["commit", "-q", "-m", "on no branch"]);
        let commit = run(dir, &["rev-parse", "HEAD"]).trim().to_owned();
        run(dir, &["switch", "-q", branch.trim()]);
        run(dir, &["branch", "-q", "-D", "no-branch"]);
        commit
    }

    /// Makes the repository's one graft give `commit` the `parents`, which git follows unless told
    /// not to, and turns off the hint git gives about grafts on every command.
    pub fn graft(dir: &Path, commit: &str, parents: &[&str]) {
        let file = dir.join(run(dir, &["rev-parse", "--git-path", "info/grafts"]).trim());
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(file, hashes(commit, parents).join(" ") + "\n").unwrap();
        run(dir, &["config", "advice.graftFileDeprecated", "false"]);
    }

    /// A way to have git show a commit with parents it doesn't record, as [`graft`] does.
    pub type ShowParents = fn(&Path, &str, &[&str]);

    /// Grafts as [`graft`] does, then writes a reachability bitmap, and checks that git wrote one.
    pub fn graft_and_write_a_bitmap(dir: &Path, commit: &str, parents: &[&str]) {
        graft(dir, commit, parents);
        run(dir, &["repack", "-a", "-d", "-b", "-q"]);
        let packs = dir.join(run(dir, &["rev-parse", "--git-path", "objects/pack"]).trim());
        let bitmaps = fs::read_dir(packs)
            .unwrap()
            .filter(|entry| entry.as_ref().unwrap().path().extension() == Some("bitmap".as_ref()))
            .count();
        assert_eq!(bitmaps, 1, "git wrote no bitmap");
    }

    /// Gives `commit` the `parents` through `git replace`, which git's reads follow unless told
    /// not to.
    pub fn replace_parents(dir: &Path, commit: &str, parents: &[&str]) {
        run(
            dir,
            &[&["replace", "--graft"], &hashes(commit, parents)[..]].concat(),
        );
    }

    /// `commit` and its `parents`, without the line ends git prints after a hash.
    fn hashes<'a>(commit: &'a str, parents: &[&'a str]) -> Vec<&'a str> {
        [commit]
            .iter()
            .chain(parents)
            .map(|hash| hash.trim())
            .collect()
    }

    /// Whether the repository at `dir` holds the object `hash`, which must be a valid name.
    pub fn has_object(dir: &Path, hash: &str) -> bool {
        let output = Command::new("git")
            .current_dir(dir)
            .args(["cat-file", "-e", hash])
            .output()
            .unwrap();
        match output.status.code() {
            Some(0) => true,
            Some(1) => false,
            _ => panic!(
                "git cat-file -e {hash} failed: {}",
                String::from_utf8_lossy(&output.stderr)
            ),
        }
    }

    /// A repository with lib.rs committed, without the user's global settings
    /// for signing and hooks.
    pub fn isolated_repo() -> (TempDir, Repo) {
        let dir = TempDir::new().unwrap();
        run(dir.path(), &["init", "-q", "--initial-branch", "main"]);
        isolate(dir.path());
        fs::write(dir.path().join("lib.rs"), "fn a() {}\n").unwrap();
        run(dir.path(), &["add", "lib.rs"]);
        run(dir.path(), &["commit", "-q", "-m", "init"]);
        let repo = Repo::open(dir.path()).unwrap();
        (dir, repo)
    }

    /// A repository with a submodule, and that submodule's folder and a new commit
    /// there, for moving it.
    pub fn with_submodule() -> (TempDir, Repo, TempDir, String) {
        let (dir, repo) = isolated_repo();
        let library = TempDir::new().unwrap();
        run(library.path(), &["init", "-q", "--initial-branch", "main"]);
        run(library.path(), &["config", "user.name", "Test"]);
        run(
            library.path(),
            &["config", "user.email", "test@example.com"],
        );
        run(
            library.path(),
            &["commit", "-q", "--allow-empty", "-m", "one"],
        );
        let url = library.path().to_string_lossy().into_owned();
        run(
            dir.path(),
            &[
                "-c",
                "protocol.file.allow=always",
                "submodule",
                "add",
                "-q",
                &url,
                "library",
            ],
        );
        run(dir.path(), &["commit", "-q", "-m", "add the library"]);
        run(
            library.path(),
            &["commit", "-q", "--allow-empty", "-m", "two"],
        );
        let moved = run(library.path(), &["rev-parse", "HEAD"])
            .trim()
            .to_owned();
        (dir, repo, library, moved)
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::{
        add_remote, commit_elsewhere, git_is_at_least, hook, isolate, isolated_repo, push,
    };
    use super::*;
    use std::cell::Cell;
    use tempfile::TempDir;

    fn fields(raw: &[&str]) -> Vec<String> {
        raw.iter().map(ToString::to_string).collect()
    }

    /// How many commits [`Repo::published_commits`] reads for `range`.
    fn published_count(repo: &Repo, range: &[&str]) -> usize {
        repo.published_commits(range, |output, marks| {
            let lines = output.split(b'\n').collect::<io::Result<Vec<_>>>()?;
            Ok(lines
                .iter()
                .filter(|line| matches!(marks.line(line), Ok(LogLine::Commit(_))))
                .count())
        })
        .unwrap()
    }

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

    /// Each mark of a log read a line at a time is a line of its own: a commit's, with its hash,
    /// and the end of its message. A commit's line without a hash fails the read.
    #[test]
    fn tells_the_lines_of_a_log_by_their_marks() {
        let marks = LogMarks::new();
        let (record, field) = (&marks.record, &marks.field);
        let line = |text: &str| marks.line(text.as_bytes());

        let full = format!("1a2b3c4{}", "0".repeat(33));
        assert_eq!(
            line(&format!("{record}{full} 1a2b3c4\n")).unwrap(),
            LogLine::Commit(CommitId::of("1a2b3c4"))
        );
        assert_eq!(line(&format!("{field}\n")).unwrap(), LogLine::MessageEnd);
        assert_eq!(line(field).unwrap(), LogLine::MessageEnd);
        for text in [
            "feat: add b\n".to_owned(),
            "\u{1e}1a2b3c4\n".to_owned(),
            "\u{1f}\n".to_owned(),
            format!("{field} more\n"),
            format!(" {record}1a2b3c4\n"),
            String::new(),
        ] {
            assert_eq!(line(&text).unwrap(), LogLine::Text, "{text:?}");
        }
        for text in [
            format!("{record}\n"),
            format!("{record}not-a-hash\n"),
            format!("{record}1a2b3c4\n"),
            format!("{record}{full} 9f9f9f9\n"),
            format!("{record}{full} \n"),
        ] {
            let error = line(&text).unwrap_err().to_string();
            assert!(error.contains("a commit in it has no hash"), "{text:?}");
        }
        assert!(
            marks
                .stream_format()
                .ends_with(&format!("%H %h%n%B%n{}", marks.field_format()))
        );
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

    #[test]
    fn reads_each_kind_of_raw_entry() {
        let zero = "0".repeat(40);
        let (old, new) = ("a".repeat(40), "b".repeat(40));
        let raw = fields(&[
            &format!(":160000 160000 {old} {new} M"),
            "library",
            &format!(":000000 160000 {zero} {new} A"),
            "a\nb",
            &format!(":160000 000000 {old} {zero} D"),
            "gone lib",
        ]);
        let entry = |mode: &str, object: &str, path: &str| IndexEntry {
            mode: mode.to_owned(),
            object: object.to_owned(),
            path: path.to_owned(),
        };
        assert_eq!(
            raw_entries(&raw).unwrap(),
            [
                entry("160000", &new, "library"),
                entry("160000", &new, "a\nb"),
                entry("000000", &zero, "gone lib"),
            ]
        );
        assert!(raw_entries(&[]).unwrap().is_empty());
    }

    #[test]
    fn refuses_raw_output_it_cant_read() {
        let half = fields(&[":160000 160000 a b M"]);
        assert!(raw_entries(&half).is_err());
        let short = fields(&[":160000 a M", "library"]);
        assert!(raw_entries(&short).is_err());
        let no_colon = fields(&["160000 160000 a b M", "library"]);
        assert!(raw_entries(&no_colon).is_err());
    }

    /// Runs git in `dir`, panicking on failure, and returns its stdout.
    fn run(dir: &Path, args: &[&str]) -> String {
        let output = Command::new("git")
            .current_dir(dir)
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).into_owned()
    }

    fn setup() -> (TempDir, Repo) {
        let dir = TempDir::new().unwrap();
        run(dir.path(), &["init", "-q", "--initial-branch", "main"]);
        isolate(dir.path());
        fs::write(dir.path().join("lib.rs"), "fn a() {}\n").unwrap();
        run(dir.path(), &["add", "lib.rs"]);
        run(dir.path(), &["commit", "-q", "-m", "init"]);
        let repo = Repo::open(dir.path()).unwrap();
        (dir, repo)
    }

    /// Commits a file with Norwegian letters in its name, then changes it.
    fn change_norwegian_file(dir: &Path) {
        fs::write(dir.join("Kjøre.txt"), "en\n").unwrap();
        run(dir, &["add", "--all"]);
        run(dir, &["commit", "-q", "-m", "add the file"]);
        fs::write(dir.join("Kjøre.txt"), "to\n").unwrap();
    }

    fn log(repo: &Repo) -> String {
        repo.git(&["log", "--format=%B", "-1"]).unwrap()
    }

    #[test]
    fn rejects_non_repository() {
        let dir = TempDir::new().unwrap();
        assert!(Repo::open(dir.path()).is_err());
    }

    #[test]
    fn no_changes() {
        let (_dir, repo) = setup();
        assert!(repo.changes(&[]).unwrap().is_none());
    }

    #[test]
    fn unstaged_changes_are_committed_with_all() {
        let (dir, repo) = setup();
        fs::write(dir.path().join("lib.rs"), "fn b() {}\n").unwrap();
        fs::write(dir.path().join("new.rs"), "fn c() {}\n").unwrap();

        let (scope, changes) = repo.changes(&[]).unwrap().unwrap();
        assert_eq!(scope, Scope::Tracked);
        assert!(changes.diff.contains("+fn b() {}"));
        assert_eq!(repo.untracked_count().unwrap(), 1);

        repo.commit("fix: rename a to b", scope, &[], &[]).unwrap();
        assert_eq!(log(&repo).trim(), "fix: rename a to b");
        assert!(repo.changes(&[]).unwrap().is_none());
        assert!(!repo.git_path("GIT_AGENT_MSG").unwrap().exists());
    }

    #[test]
    fn staged_changes_take_priority() {
        let (dir, repo) = setup();
        fs::write(dir.path().join("lib.rs"), "fn b() {}\n").unwrap();
        fs::write(dir.path().join("staged.rs"), "fn s() {}\n").unwrap();
        repo.git(&["add", "staged.rs"]).unwrap();

        let (scope, changes) = repo.changes(&[]).unwrap().unwrap();
        assert_eq!(scope, Scope::Staged);
        assert!(changes.diff.contains("staged.rs"));
        assert!(!changes.diff.contains("lib.rs"));
    }

    #[test]
    fn excluded_files_are_listed_but_not_diffed() {
        let (dir, repo) = setup();
        fs::create_dir(dir.path().join("sub")).unwrap();
        fs::write(dir.path().join("sub/Cargo.lock"), "lock\n").unwrap();
        fs::write(dir.path().join("main.rs"), "fn main() {}\n").unwrap();
        repo.stage_all_except(&[]).unwrap();

        let (_, changes) = repo.changes(&["Cargo.lock".into()]).unwrap().unwrap();
        assert!(changes.stat.contains("sub/Cargo.lock"));
        assert!(!changes.diff.contains("Cargo.lock"));
        assert!(changes.diff.contains("main.rs"));
    }

    #[test]
    fn deleted_files_show_only_their_name() {
        let (dir, repo) = setup();
        fs::remove_file(dir.path().join("lib.rs")).unwrap();

        let (_, changes) = repo.changes(&[]).unwrap().unwrap();
        assert!(changes.diff.contains("deleted file"));
        assert!(!changes.diff.contains("fn a()"));
    }

    #[test]
    fn describes_a_branch_since_it_left_the_remote_base() {
        let (dir, repo) = setup();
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
    fn traces_the_history_of_lines_through_a_rename() {
        use crate::why;
        let (dir, repo) = setup();
        let write = |content: &str| fs::write(dir.path().join("core.rs"), content).unwrap();
        fs::write(
            dir.path().join("lib.rs"),
            "fn a() {}\nfn b() {}\nfn c() {}\n",
        )
        .unwrap();
        repo.commit("feat: add b and c", Scope::Tracked, &[], &[])
            .unwrap();
        run(dir.path(), &["mv", "lib.rs", "core.rs"]);
        repo.commit("refactor: rename lib to core", Scope::Staged, &[], &[])
            .unwrap();
        write("fn a() {}\nfn b2() {}\nfn c() {}\n");
        repo.commit("fix: rename b", Scope::Tracked, &[], &[])
            .unwrap();
        write("// new\nfn a() {}\nfn b2() {}\nfn c() {}\n");
        assert!(repo.in_head("core.rs") && !repo.in_head("lib.rs"));

        let blamed = why::parse_blame(&repo.blame("core.rs", "1,3").unwrap());
        let lines: Vec<(usize, bool)> = blamed
            .iter()
            .map(|line| (line.line, line.is_committed()))
            .collect();
        assert_eq!(lines, [(1, false), (2, true), (3, true)]);
        let summaries = repo.summaries(&[&blamed[1].hash, &blamed[2].hash]).unwrap();
        let subjects: Vec<&str> = summaries.iter().map(|s| s.subject.as_str()).collect();
        assert_eq!(subjects, ["init", "fix: rename b"]);
        assert!(summaries[0].short.len() >= 7 && summaries[0].date.len() == 10);

        let hunks = why::parse_hunks(&repo.uncommitted_hunks("core.rs").unwrap());
        assert_eq!(why::head_line(&hunks, 3), Some(2));
        let history =
            why::parse_history(&repo.line_history("core.rs", "2,2", 10).unwrap()).unwrap();
        let subjects: Vec<&str> = history.iter().map(|c| c.message.as_str()).collect();
        assert_eq!(subjects.first(), Some(&"fix: rename b"));
        assert_eq!(subjects.last(), Some(&"feat: add b and c"));
        assert!(history[0].patch.contains("-fn b() {}\n+fn b2() {}"));
        // Before the rename, the lines were in lib.rs.
        assert!(history.last().unwrap().patch.contains("lib.rs"));
        assert_eq!(history[0].author, "Test");
    }

    #[test]
    fn finds_methods_with_the_built_in_diff_drivers() {
        let (dir, repo) = setup();
        let code = "struct Repo;\n\nimpl Repo {\n    fn has_open(&self) {}\n\n    \
                    pub fn open() -> Self {\n        Repo\n    }\n}\n";
        fs::write(dir.path().join("lib.rs"), code).unwrap();
        repo.commit("feat: open", Scope::Tracked, &[], &[]).unwrap();
        let word = crate::why::Target {
            path: "lib.rs".into(),
            lines: crate::why::Lines::Function("open".into()),
        }
        .ranges()
        .remove(0);
        // Without a driver, git only finds what starts at the first column.
        let err = repo.blame("lib.rs", &word).unwrap_err();
        assert!(err.to_string().contains("no match"), "{err}");

        let attributes = repo.git_path("test-attributes").unwrap();
        repo.write_function_attributes(&attributes).unwrap();
        let drivers = repo.with_attributes(attributes);
        let blamed = crate::why::parse_blame(&drivers.blame("lib.rs", &word).unwrap());
        let lines: Vec<usize> = blamed.iter().map(|line| line.line).collect();
        assert_eq!(lines, [6, 7, 8, 9]);
        let history = drivers.line_history("lib.rs", &word, 5).unwrap();
        let history = history.text();
        assert!(history.contains("feat: open") && history.contains("+    pub fn open()"));
    }

    #[test]
    fn resolves_commits_and_their_parents() {
        let (dir, repo) = setup();
        fs::write(dir.path().join("lib.rs"), "fn b() {}\n").unwrap();
        repo.commit("feat: b\n\nWhy b.", Scope::Tracked, &[], &[])
            .unwrap();
        let head = repo.resolve("HEAD").unwrap().unwrap();
        let first = repo.resolve("HEAD~1").unwrap().unwrap();
        assert_eq!(repo.parents(&head).unwrap(), std::slice::from_ref(&first));
        assert!(repo.parents(&first).unwrap().is_empty());
        assert!(repo.resolve("no-such-branch").unwrap().is_none());
        assert!(repo.resolve("--all").unwrap().is_none());
        assert!(repo.is_branch("main") && !repo.is_branch("HEAD~1"));

        let empty = repo.empty_tree().unwrap();
        let changes = repo.changes_between(&[&empty, &first], &[]).unwrap();
        assert!(changes.diff.contains("+fn a() {}"));
        let commits = repo.commits(&["--max-count=1", &head]).unwrap();
        assert_eq!(commits.len(), 1);
        assert_eq!(commits[0].message, "- feat: b\n  Why b.");
        assert_eq!(commits[0].author, "Test");
        // Without a remote, branches start from main.
        assert_eq!(repo.default_base().unwrap(), "main");
    }

    #[test]
    fn creates_a_branch_that_takes_the_changes_along() {
        let (dir, repo) = setup();
        let remote = add_remote(&repo);
        commit_elsewhere(&remote, "LICENSE", "MIT\n", "docs: add license");
        run(dir.path(), &["fetch", "-q"]);
        run(dir.path(), &["branch", "-q", "fix/old"]);
        // Each once, though main is also origin/main.
        let mut names = repo.branch_names().unwrap();
        names.sort();
        assert_eq!(names, ["fix/old", "main"]);
        assert!(repo.is_valid_branch_name("feat/add-cache"));
        assert!(!repo.is_valid_branch_name("feat/add cache"));
        assert!(!repo.is_valid_branch_name("-x"));

        fs::write(dir.path().join("lib.rs"), "fn b() {}\n").unwrap();
        repo.create_branch("feat/b", Some("origin/main")).unwrap();
        assert_eq!(repo.current_branch().unwrap(), "feat/b");
        // It starts from the remote's latest commit, and the change came along.
        assert!(dir.path().join("LICENSE").exists());
        assert!(repo.has_uncommitted_changes().unwrap());
        // It doesn't track origin/main, so its first push makes origin/feat/b.
        assert!(!repo.has_upstream());
        repo.commit("feat: b", Scope::Tracked, &[], &[]).unwrap();
        push(&repo);
        let pushed = run(remote.path(), &["log", "--format=%s", "-1", "feat/b"]);
        assert_eq!(pushed.trim(), "feat: b");
        assert_eq!(repo.branch_names().unwrap().len(), 3);
        assert!(repo.create_branch("feat/b", None).is_err());
    }

    #[test]
    fn rewrites_commits_without_touching_the_work_tree() {
        let (dir, repo) = setup();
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

    /// A commit message can hold the bytes that separate commits in `git log`'s output, with
    /// lines meant for a rebase between them; the reads still give the one real commit.
    #[test]
    fn reads_a_commit_whose_message_holds_separator_bytes() {
        let (dir, repo) = setup();
        let base = run(dir.path(), &["rev-parse", "--short", "HEAD"]);
        let base = base.trim();
        fs::write(dir.path().join("b.txt"), "b\n").unwrap();
        run(dir.path(), &["add", "b.txt"]);
        let message = format!(
            "subject\n\n\u{1e}{base}\nexec echo injected\npick {base}\u{1f}more\n\u{1f}tail"
        );
        run(dir.path(), &["commit", "-q", "-m", &message]);
        let head = run(dir.path(), &["rev-parse", "--short", "HEAD"]);

        let patches = repo.commit_patches(&["-1"], &[]).unwrap();
        assert_eq!(patches.len(), 1);
        assert_eq!(patches[0].id.short(), head.trim());
        assert!(
            patches[0].message.contains("exec echo injected"),
            "{patches:?}"
        );
        assert!(patches[0].message.ends_with("tail"), "{patches:?}");
        assert!(
            patches[0]
                .patch
                .trim_start()
                .starts_with("diff --git a/b.txt")
        );
        let commits = repo.commits(&["--max-count=1", "HEAD"]).unwrap();
        assert_eq!(commits.len(), 1);
        assert_eq!(commits[0].id.short(), head.trim());
        assert!(commits[0].message.ends_with("tail"), "{commits:?}");
    }

    #[test]
    fn detached_head_has_no_branch() {
        let (dir, repo) = setup();
        run(dir.path(), &["switch", "-q", "--detach"]);
        let err = repo.current_branch().unwrap_err();
        assert!(err.to_string().contains("detached"));
    }

    #[test]
    fn shows_file_names_as_they_are_whatever_the_setting_is() {
        for setting in [None, Some("true"), Some("false")] {
            let (dir, repo) = setup();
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
    fn keeps_a_patch_in_ascii_whatever_the_setting_is() {
        for setting in [None, Some("true"), Some("false")] {
            let (dir, repo) = setup();
            if let Some(setting) = setting {
                run(dir.path(), &["config", "core.quotePath", setting]);
            }
            change_norwegian_file(dir.path());
            let patch = repo.patch(Scope::Tracked).unwrap();
            assert!(
                patch.starts_with("diff --git \"a/Kj\\303\\270re.txt\" \"b/Kj\\303\\270re.txt\""),
                "{setting:?}: {patch}"
            );
        }
    }

    #[test]
    fn lists_included_paths_in_the_form_a_parsed_patch_names_them() {
        let (dir, repo) = setup();
        for name in ["Kjøre.txt", "tab\there.txt", "skip.lock"] {
            fs::write(dir.path().join(name), "en\n").unwrap();
        }
        run(dir.path(), &["add", "--all"]);
        let included = repo
            .included_paths(Scope::Staged, &["*.lock".to_owned()])
            .unwrap();
        let expected = ["Kjøre.txt", "tab\\there.txt"].map(str::to_owned);
        assert_eq!(included, HashSet::from(expected));
    }

    #[test]
    fn finds_the_names_of_the_candidates_among_the_files_in_head() {
        let (dir, repo) = setup();
        fs::create_dir_all(dir.path().join("deep/er")).unwrap();
        for name in [
            "Kjøre.txt",
            "deep/guide.md",
            "deep/er/guide.md",
            "deep/er/tab\there.txt",
        ] {
            fs::write(dir.path().join(name), "en\n").unwrap();
        }
        run(dir.path(), &["add", "--all"]);
        run(dir.path(), &["commit", "-q", "-m", "add files"]);
        fs::write(dir.path().join("staged.txt"), "en\n").unwrap();
        run(dir.path(), &["add", "--all"]);
        let sub = Repo::open(dir.path().join("deep")).unwrap();
        let candidates: HashSet<String> = [
            "Kjøre.txt",
            "guide.md",
            "tab\\there.txt",
            "staged.txt",
            "deep",
            "er",
            "new.md",
        ]
        .map(str::to_owned)
        .into();
        let expected: HashSet<String> = ["Kjøre.txt", "guide.md", "tab\\there.txt"]
            .map(str::to_owned)
            .into();
        for repo in [&repo, &sub] {
            assert_eq!(repo.names_in_head(&candidates).unwrap(), expected);
        }
    }

    #[test]
    fn reads_no_names_when_there_are_no_candidates() {
        let dir = TempDir::new().unwrap();
        run(dir.path(), &["init", "-q", "--initial-branch", "main"]);
        let repo = Repo::open(dir.path()).unwrap();
        assert!(repo.names_in_head(&HashSet::new()).unwrap().is_empty());
        let candidates = HashSet::from(["guide.md".to_owned()]);
        let error = repo.names_in_head(&candidates).unwrap_err();
        assert!(format!("{error:#}").contains("HEAD"), "{error:#}");
    }

    #[test]
    #[cfg(unix)]
    fn leaves_the_quoting_setting_alone_for_commit_hooks() {
        let (dir, repo) = setup();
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

    #[test]
    fn leaves_only_a_submodules_commit_in_a_patch() {
        let old = "a".repeat(40);
        let new = "b".repeat(40);
        let header = "diff --git a/library b/library\n";
        let moved = format!(
            "{header}index aaaaaaa..bbbbbbb 160000\n--- a/library\n+++ b/library\n@@ -1 +1 @@\n\
             -Subproject commit {old}\n+Subproject commit {new}\n"
        );
        let dirty_too = moved.replace(
            &format!("+Subproject commit {new}"),
            &format!("+Subproject commit {new}-dirty"),
        );
        let only_dirty = format!(
            "{header}--- a/library\n+++ b/library\n@@ -1 +1 @@\n\
             -Subproject commit {old}\n+Subproject commit {old}-dirty\n"
        );
        let other = "diff --git a/a.txt b/a.txt\nindex 1..2 100644\n--- a/a.txt\n+++ b/a.txt\n\
                     @@ -1 +1 @@\n-a\n+b\n";
        // A file whose text only looks like this stays as it is.
        let lookalike = format!(
            "diff --git a/n.txt b/n.txt\nindex 1..2 100644\n--- a/n.txt\n+++ b/n.txt\n@@ -1 +1 @@\n\
             -Subproject commit {old}\n+Subproject commit {old}-dirty\n"
        );
        assert_eq!(without_dirty_submodules(&moved), moved);
        assert_eq!(without_dirty_submodules(&dirty_too), moved);
        assert_eq!(without_dirty_submodules(&only_dirty), "");
        assert_eq!(without_dirty_submodules(other), other);
        assert_eq!(without_dirty_submodules(&lookalike), lookalike);
        assert_eq!(
            without_dirty_submodules(&format!("{only_dirty}{other}{dirty_too}")),
            format!("{other}{moved}")
        );
        assert_eq!(without_dirty_submodules(""), "");
    }

    #[test]
    fn tells_when_a_conflict_is_unresolved() {
        let (dir, repo) = setup();
        assert!(repo.unmerged_paths().unwrap().is_empty());
        let blob = run(dir.path(), &["rev-parse", "HEAD:lib.rs"]);
        let entry = format!("100644,{},lib.rs", blob.trim());
        run(dir.path(), &["update-index", "--force-remove", "lib.rs"]);
        run(
            dir.path(),
            &["update-index", "--add", "--cacheinfo", &entry],
        );
        assert!(repo.unmerged_paths().unwrap().is_empty());
        let mut child = Command::new("git")
            .current_dir(dir.path())
            .args(["update-index", "--index-info"])
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        let unmerged = format!(
            "0 {} 0\tlib.rs\n100644 {} 2\tlib.rs\n",
            "0".repeat(40),
            blob.trim()
        );
        child
            .stdin
            .as_mut()
            .unwrap()
            .write_all(unmerged.as_bytes())
            .unwrap();
        assert!(child.wait().unwrap().success());
        assert_eq!(repo.unmerged_paths().unwrap(), ["lib.rs"]);
    }

    #[test]
    fn sees_changes_whatever_an_external_diff_says() {
        let (dir, repo) = setup();
        run(dir.path(), &["config", "diff.external", "true"]);
        run(dir.path(), &["config", "diff.trustExitCode", "true"]);
        assert!(repo.changes(&[]).unwrap().is_none());
        fs::write(dir.path().join("lib.rs"), "fn b() {}\n").unwrap();
        assert!(repo.changes(&[]).unwrap().is_some());
        let tree = repo.tree("HEAD").unwrap();
        assert!(repo.differs_from_tree(Scope::Tracked, &tree).unwrap());
    }

    #[test]
    fn keeps_hooks_off_for_a_scratch_index() {
        let (dir, repo) = setup();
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

    /// The `git commit` of `scope` in `repo` with `message`, as `Repo::commit` builds it, in the
    /// C locale, so that git says what the tests expect.
    fn commit_of(repo: &Repo, scope: Scope, message: &str) -> Command {
        let file = repo.git_path("TEST_MESSAGE").unwrap();
        fs::write(&file, format!("{message}\n")).unwrap();
        let mut command = repo.commit_command(&file, scope, &[], &[]);
        command.env("LC_ALL", "C");
        command
    }

    /// Runs `command` as `Repo::commit` does, with a pipe for git's stderr that a thread reads as
    /// git writes, so that a hook that prints a lot can't make git wait, and gives how git ended
    /// and what it wrote to stderr.
    fn run_with_output(command: Command) -> (CommitRun, String) {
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
        let (dir, repo) = setup();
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
        let (dir, repo) = setup();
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
        let (dir, repo) = setup();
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
        let (dir, repo) = setup();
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
        let (dir, repo) = setup();
        fs::write(dir.path().join("lib.rs"), "fn b() {}\n").unwrap();
        let err = repo
            .commit("feat: x", Scope::Tracked, &["--no-such-flag".into()], &[])
            .unwrap_err();
        let saved = repo.git_path("GIT_AGENT_MSG").unwrap();
        assert!(err.to_string().contains("GIT_AGENT_MSG"));
        assert_eq!(fs::read_to_string(saved).unwrap(), "feat: x\n");
    }

    /// Stores `bytes` in `dir`'s repository as a blob, and returns its hash.
    fn stored(dir: &Path, bytes: &[u8]) -> String {
        fs::write(dir.join("blob.tmp"), bytes).unwrap();
        let hash = run(dir, &["hash-object", "-w", "--", "blob.tmp"]);
        fs::remove_file(dir.join("blob.tmp")).unwrap();
        hash.trim().to_owned()
    }

    #[test]
    fn reads_the_sizes_of_many_blobs_with_one_git() {
        let (dir, repo) = setup();
        let contents = [&b"one\n"[..], b"", b"\0two\nlines\0"];
        let blobs = contents.map(|bytes| stored(dir.path(), bytes));

        let sizes = repo.blob_sizes(&blobs).unwrap();

        assert_eq!(sizes.len(), 3);
        let expected = contents.map(|bytes| bytes.len() as u64);
        assert_eq!(blobs.map(|hash| sizes[&hash]), expected);
        assert!(repo.blob_sizes(&[]).unwrap().is_empty());
    }

    /// A blob git doesn't have, an object that isn't a blob, or a word that isn't a hash fails,
    /// rather than pass for an empty blob.
    #[test]
    fn fails_to_size_what_isnt_a_blob() {
        let (dir, repo) = setup();
        let blob = stored(dir.path(), b"one\n");
        let tree = run(dir.path(), &["rev-parse", "HEAD^{tree}"])
            .trim()
            .to_owned();
        for wrong in ["1".repeat(40), tree, "--batch".to_owned()] {
            let error = repo.blob_sizes(&[blob.clone(), wrong.clone()]).unwrap_err();
            assert!(error.to_string().contains(&wrong), "{error}");
        }
    }

    #[test]
    fn reads_whole_blobs_one_after_another_from_one_git() {
        let (dir, repo) = setup();
        let contents = [&b"\0binary\nwith\nline ends\n\0"[..], b"", b"text\n"];
        let blobs = contents.map(|bytes| stored(dir.path(), bytes));
        let mut batch = repo.blob_batch().unwrap();

        for (hash, bytes) in blobs.iter().zip(contents).chain(blobs.iter().zip(contents)) {
            assert_eq!(batch.read(hash, bytes.len() as u64).unwrap(), bytes);
        }
    }

    /// The batch fails on a blob it can't read, and on a size other than the one git gives, so
    /// it never holds more than it was told.
    #[test]
    fn fails_to_read_a_blob_git_lacks_or_of_another_size() {
        let (dir, repo) = setup();
        let blob = stored(dir.path(), b"text\n");
        let batch = || repo.blob_batch().unwrap();

        assert!(batch().read(&"1".repeat(40), 4).is_err());
        assert!(batch().read("HEAD", 4).is_err());
        let error = batch().read(&blob, 1 << 40).unwrap_err();
        assert!(
            format!("{error:#}").contains("not 1099511627776"),
            "{error:#}"
        );
    }

    /// git takes a 64-digit name in a repository of 40-digit hashes, or a hash in capitals, for a
    /// ref's name, and answers with what that names: such an answer isn't taken for the hash.
    #[test]
    fn fails_on_a_hash_git_takes_for_a_name() {
        let dir = TempDir::new().unwrap();
        run(
            dir.path(),
            &[
                "init",
                "-q",
                "--object-format=sha1",
                "--initial-branch",
                "main",
            ],
        );
        isolate(dir.path());
        let repo = Repo::open(dir.path()).unwrap();
        let blob = stored(dir.path(), b"text\n");
        let long = "a".repeat(64);
        run(dir.path(), &["tag", &long, &blob]);
        for name in [long, blob.to_uppercase()] {
            assert!(
                repo.blob_sizes(std::slice::from_ref(&name)).is_err(),
                "{name}"
            );
            assert!(repo.blob_batch().unwrap().read(&name, 5).is_err(), "{name}");
        }
    }

    fn names(list: &[&str]) -> Vec<String> {
        list.iter().map(|name| name.to_string()).collect()
    }

    #[test]
    fn resets_only_the_paths_it_is_given() {
        let (dir, repo) = setup();
        for name in ["a*", "ab", "blå bær", ":colon"] {
            fs::write(dir.path().join(name), "one\n").unwrap();
        }
        run(dir.path(), &["add", "--all"]);
        run(dir.path(), &["commit", "-q", "-m", "add them"]);
        for name in ["a*", "ab", "blå bær", ":colon"] {
            fs::write(dir.path().join(name), "two\n").unwrap();
        }
        run(dir.path(), &["add", "--all"]);

        repo.reset_paths("HEAD", &[]).unwrap();
        assert_eq!(repo.staged_against("HEAD").unwrap().len(), 4);

        repo.reset_paths("HEAD", &names(&["a*", "blå bær", ":colon"]))
            .unwrap();
        assert_eq!(repo.staged_against("HEAD").unwrap(), ["ab"]);
        assert_eq!(fs::read_to_string(dir.path().join("a*")).unwrap(), "two\n");
    }

    #[test]
    fn lists_both_paths_of_a_rename_as_changed() {
        let (dir, repo) = setup();
        fs::write(dir.path().join("old.txt"), "the same text\n").unwrap();
        run(dir.path(), &["add", "--all"]);
        run(dir.path(), &["commit", "-q", "-m", "add old"]);
        run(dir.path(), &["mv", "old.txt", "new.txt"]);
        run(dir.path(), &["commit", "-q", "-m", "rename"]);
        assert_eq!(
            repo.changed_between("HEAD~", "HEAD").unwrap(),
            ["new.txt", "old.txt"]
        );
        assert!(repo.changed_between("HEAD", "HEAD").unwrap().is_empty());
    }

    #[test]
    fn stages_all_but_what_it_is_told_to_leave_out_from_a_subfolder() {
        let (dir, _repo) = setup();
        fs::create_dir(dir.path().join("sub")).unwrap();
        for name in [
            "keep.txt",
            "key*.pem",
            "key1.pem",
            "sub/deep.o",
            "sub/keep.txt",
        ] {
            fs::write(dir.path().join(name), "x\n").unwrap();
        }
        let repo = Repo::open(dir.path().join("sub")).unwrap();
        repo.stage_all_except(&names(&[
            ":(top,exclude,literal)key*.pem",
            ":(top,exclude,glob)**/*.o",
        ]))
        .unwrap();
        let staged = run(dir.path(), &["diff", "--cached", "--name-only"]);
        assert_eq!(staged, "keep.txt\nkey1.pem\nsub/keep.txt\n");
    }

    #[test]
    fn stages_everything_with_nothing_to_leave_out() {
        let (dir, repo) = setup();
        fs::write(dir.path().join("a.txt"), "x\n").unwrap();
        repo.stage_all_except(&[]).unwrap();
        assert_eq!(repo.staged_against("HEAD").unwrap(), ["a.txt"]);
    }

    #[test]
    fn lists_conflicts_outside_the_folder_whatever_diff_relative_says() {
        let (dir, _repo) = setup();
        fs::create_dir(dir.path().join("sub")).unwrap();
        fs::write(dir.path().join("sub/s.txt"), "s\n").unwrap();
        fs::write(dir.path().join("f.txt"), "base\n").unwrap();
        run(dir.path(), &["add", "--all"]);
        run(dir.path(), &["commit", "-q", "-m", "base"]);
        fs::write(dir.path().join("f.txt"), "stashed\n").unwrap();
        run(dir.path(), &["stash", "-q"]);
        fs::write(dir.path().join("f.txt"), "theirs\n").unwrap();
        run(dir.path(), &["commit", "-q", "-a", "-m", "theirs"]);
        let popped = Command::new("git")
            .current_dir(dir.path())
            .args(["stash", "pop", "-q"])
            .output()
            .unwrap();
        assert!(!popped.status.success());
        run(dir.path(), &["config", "diff.relative", "true"]);
        let repo = Repo::open(dir.path().join("sub")).unwrap();
        assert_eq!(repo.unmerged_paths().unwrap(), ["f.txt"]);
        fs::write(dir.path().join("sub/s.txt"), "s2\n").unwrap();
        run(dir.path(), &["add", "sub/s.txt"]);
        assert_eq!(repo.staged_paths().unwrap(), ["f.txt", "sub/s.txt"]);
    }

    #[test]
    fn reads_all_the_changes_from_a_subfolder_whatever_diff_relative_says() {
        let (dir, _repo) = setup();
        fs::create_dir(dir.path().join("sub")).unwrap();
        fs::write(dir.path().join("sub/s.txt"), "s\n").unwrap();
        run(dir.path(), &["add", "--all"]);
        run(dir.path(), &["commit", "-q", "-m", "add sub"]);
        run(dir.path(), &["config", "diff.relative", "true"]);
        let repo = Repo::open(dir.path().join("sub")).unwrap();

        fs::write(dir.path().join("lib.rs"), "fn b() {}\n").unwrap();
        let (scope, changes) = repo.changes(&[]).unwrap().expect("a change outside sub/");
        assert_eq!(scope, Scope::Tracked);
        assert!(changes.diff.contains("+++ b/lib.rs"), "{}", changes.diff);
        assert!(changes.stat.contains("lib.rs"), "{}", changes.stat);

        fs::write(dir.path().join("sub/s.txt"), "s2\n").unwrap();
        run(dir.path(), &["add", "--all"]);
        let (scope, changes) = repo.changes(&[]).unwrap().unwrap();
        assert_eq!(scope, Scope::Staged);
        for name in ["lib.rs", "sub/s.txt"] {
            assert!(
                changes.diff.contains(&format!("+++ b/{name}")),
                "{}",
                changes.diff
            );
        }
        let patch = repo.patch(Scope::Staged).unwrap();
        assert!(patch.contains("+++ b/lib.rs") && patch.contains("+++ b/sub/s.txt"));
        assert_eq!(
            repo.included_paths(Scope::Staged, &[]).unwrap(),
            HashSet::from(["lib.rs".to_owned(), "sub/s.txt".to_owned()])
        );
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

    #[test]
    fn lists_a_conflicted_submodule_under_any_ignore_setting() {
        let (dir, repo, _library, moved) = test_support::with_submodule();
        let base = run(dir.path(), &["rev-parse", "HEAD:library"]);
        let info = format!(
            "0 {zero} 0\tlibrary\n160000 {base} 1\tlibrary\n160000 {moved} 2\tlibrary\n\
             160000 {base} 3\tlibrary\n",
            zero = "0".repeat(40),
            base = base.trim()
        );
        let mut child = Command::new("git")
            .current_dir(dir.path())
            .args(["update-index", "--index-info"])
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .as_mut()
            .unwrap()
            .write_all(info.as_bytes())
            .unwrap();
        assert!(child.wait().unwrap().success());
        for (key, value) in [
            ("submodule.library.ignore", "all"),
            ("diff.ignoreSubmodules", "all"),
        ] {
            run(dir.path(), &["config", key, value]);
            assert_eq!(repo.unmerged_paths().unwrap(), ["library"], "{key}");
        }
    }

    #[test]
    fn lists_unmerged_files_once_each_with_their_real_names() {
        let (dir, repo) = setup();
        fs::write(dir.path().join("Kjøre.txt"), "base\n").unwrap();
        run(dir.path(), &["add", "--all"]);
        run(dir.path(), &["commit", "-q", "-m", "base"]);
        fs::write(dir.path().join("Kjøre.txt"), "stashed\n").unwrap();
        run(dir.path(), &["stash", "-q"]);
        fs::write(dir.path().join("Kjøre.txt"), "theirs\n").unwrap();
        run(dir.path(), &["commit", "-q", "-a", "-m", "theirs"]);
        let popped = Command::new("git")
            .current_dir(dir.path())
            .args(["stash", "pop", "-q"])
            .output()
            .unwrap();
        assert!(!popped.status.success());
        assert_eq!(repo.unmerged_paths().unwrap(), ["Kjøre.txt"]);
    }

    #[test]
    fn finds_pointers_the_diff_hides_under_a_submodule_setting() {
        let (dir, repo, _library, moved) = test_support::with_submodule();
        run(dir.path(), &["config", "submodule.library.ignore", "all"]);
        test_support::move_pointer(dir.path(), &moved);
        assert!(!repo.has_diff(&[]).unwrap());
        assert_eq!(repo.hidden_changed_pointers().unwrap(), ["library"]);
        assert!(repo.hidden_staged_pointers().unwrap().is_empty());

        run(dir.path(), &["add", "--all"]);
        assert!(!repo.has_diff(&["--cached"]).unwrap());
        assert_eq!(repo.hidden_staged_pointers().unwrap(), ["library"]);
    }

    #[test]
    fn finds_only_staged_pointers_under_the_diff_setting() {
        let (dir, repo, _library, moved) = test_support::with_submodule();
        run(dir.path(), &["config", "diff.ignoreSubmodules", "all"]);
        test_support::move_pointer(dir.path(), &moved);
        assert!(repo.hidden_changed_pointers().unwrap().is_empty());
        assert!(repo.hidden_staged_pointers().unwrap().is_empty());

        run(dir.path(), &["add", "--all"]);
        assert_eq!(repo.hidden_staged_pointers().unwrap(), ["library"]);
    }

    #[test]
    fn finds_no_hidden_pointers_when_the_diff_shows_them_or_nothing_moved() {
        let (dir, repo, _library, moved) = test_support::with_submodule();
        assert!(repo.hidden_changed_pointers().unwrap().is_empty());
        fs::write(dir.path().join("library/loose.txt"), "dirty\n").unwrap();
        run(dir.path(), &["config", "submodule.library.ignore", "all"]);
        assert!(repo.hidden_changed_pointers().unwrap().is_empty());
        run(
            dir.path(),
            &["config", "--unset", "submodule.library.ignore"],
        );
        fs::remove_file(dir.path().join("library/loose.txt")).unwrap();
        test_support::move_pointer(dir.path(), &moved);
        assert!(repo.hidden_changed_pointers().unwrap().is_empty());
        run(dir.path(), &["add", "--all"]);
        assert!(repo.hidden_staged_pointers().unwrap().is_empty());
    }

    #[test]
    fn lists_a_hidden_pointer_a_commit_changed() {
        let (dir, repo, _library, moved) = test_support::with_submodule();
        run(dir.path(), &["config", "submodule.library.ignore", "all"]);
        test_support::move_pointer(dir.path(), &moved);
        run(dir.path(), &["add", "--all"]);
        run(dir.path(), &["commit", "-q", "-m", "move the library"]);
        assert_eq!(repo.changed_between("HEAD~", "HEAD").unwrap(), ["library"]);
    }

    /// Every pathspec git-agent writes means what it does by git's default, whatever the
    /// environment says.
    #[test]
    fn runs_git_without_the_settings_that_change_what_a_pathspec_means() {
        let (_dir, repo) = setup();
        let command = repo.command(&["status"]);
        let mut expected = PATHSPEC_SETTINGS.map(str::to_owned);
        expected.sort();
        assert_eq!(test_support::removed_variables(&command), expected);
    }

    /// Output whose marks didn't come out as written, as with a log encoding such as UTF-16,
    /// fails rather than read as no commits.
    /// A record of [`Repo::commits`]'s log names its commit by both hashes, and fails the read
    /// rather than be skipped when they don't fit: a record that isn't one, as when the marks
    /// didn't come out as written.
    #[test]
    fn reads_a_commit_from_its_record_and_refuses_one_without_its_hashes() {
        let full = format!("1a2b3c4{}", "0".repeat(33));
        let commit = commit_of_record(&format!(
            "{full}\n1a2b3c4\nAnn\n2025-10-02\nfeat: add b\n\nb replaces a.  "
        ))
        .unwrap();
        assert_eq!(commit.id, CommitId::of("1a2b3c4"));
        assert_eq!(commit.author, "Ann");
        assert_eq!(commit.message, "- feat: add b\n\n  b replaces a.");
        for broken in [
            "Good \"git\" signature for ann@example.com".to_owned(),
            format!("{full}\n9f9f9f9\nAnn"),
            "1a2b3c4\n1a2b3c4\nAnn".to_owned(),
            full.clone(),
        ] {
            let error = commit_of_record(&broken).unwrap_err().to_string();
            assert!(error.contains("a commit in it has no hash"), "{broken:?}");
        }
    }

    /// Stands in for gpg the way git calls it, on every git git-agent supports: `-bsau <key>` signs
    /// what comes in, and `--verify <signature> -` finds a signature by ann@example.com good. Each
    /// status line follows a newline, as git 2.31 looks for it.
    #[cfg(unix)]
    const STAND_IN_FOR_GPG: &str = r#"#!/bin/sh
cat > /dev/null
case " $* " in
*" --verify "*)
    printf '\n[GNUPG:] GOODSIG 0123456789ABCDEF Ann <ann@example.com>\n'
    printf 'gpg: Good signature from "Ann <ann@example.com>"\n' >&2
    ;;
*)
    printf '%s\n' '-----BEGIN PGP SIGNATURE-----' '' 'c3RhbmQtaW4=' '-----END PGP SIGNATURE-----'
    printf '\n[GNUPG:] SIG_CREATED D 22 8 00 0 0123456789ABCDEF\n' >&2
    ;;
esac
"#;

    /// Signs every commit in `dir` through the stand-in for gpg, and has `git log` show each
    /// signature's check, which names ann@example.com, before the record git-agent asks for.
    #[cfg(unix)]
    fn sign_commits_and_show_signatures(dir: &Path) {
        use std::os::unix::fs::PermissionsExt;
        let signer = dir.join(".git").join("stand-in-for-gpg");
        fs::write(&signer, STAND_IN_FOR_GPG).unwrap();
        fs::set_permissions(&signer, fs::Permissions::from_mode(0o755)).unwrap();
        run(dir, &["config", "gpg.program", &signer.to_string_lossy()]);
        run(dir, &["config", "user.signingkey", "ann@example.com"]);
        run(dir, &["config", "commit.gpgsign", "true"]);
        run(dir, &["config", "log.showSignature", "true"]);
    }

    /// The logs git-agent reads ask git not to show signatures, so no reader fails, or takes a
    /// signature's check, which names the signer, for part of a message or a patch.
    #[test]
    #[cfg(unix)]
    fn reads_signed_commits_whatever_log_show_signature_says() {
        let (dir, repo) = isolated_repo();
        let dir = dir.path();
        sign_commits_and_show_signatures(dir);
        for text in ["fn b() {}\n", "fn c() {}\n"] {
            fs::write(dir.join("lib.rs"), text).unwrap();
            run(dir, &["commit", "-q", "-am", "change lib"]);
        }
        let shown = run(dir, &["log", "-1"]);
        assert!(
            shown.contains("Good signature from \"Ann <ann@example.com>\""),
            "git shows no signature check: {shown}"
        );

        let commits = repo.commits(&["HEAD~2..HEAD"]).unwrap();
        let patches = repo.commit_patches(&["HEAD~2..HEAD"], &[]).unwrap();
        let lines = repo.line_history("lib.rs", "1,1", 10).unwrap();
        let history = crate::why::parse_history(&lines).unwrap();

        assert_eq!((commits.len(), patches.len(), history.len()), (2, 2, 3));
        let texts = commits
            .iter()
            .map(|commit| commit.message.as_str())
            .chain(
                patches
                    .iter()
                    .flat_map(|patch| [patch.message.as_str(), &patch.patch]),
            )
            .chain(
                history
                    .iter()
                    .flat_map(|change| [change.message.as_str(), &change.patch]),
            );
        for text in texts {
            assert!(
                !text.contains("ignature") && !text.contains("ann@example.com"),
                "{text}"
            );
        }
    }

    #[test]
    fn refuses_a_list_of_commits_with_a_record_that_has_no_hash() {
        let patches = |text: &str| MarkedLog::plain(text).patches();
        let full = format!("1a2b3c4{}", "0".repeat(33));
        let read = patches(&format!(
            "\u{1e}{full}\u{1f}1a2b3c4\u{1f}subject\n\u{1f}diff --git a/x b/x\n"
        ))
        .unwrap();
        assert_eq!(read.len(), 1);
        assert_eq!(
            (read[0].id.clone(), read[0].message.as_str()),
            (CommitId::of("1a2b3c4"), "subject")
        );
        assert!(patches("").unwrap().is_empty());
        assert!(patches("\n").unwrap().is_empty());
        for broken in [
            "1a2b3c4 subject diff --git a/x b/x",
            "\u{1e}not a hash\u{1f}subject\u{1f}",
            "\u{1e}\u{1f}subject\u{1f}diff --git a/x b/x",
            "\u{1e}1a2\u{1f}subject\u{1f}",
            "\u{1e}1a2b3c4\u{1f}subject\u{1f}diff --git a/x b/x",
            &format!("\u{1e}{full}\u{1f}9f9f9f9\u{1f}subject\u{1f}"),
        ] {
            assert!(patches(broken).is_err(), "{broken:?}");
        }
    }

    /// `git replace` can swap HEAD for a tag of another commit, but a commit's parent, and what
    /// a push sends, is HEAD as it is.
    #[test]
    fn resolves_a_commit_as_it_is_whatever_a_replacement_says() {
        let (dir, repo) = setup();
        let dir = dir.path();
        let head = run(dir, &["rev-parse", "HEAD"]);
        let other = run(dir, &["commit-tree", "-m", "other", "HEAD^{tree}"]);
        let tag = [
            "-c",
            "tag.gpgSign=false",
            "tag",
            "-a",
            "-m",
            "other",
            "other",
        ];
        run(dir, &[&tag[..], &[other.trim()]].concat());
        let tag = run(dir, &["rev-parse", "other"]);
        run(dir, &["replace", "-f", head.trim(), tag.trim()]);
        assert_eq!(run(dir, &["rev-parse", "HEAD^{commit}"]), other);

        assert_eq!(repo.resolve("HEAD").unwrap().as_deref(), Some(head.trim()));
    }

    /// Tidy reads every commit, and one that changes only excluded files keeps its place, with
    /// an empty patch and its files named by `files_of`.
    #[test]
    fn reads_a_commit_that_changes_only_excluded_files() {
        let (dir, repo) = setup();
        let dir = dir.path();
        fs::write(dir.join("Cargo.lock"), "v1\n").unwrap();
        run(dir, &["add", "Cargo.lock"]);
        run(dir, &["commit", "-q", "-m", "chore: bump the lockfile"]);
        fs::write(dir.join("lib.rs"), "fn b() {}\n").unwrap();
        run(dir, &["commit", "-q", "-am", "feat: b"]);
        let exclude = ["Cargo.lock".to_owned()];

        let patches = repo.commit_patches(&["HEAD~2..HEAD"], &exclude).unwrap();

        let subjects: Vec<&str> = patches
            .iter()
            .map(|commit| commit.message.as_str())
            .collect();
        assert_eq!(subjects, ["feat: b", "chore: bump the lockfile"]);
        assert!(patches[1].patch.trim().is_empty(), "{:?}", patches[1].patch);
        assert!(patches[0].patch.contains("+fn b() {}"));
        assert_eq!(repo.files_of(&patches[1].id).unwrap(), ["Cargo.lock"]);
        assert_eq!(repo.files_of(&patches[0].id).unwrap(), ["lib.rs"]);
        let first = run(dir, &["rev-list", "--max-parents=0", "HEAD"]);
        let first = CommitId::new(first.trim(), &first[..7]).unwrap();
        assert_eq!(repo.files_of(&first).unwrap(), ["lib.rs"]);
    }

    /// The commits tidy reads, as `git rev-list` lists them, and the first commit's diff,
    /// whatever `log.follow` and `log.showRoot` say, with an empty commit and commits that change
    /// only the lockfile among them.
    #[test]
    fn reads_every_commit_to_tidy_whatever_the_users_log_settings() {
        let (dir, repo) = setup();
        let dir = dir.path();
        run(dir, &["commit", "-q", "--allow-empty", "-m", "empty"]);
        for (text, subject) in [("v2\n", "lock v2"), ("v1\n", "lock v1")] {
            fs::write(dir.join("Cargo.lock"), text).unwrap();
            run(dir, &["add", "Cargo.lock"]);
            run(dir, &["commit", "-q", "-m", subject]);
        }
        run(dir, &["config", "log.follow", "true"]);
        run(dir, &["config", "log.showRoot", "false"]);
        let listed = run(dir, &["rev-list", "--count", "HEAD"]);
        assert_eq!(listed.trim(), "4");

        for exclude in [vec![], vec!["Cargo.lock".to_owned()]] {
            let patches = repo.commit_patches(&["HEAD"], &exclude).unwrap();
            let subjects: Vec<&str> = patches
                .iter()
                .map(|commit| commit.message.as_str())
                .collect();
            assert_eq!(
                subjects,
                ["lock v1", "lock v2", "empty", "init"],
                "{exclude:?}"
            );
            assert!(patches[3].patch.contains("+fn a() {}"), "{exclude:?}");
            assert!(patches[2].patch.trim().is_empty());
        }
    }

    /// A commit that only moves a submodule shows the commits it moves between, whatever
    /// `diff.ignoreSubmodules` and `diff.submodule` say, so tidy doesn't take it for one without a
    /// diff.
    #[test]
    fn reads_a_commit_that_moves_a_submodule_whatever_the_users_settings() {
        let (dir, repo, _library, moved) = test_support::with_submodule();
        test_support::move_pointer(dir.path(), &moved);
        run(dir.path(), &["add", "library"]);
        run(dir.path(), &["commit", "-q", "-m", "move the library"]);
        run(dir.path(), &["config", "diff.ignoreSubmodules", "all"]);
        run(dir.path(), &["config", "diff.submodule", "log"]);

        let patches = repo.commit_patches(&["HEAD~1..HEAD"], &[]).unwrap();

        assert_eq!(patches.len(), 1);
        let shown = format!("+Subproject commit {moved}");
        assert!(patches[0].patch.contains(&shown), "{:?}", patches[0].patch);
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

    /// A commit's changes and files are read by its full hash, so a tag named like its
    /// abbreviation doesn't change which commit is read; and the changes of several commits
    /// come together, a first commit's against the empty tree.
    #[test]
    fn reads_a_commit_by_its_full_hash_though_a_tag_has_its_short_name() {
        let (dir, repo) = isolated_repo();
        let dir = dir.path();
        let id_of = |revision: &str| {
            let full = run(dir, &["rev-parse", revision]);
            let short = run(dir, &["rev-parse", "--short", revision]);
            CommitId::new(full.trim(), short.trim()).unwrap()
        };
        let first = id_of("HEAD");
        for file in ["a.txt", "b.txt"] {
            fs::write(dir.join(file), format!("{file}\n")).unwrap();
            run(dir, &["add", file]);
            run(dir, &["commit", "-q", "-m", &format!("add {file}")]);
        }
        let last = id_of("HEAD");
        run(dir, &["tag", last.short(), "HEAD~1"]);
        for named in [&first, &last] {
            fs::write(dir.join(named.full()), "a file named like a commit\n").unwrap();
        }

        assert_eq!(repo.files_of(&last).unwrap(), ["b.txt"]);
        let changes = repo.changes_of(&[&last], &[]).unwrap();
        assert!(changes.diff.contains("+++ b/b.txt"), "{}", changes.diff);
        assert!(!changes.diff.contains("a.txt"), "{}", changes.diff);
        let both = repo.changes_of(&[&first, &last], &[]).unwrap();
        let files: Vec<&str> = both
            .diff
            .lines()
            .filter_map(|line| line.strip_prefix("+++ b/"))
            .collect();
        assert_eq!(files, ["lib.rs", "b.txt"]);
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

    /// The rebase's git runs in its checkout without hooks, whatever `GIT_DIR`, `GIT_WORK_TREE` and
    /// `GIT_INDEX_FILE` say, and with the settings the user gave as `git -c`.
    #[test]
    fn rebases_without_the_variables_of_the_users_repository() {
        let (dir, repo) = isolated_repo();
        let worktree = TempWorktree::add(&repo, "HEAD").unwrap();
        let command = rebase_command(&worktree, None, &dir.path().join("todo"));
        test_support::assert_runs_apart_in(&worktree, &command);
        let args: Vec<_> = command.get_args().collect();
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
                "git::tests::rewrite_helper",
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
        let (dir, repo) = setup();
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

    /// A blob is read as git writes it, and one git can't read fails at its end rather than
    /// pass for an empty one.
    #[test]
    fn reads_a_blob_and_fails_on_one_git_cannot_read() {
        let (dir, repo) = setup();
        fs::write(dir.path().join("data.bin"), b"a\0b\n").unwrap();
        let hash = run(dir.path(), &["hash-object", "-w", "data.bin"]);
        let mut content = Vec::new();
        std::io::Read::read_to_end(&mut repo.open_blob(hash.trim()).unwrap(), &mut content)
            .unwrap();
        assert_eq!(content, b"a\0b\n");
        let hash = hash.trim().to_owned();
        assert_eq!(
            repo.blob_sizes(std::slice::from_ref(&hash)).unwrap()[&hash],
            4
        );

        let missing = "1".repeat(40);
        let mut blob = repo.open_blob(&missing).unwrap();
        assert!(std::io::Read::read_to_end(&mut blob, &mut Vec::new()).is_err());
        assert!(repo.blob_sizes(std::slice::from_ref(&missing)).is_err());
        assert!(repo.open_blob("HEAD").is_err());
        assert!(repo.blob_sizes(&["a".repeat(41)]).is_err());
    }

    /// Sets `textconv`, a shell command given the file, as the textconv driver for `*.txt`.
    fn convert_text_files(dir: &Path, textconv: &str) {
        fs::write(dir.join(".gitattributes"), "*.txt diff=shown\n").unwrap();
        run(dir, &["config", "diff.shown.textconv", textconv]);
    }

    /// A repository's textconv driver changes nothing git-agent reads: not the diff the model
    /// gets, a commit's patch, blame, uncommitted hunks or a line's history. A stat shows no
    /// content to check.
    #[test]
    fn reads_past_a_textconv_driver() {
        let (dir, repo) = setup();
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

    /// A driver that prints the same for every version can't hide a change.
    #[test]
    fn sees_a_change_a_textconv_driver_hides() {
        let (dir, repo) = setup();
        let dir = dir.path();
        convert_text_files(dir, "echo the-same-for-every-version #");
        fs::write(dir.join("notes.txt"), "one\n").unwrap();
        run(dir, &["add", "--all"]);
        run(dir, &["commit", "-q", "-m", "add notes"]);
        fs::write(dir.join("notes.txt"), "two\n").unwrap();

        assert!(repo.has_uncommitted_changes().unwrap());
        run(dir, &["add", "notes.txt"]);
        assert!(repo.has_staged_changes().unwrap());
    }

    #[test]
    fn reads_the_filter_a_file_is_stored_through() {
        let (dir, repo) = setup();
        let attributes = "secret.env filter=crypt\nopen.env -filter\nplain.rs diff=rust\n\
                          set.env filter\n";
        fs::write(dir.path().join(".gitattributes"), attributes).unwrap();

        assert_eq!(
            repo.filter_of("secret.env").unwrap().as_deref(),
            Some("crypt")
        );
        assert_eq!(repo.filter_of("set.env").unwrap().as_deref(), Some("set"));
        for path in ["open.env", "plain.rs", "lib.rs", "missing.txt"] {
            assert_eq!(repo.filter_of(path).unwrap(), None, "{path}");
        }
    }

    /// An undo moves a branch, or a detached HEAD, back only while it's still at the commit, and
    /// deletes a branch whose first commit it was.
    #[test]
    fn undoes_a_commit_only_while_head_is_at_it() {
        let (dir, repo) = setup();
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
