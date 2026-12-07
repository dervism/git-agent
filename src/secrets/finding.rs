//! What a scan finds, and where: the words the scans, the checks and the flows share.

use super::fingerprint::Fingerprint;
use crate::git::CommitId;
use std::fmt;

pub(super) mod held;

/// A secret that was found, and replaced wherever the text goes to a model.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Finding {
    pub place: Place,
    /// Its line in the file's new version, or in the old version for a removed
    /// line. `None` in plain text, whose lines may not match any file's.
    pub line: Option<usize>,
    pub change: Change,
    /// What it looks like, e.g. "GitHub token".
    pub kind: String,
    /// The secret's fingerprint, which tells it from another of the same kind.
    pub print: Fingerprint,
}

impl Finding {
    /// The finding as one in `commit`: a file of the changes is that file in its patch, and the
    /// message being made and the arguments, whose trailers join it, are its message. What names
    /// a commit already stays in it.
    pub fn in_commit(self, commit: &CommitId) -> Self {
        Self {
            place: self.place.in_commit(commit),
            ..self
        }
    }
}

/// What a change does to the line a secret is on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Change {
    /// The change adds the line, or the secret is in a commit message.
    Added,
    /// The line is shown around a change, which leaves it as it was.
    Unchanged,
    /// The change removes the line, and the secret with it.
    Removed,
}

/// Where a finding is.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Place {
    File(FileRef),
    /// A commit's message, or without a commit the message of the commit being made.
    Message(Option<CommitId>),
    /// The arguments the commit being made is made with.
    Arguments,
    /// Other text the model reads, by what it is, such as "issue #12" or "git blame".
    Text(String),
}

impl Place {
    /// The file at `path` among the changes.
    pub fn file(path: impl Into<String>) -> Self {
        Self::File(FileRef::changed(path))
    }

    /// Text the model reads, named `name`.
    pub fn text(name: impl Into<String>) -> Self {
        Self::Text(name.into())
    }

    fn in_commit(self, commit: &CommitId) -> Self {
        match self {
            Self::File(file) => Self::File(file.in_commit(commit)),
            Self::Message(None) | Self::Arguments => Self::Message(Some(commit.clone())),
            other => other,
        }
    }

    /// Whether the place is in a commit: a file of its patch, or its message.
    pub fn is_in_a_commit(&self) -> bool {
        match self {
            Self::File(file) => file.commit.is_some(),
            Self::Message(commit) => commit.is_some(),
            Self::Arguments | Self::Text(_) => false,
        }
    }
}

impl fmt::Display for Place {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::File(file) => file.fmt(f),
            Self::Message(Some(commit)) => write!(f, "commit {commit} message"),
            Self::Message(None) => f.write_str("message"),
            Self::Arguments => f.write_str("arguments"),
            Self::Text(name) => f.write_str(name),
        }
    }
}

/// A file of the changes, or of a commit's patch.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub struct FileRef {
    pub commit: Option<CommitId>,
    pub path: String,
}

impl FileRef {
    /// The file at `path` among the changes.
    pub fn changed(path: impl Into<String>) -> Self {
        Self {
            commit: None,
            path: path.into(),
        }
    }

    /// The same file in `commit`'s patch, unless it names a commit already.
    pub fn in_commit(self, commit: &CommitId) -> Self {
        Self {
            commit: self.commit.or_else(|| Some(commit.clone())),
            ..self
        }
    }
}

impl fmt::Display for FileRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.commit {
            Some(commit) => write!(f, "commit {commit} {}", self.path),
            None => f.write_str(&self.path),
        }
    }
}

/// A binary file over the size the checks read, which they don't check.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Unchecked {
    pub place: FileRef,
    pub size: u64,
    /// The blob of its content, by its full hash.
    pub blob: String,
}

impl Unchecked {
    /// The same file in `commit`, unless it names a commit already.
    pub fn in_commit(self, commit: &CommitId) -> Self {
        Self {
            place: self.place.in_commit(commit),
            ..self
        }
    }
}

/// What a check read: the secrets it found, and the files it couldn't check.
#[derive(Debug, Default, PartialEq)]
pub struct Scanned {
    pub findings: Vec<Finding>,
    pub unchecked: Vec<Unchecked>,
}

impl Scanned {
    /// What was read just before `commits` were made, as in each of them, as [`Finding::in_commit`]
    /// and [`Unchecked::in_commit`] place each.
    pub fn in_commits(&self, commits: &[CommitId]) -> Self {
        let findings = commits.iter().flat_map(|commit| {
            let each = self.findings.iter().cloned();
            each.map(move |finding| finding.in_commit(commit))
        });
        let unchecked = commits.iter().flat_map(|commit| {
            let each = self.unchecked.iter().cloned();
            each.map(move |file| file.in_commit(commit))
        });
        Self {
            findings: findings.collect(),
            unchecked: unchecked.collect(),
        }
    }
}

/// The prints, places, findings and files the tests of several modules build.
#[cfg(test)]
pub mod test_support {
    use super::super::fingerprint::Key;
    use super::*;

    /// The print of `secret`, whole or as only part of what it stands for.
    pub fn print_of(secret: &str, partial: bool) -> Fingerprint {
        let mut print = Key::for_run().start();
        print.feed(secret.as_bytes());
        if partial {
            print.finish_partial()
        } else {
            print.finish()
        }
    }

    /// The file at `path` in the commit abbreviated `short`.
    pub fn in_commit(short: &str, path: &str) -> Place {
        Place::file(path).in_commit(&CommitId::of(short))
    }

    /// A GitHub token found on line 1 of `place`, with the print of `secret`.
    pub fn token(place: Place, secret: &str) -> Finding {
        Finding {
            place,
            line: Some(1),
            change: Change::Added,
            kind: "GitHub token".to_owned(),
            print: print_of(secret, false),
        }
    }

    /// A file too large to check at `place`, whose blob's hash is `blob` over and over.
    pub fn unchecked(place: FileRef, blob: &str) -> Unchecked {
        Unchecked {
            place,
            size: 1,
            blob: blob.repeat(40),
        }
    }

    /// Places that hold each other, or don't, in every way the rule tells them apart.
    pub fn every_kind_of_place() -> [Place; 10] {
        [
            Place::file("a.env"),
            Place::file("b.env"),
            in_commit("1a2b3c4", "a.env"),
            in_commit("5d6e7f8", "a.env"),
            in_commit("1a2b3c4", "b.env"),
            Place::Message(None),
            Place::Message(Some(CommitId::of("1a2b3c4"))),
            Place::Message(Some(CommitId::of("5d6e7f8"))),
            Place::Arguments,
            Place::text("a.env"),
        ]
    }

    /// Findings in every combination of print, kind, change, place and line.
    pub fn every_kind_of_finding() -> Vec<Finding> {
        let prints = [
            print_of("one", false),
            print_of("two", false),
            print_of("one", true),
        ];
        let places = every_kind_of_place();
        let kinds = ["GitHub token", "AWS access key"];
        let changes = [Change::Added, Change::Removed];
        let lines = [None, Some(1), Some(2)];
        let found = |print, place: &Place, kind: &str, change, line| Finding {
            place: place.clone(),
            line,
            change,
            kind: kind.to_owned(),
            print,
        };
        prints
            .iter()
            .flat_map(|&print| places.iter().map(move |place| (print, place)))
            .flat_map(|(print, place)| kinds.iter().map(move |kind| (print, place, kind)))
            .flat_map(|(print, place, kind)| {
                changes
                    .iter()
                    .map(move |&change| (print, place, kind, change))
            })
            .flat_map(|(print, place, kind, change)| {
                lines
                    .iter()
                    .map(move |&line| found(print, place, kind, change, line))
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::{in_commit, unchecked};
    use super::*;

    #[test]
    fn places_read_as_they_always_have() {
        let commit = CommitId::of("1a2b3c4");
        let cases = [
            (Place::file("src/my file.rs"), "src/my file.rs"),
            (in_commit("1a2b3c4", "src/a.rs"), "commit 1a2b3c4 src/a.rs"),
            (Place::Message(Some(commit)), "commit 1a2b3c4 message"),
            (Place::Message(None), "message"),
            (Place::Arguments, "arguments"),
            (Place::text("issue #12"), "issue #12"),
        ];
        for (place, shown) in cases {
            assert_eq!(place.to_string(), shown);
        }
    }

    /// Bound to the commit made, the changes' files become its files, and the message being made
    /// and the arguments its message; what is already in a commit and other text stay as they
    /// were.
    #[test]
    fn binds_the_changes_and_the_message_being_made_to_the_commit_made() {
        let made = CommitId::of("1a2b3c4");
        let cases = [
            (Place::file("a.rs"), in_commit("1a2b3c4", "a.rs")),
            (Place::Message(None), Place::Message(Some(made.clone()))),
            (in_commit("5d6e7f8", "a.rs"), in_commit("5d6e7f8", "a.rs")),
            (
                Place::Message(Some(CommitId::of("5d6e7f8"))),
                Place::Message(Some(CommitId::of("5d6e7f8"))),
            ),
            (Place::Arguments, Place::Message(Some(made.clone()))),
            (Place::text("issue #1"), Place::text("issue #1")),
        ];
        for (before, bound) in cases {
            assert_eq!(before.clone().in_commit(&made), bound, "{before}");
        }
    }

    #[test]
    fn tells_the_places_in_a_commit() {
        let cases = [
            (in_commit("1a2b3c4", "a.rs"), true),
            (Place::Message(Some(CommitId::of("1a2b3c4"))), true),
            (Place::file("a.rs"), false),
            (Place::Message(None), false),
            (Place::Arguments, false),
            (Place::text("issue #1"), false),
        ];
        for (place, in_a_commit) in cases {
            assert_eq!(place.is_in_a_commit(), in_a_commit, "{place}");
        }
    }

    /// What a check read before a commit: a file of the changes, the message being made, the
    /// arguments, and a file too large to check.
    fn read_before_a_commit() -> Scanned {
        let at = |place: Place| Finding {
            place,
            line: None,
            change: Change::Added,
            kind: "AWS access key".to_owned(),
            print: Fingerprint::unmatched(),
        };
        Scanned {
            findings: vec![
                at(Place::file("a.env")),
                at(Place::Message(None)),
                at(Place::Arguments),
            ],
            unchecked: vec![unchecked(FileRef::changed("big.bin"), "a")],
        }
    }

    /// What was read before a commit, in the commit made: each finding and file as it is placed
    /// there.
    #[test]
    fn binds_what_was_read_before_a_commit_to_the_commit_made() {
        let made = CommitId::of("1a2b3c4");
        let read = read_before_a_commit();

        let bound = read.in_commits(std::slice::from_ref(&made));

        let moved_to = |index: usize, place: Place| Finding {
            place,
            ..read.findings[index].clone()
        };
        let in_made = Place::File(FileRef::changed("a.env").in_commit(&made));
        let made_message = Place::Message(Some(made.clone()));
        let findings = [
            moved_to(0, in_made),
            moved_to(1, made_message.clone()),
            moved_to(2, made_message),
        ];
        assert_eq!(bound.findings, findings);
        let big = unchecked(FileRef::changed("big.bin").in_commit(&made), "a");
        assert_eq!(bound.unchecked, [big]);
    }

    /// Bound to several commits made, what was read is in each of them, in their order; bound to
    /// none, or with nothing read, it's nothing.
    #[test]
    fn binds_what_was_read_to_each_commit_made() {
        let (made, other) = (CommitId::of("1a2b3c4"), CommitId::of("5d6e7f8"));
        let read = read_before_a_commit();

        let in_both = read.in_commits(&[made.clone(), other.clone()]);

        assert_eq!(in_both.findings.len(), 6);
        assert_eq!(
            in_both.findings[0].place,
            Place::file("a.env").in_commit(&made)
        );
        assert_eq!(
            in_both.findings[3].place,
            Place::file("a.env").in_commit(&other)
        );
        assert_eq!(in_both.unchecked.len(), 2);
        assert_eq!(read.in_commits(&[]), Scanned::default());
        let nothing = Scanned::default().in_commits(std::slice::from_ref(&made));
        assert_eq!(nothing, Scanned::default());
    }
}
