//! What changed, as git's diffs show it: the changes in a scope, of commits or between them, the
//! patch to apply and the paths it names. And git's diff text, cut into one part per file, without
//! the header lines that only repeat what a file's first line says or name blobs.

use super::commit_id::CommitId;
use super::run::{WHOLE_TREE, stream_of};
use super::{Repo, exclude_pathspecs, lossless, names, with_revisions};
use anyhow::Result;
use std::collections::HashSet;

/// Whether `line` starts a file's part of a diff, a merge's combined diff included.
pub fn is_file_header(line: &str) -> bool {
    ["diff --git ", "diff --cc ", "diff --combined "]
        .iter()
        .any(|start| line.starts_with(start))
}

/// Splits a diff into one part per file. Each part starts with "diff --git".
pub fn split_files(diff: &str) -> Vec<&str> {
    let mut starts: Vec<usize> = diff
        .match_indices("diff --git ")
        .map(|(index, _)| index)
        .filter(|&index| index == 0 || diff.as_bytes()[index - 1] == b'\n')
        .collect();
    if starts.first() != Some(&0) {
        starts.insert(0, 0);
    }
    let ends = starts.iter().skip(1).copied().chain([diff.len()]);
    starts
        .iter()
        .zip(ends)
        .map(|(&start, end)| &diff[start..end])
        .filter(|file| !file.is_empty())
        .collect()
}

/// Takes out the `index` line, with its blob hashes, and the `---` and `+++` lines, which
/// repeat the paths of the first line.
/// Lines such as "new file mode" and "rename from" stay.
pub fn compact_header(file: &str) -> String {
    let hunks = file.find("\n@@").map_or(file.len(), |newline| newline + 1);
    let (header, hunks) = file.split_at(hunks);
    let mut out: String = header
        .split_inclusive('\n')
        .filter(|line| {
            !["index ", "--- ", "+++ "]
                .iter()
                .any(|start| line.starts_with(start))
        })
        .collect();
    out.push_str(hunks);
    out
}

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

/// For a patch that goes back to `git apply` after being read as text: a name
/// that isn't valid UTF-8 only survives that in git's ASCII quoting.
const QUOTED_NAMES: [&str; 2] = ["-c", "core.quotePath=true"];

impl Repo {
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

    /// The changes between two commits, or what `git diff` shows for a range
    /// such as `main...feature`, without the diffs of files matching `exclude`.
    pub fn changes_between(&self, revisions: &[&str], exclude: &[String]) -> Result<Changes> {
        self.diff(&[], revisions, exclude)
    }
}

/// `patch` without what a commit can't hold: that a submodule has uncommitted work
/// of its own, which git writes as `-dirty` after its commit. The patch stays as
/// git wrote it otherwise, which respects the user's settings for submodules.
fn without_dirty_submodules(patch: &str) -> String {
    split_files(patch)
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::test_support::{self, change_norwegian_file, isolated_repo, log, run};
    use std::fs;
    use tempfile::TempDir;

    #[test]
    fn compacts_headers_but_keeps_what_happened_to_the_file() {
        let new_file = "diff --git a/n.rs b/n.rs\nnew file mode 100644\nindex 0000000..1111111\n\
                        --- /dev/null\n+++ b/n.rs\n@@ -0,0 +1 @@\n+fn n() {}\n--- a removed line\n";
        assert_eq!(
            compact_header(new_file),
            "diff --git a/n.rs b/n.rs\nnew file mode 100644\n@@ -0,0 +1 @@\n+fn n() {}\n\
             --- a removed line\n"
        );
    }

    #[test]
    fn splits_a_diff_at_each_file() {
        let first = "diff --git a/a b/a\n@@ -1 +1 @@\n-a\n+b\n";
        let second = "diff --git a/c d/b/c d\nnew file mode 100644\n";
        assert_eq!(split_files(&format!("{first}{second}")), [first, second]);
        assert_eq!(split_files(first), [first]);
        assert!(split_files("").is_empty());
    }

    #[test]
    fn splits_only_where_a_line_starts_a_file() {
        let file = "diff --git a/a b/a\n@@ -1 +1 @@\n+text with diff --git a/x b/x in it\n";
        assert_eq!(split_files(file), [file]);
    }

    #[test]
    fn keeps_what_comes_before_the_first_file() {
        let diff = "a note\ndiff --git a/a b/a\n+x\n";
        assert_eq!(split_files(diff), ["a note\n", "diff --git a/a b/a\n+x\n"]);
    }

    #[test]
    fn leaves_a_header_without_hunks_as_it_is_but_for_its_hashes() {
        let renamed = "diff --git a/a b/b\nsimilarity index 100%\nrename from a\nrename to b\n";
        assert_eq!(compact_header(renamed), renamed);
        let mode = "diff --git a/a b/a\nold mode 100644\nnew mode 100755\nindex 1..2\n";
        assert_eq!(
            compact_header(mode),
            "diff --git a/a b/a\nold mode 100644\nnew mode 100755\n"
        );
    }

    #[test]
    fn no_changes() {
        let (_dir, repo) = isolated_repo();
        assert!(repo.changes(&[]).unwrap().is_none());
    }

    #[test]
    fn unstaged_changes_are_committed_with_all() {
        let (dir, repo) = isolated_repo();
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
        let (dir, repo) = isolated_repo();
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
        let (dir, repo) = isolated_repo();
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
        let (dir, repo) = isolated_repo();
        fs::remove_file(dir.path().join("lib.rs")).unwrap();

        let (_, changes) = repo.changes(&[]).unwrap().unwrap();
        assert!(changes.diff.contains("deleted file"));
        assert!(!changes.diff.contains("fn a()"));
    }

    #[test]
    fn keeps_a_patch_in_ascii_whatever_the_setting_is() {
        for setting in [None, Some("true"), Some("false")] {
            let (dir, repo) = isolated_repo();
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
        let (dir, repo) = isolated_repo();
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
        let (dir, repo) = isolated_repo();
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
    fn sees_changes_whatever_an_external_diff_says() {
        let (dir, repo) = isolated_repo();
        run(dir.path(), &["config", "diff.external", "true"]);
        run(dir.path(), &["config", "diff.trustExitCode", "true"]);
        assert!(repo.changes(&[]).unwrap().is_none());
        fs::write(dir.path().join("lib.rs"), "fn b() {}\n").unwrap();
        assert!(repo.changes(&[]).unwrap().is_some());
        let tree = repo.tree("HEAD").unwrap();
        assert!(repo.differs_from_tree(Scope::Tracked, &tree).unwrap());
    }

    #[test]
    fn lists_both_paths_of_a_rename_as_changed() {
        let (dir, repo) = isolated_repo();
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
    fn reads_all_the_changes_from_a_subfolder_whatever_diff_relative_says() {
        let (dir, _repo) = isolated_repo();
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
    fn lists_a_hidden_pointer_a_commit_changed() {
        let (dir, repo, _library, moved) = test_support::with_submodule();
        run(dir.path(), &["config", "submodule.library.ignore", "all"]);
        test_support::move_pointer(dir.path(), &moved);
        run(dir.path(), &["add", "--all"]);
        run(dir.path(), &["commit", "-q", "-m", "move the library"]);
        assert_eq!(repo.changed_between("HEAD~", "HEAD").unwrap(), ["library"]);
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
}
