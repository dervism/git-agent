//! Finds secrets in text before it is sent to a model, and replaces them with
//! [`REDACTED`].
//!
//! The rules match formats that are almost always secrets: tokens with a known
//! prefix, private key blocks, passwords in URLs, bearer tokens, and values
//! assigned to names such as `password` or `API_KEY`. Placeholders such as
//! `your-api-key` and references such as `${TOKEN}` are left alone, and so are
//! secrets in formats none of the rules know.
//!
//! `rules` holds the patterns, `line_scan` reads plain text, `diff_scan` reads diffs, and
//! `key_block` follows a private key's block from line to line. This file holds the words the
//! scans share, `commit`, which reads a commit with both readers, and `scrub`.

use super::finding::{Finding, Place};
use super::fingerprint::Fingerprint;
use crate::git::CommitId;
use std::fmt;

mod diff_scan;
mod key_block;
mod line_scan;
mod rules;

pub use diff_scan::diff;
pub(super) use diff_scan::{DiffScan, diff_findings};
pub use line_scan::text;
pub(super) use line_scan::{
    Held, LineScan, SecretLine, Windows, give_prints, matched_in, scan_window, secret_lines,
};

pub const REDACTED: &str = "[REDACTED]";

/// The secrets in `commit`'s message and patch. Findings name the commit.
pub fn commit(commit: &CommitId, message: &str, patch: &str) -> Vec<Finding> {
    let mut findings = text(message, &Place::Message(Some(commit.clone()))).findings;
    findings.extend(
        diff_findings(patch)
            .into_iter()
            .map(|finding| finding.in_commit(commit)),
    );
    findings
}

pub struct Redacted {
    pub text: String,
    pub findings: Vec<Finding>,
}

/// A secret a scan found: what it looks like, and its fingerprint.
#[derive(Debug, Clone, PartialEq)]
pub struct Secret {
    pub kind: String,
    pub print: Fingerprint,
}

impl Secret {
    /// A private key, whose print its block gives once it closes; until then, one that matches
    /// nothing.
    fn key() -> Self {
        Self {
            kind: PRIVATE_KEY.to_owned(),
            print: Fingerprint::unmatched(),
        }
    }
}

/// A secret a rule matched on a line, its text, and whether it runs to the line's end, where a
/// window of a long line can cut it.
#[derive(Clone, PartialEq)]
pub struct Matched {
    pub secret: Secret,
    pub(in crate::secrets) text: String,
    pub to_end: bool,
}

impl fmt::Debug for Matched {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Matched")
            .field("secret", &self.secret)
            .field("to_end", &self.to_end)
            .finish_non_exhaustive()
    }
}

/// The kind of a private key's finding.
const PRIVATE_KEY: &str = "private key";

/// `text` with its secrets replaced, for a caller that has no use for what they were.
pub fn scrub(text: &str) -> String {
    self::text(text, &Place::text("")).text
}

/// The keys and prints the tests of several readers build.
#[cfg(test)]
mod test_support {
    use super::text;
    use crate::secrets::finding::Place;
    use crate::secrets::fingerprint::Fingerprint;

    /// A private key whose data is the lines tagged `tags`, with its BEGIN and END lines.
    pub(super) fn key_of(tags: &[&str]) -> Vec<String> {
        use crate::secrets::test_support::{key_begin, key_data, key_end};
        let data = tags.iter().map(|tag| key_data(tag));
        std::iter::once(key_begin("OPENSSH"))
            .chain(data)
            .chain(std::iter::once(key_end("OPENSSH")))
            .collect()
    }

    /// The print of the one secret plain text holds.
    pub(super) fn text_print(text: &str) -> Fingerprint {
        let found = self::text(text, &Place::text("message")).findings;
        assert_eq!(found.len(), 1, "{text}");
        found[0].print
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::{key_of, text_print};
    use super::*;
    use crate::secrets::finding::Change;
    use crate::secrets::test_support::noise;

    #[test]
    fn finds_a_secret_split_by_an_invisible_character() {
        let key = crate::secrets::test_support::aws_key();
        let hidden = format!("key = \"{}\u{200b}{}\"\n", &key[..8], &key[8..]);
        let redacted = text(&hidden, &Place::text("message"));
        assert_eq!(redacted.findings.len(), 1, "{:?}", redacted.findings);
        assert!(!redacted.text.contains("AKIA"), "{}", redacted.text);
        let patch = format!("diff --git a/x b/x\n--- a/x\n+++ b/x\n@@ -0,0 +1 @@\n+{hidden}");
        assert_eq!(diff(&patch).findings.len(), 1);
    }

    #[test]
    fn leaves_hidden_characters_in_a_line_without_a_secret_for_the_model_to_see() {
        let line = "+let ok = \"admin\u{202e} \u{2066}// check\u{2069}\u{2066}\";\u{1b}[2J\r\n";
        let patch = format!("diff --git a/x b/x\n--- a/x\n+++ b/x\n@@ -0,0 +1 @@\n{line}");
        let redacted = diff(&patch);
        assert!(redacted.findings.is_empty());
        assert_eq!(redacted.text, patch);
        assert_eq!(text(&line[1..], &Place::text("message")).text, &line[1..]);
    }

    /// The print of the one secret a diff that adds `lines` to a file holds.
    fn diff_print(lines: &[String]) -> Fingerprint {
        let body: String = lines.iter().map(|line| format!("+{line}\n")).collect();
        let diff = format!(
            "diff --git a/k b/k\n--- /dev/null\n+++ b/k\n@@ -0,0 +1,{} @@\n{body}",
            lines.len()
        );
        let found = self::diff(&diff).findings;
        assert_eq!(found.len(), 1, "{diff}");
        found[0].print
    }

    /// Keys of one type can begin with the same data line, so each reader tells them by all of
    /// their data: plain text, a diff, and the lines of a binary file.
    #[test]
    fn tells_keys_with_the_same_first_line_apart_in_every_reader() {
        let (one, two) = (key_of(&["Ab1", "Cd2"]), key_of(&["Ab1", "Ef3"]));
        let lines_print = |key: &[String]| secret_lines(key.to_vec())[0].secrets[0].print;

        assert_ne!(text_print(&one.join("\n")), text_print(&two.join("\n")));
        assert_ne!(diff_print(&one), diff_print(&two));
        assert_ne!(lines_print(&one), lines_print(&two));
        assert_eq!(text_print(&one.join("\n")), diff_print(&one));
        assert_eq!(text_print(&one.join("\n")), lines_print(&one));
    }

    /// A key that a hunk or the text cuts off before its END line has a print of only the data it
    /// shows, never equal to a whole key's of the same data.
    #[test]
    fn gives_a_key_cut_off_before_its_end_a_partial_print() {
        let whole = key_of(&["Ab1", "Cd2"]);
        let cut = &whole[..whole.len() - 1];

        assert_ne!(diff_print(cut), diff_print(&whole));
        assert_eq!(diff_print(cut), diff_print(cut));
        assert_ne!(text_print(&cut.join("\n")), text_print(&whole.join("\n")));
        assert_eq!(text_print(&cut.join("\n")), diff_print(cut));
    }

    /// A secret's print is that of its own text: two tokens of one kind differ, and one token
    /// reads the same in plain text, in a diff, and among a binary file's lines.
    #[test]
    fn prints_each_secret_by_its_own_text() {
        let one = format!("ghp_{}", noise(36));
        let two = format!("ghp_{}", &noise(40)[4..]);
        let line = |token: &str| format!("export TOKEN={token}");
        let lines_print = |token: &str| secret_lines(vec![line(token)])[0].secrets[0].print;

        assert_ne!(text_print(&line(&one)), text_print(&line(&two)));
        assert_eq!(text_print(&line(&one)), diff_print(&[line(&one)]));
        assert_eq!(text_print(&line(&one)), lines_print(&one));
    }

    /// A key that a hunk's or a file's header cuts off in a diff has the partial print of the data
    /// it shows, as at the end of a text, never a whole key's.
    #[test]
    fn gives_a_key_cut_off_by_a_header_a_partial_print() {
        let whole = key_of(&["Ab1", "Cd2"]);
        let cut = &whole[..whole.len() - 1];
        let added: String = cut.iter().map(|line| format!("+{line}\n")).collect();
        let start = format!("diff --git a/k b/k\n--- /dev/null\n+++ b/k\n@@ -0,0 +1,3 @@\n{added}");
        let by_hunk = format!("{start}@@ -10,0 +11 @@\n+x = 1\n");
        let by_file =
            format!("{start}diff --git a/l b/l\n--- /dev/null\n+++ b/l\n@@ -0,0 +1 @@\n+x\n");

        for diff in [by_hunk, by_file] {
            let found = self::diff(&diff).findings;
            assert_eq!(found.len(), 1, "{diff}");
            assert_eq!(found[0].print, text_print(&cut.join("\n")), "{diff}");
            assert_ne!(found[0].print, text_print(&whole.join("\n")), "{diff}");
        }
    }

    #[test]
    fn names_the_commit_in_its_findings() {
        let patch = format!(
            "diff --git a/.env b/.env\n@@ -0,0 +1 @@\n+API_TOKEN={}\n",
            noise(20)
        );
        let message = format!("ci: deploy\n\nUses sk-proj-{} for now.", noise(40));
        let found: Vec<_> = commit(&CommitId::of("1a2b3c4"), &message, &patch)
            .into_iter()
            .map(|finding| (finding.place.to_string(), finding.line, finding.change))
            .collect();
        assert_eq!(
            found,
            [
                ("commit 1a2b3c4 message".to_owned(), None, Change::Added),
                ("commit 1a2b3c4 .env".to_owned(), Some(1), Change::Added)
            ]
        );
    }
}
