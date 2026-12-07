//! What the work tree and the index hold: ignored and untracked files, staged and unmerged
//! paths, an operation in progress, and whether anything changed.

use super::{Repo, Scope, WHOLE_TREE, lossless, nul_joined};
use anyhow::{Context, Result, bail};

impl Repo {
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

    /// Whether tracked files have staged or unstaged changes.
    pub fn has_uncommitted_changes(&self) -> Result<bool> {
        Ok(self.has_diff(&["--cached"])? || self.has_diff(&[])?)
    }

    /// Number of untracked, non-ignored paths (directories count once).
    pub fn untracked_count(&self) -> Result<usize> {
        let status = self.git(&["status", "--porcelain"])?;
        Ok(status.lines().filter(|line| line.starts_with("??")).count())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::test_support::{self, convert_text_files, isolated_repo, run};
    use std::fs;
    use std::io::Write;
    use std::process::{Command, Stdio};

    #[test]
    fn tells_when_a_conflict_is_unresolved() {
        let (dir, repo) = isolated_repo();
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
    fn lists_conflicts_outside_the_folder_whatever_diff_relative_says() {
        let (dir, _repo) = isolated_repo();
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
        let (dir, repo) = isolated_repo();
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

    /// A driver that prints the same for every version can't hide a change.
    #[test]
    fn sees_a_change_a_textconv_driver_hides() {
        let (dir, repo) = isolated_repo();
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
}
