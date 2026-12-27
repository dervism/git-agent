//! The history: commits with their summaries, patches, parents and trees, read from `git log` by
//! marks no message can hold, and the last pull that changed a branch.

use super::commit_id::CommitId;
use super::run::readable;
use super::stored::NO_REPLACEMENTS;
use super::{Repo, exclude_pathspecs, random_hex, with_revisions};
use crate::safe_text::one_line;
use anyhow::{Context, Result, bail};
use std::io::BufRead;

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

/// A commit's message and patch, as pushing it would publish them.
#[derive(Debug)]
pub struct CommitPatch {
    pub id: CommitId,
    pub message: String,
    pub patch: String,
}

impl Repo {
    /// The last `count` commits as `<hash> <subject>` lines, newest first.
    pub fn recent_commits(&self, count: usize) -> Result<Vec<String>> {
        let log = self.git(&["log", "--format=%h %s", &format!("--max-count={count}")])?;
        Ok(log.lines().map(one_line).collect())
    }

    /// The commits in `range` (`git log` arguments, e.g. `main..HEAD`) with
    /// their patches, without the diffs of files matching `exclude`. Every commit is there,
    /// whatever `log.follow` says, and one that changes only such files has an empty patch. A
    /// first commit shows its diff, and a submodule shows the commit it points to.
    pub fn commit_patches(&self, range: &[&str], exclude: &[String]) -> Result<Vec<CommitPatch>> {
        let excludes = exclude_pathspecs(exclude);
        let marks = LogMarks::new();
        let format = marks.stream_format();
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
        self.command(&readable(&args))
            .stream(None, |log| patches_in(log, &marks))
    }

    /// The commits `git log` with `args` lists, held whole, each record holding `fields`, the
    /// placeholders of `--format`, set apart by marks.
    pub(super) fn marked_log(&self, fields: &[&str], args: &[&str]) -> Result<MarkedLog> {
        let marks = LogMarks::new();
        let format = format!(
            "--format={}{}",
            marks.record_format(),
            fields.join(&marks.field_format())
        );
        let options = ["log", "--no-show-signature", &format];
        let text = self.git_readable(&[&options[..], args].concat())?;
        Ok(MarkedLog { text, marks })
    }

    /// The commits on HEAD that `base` lacks, oldest first, without merges.
    pub fn commits_since(&self, base: &str) -> Result<Vec<Commit>> {
        self.commits(&[&format!("{base}..HEAD")])
    }

    /// The commits `git log` lists for `revisions` (e.g. `main..HEAD`), oldest
    /// first, without merges.
    pub fn commits(&self, revisions: &[&str]) -> Result<Vec<Commit>> {
        let options = ["--reverse", "--no-merges"];
        let log = self.marked_log(
            &["%H%n%h%n%an%n%as%n%s%n%b"],
            &[&options[..], revisions, &["--"]].concat(),
        )?;
        log.records(1)
            .iter()
            .filter_map(|parts| parts.first().map(|text| text.trim()))
            .filter(|text| !text.is_empty())
            .map(commit_of_record)
            .collect()
    }

    /// The full hash of the commit `revision` names, or `None` if it names none. It reads no
    /// replacements, but unlike [`Repo::stored_command`] it follows grafts, as the user's git does
    /// for a revision such as `HEAD~1`.
    pub fn resolve(&self, revision: &str) -> Result<Option<String>> {
        if revision.starts_with('-') {
            return Ok(None);
        }
        let output = self
            .command_with(&NO_REPLACEMENTS, &["rev-parse", "--verify", "--quiet"])
            .arg(format!("{revision}^{{commit}}"))
            .captured()?;
        let hash = String::from_utf8_lossy(&output.stdout).trim().to_owned();
        Ok((output.status.success() && !hash.is_empty()).then_some(hash))
    }

    /// The parents of `commit`: none for a first commit, two or more for a merge.
    pub fn parents(&self, commit: &str) -> Result<Vec<String>> {
        let options = ["rev-list", "--parents", "--max-count=1"];
        let line = self.git(&with_revisions(&options, &[commit])?)?;
        Ok(line.split_whitespace().skip(1).map(str::to_owned).collect())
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
    pub(super) fn new() -> Self {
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
    pub(super) fn stream_format(&self) -> String {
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
}

/// The commits of a `log` in [`LogMarks::stream_format`], with their patches. Fails on a log that
/// starts with anything but a commit, as when the marks didn't come out as written, rather than
/// read a commit as none.
fn patches_in(log: &mut dyn BufRead, marks: &LogMarks) -> Result<Vec<CommitPatch>> {
    let mut commits: Vec<RawPatch> = Vec::new();
    let mut line = Vec::new();
    while log.read_until(b'\n', &mut line)? > 0 {
        match (marks.line(&line)?, commits.last_mut()) {
            (LogLine::Commit(id), _) => commits.push(RawPatch::of(id)),
            (LogLine::MessageEnd, Some(commit)) => commit.start_patch(),
            (LogLine::Text, Some(commit)) if commit.in_patch => commit.patch.extend(&line),
            (LogLine::Text, Some(commit)) => commit.message.extend(&line),
            (_, None) if line.trim_ascii().is_empty() => {}
            (_, None) => bail!(UNREADABLE_LOG),
        }
        line.clear();
    }
    Ok(commits
        .into_iter()
        .map(RawPatch::into_commit_patch)
        .collect())
}

/// A commit whose message and patch are being read, as git writes them.
struct RawPatch {
    id: CommitId,
    message: Vec<u8>,
    patch: Vec<u8>,
    in_patch: bool,
}

impl RawPatch {
    fn of(id: CommitId) -> Self {
        Self {
            id,
            message: Vec::new(),
            patch: Vec::new(),
            in_patch: false,
        }
    }

    /// The patch is all that follows the mark, so the end of the mark's line is its first.
    fn start_patch(&mut self) {
        self.in_patch = true;
        self.patch.push(b'\n');
    }

    fn into_commit_patch(self) -> CommitPatch {
        CommitPatch {
            id: self.id,
            message: String::from_utf8_lossy(&self.message).trim().to_owned(),
            patch: String::from_utf8_lossy(&self.patch).into_owned(),
        }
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::Scope;
    use crate::git::test_support::{self, isolated_repo, run};
    use std::fs;
    use std::path::Path;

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

    #[test]
    fn resolves_commits_and_their_parents() {
        let (dir, repo) = isolated_repo();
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

    /// A commit message can hold the bytes that separate commits in `git log`'s output, with
    /// lines meant for a rebase between them; the reads still give the one real commit.
    #[test]
    fn reads_a_commit_whose_message_holds_separator_bytes() {
        let (dir, repo) = isolated_repo();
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
        let history = repo.line_history("lib.rs", "1,1", 10).unwrap();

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

    /// Bytes that aren't UTF-8 come out as replacement characters, and the rest of the message and
    /// the patch is kept.
    #[test]
    fn keeps_a_message_and_a_patch_that_are_not_utf8() {
        let full = format!("1a2b3c4{}", "0".repeat(33));
        let mut log = format!("\u{1e}{full} 1a2b3c4\n").into_bytes();
        log.extend(b"caf\xe9 opens\n\x1f\n\n+caf\xe9 = 1\n+open = 2\n");

        let read = patches_in(&mut log.as_slice(), &LogMarks::plain()).unwrap();

        assert_eq!(read.len(), 1);
        assert_eq!(read[0].message, "caf\u{fffd} opens");
        assert_eq!(read[0].patch, "\n\n+caf\u{fffd} = 1\n+open = 2\n");
    }

    /// Output whose marks didn't come out as written, as with a log encoding such as UTF-16,
    /// fails rather than read as no commits.
    #[test]
    fn refuses_a_list_of_commits_with_a_record_that_has_no_hash() {
        let patches = |text: &str| patches_in(&mut text.as_bytes(), &LogMarks::plain());
        let full = format!("1a2b3c4{}", "0".repeat(33));
        let read = patches(&format!(
            "\u{1e}{full} 1a2b3c4\nsubject\n\nbody\n\n\u{1f}\n\ndiff --git a/x b/x\n\
             \u{1e}{full} 1a2b3c4\nempty\n\u{1f}\n"
        ))
        .unwrap();
        let shown: Vec<(&str, &str)> = read
            .iter()
            .map(|commit| (commit.message.as_str(), commit.patch.as_str()))
            .collect();
        assert_eq!(
            shown,
            [
                ("subject\n\nbody", "\n\ndiff --git a/x b/x\n"),
                ("empty", "\n")
            ]
        );
        assert_eq!(read[0].id, CommitId::of("1a2b3c4"));
        assert!(patches("").unwrap().is_empty());
        assert!(patches("\n").unwrap().is_empty());
        for broken in [
            "1a2b3c4 subject diff --git a/x b/x",
            "\u{1f}\n",
            "\u{1e}not a hash\nsubject\n\u{1f}\n",
            "\u{1e}\nsubject\n\u{1f}\ndiff --git a/x b/x",
            "\u{1e}1a2 1a2\nsubject\n\u{1f}\n",
            "\u{1e}1a2b3c4 1a2b3c4\nsubject\n\u{1f}\ndiff --git a/x b/x",
            &format!("\u{1e}{full} 9f9f9f9\nsubject\n\u{1f}\n"),
        ] {
            assert!(patches(broken).is_err(), "{broken:?}");
        }
    }

    /// `git replace` can swap HEAD for a tag of another commit, but a commit's parent, and what
    /// a push sends, is HEAD as it is.
    #[test]
    fn resolves_a_commit_as_it_is_whatever_a_replacement_says() {
        let (dir, repo) = isolated_repo();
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
        let (dir, repo) = isolated_repo();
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
        let (dir, repo) = isolated_repo();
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
}
