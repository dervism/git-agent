//! Pushing a branch: the commits that came in from its upstream and the rebase onto them, a push
//! that sends one checked commit where `git push` would send the branch and nothing else, and the
//! upstream a first push sets.

use super::commit_id::object_hash;
use super::remote::Destination;
use super::{Repo, without_grafts};
use crate::safe_text::one_line;
use crate::ui;
use anyhow::{Context, Result, bail};
use std::process::{Command, Stdio};

/// Has `git push` find what to send by walking the history, not through reachability bitmaps. It
/// sets `pack.useBitmaps`, which git has read since bitmaps came in 2.0, rather than
/// `push.useBitmaps`, which came in 2.38: git 2.31 to 2.37 would ignore that as a key it doesn't
/// know.
const NO_BITMAPS: [&str; 2] = ["-c", "pack.useBitmaps=false"];

impl Repo {
    /// The commits on the current branch's upstream that the branch lacks, as `<hash> <subject>`
    /// lines, as [`Repo::fetch_for_push`] left them. Empty without an upstream, or when its branch
    /// is gone from the remote.
    pub fn incoming_commits(&self) -> Result<Vec<String>> {
        if !self.has_upstream() {
            return Ok(Vec::new());
        }
        let log = self.git(&["log", "--format=%h %s", "HEAD..@{upstream}"])?;
        Ok(log.lines().map(one_line).collect())
    }

    /// Replays local commits on top of the upstream, setting uncommitted changes
    /// aside meanwhile. If that fails the rebase is aborted, leaving the branch as it was.
    pub fn rebase_onto_upstream(&self) -> Result<()> {
        let output = self
            .command(&["rebase", "--autostash", "@{upstream}"])
            .output()
            .context("failed to run git rebase")?;
        if output.status.success() {
            return Ok(());
        }
        let _ = self.command(&["rebase", "--abort"]).output();

        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        let conflicts: Vec<&str> = stdout
            .lines()
            .chain(stderr.lines())
            .filter(|line| line.starts_with("CONFLICT"))
            .collect();
        if conflicts.is_empty() {
            bail!("`git rebase` failed: {}", stderr.trim());
        }
        bail!(
            "your changes conflict with the new remote commits, so the rebase was cancelled:\n  {}\n\
             Run `git pull --rebase`, resolve the conflicts, then `git push`",
            conflicts.join("\n  ")
        );
    }

    /// Pushes `commit` to `destination`, and nothing else: no tags, whatever `push.followTags`
    /// says, and no submodule's commits, which are only checked where the user's settings ask
    /// git to push or check them.
    pub fn push_commit(&self, commit: &str, destination: &Destination) -> Result<()> {
        let stdout = ui::child_stdout_on_stderr().context("failed to give git push a stdout")?;
        let status = self
            .push_command(commit, destination, stdout)?
            .status()
            .context("failed to run git push")?;
        if !status.success() {
            bail!("`git push` failed ({status})");
        }
        Ok(())
    }

    /// The `git push` of [`Repo::push_commit`], with `stdout` for git's standard output. It isn't
    /// git-agent's own: a `pre-push` hook writes there. With the reader of that output gone, the
    /// hook would die, and the push with it. The push runs without replacements, grafts and
    /// bitmaps, so that it sends the history the secret checks read, whichever of git's programs
    /// sends it for the remote. A `pre-push` hook inherits that environment: the git it runs sees
    /// no replacements or grafts either, and uses no bitmaps, though git's submodule commands set
    /// the first two aside.
    fn push_command(
        &self,
        commit: &str,
        destination: &Destination,
        stdout: Stdio,
    ) -> Result<Command> {
        let commit = object_hash(commit)?;
        let refspec = format!("{commit}:refs/heads/{}", destination.branch);
        let push = [
            "--no-replace-objects",
            "push",
            "--no-follow-tags",
            destination.submodules.option(),
            "--",
            &destination.remote,
            &refspec,
        ];
        let mut command = self.command(&[&NO_BITMAPS[..], &push].concat());
        without_grafts(&mut command).stdout(stdout);
        Ok(command)
    }

    /// Makes the branch of `destination` track it, as `git push --set-upstream` does, once a push
    /// that [`Destination::sets_upstream`] has gone.
    pub fn set_upstream(&self, destination: &Destination) -> Result<()> {
        let key = |name: &str| format!("branch.{}.{name}", destination.local());
        let merge = format!("refs/heads/{}", destination.branch);
        self.git(&["config", &key("remote"), &destination.remote])?;
        self.git(&["config", &key("merge"), &merge])?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use crate::git::test_support::hook;
    use crate::git::test_support::{
        ShowParents, add_remote, commit, commit_elsewhere, commit_on_no_branch,
        graft_and_write_a_bitmap, has_object, head, isolated_repo, push, replace_parents, run,
        with_a_submodule_commit_not_pushed, with_an_empty_remote,
    };
    use std::fs;
    use std::path::Path;
    use tempfile::TempDir;

    fn remote_has(remote: &TempDir, branch: &str) -> bool {
        !run(remote.path(), &["branch", "--list", branch]).is_empty()
    }

    /// Whatever a graft, with a bitmap written then, or a replacement shows as the pushed commit's
    /// parents, the push sends the commits as they are stored, as the secret checks read them, and
    /// its `pre-push` hook sees them so too.
    #[cfg(unix)]
    #[test]
    fn pushes_the_commits_as_git_stores_them_whatever_a_graft_or_a_replacement_says() {
        let rewrites: [(&str, ShowParents); 2] = [
            ("graft in a bitmap", graft_and_write_a_bitmap),
            ("replacement", replace_parents),
        ];
        for (case, show_parents) in rewrites {
            let (dir, repo) = isolated_repo();
            let dir = dir.path();
            let remote = add_remote(&repo);
            let elsewhere = commit_on_no_branch(dir, "other.rs", "fn other() {}\n");
            let pushed = commit(dir, &repo, "fn b() {}\n", "feat: second");
            let parents = |dir: &Path| run(dir, &["rev-list", "--parents", "-n", "1", "HEAD"]);
            let stored = parents(dir);
            let parent = run(dir, &["rev-parse", "HEAD~1"]);
            show_parents(dir, &pushed, &[&parent, &elsewhere]);
            assert_ne!(parents(dir), stored, "{case}");
            let script = "git rev-list --parents -n 1 HEAD > hook-saw\n";
            hook(dir, "pre-push", script);

            push(&repo);

            let at_main = run(remote.path(), &["rev-parse", "main"]);
            assert_eq!(at_main.trim(), pushed, "{case}");
            assert!(!has_object(remote.path(), &elsewhere), "{case}");
            let saw = fs::read_to_string(dir.join("hook-saw")).unwrap();
            assert_eq!(saw, stored, "{case}");
        }
    }

    #[test]
    fn push_sets_upstream_then_reuses_it() {
        let (dir, repo) = isolated_repo();
        let remote = add_remote(&repo);
        assert!(repo.has_upstream());
        commit(dir.path(), &repo, "fn b() {}\n", "feat: second");

        assert!(repo.incoming_commits().unwrap().is_empty());
        assert!(!repo.push_destination().unwrap().sets_upstream());
        push(&repo);

        let pushed = run(remote.path(), &["log", "--format=%s", "-1", "main"]);
        assert_eq!(pushed.trim(), "feat: second");
    }

    /// A first push goes, under the branch's own name, to the only remote, and the branch tracks
    /// it afterwards.
    #[test]
    fn a_first_push_sets_the_upstream_to_where_it_went() {
        let (dir, repo, remote) = with_an_empty_remote();
        let destination = repo.push_destination().unwrap();

        repo.push_commit(&head(&repo), &destination).unwrap();
        repo.set_upstream(&destination).unwrap();

        assert!(destination.sets_upstream());
        let to = (destination.remote.as_str(), destination.branch.as_str());
        assert_eq!(to, ("origin", "main"));
        assert!(remote_has(&remote, "main"));
        let upstream = run(dir.path(), &["rev-parse", "--abbrev-ref", "@{upstream}"]);
        assert_eq!(upstream.trim(), "origin/main");
    }

    /// The commit pushed is the one it's given, the one that was checked, even when HEAD has
    /// moved on since.
    #[test]
    fn pushes_the_commit_it_is_given_and_not_where_head_is_now() {
        let (dir, repo, remote) = with_an_empty_remote();
        let checked = head(&repo);
        commit(
            dir.path(),
            &repo,
            "fn later() {}\n",
            "feat: after the check",
        );

        repo.push_commit(&checked, &repo.push_destination().unwrap())
            .unwrap();

        assert_eq!(run(remote.path(), &["rev-parse", "main"]).trim(), checked);
    }

    /// A pre-push hook writes to git's stdout, so with the reader of that output gone the hook
    /// would die, and the push with it: that's why git is given a stdout of its own.
    #[cfg(unix)]
    #[test]
    fn a_pre_push_hook_that_writes_to_a_stdout_nobody_reads_stops_the_push() {
        let (dir, repo, remote) = with_an_empty_remote();
        hook(dir.path(), "pre-push", "echo checking\n");
        let (reader, writer) = std::io::pipe().unwrap();
        drop(reader);
        let destination = repo.push_destination().unwrap();

        let status = repo
            .push_command(&head(&repo), &destination, Stdio::from(writer))
            .unwrap()
            .status()
            .unwrap();

        assert!(!status.success());
        assert!(!remote_has(&remote, "main"));
    }

    #[cfg(unix)]
    #[test]
    fn a_pre_push_hook_writes_to_the_stream_it_is_given() {
        let (dir, repo, remote) = with_an_empty_remote();
        hook(dir.path(), "pre-push", "echo checking\n");
        let (mut reader, writer) = std::io::pipe().unwrap();
        let destination = repo.push_destination().unwrap();

        let status = repo
            .push_command(&head(&repo), &destination, Stdio::from(writer))
            .unwrap()
            .status()
            .unwrap();

        assert!(status.success());
        assert!(remote_has(&remote, "main"));
        let mut written = String::new();
        std::io::Read::read_to_string(&mut reader, &mut written).unwrap();
        assert_eq!(written, "checking\n");
    }

    #[test]
    fn a_push_writes_nothing_to_stdout_so_it_survives_a_closed_one() {
        let (_dir, repo, remote) = with_an_empty_remote();
        let (reader, writer) = std::io::pipe().unwrap();
        drop(reader);
        let destination = repo.push_destination().unwrap();

        let status = repo
            .push_command(&head(&repo), &destination, Stdio::from(writer))
            .unwrap()
            .status()
            .unwrap();

        assert!(status.success());
        assert!(remote_has(&remote, "main"));
    }

    #[test]
    fn push_without_remote_explains_how_to_add_one() {
        let (_dir, repo) = isolated_repo();
        assert!(repo.incoming_commits().unwrap().is_empty());
        let error = repo.push_destination().unwrap_err();
        assert!(error.to_string().contains("gh repo create"), "{error}");
    }

    #[test]
    fn rebases_onto_remote_commits_keeping_uncommitted_changes() {
        let (dir, repo) = isolated_repo();
        let remote = add_remote(&repo);
        commit_elsewhere(&remote, "LICENSE", "MIT\n", "docs: add license");
        commit(dir.path(), &repo, "fn b() {}\n", "feat: local");
        fs::write(dir.path().join("lib.rs"), "fn uncommitted() {}\n").unwrap();

        repo.fetch_for_push(&repo.push_destination().unwrap())
            .unwrap();
        let incoming = repo.incoming_commits().unwrap();
        assert_eq!(incoming.len(), 1);
        assert!(incoming[0].ends_with(" docs: add license"));
        repo.rebase_onto_upstream().unwrap();
        push(&repo);

        let history = run(remote.path(), &["log", "--format=%s", "main"]);
        assert_eq!(history, "feat: local\ndocs: add license\ninit\n");
        let lib = fs::read_to_string(dir.path().join("lib.rs")).unwrap();
        assert_eq!(lib, "fn uncommitted() {}\n");
    }

    #[test]
    fn conflicting_rebase_is_cancelled() {
        let (dir, repo) = isolated_repo();
        let remote = add_remote(&repo);
        commit_elsewhere(&remote, "lib.rs", "fn remote() {}\n", "fix: remote");
        let before = commit(dir.path(), &repo, "fn local() {}\n", "fix: local");

        repo.fetch_for_push(&repo.push_destination().unwrap())
            .unwrap();
        assert_eq!(repo.incoming_commits().unwrap().len(), 1);
        let error = repo.rebase_onto_upstream().unwrap_err();

        assert!(
            error.to_string().contains("Merge conflict in lib.rs"),
            "{error}"
        );
        assert_eq!(head(&repo), before);
        assert!(!repo.git_path("rebase-merge").unwrap().exists());
        assert!(repo.changes(&[]).unwrap().is_none());
    }

    /// The branch alone is pushed: no other branch, though `push.default` is `matching`, and no
    /// tag, though `push.followTags` asks for them.
    #[test]
    fn pushes_only_the_branch_whatever_push_default_and_follow_tags_say() {
        let (dir, repo) = isolated_repo();
        let dir = dir.path();
        let remote = add_remote(&repo);
        run(dir, &["push", "-q", "origin", "main:side"]);
        let side = head(&repo);
        run(dir, &["switch", "-q", "-c", "side"]);
        commit(dir, &repo, "fn side() {}\n", "feat: side");
        run(dir, &["switch", "-q", "main"]);
        let main = commit(dir, &repo, "fn b() {}\n", "feat: b");
        run(dir, &["tag", "-a", "v1", "-m", "v1"]);
        run(dir, &["config", "push.default", "matching"]);
        run(dir, &["config", "push.followTags", "true"]);

        push(&repo);

        assert_eq!(run(remote.path(), &["rev-parse", "main"]).trim(), main);
        assert_eq!(run(remote.path(), &["rev-parse", "side"]).trim(), side);
        assert!(run(remote.path(), &["tag"]).is_empty());
    }

    /// A commit of a submodule that its remote lacks stops the push where the user's settings
    /// ask git to push or check submodules, and is never pushed itself; without such settings
    /// the push goes, as git's does.
    #[test]
    fn checks_submodules_only_where_the_settings_ask_git_to() {
        let (dir, repo, _library, _remote) = with_a_submodule_commit_not_pushed();
        let dir = dir.path();
        let checkout = dir.join("library");
        let three = run(&checkout, &["rev-parse", "HEAD"]).trim().to_owned();
        run(dir, &["config", "push.recurseSubmodules", "on-demand"]);

        let checked = repo.push_destination().unwrap();
        let error = repo.push_commit(&head(&repo), &checked).unwrap_err();

        assert!(error.to_string().contains("git push"), "{error}");
        let on_remote = run(&checkout, &["branch", "-r", "--contains", &three]);
        assert!(on_remote.is_empty(), "{on_remote}");
        run(dir, &["config", "--unset", "push.recurseSubmodules"]);
        let unchecked = repo.push_destination().unwrap();
        repo.push_commit(&head(&repo), &unchecked).unwrap();
    }
}
