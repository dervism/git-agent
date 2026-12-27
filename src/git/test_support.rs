//! What the tests of git and its submodules share: repositories to test in, with the commits,
//! remotes, submodules, grafts and hooks they need, and reads of what git and its commands did.

use super::rewrite::GitVersion;
pub use super::tips::test_support::tips_of;
use super::worktree::TempWorktree;
use super::*;
use std::fs;
use std::io::{self, BufRead};
use std::process::Command;
use tempfile::TempDir;

/// The variables `command` leaves out of what it inherits, by name, sorted.
pub fn removed_variables(command: &Command) -> Vec<String> {
    let mut removed: Vec<String> = command
        .get_envs()
        .filter(|(_, value)| value.is_none())
        .map(|(name, _)| name.to_string_lossy().into_owned())
        .collect();
    removed.sort();
    removed
}

/// Checks that `command` runs in `worktree` without the variables that say where the user's
/// repository is, and with the settings given to git as `git -c` gives them.
pub fn assert_runs_apart_in(worktree: &TempWorktree, command: &Command) {
    let removed = removed_variables(command);
    for variable in ["GIT_DIR", "GIT_INDEX_FILE", "GIT_WORK_TREE"] {
        assert!(removed.iter().any(|known| known == variable), "{variable}");
    }
    for kept in ["GIT_CONFIG_PARAMETERS", "GIT_CONFIG_COUNT"] {
        assert!(!removed.iter().any(|known| known == kept), "{kept}");
    }
    assert_eq!(command.get_current_dir(), Some(worktree.path()));
}

/// The short hash of the commit HEAD is at in `dir`.
pub fn short_head(dir: &Path) -> String {
    run(dir, &["rev-parse", "--short", "HEAD"])
        .trim()
        .to_owned()
}

/// Whether the git the tests run is release `major.minor` or newer, as `git version` says.
pub fn git_is_at_least(major: u32, minor: u32) -> bool {
    let output = Command::new("git").arg("version").output().unwrap();
    let printed = String::from_utf8_lossy(&output.stdout);
    let Some(release) = GitVersion::parse(&printed) else {
        panic!("no release in {printed:?}");
    };
    release >= GitVersion { major, minor }
}

/// Runs git in `dir`, panicking on failure, and returns its stdout.
pub fn run(dir: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .current_dir(dir)
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).into_owned()
}

/// Moves the pointer of the submodule at `library` in the work tree of `dir` to `moved`.
pub fn move_pointer(dir: &Path, moved: &str) {
    let library = dir.join("library");
    run(
        &library,
        &["-c", "protocol.file.allow=always", "fetch", "-q", "origin"],
    );
    run(&library, &["checkout", "-q", moved]);
}

/// A text of `count` numbered lines.
pub fn numbered_lines(count: usize) -> String {
    (1..=count).map(|n| format!("line {n}\n")).collect()
}

/// Installs `script` as the hook `name`, from a folder of hooks of the test's own.
#[cfg(unix)]
pub fn hook(dir: &Path, name: &str, script: &str) {
    use std::os::unix::fs::PermissionsExt;
    let hook = dir.join("hooks").join(name);
    fs::create_dir_all(hook.parent().unwrap()).unwrap();
    fs::write(&hook, format!("#!/bin/sh\n{script}")).unwrap();
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
    run(dir, &["config", "core.hooksPath", "hooks"]);
}

/// Keeps the user's global settings (signing, hooks) out of the tests.
pub fn isolate(dir: &Path) {
    run(dir, &["config", "user.name", "Test"]);
    run(dir, &["config", "user.email", "test@example.com"]);
    run(dir, &["config", "commit.gpgsign", "false"]);
    run(dir, &["config", "core.hooksPath", "no-hooks"]);
}

/// Adds a bare repository as `origin` and pushes to it, setting the upstream.
pub fn add_remote(repo: &Repo) -> TempDir {
    let remote = TempDir::new().unwrap();
    run(
        remote.path(),
        &["init", "--bare", "-q", "--initial-branch", "main"],
    );
    repo.git(&["remote", "add", "origin", remote.path().to_str().unwrap()])
        .unwrap();
    push(repo);
    remote
}

/// Pushes the current branch where git-agent would, as `delivery::push` does without its
/// checks of secrets.
pub fn push(repo: &Repo) {
    let destination = repo.push_destination().unwrap();
    repo.fetch_for_push(&destination).unwrap();
    let commit = repo.head_commit().unwrap().unwrap();
    repo.push_commit(&commit, &destination).unwrap();
    if destination.sets_upstream() {
        repo.set_upstream(&destination).unwrap();
    }
}

/// Pushes a commit to `remote` from another clone, like an edit made on GitHub.
pub fn commit_elsewhere(remote: &TempDir, file: &str, content: &str, subject: &str) {
    let clone = TempDir::new().unwrap();
    run(
        clone.path(),
        &["clone", "-q", remote.path().to_str().unwrap(), "."],
    );
    isolate(clone.path());
    fs::write(clone.path().join(file), content).unwrap();
    run(clone.path(), &["add", "--all"]);
    run(clone.path(), &["commit", "-q", "-m", subject]);
    run(clone.path(), &["push", "-q"]);
}

/// A commit with no parent that no branch holds, whose tree has `file` with `content`. HEAD
/// must be on a branch, with a clean work tree; both are left as they were, though the commit
/// stays in HEAD's reflog.
pub fn commit_on_no_branch(dir: &Path, file: &str, content: &str) -> String {
    let branch = run(dir, &["branch", "--show-current"]);
    run(dir, &["switch", "-q", "--orphan", "no-branch"]);
    fs::write(dir.join(file), content).unwrap();
    run(dir, &["add", "--", file]);
    run(dir, &["commit", "-q", "-m", "on no branch"]);
    let commit = run(dir, &["rev-parse", "HEAD"]).trim().to_owned();
    run(dir, &["switch", "-q", branch.trim()]);
    run(dir, &["branch", "-q", "-D", "no-branch"]);
    commit
}

/// Makes the repository's one graft give `commit` the `parents`, which git follows unless told
/// not to, and turns off the hint git gives about grafts on every command.
pub fn graft(dir: &Path, commit: &str, parents: &[&str]) {
    let file = dir.join(run(dir, &["rev-parse", "--git-path", "info/grafts"]).trim());
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    fs::write(file, hashes(commit, parents).join(" ") + "\n").unwrap();
    run(dir, &["config", "advice.graftFileDeprecated", "false"]);
}

/// A way to have git show a commit with parents it doesn't record, as [`graft`] does.
pub type ShowParents = fn(&Path, &str, &[&str]);

/// Grafts as [`graft`] does, then writes a reachability bitmap, and checks that git wrote one.
pub fn graft_and_write_a_bitmap(dir: &Path, commit: &str, parents: &[&str]) {
    graft(dir, commit, parents);
    run(dir, &["repack", "-a", "-d", "-b", "-q"]);
    let packs = dir.join(run(dir, &["rev-parse", "--git-path", "objects/pack"]).trim());
    let bitmaps = fs::read_dir(packs)
        .unwrap()
        .filter(|entry| entry.as_ref().unwrap().path().extension() == Some("bitmap".as_ref()))
        .count();
    assert_eq!(bitmaps, 1, "git wrote no bitmap");
}

/// Gives `commit` the `parents` through `git replace`, which git's reads follow unless told
/// not to.
pub fn replace_parents(dir: &Path, commit: &str, parents: &[&str]) {
    run(
        dir,
        &[&["replace", "--graft"], &hashes(commit, parents)[..]].concat(),
    );
}

/// `commit` and its `parents`, without the line ends git prints after a hash.
fn hashes<'a>(commit: &'a str, parents: &[&'a str]) -> Vec<&'a str> {
    [commit]
        .iter()
        .chain(parents)
        .map(|hash| hash.trim())
        .collect()
}

/// Whether the repository at `dir` holds the object `hash`, which must be a valid name.
pub fn has_object(dir: &Path, hash: &str) -> bool {
    let output = Command::new("git")
        .current_dir(dir)
        .args(["cat-file", "-e", hash])
        .output()
        .unwrap();
    match output.status.code() {
        Some(0) => true,
        Some(1) => false,
        _ => panic!(
            "git cat-file -e {hash} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        ),
    }
}

/// A repository with lib.rs committed, without the user's global settings
/// for signing and hooks.
pub fn isolated_repo() -> (TempDir, Repo) {
    let dir = TempDir::new().unwrap();
    run(dir.path(), &["init", "-q", "--initial-branch", "main"]);
    isolate(dir.path());
    fs::write(dir.path().join("lib.rs"), "fn a() {}\n").unwrap();
    run(dir.path(), &["add", "lib.rs"]);
    run(dir.path(), &["commit", "-q", "-m", "init"]);
    let repo = Repo::open(dir.path()).unwrap();
    (dir, repo)
}

/// A repository with a submodule, and that submodule's folder and a new commit
/// there, for moving it.
pub fn with_submodule() -> (TempDir, Repo, TempDir, String) {
    let (dir, repo) = isolated_repo();
    let library = TempDir::new().unwrap();
    run(library.path(), &["init", "-q", "--initial-branch", "main"]);
    run(library.path(), &["config", "user.name", "Test"]);
    run(
        library.path(),
        &["config", "user.email", "test@example.com"],
    );
    run(
        library.path(),
        &["commit", "-q", "--allow-empty", "-m", "one"],
    );
    let url = library.path().to_string_lossy().into_owned();
    run(
        dir.path(),
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            "-q",
            &url,
            "library",
        ],
    );
    run(dir.path(), &["commit", "-q", "-m", "add the library"]);
    run(
        library.path(),
        &["commit", "-q", "--allow-empty", "-m", "two"],
    );
    let moved = run(library.path(), &["rev-parse", "HEAD"])
        .trim()
        .to_owned();
    (dir, repo, library, moved)
}

pub fn names(list: &[&str]) -> Vec<String> {
    list.iter().map(|name| name.to_string()).collect()
}

pub fn log(repo: &Repo) -> String {
    repo.git(&["log", "--format=%B", "-1"]).unwrap()
}

/// How many commits [`Repo::published_commits`] reads for `range`.
pub fn published_count(repo: &Repo, range: &[&str]) -> usize {
    repo.published_commits(range, |output, marks| {
        let lines = output.split(b'\n').collect::<io::Result<Vec<_>>>()?;
        Ok(lines
            .iter()
            .filter(|line| matches!(marks.line(line), Ok(LogLine::Commit(_))))
            .count())
    })
    .unwrap()
}

/// Sets `textconv`, a shell command given the file, as the textconv driver for `*.txt`.
pub fn convert_text_files(dir: &Path, textconv: &str) {
    fs::write(dir.join(".gitattributes"), "*.txt diff=shown\n").unwrap();
    run(dir, &["config", "diff.shown.textconv", textconv]);
}

/// Commits a file with Norwegian letters in its name, then changes it.
pub fn change_norwegian_file(dir: &Path) {
    fs::write(dir.join("Kjøre.txt"), "en\n").unwrap();
    run(dir, &["add", "--all"]);
    run(dir, &["commit", "-q", "-m", "add the file"]);
    fs::write(dir.join("Kjøre.txt"), "to\n").unwrap();
}

/// An empty bare repository, to push to.
pub fn bare() -> TempDir {
    let remote = TempDir::new().unwrap();
    run(
        remote.path(),
        &["init", "--bare", "-q", "--initial-branch", "main"],
    );
    remote
}

pub fn path(remote: &TempDir) -> &str {
    remote.path().to_str().unwrap()
}

/// A repository with `origin` as a bare repository that holds nothing yet, so that the
/// branch has no upstream to push to.
pub fn with_an_empty_remote() -> (TempDir, Repo, TempDir) {
    let (dir, repo) = isolated_repo();
    let remote = bare();
    run(dir.path(), &["remote", "add", "origin", path(&remote)]);
    (dir, repo, remote)
}

pub fn head(repo: &Repo) -> String {
    repo.head_commit().unwrap().unwrap()
}

pub fn commit(dir: &Path, repo: &Repo, content: &str, subject: &str) -> String {
    fs::write(dir.join("lib.rs"), content).unwrap();
    repo.commit(subject, Scope::Tracked, &[], &[]).unwrap();
    head(repo)
}

/// A repository whose last commit moves its submodule to a commit the submodule's remote
/// lacks, with `origin` to push to.
pub fn with_a_submodule_commit_not_pushed() -> (TempDir, Repo, TempDir, TempDir) {
    let (dir, repo, library, _moved) = with_submodule();
    let remote = add_remote(&repo);
    let checkout = dir.path().join("library");
    isolate(&checkout);
    run(&checkout, &["commit", "-q", "--allow-empty", "-m", "three"]);
    run(dir.path(), &["add", "library"]);
    repo.commit("chore: move the library", Scope::Staged, &[], &[])
        .unwrap();
    (dir, repo, library, remote)
}
