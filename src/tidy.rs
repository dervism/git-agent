//! Tidying the commits that aren't pushed yet (`git agent tidy`): giving
//! commits whose messages don't say what they do a new message, and folding
//! fixes into the commits they fix.
//!
//! The model proposes an action for each commit, and the plan becomes a
//! `git rebase -i` todo list. Commits named `fixup! <subject>` or
//! `squash! <subject>` always fold into their target, as `git rebase
//! --autosquash` would do.

use crate::conversation::fit;
use crate::git::CommitId;
use crate::safe_text::{escaped, one_line};
use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use std::fmt::Write;
use std::path::PathBuf;

/// Help at the top of the plan when the user edits it.
const EDIT_HELP: &str = "\
# Edit the plan. Each line is a commit, oldest first:
#   keep    leave the commit as it is
#   reword  give the commit a new message, written from its changes
#   fold    fold the commit into the commit on the line above, keeping that
#           commit's message
# Move a fold line under the commit it fixes. Every commit must stay in the
# plan. Lines starting with '#' are ignored.
";

/// A commit to tidy.
#[derive(Debug, Clone, PartialEq)]
pub struct Commit {
    /// The commit: its full hash, which the todo names it by, and git's abbreviation, which the
    /// model and the user see.
    pub id: CommitId,
    /// The whole message.
    pub message: String,
    /// The patch, without the diffs of excluded files.
    pub patch: String,
    /// The files the commit changes, when it has no diff to show.
    pub left_out: Vec<String>,
}

impl Commit {
    pub fn subject(&self) -> &str {
        self.message.lines().next().unwrap_or_default()
    }

    /// Whether the commit has no diff to show the model.
    pub fn shows_no_patch(&self) -> bool {
        self.patch.trim().is_empty()
    }
}

/// Whether `commits`, oldest first, are the commits of `hashes`, git's full hashes in the same
/// order. A commit missing from them would drop out of the rebase.
pub fn lists_all(hashes: &[String], commits: &[Commit]) -> bool {
    hashes.len() == commits.len()
        && hashes
            .iter()
            .zip(commits)
            .all(|(hash, commit)| hash == commit.id.full())
}

/// The commits after tidying, in order.
#[derive(Debug, Clone, PartialEq)]
pub struct Plan {
    pub groups: Vec<Group>,
}

/// A commit after tidying: one of the original commits, perhaps with a new
/// message, and the commits folded into it.
#[derive(Debug, Clone, PartialEq)]
pub struct Group {
    /// Index of the commit in the list of commits.
    pub commit: usize,
    pub reword: bool,
    pub folded: Vec<usize>,
}

impl Group {
    /// The positions of the group's commit and of the commits folded into it, in order.
    pub fn members(&self) -> impl Iterator<Item = usize> + '_ {
        std::iter::once(self.commit).chain(self.folded.iter().copied())
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Action {
    Keep,
    Reword,
    /// Fold into the commit at this index.
    Fold(usize),
}

impl Plan {
    /// Whether the plan changes any commit.
    pub fn changes_anything(&self) -> bool {
        self.groups
            .iter()
            .any(|group| group.reword || !group.folded.is_empty())
    }

    /// The plan as JSON in the form the model writes, for asking it to revise the plan.
    pub fn to_json(&self) -> String {
        let mut entries = Vec::new();
        for group in &self.groups {
            let action = if group.reword { "reword" } else { "keep" };
            entries.push(json!({"commit": group.commit + 1, "action": action}));
            for &folded in &group.folded {
                entries.push(
                    json!({"commit": folded + 1, "action": "fold", "into": group.commit + 1}),
                );
            }
        }
        json!({ "commits": entries }).to_string()
    }

    /// One line per commit, in the new order, as `show` and the editor list them.
    fn lines(&self, commits: &[Commit]) -> String {
        let mut out = String::new();
        let line = |out: &mut String, verb: &str, index: usize| {
            let commit = &commits[index];
            let _ = writeln!(
                out,
                "{verb:<7}{} {}",
                commit.id.short(),
                one_line(commit.subject())
            );
        };
        for group in &self.groups {
            line(
                &mut out,
                if group.reword { "reword" } else { "keep" },
                group.commit,
            );
            for &folded in &group.folded {
                line(&mut out, "fold", folded);
            }
        }
        out
    }
}

/// The plan as the review shows it: a line per commit and what comes of them.
pub fn show(plan: &Plan, commits: &[Commit]) -> String {
    let folded: usize = plan.groups.iter().map(|group| group.folded.len()).sum();
    let reworded = plan.groups.iter().filter(|group| group.reword).count();
    let mut parts = Vec::new();
    if folded > 0 {
        parts.push(format!("{folded} folded into others"));
    }
    if reworded > 0 {
        parts.push(format!("{reworded} with a new message"));
    }
    let mut out = plan.lines(commits);
    let _ = write!(
        out,
        "\n{} commits become {}",
        commits.len(),
        plan.groups.len()
    );
    if !parts.is_empty() {
        let _ = write!(out, ": {}", parts.join(", "));
    }
    out
}

/// The plan as text to edit.
pub fn to_text(plan: &Plan, commits: &[Commit]) -> String {
    format!("{EDIT_HELP}\n{}", escaped(&plan.lines(commits)))
}

/// Reads an edited plan. Every commit must appear once; a fold line folds
/// into the commit on the nearest keep or reword line above it.
pub fn from_text(text: &str, commits: &[Commit]) -> Result<Plan> {
    let mut groups: Vec<Group> = Vec::new();
    let mut seen = vec![false; commits.len()];
    for line in text.lines().map(str::trim) {
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut words = line.split_whitespace();
        let verb = words.next().unwrap_or_default().to_lowercase();
        let hash = words.next().unwrap_or_default();
        let index =
            position_named(hash, commits).with_context(|| format!("in the line {line:?}"))?;
        if std::mem::replace(&mut seen[index], true) {
            bail!("commit {hash} is in the plan twice");
        }
        match verb.as_str() {
            "keep" | "k" | "pick" | "p" => groups.push(Group {
                commit: index,
                reword: false,
                folded: Vec::new(),
            }),
            "reword" | "r" => groups.push(Group {
                commit: index,
                reword: true,
                folded: Vec::new(),
            }),
            "fold" | "f" | "fixup" | "squash" | "s" => match groups.last_mut() {
                Some(group) => group.folded.push(index),
                None => {
                    bail!("the first line can't fold: there is no commit above it to fold into")
                }
            },
            other => bail!("unknown action {other:?}; use keep, reword or fold"),
        }
    }
    if let Some(missing) = seen.iter().position(|seen| !seen) {
        bail!(
            "commit {} is missing from the plan; every commit must stay",
            commits[missing].id.short()
        );
    }
    Ok(Plan { groups })
}

/// The position in `commits` of the one commit `word` abbreviates. Fails when none does, as when
/// `word` isn't 4 hex digits or more, and when more than one does.
fn position_named(word: &str, commits: &[Commit]) -> Result<usize> {
    let mut named = commits
        .iter()
        .enumerate()
        .filter(|(_, commit)| commit.id.is_abbreviated_by(word))
        .map(|(index, _)| index);
    match (named.next(), named.next()) {
        (Some(index), None) => Ok(index),
        (None, _) => bail!("{word:?} names no commit"),
        (Some(_), Some(_)) => bail!("{word:?} names more than one commit; give more of its hash"),
    }
}

/// The model's plan, read from its JSON reply and made consistent (see
/// [`settle`]). With `autosquash`, fixup! and squash! commits fold into their
/// targets whatever the model says; a plan revised at the user's request
/// keeps the model's choice. Also returns notes on what had to be changed.
pub fn parse_plan(
    reply: &str,
    commits: &[Commit],
    autosquash: bool,
) -> Result<(Plan, Vec<String>)> {
    let start = reply.find(['{', '[']).context("the reply has no JSON")?;
    let end = reply.rfind(['}', ']']).context("the reply has no JSON")?;
    if end < start {
        bail!("the reply has no JSON");
    }
    let value: Value =
        serde_json::from_str(&reply[start..=end]).context("the reply isn't valid JSON")?;
    let entries = value
        .get("commits")
        .and_then(Value::as_array)
        .or_else(|| value.as_array())
        .context("the JSON has no list of commits")?;
    let number = |value: &Value| -> Option<usize> {
        let number = value
            .as_u64()
            .or_else(|| value.as_str().and_then(|text| text.trim().parse().ok()))?;
        usize::try_from(number).ok()?.checked_sub(1)
    };
    let mut actions = vec![Action::Keep; commits.len()];
    for entry in entries {
        let Some(index) = number(&entry["commit"]).filter(|&index| index < commits.len()) else {
            continue;
        };
        let action = entry["action"].as_str().unwrap_or_default().to_lowercase();
        actions[index] = match action.as_str() {
            "reword" => Action::Reword,
            "fold" | "fixup" | "squash" => match number(&entry["into"]) {
                Some(into) => Action::Fold(into),
                // Without a target, a fold usually means the commit just above.
                None => Action::Fold(index.wrapping_sub(1)),
            },
            _ => Action::Keep,
        };
    }
    if autosquash {
        autosquash_fixups(&mut actions, commits);
    }
    Ok(settle(actions, commits))
}

/// Folds fixup! and squash! commits into their targets, as `git rebase
/// --autosquash` does, and rewords those whose targets aren't in the list.
fn autosquash_fixups(actions: &mut [Action], commits: &[Commit]) {
    for (index, commit) in commits.iter().enumerate() {
        let Some(target) = fixup_target(commit.subject()) else {
            continue;
        };
        let found = (0..index)
            .rev()
            .find(|&earlier| commits[earlier].subject().starts_with(target));
        actions[index] = match found {
            Some(earlier) => Action::Fold(earlier),
            // Its commit is pushed already, so it needs a message of its own.
            None => Action::Reword,
        };
    }
}

/// Makes the actions consistent: a fold must go into an earlier commit, and
/// a fold into a commit that is itself folded goes into that commit's target.
fn settle(mut actions: Vec<Action>, commits: &[Commit]) -> (Plan, Vec<String>) {
    let mut notes = Vec::new();
    for index in 0..actions.len() {
        if let Action::Fold(into) = actions[index] {
            if into >= index {
                notes.push(format!(
                    "the model folded {} into a later commit; git-agent keeps it",
                    commits[index].id.short()
                ));
                actions[index] = Action::Keep;
                continue;
            }
            let mut target = into;
            while let Action::Fold(next) = actions[target] {
                target = next;
            }
            actions[index] = Action::Fold(target);
        }
    }
    let mut groups: Vec<Group> = Vec::new();
    for (index, action) in actions.into_iter().enumerate() {
        match action {
            Action::Fold(into) => {
                if let Some(group) = groups.iter_mut().find(|group| group.commit == into) {
                    group.folded.push(index);
                }
            }
            _ => groups.push(Group {
                commit: index,
                reword: action == Action::Reword,
                folded: Vec::new(),
            }),
        }
    }
    (Plan { groups }, notes)
}

/// The subject a `fixup! <subject>` or `squash! <subject>` commit fixes.
fn fixup_target(subject: &str) -> Option<&str> {
    let mut rest = subject;
    while let Some(after) = ["fixup! ", "squash! "]
        .iter()
        .find_map(|prefix| rest.strip_prefix(prefix))
    {
        rest = after;
    }
    (rest.len() < subject.len() && !rest.trim().is_empty()).then_some(rest)
}

/// The commits for the model, numbered and oldest first, in about `room`
/// bytes. Messages are shown whole; the changes share what room is left.
pub fn describe(commits: &[Commit], room: usize) -> String {
    let heads: Vec<String> = commits
        .iter()
        .enumerate()
        .map(|(index, commit)| {
            let mut head = format!("Commit {} ({}):\n", index + 1, commit.id.short());
            for line in commit.message.lines() {
                let _ = writeln!(head, "    {line}");
            }
            head.push_str("Changes:\n");
            if commit.shows_no_patch() {
                head.push_str(&without_patch(&commit.left_out));
            }
            head
        })
        .collect();
    let heads_size: usize = heads.iter().map(String::len).sum();
    let sizes: Vec<usize> = commits.iter().map(|commit| commit.patch.len()).collect();
    let left = room.saturating_sub(heads_size);
    let shares = if sizes.iter().sum::<usize>() <= left {
        sizes
    } else {
        fit::share(&sizes, left)
    };
    let mut out = String::new();
    for ((head, commit), share) in heads.iter().zip(commits).zip(shares) {
        out.push_str(head);
        if !commit.shows_no_patch() {
            out.push_str(&fit::fit(&commit.patch, share).text);
        }
        out.push('\n');
    }
    out
}

/// The most files named for a commit without a diff to show.
const MOST_NAMED: usize = 10;

/// What stands for the patch of a commit that has none to show: the first few files it
/// changes, if it changes any.
fn without_patch(files: &[String]) -> String {
    if files.is_empty() {
        return "(no changes shown)\n".to_owned();
    }
    let mut named = files[..files.len().min(MOST_NAMED)].join(", ");
    if files.len() > MOST_NAMED {
        let _ = write!(named, ", and {} more", files.len() - MOST_NAMED);
    }
    format!("(no diff shown; it changes {named})\n")
}

/// The `git rebase -i` todo list that carries out `plan`. `messages` holds,
/// for each group in order, the file with its new message, if it gets one. Each commit goes by its
/// full hash, which git takes as the commit itself, though a branch or tag has the name of its
/// abbreviation.
pub fn todo(plan: &Plan, commits: &[Commit], messages: &[Option<PathBuf>]) -> String {
    let mut out = String::new();
    let line = |out: &mut String, verb: &str, index: usize| {
        let commit = &commits[index];
        let subject = one_line(commit.subject());
        let _ = writeln!(out, "{verb} {} {subject}", commit.id.full());
    };
    for (group, message) in plan.groups.iter().zip(messages) {
        line(&mut out, "pick", group.commit);
        for &folded in &group.folded {
            line(&mut out, "fixup", folded);
        }
        if let Some(path) = message {
            let _ = writeln!(out, "{}", crate::git::amend_message_line(path));
        }
    }
    out
}

/// What the tests of tidy share.
#[cfg(test)]
pub mod test_support {
    use super::{Commit, CommitId};

    /// Commits with these subjects, each changing a file of its own.
    pub fn commits(subjects: &[&str]) -> Vec<Commit> {
        subjects
            .iter()
            .enumerate()
            .map(|(index, subject)| Commit {
                id: CommitId::of(&format!("c{index:06}")),
                message: subject.to_string(),
                patch: format!(
                    "diff --git a/f{index}.rs b/f{index}.rs\n--- a/f{index}.rs\n+++ b/f{index}.rs\n\
                     @@ -1 +1 @@\n-old\n+new {index}\n"
                ),
                left_out: Vec::new(),
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::commits;
    use super::*;

    fn group(commit: usize, reword: bool, folded: &[usize]) -> Group {
        Group {
            commit,
            reword,
            folded: folded.to_vec(),
        }
    }

    #[test]
    fn reads_the_models_plan() {
        let commits = commits(&["feat: add cache", "wip", "docs: readme", "fix typo"]);
        let reply = "Here is the plan:\n```json\n{\"commits\": [{\"commit\": 1, \"action\": \"keep\"}, \
                     {\"commit\": 2, \"action\": \"reword\"}, {\"commit\": \"4\", \"action\": \"fold\", \
                     \"into\": 1}]}\n```";
        let (plan, notes) = parse_plan(reply, &commits, true).unwrap();
        assert!(notes.is_empty());
        assert_eq!(
            plan.groups,
            [
                group(0, false, &[3]),
                group(1, true, &[]),
                group(2, false, &[])
            ]
        );
        assert!(plan.changes_anything());
        assert!(parse_plan("no plan", &commits, true).is_err());
        let (untouched, _) = parse_plan("{\"commits\": []}", &commits, true).unwrap();
        assert!(!untouched.changes_anything());
    }

    #[test]
    fn settles_folds_the_model_got_wrong() {
        let commits = commits(&["feat: a", "fix: b", "oops", "more"]);
        // Into a later commit, into itself, and into a folded commit.
        let reply = r#"[{"commit": 1, "action": "fold", "into": 3}, {"commit": 3, "action": "fold", "into": 2},
                        {"commit": 4, "action": "fold", "into": 3}, {"commit": 2, "action": "fold"}]"#;
        let (plan, notes) = parse_plan(reply, &commits, true).unwrap();
        assert_eq!(notes.len(), 1);
        assert_eq!(plan.groups, [group(0, false, &[1, 2, 3])]);
    }

    #[test]
    fn folds_fixup_commits_into_their_targets() {
        let commits = commits(&[
            "feat: add cache",
            "docs: readme",
            "fixup! feat: add cache",
            "fixup! fixup! docs: readme",
            "squash! feat: something pushed already",
        ]);
        let (plan, _) = parse_plan(r#"{"commits": []}"#, &commits, true).unwrap();
        assert_eq!(
            plan.groups,
            [
                group(0, false, &[2]),
                group(1, false, &[3]),
                group(4, true, &[])
            ]
        );
        // After the user's feedback, the model's choice stands.
        let (plan, _) = parse_plan(r#"{"commits": []}"#, &commits, false).unwrap();
        assert!(!plan.changes_anything());
        assert_eq!(fixup_target("fixup! "), None);
        assert_eq!(fixup_target("feat: x"), None);
    }

    #[test]
    fn shows_and_edits_the_plan_as_lines() {
        let commits = commits(&["feat: add cache", "wip", "fix typo"]);
        let plan = Plan {
            groups: vec![group(0, false, &[2]), group(1, true, &[])],
        };
        let shown = show(&plan, &commits);
        assert_eq!(
            shown,
            "keep   c000000 feat: add cache\nfold   c000002 fix typo\nreword c000001 wip\n\n\
             3 commits become 2: 1 folded into others, 1 with a new message"
        );
        let text = to_text(&plan, &commits);
        assert!(text.starts_with("# Edit the plan."));
        assert_eq!(from_text(&text, &commits).unwrap(), plan);

        let edited = "pick c000000 x\nr c000002\nf c000001 wip\n";
        assert_eq!(
            from_text(edited, &commits).unwrap().groups,
            [group(0, false, &[]), group(2, true, &[1])]
        );
    }

    /// An edited plan that doesn't name each commit once, in a way tidy can carry out, is refused
    /// with the reason, the whole chain of it as the user sees it.
    #[test]
    fn refuses_an_edited_plan_it_cannot_carry_out() {
        let commits = commits(&["feat: add cache", "wip", "fix typo"]);
        let cases = [
            ("keep c000000\nkeep c000001\n", "c000002 is missing"),
            (
                "fold c000000\nkeep c000001\nkeep c000002",
                "first line can't fold",
            ),
            ("keep c000000\nkeep c000000", "twice"),
            ("drop c000000\nkeep c000001\nkeep c000002", "unknown action"),
            (
                "keep nope",
                "in the line \"keep nope\": \"nope\" names no commit",
            ),
            (
                "keep c000\nkeep c000001",
                "\"c000\" names more than one commit",
            ),
        ];
        for (text, reason) in cases {
            let error = format!("{:#}", from_text(text, &commits).unwrap_err());
            assert!(error.contains(reason), "{text:?}: {error}");
        }
    }

    /// A group's members are its commit, then the commits folded into it, in order.
    #[test]
    fn lists_a_group_s_commit_before_the_ones_folded_into_it() {
        let members: Vec<usize> = group(2, false, &[0, 3]).members().collect();
        assert_eq!(members, [2, 0, 3]);
        assert_eq!(group(1, true, &[]).members().collect::<Vec<_>>(), [1]);
    }

    /// A line of an edited plan names its commit by a prefix of its full hash, in either case, as
    /// long as only that commit's hash starts with it.
    #[test]
    fn finds_the_commit_a_line_names_by_a_prefix_of_its_hash() {
        let commits = commits(&["feat: add cache", "wip"]);
        let full = commits[1].id.full();
        let found = [
            ("c000000", Some(0)),
            ("c0000010", Some(1)),
            (full, Some(1)),
            ("C000001", Some(1)),
            ("c00", None),
            ("c000", None),
            ("c000000junk", None),
            ("c000002", None),
            ("", None),
        ];
        for (word, index) in found {
            assert_eq!(position_named(word, &commits).ok(), index, "{word:?}");
        }
        let ambiguous = position_named("c000", &commits).unwrap_err().to_string();
        assert!(ambiguous.contains("more than one"), "{ambiguous}");
    }

    /// Whatever a subject holds, the todo has one line per command, and only its own `exec`.
    #[test]
    fn writes_one_todo_line_per_command_whatever_the_subjects_hold() {
        let commits = commits(&[
            "a\rexec echo one",
            "b\rexec echo two",
            "\nexec echo three",
            "c\r\nexec echo four",
        ]);
        let plan = Plan {
            groups: vec![group(0, false, &[1]), group(2, true, &[3])],
        };

        let todo = todo(&plan, &commits, &[None, Some(PathBuf::from("/tmp/m"))]);

        let lines: Vec<&str> = todo.split('\n').filter(|line| !line.is_empty()).collect();
        assert_eq!(lines.len(), 5, "{todo:?}");
        let commands: Vec<&str> = lines
            .iter()
            .map(|line| line.split(' ').next().unwrap())
            .collect();
        assert_eq!(commands, ["pick", "fixup", "pick", "fixup", "exec"]);
        assert!(!todo.contains('\r'), "{todo:?}");
    }

    #[test]
    fn describes_the_commits_within_the_room() {
        let mut commits = commits(&["feat: add cache\n\nIt is faster.", "wip"]);
        assert!(describe(&commits, 100_000).starts_with(
            "Commit 1 (c000000):\n    feat: add cache\n    \n    It is faster.\nChanges:\ndiff --git"
        ));
        commits[1].patch = format!(
            "diff --git a/big.rs b/big.rs\n@@ -1 +1,2000 @@\n{}",
            "+a long line of new code\n".repeat(2000)
        );
        let text = describe(&commits, 6000);
        assert!(text.len() < 6000 + 500, "{} bytes", text.len());
        assert!(text.contains("Commit 2 (c000001):\n    wip\n"));
        assert!(text.contains("+new 0"));
    }

    /// A commit that changes only files whose diffs are left out, such as lockfiles, is named
    /// by its files rather than shown as an empty change.
    #[test]
    fn names_the_files_of_a_commit_whose_diffs_are_all_left_out() {
        let mut commits = commits(&["feat: add cache", "chore: bump", "chore: empty"]);
        commits[1].patch = String::new();
        commits[1].left_out = vec!["Cargo.lock".to_owned(), "web/package-lock.json".to_owned()];
        commits[2].patch = "\n".to_owned();

        let text = describe(&commits, 100_000);

        assert!(
            text.contains(
                "Commit 2 (c000001):\n    chore: bump\nChanges:\n(no diff shown; it changes \
                 Cargo.lock, web/package-lock.json)\n\n"
            ),
            "{text}"
        );
        assert!(
            text.contains(
                "Commit 3 (c000002):\n    chore: empty\nChanges:\n(no changes shown)\n\n"
            ),
            "{text}"
        );
        assert!(text.contains("+new 0"));
    }

    #[test]
    fn names_at_most_ten_files_of_a_commit_without_a_diff() {
        let files: Vec<String> = (1..=12)
            .map(|n| format!("pkg{n}/package-lock.json"))
            .collect();
        assert_eq!(
            without_patch(&files[..10]),
            format!("(no diff shown; it changes {})\n", files[..10].join(", "))
        );
        assert_eq!(
            without_patch(&files),
            format!(
                "(no diff shown; it changes {}, and 2 more)\n",
                files[..10].join(", ")
            )
        );
        assert_eq!(without_patch(&[]), "(no changes shown)\n");
    }

    #[test]
    fn checks_that_the_commits_read_are_the_commits_to_tidy() {
        let commits = commits(&["feat: add cache", "wip"]);
        let hashes: Vec<String> = commits
            .iter()
            .map(|commit| commit.id.full().to_owned())
            .collect();
        assert!(lists_all(&hashes, &commits));
        assert!(!lists_all(&hashes[..1], &commits));
        assert!(!lists_all(&hashes, &commits[..1]));
        let swapped = [hashes[1].clone(), hashes[0].clone()];
        assert!(!lists_all(&swapped, &commits));
        let abbreviated = [commits[0].id.short().to_owned(), hashes[1].clone()];
        assert!(!lists_all(&abbreviated, &commits));
        let another = [hashes[0].clone(), format!("c000001{}", "b".repeat(33))];
        assert!(!lists_all(&another, &commits));
        assert!(lists_all(&[], &[]));
    }

    #[test]
    fn writes_the_rebase_todo_list() {
        let commits = commits(&["feat: add cache", "wip", "fix typo"]);
        let plan = Plan {
            groups: vec![group(0, false, &[2]), group(1, true, &[])],
        };
        let todo = todo(&plan, &commits, &[None, Some(PathBuf::from("/tmp/it's"))]);
        let full = |index: usize| commits[index].id.full();
        assert_eq!(
            todo,
            format!(
                "pick {} feat: add cache\nfixup {} fix typo\npick {} wip\nexec git commit --amend \
                 --quiet --no-verify --allow-empty --cleanup=whitespace --file '/tmp/it'\\''s'\n",
                full(0),
                full(2),
                full(1)
            )
        );
        assert!(
            plan.to_json()
                .contains(r#"{"action":"fold","commit":3,"into":1}"#)
        );
    }
}
