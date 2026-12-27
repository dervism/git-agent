//! git on history as it is stored: each commit with what it records, whatever a replacement or a
//! graft shows in its place. The reads for the secret checks and the push both run through here, so
//! that a push sends the history that was read.

use super::Repo;
use super::run::Git;

/// Has git read the objects as they are, rather than as `git replace` shows them. The setting is
/// for a git that lets the user's `core.useReplaceRefs` win over the option.
pub(super) const NO_REPLACEMENTS: [&str; 3] =
    ["--no-replace-objects", "-c", "core.useReplaceRefs=false"];

/// Has git find what a push sends by walking the history. Reachability bitmaps written while a
/// graft was in place hold the grafted history. `pack.useBitmaps` has been there since bitmaps came
/// in 2.0, unlike `push.useBitmaps`, which came in 2.38: git 2.31 to 2.37 would ignore that as a key
/// it doesn't know.
const NO_BITMAPS: [&str; 2] = ["-c", "pack.useBitmaps=false"];

/// A graft file that can't exist on Unix, where `/dev/null` is no folder, so git reads no grafts
/// and doesn't warn about a missing file. Elsewhere the reads and the push still read the same one.
const NO_GRAFTS: &str = "/dev/null/no-grafts";

impl Repo {
    /// git with `args` on history as it is stored, with `settings` of the read's own, which a
    /// failure doesn't name. A shallow clone's history still ends where the clone cut it.
    pub(super) fn stored_command(&self, settings: &[&str], args: &[&str]) -> Git {
        self.command_with(
            &[&NO_REPLACEMENTS[..], &NO_BITMAPS, settings].concat(),
            args,
        )
        .env("GIT_GRAFT_FILE", NO_GRAFTS)
    }
}

#[cfg(test)]
mod tests {
    use crate::git::test_support::{isolated_repo, replace_parents, run};

    /// The log of the stored history lists the commit's own parent, also when a replacement hides
    /// it from the user's git and the user's settings ask for replacements.
    #[test]
    fn reads_the_history_a_replacement_hides() {
        let (dir, repo) = isolated_repo();
        run(dir.path(), &["commit", "-q", "--allow-empty", "-m", "two"]);
        let stored = run(dir.path(), &["rev-list", "HEAD"]);
        let head = stored.lines().next().unwrap().to_owned();
        assert_eq!(stored.lines().count(), 2);

        run(dir.path(), &["config", "core.useReplaceRefs", "true"]);
        replace_parents(dir.path(), &head, &[]);

        assert_eq!(run(dir.path(), &["rev-list", "HEAD"]).lines().count(), 1);
        let read = repo
            .stored_command(&[], &["rev-list", "HEAD"])
            .stdout()
            .unwrap();
        assert_eq!(String::from_utf8(read).unwrap(), stored);
    }

    /// A failure names the command, without the settings git-agent adds to every such read.
    #[test]
    fn names_a_failed_read_without_its_settings() {
        let (_dir, repo) = isolated_repo();
        let settings = ["-c", "core.quotePath=false"];
        let error = repo
            .stored_command(&settings, &["rev-list", "no-such-revision"])
            .stdout()
            .unwrap_err()
            .to_string();
        let command = "`git rev-list no-such-revision` failed: ";
        assert!(error.starts_with(command), "{error}");
    }
}
