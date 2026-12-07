//! What a run's checks go by: the setting, and what the checks of commits found, which the push
//! doesn't list again.

use super::finding::{Finding, Scanned, Unchecked};
use crate::config::OnSecrets;

/// What the checks of one run go by: the setting, and what the checks that read commits found,
/// each made commit's and the pull request's commits'. The push leaves out their findings under
/// warn, and their files too large to check under either setting, since those never refuse.
pub struct Checks {
    on_secrets: OnSecrets,
    in_commits: Scanned,
}

impl Checks {
    pub fn new(on_secrets: OnSecrets) -> Self {
        Self {
            on_secrets,
            in_commits: Scanned::default(),
        }
    }

    pub fn on_secrets(&self) -> OnSecrets {
        self.on_secrets
    }

    /// Keeps what a check that read commits found in them: the findings in a commit's files or
    /// message, and the files in a commit too large to check.
    pub(super) fn record(&mut self, read: Scanned) {
        let findings = read
            .findings
            .into_iter()
            .filter(|finding| finding.place.is_in_a_commit());
        self.in_commits.findings.extend(findings);
        let files = read
            .unchecked
            .into_iter()
            .filter(|file| file.place.commit.is_some());
        self.in_commits.unchecked.extend(files);
    }

    /// The findings the run's checks of commits found.
    pub(super) fn findings(&self) -> &[Finding] {
        &self.in_commits.findings
    }

    /// The files the run's checks of commits found too large to check.
    pub(super) fn unchecked(&self) -> &[Unchecked] {
        &self.in_commits.unchecked
    }
}

#[cfg(test)]
mod tests {
    use super::super::finding::test_support::{in_commit, token};
    use super::super::finding::{FileRef, Place};
    use super::*;
    use crate::git::CommitId;

    /// The run keeps only what is in a commit: the findings in a commit's files and message, and
    /// the files in a commit too large to check.
    #[test]
    fn keeps_what_the_checks_of_commits_found_in_commits() {
        let commit = CommitId::of("1a2b3c4");
        let in_a_commit = [
            token(in_commit("1a2b3c4", "a.env"), "one"),
            token(Place::Message(Some(commit.clone())), "two"),
        ];
        let elsewhere = [
            token(Place::file("a.env"), "one"),
            token(Place::Message(None), "two"),
            token(Place::Arguments, "three"),
            token(Place::text("issue #1"), "four"),
        ];
        let file = |place: FileRef| Unchecked {
            place,
            size: 1,
            blob: "a".repeat(40),
        };
        let big_in_commit = file(FileRef::changed("big.bin").in_commit(&commit));
        let read = Scanned {
            findings: elsewhere.iter().chain(&in_a_commit).cloned().collect(),
            unchecked: vec![file(FileRef::changed("big.bin")), big_in_commit.clone()],
        };
        let mut checks = Checks::new(OnSecrets::Warn);
        assert!(checks.findings().is_empty() && checks.unchecked().is_empty());

        checks.record(read);
        checks.record(Scanned::default());

        assert_eq!(checks.on_secrets(), OnSecrets::Warn);
        assert_eq!(checks.findings(), in_a_commit);
        assert_eq!(checks.unchecked(), [big_in_commit]);
    }
}
