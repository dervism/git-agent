//! The index: staging and unstaging, its trees, patches applied to it, the submodule pointers a
//! diff hides, staged or changed in the work tree, and the staged ones put back as they are.

use super::{Repo, lossless, nul_joined};
use anyhow::{Result, bail};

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

impl Repo {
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

    /// Writes the index as a tree and returns its hash.
    pub fn write_tree(&self) -> Result<String> {
        Ok(self.git(&["write-tree"])?.trim().to_owned())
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::test_support::{self, isolated_repo, names, run};
    use std::fs;

    fn fields(raw: &[&str]) -> Vec<String> {
        raw.iter().map(ToString::to_string).collect()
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

    #[test]
    fn resets_only_the_paths_it_is_given() {
        let (dir, repo) = isolated_repo();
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
    fn stages_all_but_what_it_is_told_to_leave_out_from_a_subfolder() {
        let (dir, _repo) = isolated_repo();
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
        let (dir, repo) = isolated_repo();
        fs::write(dir.path().join("a.txt"), "x\n").unwrap();
        repo.stage_all_except(&[]).unwrap();
        assert_eq!(repo.staged_against("HEAD").unwrap(), ["a.txt"]);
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
}
