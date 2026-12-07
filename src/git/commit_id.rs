//! A commit as git names it, and the full hash an object is named by where a revision or an option
//! mustn't be.

use anyhow::{Result, bail};
use std::fmt;
use std::hash::{Hash, Hasher};

/// A commit, the same as another by its full hash, and shown by the abbreviation git gives it.
#[derive(Debug, Clone)]
pub struct CommitId {
    full: String,
    short: String,
}

/// How long a full hash is: SHA-1's and SHA-256's, in hex digits.
const FULL_LENGTHS: [usize; 2] = [40, 64];

/// The shortest abbreviation git writes.
const SHORTEST: usize = 4;

impl CommitId {
    /// The commit whose full hash is `full`, which git abbreviates `short`: `full` is a SHA-1 or
    /// SHA-256 hash in lowercase hex, and `short` its first 4 digits or more. `None` otherwise.
    pub fn new(full: &str, short: &str) -> Option<Self> {
        let hex = full
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'));
        let abbreviates = short.len() >= SHORTEST && full.starts_with(short);
        (FULL_LENGTHS.contains(&full.len()) && hex && abbreviates).then(|| Self {
            full: full.to_owned(),
            short: short.to_owned(),
        })
    }

    /// A commit for tests, whose full hash is `short` followed by zeros.
    #[cfg(test)]
    pub fn of(short: &str) -> Self {
        let full = format!("{short:0<40}");
        Self::new(&full, short).expect("a test commit's hash")
    }

    /// The commit's full hash.
    pub fn full(&self) -> &str {
        &self.full
    }

    /// The abbreviation git gives the commit.
    pub fn short(&self) -> &str {
        &self.short
    }

    /// Whether `word` abbreviates the commit: 4 hex digits or more, in either case, that its full
    /// hash starts with.
    pub fn is_abbreviated_by(&self, word: &str) -> bool {
        word.len() >= SHORTEST && self.full.starts_with(&word.to_ascii_lowercase())
    }
}

impl PartialEq for CommitId {
    fn eq(&self, other: &Self) -> bool {
        self.full == other.full
    }
}

impl Eq for CommitId {}

impl Hash for CommitId {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.full.hash(state);
    }
}

impl fmt::Display for CommitId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.short)
    }
}

/// `hash`, if it is an object's full hash: 40 or 64 hex digits, so it can't be taken for an
/// option or a revision.
pub(super) fn object_hash(hash: &str) -> Result<&str> {
    if [40, 64].contains(&hash.len()) && hash.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        Ok(hash)
    } else {
        bail!("git-agent read {hash:?} where a full object hash belongs")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A word abbreviates a commit when it is 4 or more hex digits, in either case, that the full
    /// hash starts with.
    #[test]
    fn tells_whether_a_word_abbreviates_the_commit() {
        let full = format!("1a2b3c4d{}", "e".repeat(32));
        let commit = CommitId::new(&full, "1a2b3c4").unwrap();
        let cases = [
            ("1a2b", true),
            ("1A2B3C4D", true),
            (full.as_str(), true),
            ("1a2", false),
            ("1a2c", false),
            ("1a2b-", false),
            ("", false),
        ];
        for (word, abbreviates) in cases {
            assert_eq!(commit.is_abbreviated_by(word), abbreviates, "{word:?}");
        }
        assert!(!commit.is_abbreviated_by(&format!("{full}0")));
    }

    #[test]
    fn commits_are_the_same_by_their_full_hash_whatever_their_abbreviation() {
        let full = format!("1a2b3c4d{}", "e".repeat(32));
        let seven = CommitId::new(&full, "1a2b3c4").unwrap();
        let nine = CommitId::new(&full, "1a2b3c4de").unwrap();
        assert_eq!(seven, nine);
        assert_eq!(nine.to_string(), "1a2b3c4de");
        let other = CommitId::new(&format!("1a2b3c4f{}", "e".repeat(32)), "1a2b3c4").unwrap();
        assert_ne!(seven, other);
    }

    #[test]
    fn a_commit_needs_an_abbreviation_of_its_hash() {
        let full = "1a2b3c4d".repeat(5);
        assert!(CommitId::new(&full, "").is_none());
        assert!(CommitId::new("", "").is_none());
        assert!(CommitId::new(&full, "9f9f9f9").is_none());
        assert!(CommitId::new(&full, "1a2").is_none());
        assert!(CommitId::new(&full, "1a2b").is_some());
        assert!(CommitId::new(&full, &full).is_some());
        assert!(CommitId::new(&full, "1a2b3c4").is_some());
    }

    #[test]
    fn a_full_hash_is_a_sha1_or_sha256_hash_in_lowercase_hex() {
        let sha256 = "1a2b3c4d".repeat(8);
        assert!(CommitId::new(&sha256, "1a2b3c4").is_some());
        for full in [
            "1a2b3c4".to_owned(),
            "1a2b3c4d".repeat(5) + "e",
            "1A2B3C4D".repeat(5),
            format!("1a2b3c4{}", "g".repeat(33)),
            format!("1a2b3c4{}", " ".repeat(33)),
        ] {
            assert!(CommitId::new(&full, "1a2b3c4").is_none(), "{full:?}");
        }
        assert!(CommitId::new("Good \"git\" signature", "Good").is_none());
    }

    #[test]
    fn abbreviations_of_one_commit_hash_alike() {
        let full = format!("1a2b3c4d{}", "e".repeat(32));
        let ids: std::collections::HashSet<CommitId> = ["1a2b", "1a2b3c4", "1a2b3c4de"]
            .into_iter()
            .map(|short| CommitId::new(&full, short).unwrap())
            .collect();
        assert_eq!(ids.len(), 1);
    }
}
