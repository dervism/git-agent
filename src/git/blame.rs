//! Where a file's lines come from: their blame, the hunks not committed yet, the history of a range
//! of lines, whether HEAD has the file and the filter it is stored through, and the attributes that
//! tell git where functions start.

use super::Repo;
use super::commit_id::CommitId;
use super::log::{LogMarks, MarkedLog, UNREADABLE_LOG};
use anyhow::{Context, Result};
use std::fs;
use std::path::Path;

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

impl Repo {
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

    /// Which commit last changed each of the lines `range` (a `-L` value such as
    /// `120,140` or `:name`) of `path` as it is in the work tree. Whitespace
    /// changes and moved or copied lines don't count as changes.
    pub fn blame(&self, path: &str, range: &str) -> Result<Vec<Blamed>> {
        Ok(parse_blame(&self.blame_porcelain(path, range)?))
    }

    /// `git blame --porcelain`, as [`Repo::blame`] reads it.
    pub(super) fn blame_porcelain(&self, path: &str, range: &str) -> Result<String> {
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

    /// Where the lines of `path` differ from HEAD.
    pub fn uncommitted_hunks(&self, path: &str) -> Result<Vec<Hunk>> {
        Ok(parse_hunks(&self.uncommitted_diff(path)?))
    }

    /// The `git diff --unified=0` that [`Repo::uncommitted_hunks`] reads.
    pub(super) fn uncommitted_diff(&self, path: &str) -> Result<String> {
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
    pub fn line_history(&self, path: &str, range: &str, limit: usize) -> Result<Vec<LineChange>> {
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
        parse_history(&MarkedLog { text, marks })
    }
}

/// The commit that last changed a line of the file in the work tree.
#[derive(Debug, Clone, PartialEq)]
pub struct Blamed {
    pub line: usize,
    /// The full hash; all zeros if the line isn't committed.
    pub hash: String,
}

impl Blamed {
    pub fn is_committed(&self) -> bool {
        !self.hash.bytes().all(|byte| byte == b'0')
    }
}

/// The lines of `git blame --porcelain` output, in order.
fn parse_blame(porcelain: &str) -> Vec<Blamed> {
    porcelain
        .lines()
        .filter(|line| !line.starts_with('\t'))
        .filter_map(|line| {
            // Each line starts with "<hash> <original line> <final line>".
            let mut parts = line.split(' ');
            let hash = parts.next()?;
            parts.next()?.parse::<usize>().ok()?;
            let line = parts.next()?.parse().ok()?;
            let is_hash = hash.len() >= 40 && hash.bytes().all(|byte| byte.is_ascii_hexdigit());
            is_hash.then(|| Blamed {
                line,
                hash: hash.to_owned(),
            })
        })
        .collect()
}

/// A `git diff --unified=0` hunk: where lines were removed and added.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Hunk {
    old_start: usize,
    old_len: usize,
    new_start: usize,
    new_len: usize,
}

/// The hunks of a `git diff --unified=0` of one file.
fn parse_hunks(diff: &str) -> Vec<Hunk> {
    diff.lines()
        .filter_map(|line| {
            let ranges = line.strip_prefix("@@ -")?.split(" @@").next()?;
            let (old, new) = ranges.split_once(" +")?;
            let (old_start, old_len) = start_and_len(old)?;
            let (new_start, new_len) = start_and_len(new)?;
            Some(Hunk {
                old_start,
                old_len,
                new_start,
                new_len,
            })
        })
        .collect()
}

/// "12,3" as (12, 3), and "12" as (12, 1).
fn start_and_len(range: &str) -> Option<(usize, usize)> {
    match range.split_once(',') {
        Some((start, len)) => Some((start.parse().ok()?, len.parse().ok()?)),
        None => Some((range.parse().ok()?, 1)),
    }
}

/// HEAD's number for `line` of the file in the work tree, given the file's
/// uncommitted `hunks`; `None` if the line itself is uncommitted.
pub fn head_line(hunks: &[Hunk], line: usize) -> Option<usize> {
    let mut offset: isize = 0;
    for hunk in hunks {
        let new_end = hunk.new_start + hunk.new_len;
        if hunk.new_len > 0 && (hunk.new_start..new_end).contains(&line) {
            return None;
        }
        // A hunk that only removes lines sits after line `new_start`.
        let before = if hunk.new_len > 0 {
            new_end <= line
        } else {
            hunk.new_start < line
        };
        if !before {
            break;
        }
        offset += hunk.old_len as isize - hunk.new_len as isize;
    }
    line.checked_add_signed(offset)
}

/// A commit in the history of some lines, from [`Repo::line_history`].
#[derive(Debug, Clone, PartialEq)]
pub struct LineChange {
    pub id: CommitId,
    pub author: String,
    pub date: String,
    pub message: String,
    /// The commit's diff of the lines.
    pub patch: String,
}

/// The commits in `git log -L` output in the format of [`Repo::line_history`].
fn parse_history(log: &MarkedLog) -> Result<Vec<LineChange>> {
    log.records(6)
        .into_iter()
        .filter(|parts| parts.iter().any(|part| !part.trim().is_empty()))
        .map(|parts| {
            let mut parts = parts.into_iter();
            let full = parts.next().unwrap_or_default().trim();
            let short = parts.next().unwrap_or_default();
            let id = CommitId::new(full, short).context(UNREADABLE_LOG)?;
            let mut next = || parts.next().unwrap_or_default();
            Ok(LineChange {
                id,
                author: next().to_owned(),
                date: next().to_owned(),
                message: next().trim().to_owned(),
                patch: next().trim_start_matches('\n').to_owned(),
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::Scope;
    use crate::git::test_support::{isolated_repo, run};

    #[test]
    fn traces_the_history_of_lines_through_a_rename() {
        let (dir, repo) = isolated_repo();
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

        let blamed = repo.blame("core.rs", "1,3").unwrap();
        let lines: Vec<(usize, bool)> = blamed
            .iter()
            .map(|line| (line.line, line.is_committed()))
            .collect();
        assert_eq!(lines, [(1, false), (2, true), (3, true)]);
        let summaries = repo.summaries(&[&blamed[1].hash, &blamed[2].hash]).unwrap();
        let subjects: Vec<&str> = summaries.iter().map(|s| s.subject.as_str()).collect();
        assert_eq!(subjects, ["init", "fix: rename b"]);
        assert!(summaries[0].short.len() >= 7 && summaries[0].date.len() == 10);

        let hunks = repo.uncommitted_hunks("core.rs").unwrap();
        assert_eq!(head_line(&hunks, 3), Some(2));
        let history = repo.line_history("core.rs", "2,2", 10).unwrap();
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
        let (dir, repo) = isolated_repo();
        let code = "struct Repo;\n\nimpl Repo {\n    fn has_open(&self) {}\n\n    \
                    pub fn open() -> Self {\n        Repo\n    }\n}\n";
        fs::write(dir.path().join("lib.rs"), code).unwrap();
        repo.commit("feat: open", Scope::Tracked, &[], &[]).unwrap();
        // `open` as a whole word, so not `has_open`.
        let word = ":[^A-Za-z0-9_]open[^A-Za-z0-9_]";
        // Without a driver, git only finds what starts at the first column.
        let err = repo.blame("lib.rs", word).unwrap_err();
        assert!(err.to_string().contains("no match"), "{err}");

        let attributes = repo.git_path("test-attributes").unwrap();
        repo.write_function_attributes(&attributes).unwrap();
        let drivers = repo.with_attributes(attributes);
        let blamed = drivers.blame("lib.rs", word).unwrap();
        let lines: Vec<usize> = blamed.iter().map(|line| line.line).collect();
        assert_eq!(lines, [6, 7, 8, 9]);
        let history = drivers.line_history("lib.rs", word, 5).unwrap();
        assert_eq!(history[0].message, "feat: open");
        assert!(history[0].patch.contains("+    pub fn open()"));
    }

    #[test]
    fn reads_the_filter_a_file_is_stored_through() {
        let (dir, repo) = isolated_repo();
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

    #[test]
    fn reads_blame_porcelain() {
        let committed = "a".repeat(40);
        let zeros = "0".repeat(40);
        let porcelain = format!(
            "{committed} 10 120 2\nauthor Ann\nsummary 1111111111111111111111111111111111111111 1 2\n\
             filename src/fit.rs\n\tlet a = 1;\n{committed} 11 121\n\tlet b = 2;\n\
             {zeros} 122 122 1\nauthor Not Committed Yet\n\tlet c = 3;\n"
        );
        let blamed = parse_blame(&porcelain);
        let lines: Vec<(usize, bool)> = blamed
            .iter()
            .map(|line| (line.line, line.is_committed()))
            .collect();
        assert_eq!(lines, [(120, true), (121, true), (122, false)]);
    }

    #[test]
    fn maps_work_tree_lines_to_head() {
        // Line 2 is new, HEAD's line 5 was removed, and line 8 replaces HEAD's 7 and 8.
        let diff = "diff --git a/f b/f\n--- a/f\n+++ b/f\n@@ -1,0 +2 @@\n+new\n\
                    @@ -5 +5,0 @@\n-gone\n@@ -7,2 +7 @@ fn x\n-a\n-b\n+c\n";
        let hunks = parse_hunks(diff);
        assert_eq!(hunks.len(), 3);
        let mapped: Vec<Option<usize>> = (1..=9).map(|line| head_line(&hunks, line)).collect();
        assert_eq!(
            mapped,
            [
                Some(1),
                None,
                Some(2),
                Some(3),
                Some(4),
                Some(6),
                None,
                Some(9),
                Some(10)
            ]
        );
        assert_eq!(head_line(&[], 4), Some(4));
    }

    #[test]
    fn reads_a_history_whose_commit_message_holds_separator_bytes() {
        let (dir, repo) = isolated_repo();
        let short = || {
            run(dir.path(), &["rev-parse", "--short", "HEAD"])
                .trim()
                .to_owned()
        };
        let first = short();
        fs::write(dir.path().join("lib.rs"), "fn b() {}\n").unwrap();
        let message = "change it\n\n\u{1e}c0ffee0\u{1f}Eve\u{1f}2020-01-01\u{1f}forged\u{1f}more";
        run(dir.path(), &["commit", "-q", "-am", message]);

        let history = repo.line_history("lib.rs", "1,1", 10).unwrap();

        let shorts: Vec<&str> = history.iter().map(|change| change.id.short()).collect();
        assert_eq!(shorts, [short(), first]);
        assert!(
            history[0].message.ends_with("forged\u{1f}more"),
            "{:?}",
            history[0].message
        );
    }

    /// A record whose hashes don't fit, as when the marks didn't come out as written, fails the
    /// read rather than be skipped.
    #[test]
    fn refuses_a_history_with_a_record_that_has_no_hashes() {
        let full = "a1b2c3d".to_owned() + &"0".repeat(33);
        for broken in [
            format!("\x1e{full}\x1f9f9f9f9\x1fAnn\x1f2025-10-02\x1fFix it\n\x1f\n"),
            "\x1ea1b2c3d\x1fAnn\x1f2025-10-02\x1fFix it\n\x1f\n".to_owned(),
            "\x1eGood signature\x1f\x1f\x1f\x1f\x1f".to_owned(),
        ] {
            let error = parse_history(&MarkedLog::plain(&broken)).unwrap_err();
            assert!(
                error.to_string().contains("a commit in it has no hash"),
                "{broken:?}"
            );
        }
        assert!(parse_history(&MarkedLog::plain("")).unwrap().is_empty());
        assert!(parse_history(&MarkedLog::plain("\n")).unwrap().is_empty());
    }

    #[test]
    fn reads_the_history_of_lines() {
        let log = format!(
            "\x1e{first:0<40}\x1f{first}\x1fAnn\x1f2025-10-02\x1fFix it\n\nBecause.\n\x1f\n\n\
             diff --git a/g.txt b/g.txt\n--- a/g.txt\n+++ b/g.txt\n@@ -2 +2 @@\n-b\n+B\n\
             \x1e{second:0<40}\x1f{second}\x1fBo\x1f2025-01-01\x1fAdd it\n\x1f\n\n\
             diff --git a/f.txt b/f.txt\n",
            first = "a1b2c3d",
            second = "5d3fc96",
        );
        let history = parse_history(&MarkedLog::plain(&log)).unwrap();
        assert_eq!(history.len(), 2);
        assert_eq!(history[0].id.short(), "a1b2c3d");
        assert_eq!(history[0].message, "Fix it\n\nBecause.");
        assert!(history[0].patch.starts_with("diff --git a/g.txt"));
        assert_eq!(history[1].author, "Bo");
    }
}
