//! The rule that tells when what was found before holds what is found later: the identities
//! a finding and a file too large to check are looked up by, and what an earlier check found,
//! for a later one to look its own up in.

use super::{Change, FileRef, Finding, Place, Unchecked};
use crate::git::CommitId;
use crate::secrets::fingerprint::Fingerprint;
use std::collections::HashSet;
use std::iter;

impl Finding {
    /// What a later finding looks this one up by.
    fn identity(&self) -> Identity<'_> {
        self.identity_at(self.place.spot())
    }

    /// The identities of the findings listed before that hold this one: the same secret, of the
    /// same kind, changed the same way, in a place that holds it, as `Place::held_at` tells; and for
    /// a print of only part of a secret, on the same line too, which a finding without one never is.
    fn held_by(&self) -> impl Iterator<Item = Identity<'_>> {
        let placed = !self.print.is_partial() || self.line.is_some();
        self.place
            .held_at()
            .filter(move |_| placed)
            .map(|spot| self.identity_at(spot))
    }

    /// Its identity at `spot`. Every field is named, so a new one can't be left out of the rule
    /// unnoticed.
    fn identity_at<'a>(&'a self, spot: Spot<'a>) -> Identity<'a> {
        let Finding {
            place: _,
            line,
            change,
            kind,
            print,
        } = self;
        Identity {
            print: *print,
            kind,
            change: *change,
            spot,
            line: line.filter(|_| print.is_partial()),
        }
    }
}

/// What the rule tells findings apart by: the secret, its kind and change, where it is, and for a
/// print of only part of a secret, its line.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Identity<'a> {
    print: Fingerprint,
    kind: &'a str,
    change: Change,
    spot: Spot<'a>,
    line: Option<usize>,
}

/// Where something is, as the rule tells places apart: a file by its path and commit, any other
/// place whole.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Spot<'a> {
    File {
        path: &'a str,
        commit: Option<&'a CommitId>,
    },
    Other(&'a Place),
}

impl Place {
    fn spot(&self) -> Spot<'_> {
        match self {
            Self::File(file) => file.spot(),
            other => Spot::Other(other),
        }
    }

    /// The spots of the places a finding here is held at: its own, and for a file in a commit, that
    /// file among the changes, which holds it in any commit.
    fn held_at(&self) -> impl Iterator<Item = Spot<'_>> {
        let among_changes = match self {
            Self::File(file) => file.among_changes(),
            _ => None,
        };
        iter::once(self.spot()).chain(among_changes)
    }
}

impl FileRef {
    fn spot(&self) -> Spot<'_> {
        Spot::File {
            path: &self.path,
            commit: self.commit.as_ref(),
        }
    }

    fn held_at(&self) -> impl Iterator<Item = Spot<'_>> {
        iter::once(self.spot()).chain(self.among_changes())
    }

    /// For a file in a commit, the same file among the changes.
    fn among_changes(&self) -> Option<Spot<'_>> {
        self.commit.as_ref().map(|_| Spot::File {
            path: &self.path,
            commit: None,
        })
    }
}

impl Unchecked {
    /// What a later file looks this one up by.
    fn identity(&self) -> FileIdentity<'_> {
        self.identity_at(self.place.spot())
    }

    /// The identities of the files listed before that hold this one: the same content in a place
    /// that holds it, as `FileRef::held_at` tells.
    fn held_by(&self) -> impl Iterator<Item = FileIdentity<'_>> {
        self.place.held_at().map(|spot| self.identity_at(spot))
    }

    /// Its identity at `spot`. Every field is named, so a new one can't be left out of the rule
    /// unnoticed.
    fn identity_at<'a>(&'a self, spot: Spot<'a>) -> FileIdentity<'a> {
        let Unchecked {
            place: _,
            size: _,
            blob,
        } = self;
        FileIdentity { blob, spot }
    }
}

/// What the rule tells files too large to check apart by: their content, and where they are.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct FileIdentity<'a> {
    blob: &'a str,
    spot: Spot<'a>,
}

/// What an earlier check found, for a later check to look up by the rule of [`Finding::held_by`]
/// and [`Unchecked::held_by`], in time that doesn't grow with how much was found.
pub struct Earlier<K>(HashSet<K>);

impl<'a> Earlier<Identity<'a>> {
    pub fn findings(findings: impl IntoIterator<Item = &'a Finding>) -> Self {
        Self(findings.into_iter().map(Finding::identity).collect())
    }

    /// Whether a finding found before holds `finding`.
    pub fn holds(&self, finding: &Finding) -> bool {
        finding.held_by().any(|identity| self.0.contains(&identity))
    }
}

impl<'a> Earlier<FileIdentity<'a>> {
    pub fn files(files: impl IntoIterator<Item = &'a Unchecked>) -> Self {
        Self(files.into_iter().map(Unchecked::identity).collect())
    }

    /// Whether a file found before holds `file`.
    pub fn holds(&self, file: &Unchecked) -> bool {
        file.held_by().any(|identity| self.0.contains(&identity))
    }
}

#[cfg(test)]
mod tests {
    use super::super::test_support::{
        every_kind_of_finding, in_commit, print_of, token, unchecked,
    };
    use super::*;

    impl Finding {
        /// Whether this finding, listed before, holds `later`, looked up as a check looks it up.
        fn holds(&self, later: &Finding) -> bool {
            Earlier::findings([self]).holds(later)
        }
    }

    impl Place {
        /// Whether a finding here holds one at `later`.
        fn holds(&self, later: &Place) -> bool {
            let own = self.spot();
            later.held_at().any(|spot| spot == own)
        }
    }

    impl Unchecked {
        /// Whether this file, listed before, holds `later`, looked up as a check looks it up.
        fn holds(&self, later: &Unchecked) -> bool {
            Earlier::files([self]).holds(later)
        }
    }

    /// The rule as the design states it, to check the keys against.
    fn rule_holds(before: &Finding, later: &Finding) -> bool {
        let Finding {
            place,
            line,
            change,
            kind,
            print,
        } = before;
        let place_holds = match (place, &later.place) {
            (Place::File(old), Place::File(new)) => {
                old.path == new.path && (old.commit.is_none() || old.commit == new.commit)
            }
            (old, new) => old == new,
        };
        let line_holds = !later.print.is_partial() || later.line.is_some() && *line == later.line;
        *kind == later.kind
            && *change == later.change
            && *print == later.print
            && place_holds
            && line_holds
    }

    #[test]
    fn a_file_of_the_changes_holds_that_file_in_any_commit() {
        let changed = Place::file("src/my file.rs");
        let cases = [
            (Place::file("src/my file.rs"), true),
            (in_commit("1a2b3c4", "src/my file.rs"), true),
            (in_commit("5d6e7f8", "src/my file.rs"), true),
            (Place::file("my file.rs"), false),
            (in_commit("1a2b3c4", "my file.rs"), false),
        ];
        for (later, held) in cases {
            assert_eq!(changed.holds(&later), held, "{later}");
        }
    }

    #[test]
    fn a_file_in_a_commit_holds_only_that_file_in_that_commit() {
        let shown = in_commit("1a2b3c4", "src/a.rs");
        assert!(shown.holds(&in_commit("1a2b3c4", "src/a.rs")));
        assert!(!shown.holds(&in_commit("5d6e7f8", "src/a.rs")));
        assert!(!shown.holds(&Place::file("src/a.rs")));
    }

    #[test]
    fn files_named_message_or_arguments_never_hold_a_message_or_the_arguments() {
        let commit = CommitId::of("1a2b3c4");
        let message = Place::Message(Some(commit.clone()));
        let file = Place::file("message");
        let file_in_commit = in_commit("1a2b3c4", "message");
        assert!(!file.holds(&message));
        assert!(!message.holds(&file_in_commit));
        assert!(!file_in_commit.holds(&message));
        assert!(!Place::Message(None).holds(&file));
        assert!(!Place::Message(None).holds(&file_in_commit));
        for arguments in [Place::file("arguments"), in_commit("1a2b3c4", "arguments")] {
            assert!(!arguments.holds(&Place::Arguments));
            assert!(!Place::Arguments.holds(&arguments));
        }
    }

    #[test]
    fn a_path_that_starts_like_a_commit_is_matched_whole() {
        let odd = Place::file("commit 1a2b3c4 notes.txt");
        assert!(!odd.holds(&in_commit("1a2b3c4", "notes.txt")));
        assert!(!Place::file("notes.txt").holds(&odd));
        assert!(odd.holds(&in_commit("9f8e7d6", "commit 1a2b3c4 notes.txt")));
    }

    /// A message, the arguments and other text each hold only themselves: a commit's message
    /// only that commit's, and the message being made only itself.
    #[test]
    fn a_message_holds_only_itself() {
        let first = Place::Message(Some(CommitId::of("1a2b3c4")));
        let second = Place::Message(Some(CommitId::of("5d6e7f8")));
        let being_made = Place::Message(None);
        let cases = [
            (first.clone(), first.clone(), true),
            (first.clone(), second, false),
            (first.clone(), being_made.clone(), false),
            (being_made.clone(), first, false),
            (being_made.clone(), Place::Message(None), true),
            (being_made.clone(), Place::Arguments, false),
            (Place::Arguments, Place::Arguments, true),
            (Place::Arguments, being_made.clone(), false),
            (Place::text("message"), being_made, false),
            (Place::text("issue #1"), Place::text("issue #1"), true),
            (Place::text("issue #1"), Place::text("issue #2"), false),
        ];
        for (listed, later, holds) in cases {
            assert_eq!(listed.holds(&later), holds, "{listed} {later}");
        }
    }

    fn found(place: Place, line: Option<usize>) -> Finding {
        Finding {
            place,
            line,
            change: Change::Added,
            kind: "GitHub token".to_owned(),
            print: print_of("one token", false),
        }
    }

    /// A finding holds a later one of the same secret, kind and change, in a place it holds, on
    /// any line; any of them told apart, it doesn't.
    #[test]
    fn holds_the_same_secret_of_the_same_kind_changed_the_same_way_in_a_place_it_holds() {
        let listed = found(Place::file("src/my file.rs"), Some(2));
        let cases = [
            (found(Place::file("src/my file.rs"), Some(2)), true),
            (found(Place::file("src/my file.rs"), Some(9)), true),
            (found(Place::file("src/my file.rs"), None), true),
            (found(in_commit("1a2b3c4", "src/my file.rs"), Some(2)), true),
            (found(in_commit("5d6e7f8", "src/my file.rs"), Some(7)), true),
            (found(Place::file("my file.rs"), Some(2)), false),
            (found(Place::Message(None), None), false),
            (
                Finding {
                    print: print_of("another token", false),
                    ..found(Place::file("src/my file.rs"), Some(2))
                },
                false,
            ),
            (
                Finding {
                    kind: "AWS access key".to_owned(),
                    ..found(Place::file("src/my file.rs"), Some(2))
                },
                false,
            ),
            (
                Finding {
                    change: Change::Unchanged,
                    ..found(Place::file("src/my file.rs"), Some(2))
                },
                false,
            ),
        ];
        for (later, held) in cases {
            assert_eq!(listed.holds(&later), held, "{later:?}");
        }
    }

    #[test]
    fn a_finding_in_a_commit_holds_only_the_same_file_in_that_commit() {
        let listed = found(in_commit("1a2b3c4", "a.env"), Some(2));
        assert!(listed.holds(&found(in_commit("1a2b3c4", "a.env"), Some(5))));
        assert!(!listed.holds(&found(in_commit("5d6e7f8", "a.env"), Some(2))));
        assert!(!listed.holds(&found(Place::file("a.env"), Some(2))));
        assert!(!listed.holds(&found(in_commit("1a2b3c4", "b.env"), Some(2))));
    }

    /// A partial print stands for only part of a secret, so it holds another only on the same
    /// line, which both must have; a whole print never holds a partial one.
    #[test]
    fn a_partial_print_holds_only_on_the_same_line() {
        let cut = |line: Option<usize>| Finding {
            print: print_of("-----BEGIN", true),
            ..found(Place::file("id_key"), line)
        };
        assert!(cut(Some(3)).holds(&cut(Some(3))));
        assert!(!cut(Some(3)).holds(&cut(Some(4))));
        assert!(!cut(None).holds(&cut(None)));
        assert!(!cut(None).holds(&cut(Some(3))));
        assert!(!cut(Some(3)).holds(&cut(None)));
        let whole = Finding {
            print: print_of("-----BEGIN", false),
            ..found(Place::file("id_key"), Some(3))
        };
        assert!(!whole.holds(&cut(Some(3))));
        assert!(!cut(Some(3)).holds(&whole));
    }

    /// A file too large to check holds a later one with the same content, in a place it holds.
    #[test]
    fn a_file_too_large_to_check_holds_the_same_content_in_a_place_it_holds() {
        let first = CommitId::of("1a2b3c4");
        let changed = unchecked(FileRef::changed("big.bin"), "a");
        let committed = unchecked(FileRef::changed("big.bin").in_commit(&first), "a");
        let cases = [
            (&changed, unchecked(FileRef::changed("big.bin"), "a"), true),
            (&changed, committed.clone(), true),
            (&changed, unchecked(FileRef::changed("big.bin"), "b"), false),
            (
                &changed,
                unchecked(FileRef::changed("other.bin"), "a"),
                false,
            ),
            (&committed, committed.clone(), true),
            (&committed, changed.clone(), false),
            (
                &committed,
                unchecked(
                    FileRef::changed("big.bin").in_commit(&CommitId::of("5d6e7f8")),
                    "a",
                ),
                false,
            ),
        ];
        for (listed, later, holds) in cases {
            assert_eq!(listed.holds(&later), holds, "{listed:?} {later:?}");
        }
    }

    /// The keys a finding is looked up by agree with the rule, for every pair of findings.
    #[test]
    fn the_keys_agree_with_the_rule() {
        let all = every_kind_of_finding();
        assert_eq!(all.len(), 360);
        for before in &all {
            for later in &all {
                assert_eq!(
                    before.holds(later),
                    rule_holds(before, later),
                    "{before:?} {later:?}"
                );
            }
        }
    }

    /// What was listed holds a finding as one of them holds it, whichever it is, and nothing
    /// holds a finding when nothing was listed.
    #[test]
    fn holds_a_finding_that_one_listed_before_holds() {
        let listed = [
            token(Place::file("a.env"), "one"),
            token(Place::file("b.env"), "one"),
            token(Place::file("a.env"), "two"),
        ];
        let held = Earlier::findings(&listed);
        let cases = [
            (token(in_commit("1a2b3c4", "a.env"), "one"), true),
            (token(in_commit("1a2b3c4", "b.env"), "one"), true),
            (token(in_commit("1a2b3c4", "a.env"), "two"), true),
            (token(in_commit("1a2b3c4", "b.env"), "two"), false),
            (token(Place::file("c.env"), "one"), false),
            (token(Place::file("a.env"), "three"), false),
        ];
        for (finding, holds) in cases {
            assert_eq!(held.holds(&finding), holds, "{finding:?}");
        }
        assert!(!Earlier::findings([]).holds(&listed[0]));
    }

    /// A lookup in what was found before agrees with the rule, for findings of every kind, found
    /// before in groups.
    #[test]
    fn a_lookup_in_what_was_found_before_agrees_with_the_rule() {
        let all = every_kind_of_finding();
        for group in all.chunks(7) {
            let earlier = Earlier::findings(group);
            for later in &all {
                let held = group.iter().any(|before| rule_holds(before, later));
                assert_eq!(earlier.holds(later), held, "{later:?}");
            }
        }
    }

    /// A lookup of a file found before agrees with the rule: the same content, at the same path,
    /// in the same commit or, for a file of the changes, in any.
    #[test]
    fn a_lookup_of_a_file_found_before_agrees_with_the_rule() {
        let file = |commit: Option<&str>, path: &str, blob: &str| Unchecked {
            place: FileRef {
                commit: commit.map(CommitId::of),
                path: path.to_owned(),
            },
            size: 1,
            blob: blob.repeat(40),
        };
        let all: Vec<Unchecked> = [None, Some("1a2b3c4"), Some("5d6e7f8")]
            .into_iter()
            .flat_map(|commit| ["a.bin", "b.bin"].map(|path| (commit, path)))
            .flat_map(|(commit, path)| ["a", "b"].map(|blob| file(commit, path, blob)))
            .collect();
        for before in &all {
            let earlier = Earlier::files([before]);
            for later in &all {
                let held = before.blob == later.blob
                    && before.place.path == later.place.path
                    && (before.place.commit.is_none() || before.place.commit == later.place.commit);
                assert_eq!(earlier.holds(later), held, "{before:?} {later:?}");
                assert_eq!(before.holds(later), held, "{before:?} {later:?}");
            }
        }
    }
}
