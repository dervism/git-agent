//! The steps of `git agent split`: from the changes to a plan the user accepts,
//! from that plan to commits that hold up, and from those to the commits.

use super::check::{self, CommitCheck, Progress};
use super::command::BuildCheck;
use super::dry_run::{CommitPlan, Snapshot, dry_run};
use super::kinds::{self, Kind};
use super::references;
use super::{Committed, FilePatch, Patch, Plan, Planned, Unit};
use crate::cli::SplitArgs;
use crate::config::{Config, Overrides};
use crate::conversation::models::Model;
use crate::conversation::{
    commit_message, connect, generate_message, initial_messages, report_fit, report_model,
    separated, tokens_in,
};
use crate::delivery::{NewCommit, commit, push, refuse_unknown_commit_args};
use crate::git::worktree::TempWorktree;
use crate::git::{Changes, Repo, Scope, names};
use crate::review::{self, Action, Choice, Decline, Person, Review, Revisions, Terminal, Told};
use crate::secrets::{Checks, Scanned, Wording, check_changes, redact, report_secrets};
use crate::server::{Message, ModelServer};
use crate::staging::{self, Purpose, Staged};
use crate::ui;
use crate::{prompt, split};
use anyhow::{Context, Result, bail};
use std::collections::HashSet;
use std::fs;
use std::io::{self, IsTerminal};
use std::time::Duration;

/// What accepting the plan of a split does. Reviewing each message comes first, since `y`
/// picks the first choice.
#[derive(Debug, Clone, Copy, PartialEq)]
enum PlanAcceptance {
    ReviewEach,
    CommitAll,
}

impl PlanAcceptance {
    fn reviews_each_message(self) -> bool {
        match self {
            Self::ReviewEach => true,
            Self::CommitAll => false,
        }
    }
}

const PLAN_REVIEW: Review<PlanAcceptance> = Review {
    heading: "Proposed commits",
    first_line: "first line",
    noun: "plan",
    what: "plan",
    edit: "edit the plan in your editor",
    accept: &[
        Choice {
            word: "commit",
            help: "make the commits one at a time, reviewing each message",
            value: PlanAcceptance::ReviewEach,
        },
        Choice {
            word: "all commits",
            help: "make all the commits, without stopping to review their messages",
            value: PlanAcceptance::CommitAll,
        },
    ],
    decline: Decline::Quit,
    quit: "quit without committing anything",
};

/// A plan that leaves out at least this many parts is asked for once more.
const ASK_AGAIN_MISSING: usize = 3;

/// What a split says when the changes add secrets.
const SECRETS: Wording = Wording {
    refused: "the changes add what look like secrets, so git-agent didn't split them",
    fix: "Take them out of the changes.",
    warned: "the changes add what look like secrets that the model doesn't read",
};

/// What accepting one commit of a split does.
#[derive(Debug, Clone, Copy, PartialEq)]
enum SplitCommitAcceptance {
    Commit,
    Skip,
}

const SPLIT_COMMIT_REVIEW: Review<SplitCommitAcceptance> = Review {
    heading: "Proposed commit message",
    first_line: "subject line",
    noun: "message",
    what: "commit message",
    edit: "edit the message in your editor",
    accept: &[
        Choice {
            word: "commit",
            help: "commit these changes with this message",
            value: SplitCommitAcceptance::Commit,
        },
        Choice {
            word: "skip",
            help: "leave these changes uncommitted and go on to the next commit",
            value: SplitCommitAcceptance::Skip,
        },
    ],
    decline: Decline::Choose(SplitCommitAcceptance::Skip),
    quit: "stop here; the commits made so far stay, and the rest stays uncommitted",
};

/// Runs `git agent split`.
pub async fn run(args: &SplitArgs, overrides: &Overrides) -> Result<()> {
    let config = Config::load(overrides)?.config;
    let repo = Repo::open_at_top(".")?;
    let Some(work) = changes_to_split(&repo, args, &config)? else {
        return Ok(());
    };
    let (server, model) = connect(&config).await?;
    split_changes(&repo, args, &config, &work, &server, &model, &Terminal).await
}

/// The changes to split, as they were before the model was asked anything.
struct Work {
    scope: Scope,
    changes: Changes,
    files: Vec<FilePatch>,
    snapshot: Snapshot,
    /// The names of the files in HEAD, which a new file's name can't be taken for.
    names_in_head: HashSet<String>,
    /// What the secret check before the model read in them, which the checks at each commit
    /// don't list again.
    found: Scanned,
}

/// Reads the changes, and checks everything that doesn't need the model.
fn changes_to_split(repo: &Repo, args: &SplitArgs, config: &Config) -> Result<Option<Work>> {
    if let Some(operation) = repo.operation_in_progress()? {
        bail!("{operation} is in progress; finish or abort it before splitting changes");
    }
    staging::refuse_unresolved_conflicts(repo, "splitting changes")?;
    refuse_unknown_commit_args(&args.git_args)?;
    let may_ask = !args.commit && io::stdin().is_terminal();
    let asking = may_ask.then_some(&Terminal as &dyn Person);
    if args.all && staging::stage_all_and_report(repo, asking, Purpose::Split)? == Staged::Quit {
        return Ok(None);
    }
    staging::report_hidden_pointers(&staging::hidden_pointers(repo, false)?, Purpose::Split);
    let Some((scope, changes)) = repo.changes(&config.exclude)? else {
        ui::info("✨ No changes to split.");
        return Ok(None);
    };
    let redacted = redact::diff(&changes.diff);
    let found = check_changes(repo, scope, config.on_secrets, &redacted.findings, &SECRETS)?;
    report_secrets(
        &redacted.findings,
        "If they are real, take them out of the files before you commit.",
    );
    let patch = repo.patch(scope)?;
    let files = split::parse(&patch, &repo.included_paths(scope, &config.exclude)?);
    // Only uncommitted work inside a submodule, which is no change a commit can hold.
    if files.is_empty() {
        ui::info("✨ No changes to split.");
        return Ok(None);
    }
    let snapshot = Snapshot::take(repo, scope, &patch)?;
    let names_in_head = repo.names_in_head(&references::candidate_file_names(&files))?;
    Ok(Some(Work {
        scope,
        changes,
        files,
        snapshot,
        names_in_head,
        found,
    }))
}

async fn split_changes<S: ModelServer>(
    repo: &Repo,
    args: &SplitArgs,
    config: &Config,
    work: &Work,
    server: &S,
    model: &Model,
    person: &dyn Person,
) -> Result<()> {
    let room = model.budget().user_message_bytes(prompt::SPLIT_PROMPT);
    let described = split::describe(&work.files, room)?;
    if described.units.len() < 2 {
        ui::info(
            "✨ The changes are a single hunk, so there is nothing to split; commit them with \
             `git agent`.",
        );
        return Ok(());
    }
    report_what_is_split(work, described.by_file);
    let text = redact::scrub(&described.text);
    let conversation = prompt::split_messages(&text, args.hint.as_deref());
    report_model(model, tokens_in(&conversation));

    let splitter = Splitter {
        repo,
        config,
        args,
        work,
        units: &described.units,
        server,
        model,
        person,
    };
    let Some((plan, acceptance)) = splitter.accepted_plan(&conversation).await? else {
        return Ok(());
    };
    let prepared = splitter.prepare_commits(&plan).await?;
    let mut checks = Checks::new(config.on_secrets);
    let outcome = splitter
        .make_commits(&prepared, acceptance, &mut checks)
        .await
        .context(
            "the split stopped; the commits made so far stay, and the rest of the changes are as \
             they were",
        )?;
    finish(repo, args, &checks, work, &outcome)
}

fn report_what_is_split(work: &Work, by_file: bool) {
    let summary = work.changes.stat.lines().last().unwrap_or_default().trim();
    match work.scope {
        Scope::Staged => ui::info(format!("🔍 Staged changes: {summary}")),
        Scope::Tracked => ui::info(format!(
            "🔍 Nothing staged; splitting all changes to tracked files: {summary}"
        )),
    }
    if by_file {
        ui::info(ui::dim(
            "   There are too many changes to show the model one by one, so it groups whole files.",
        ));
    }
}

/// Tells the user how the split ended, and pushes if they asked for that, checking what the push
/// sends as the run's `checks` say.
fn finish(
    repo: &Repo,
    args: &SplitArgs,
    checks: &Checks,
    work: &Work,
    outcome: &Outcome,
) -> Result<()> {
    const NOT_PUSHED: &str = "the commits were made, but not pushed";

    if outcome.made > 0 {
        ui::info(ui::green(format!("\n✅ Made {} commit(s):", outcome.made)));
        for line in repo.recent_commits(outcome.made)?.iter().rev() {
            ui::info(format!("   {line}"));
        }
    }
    let (left, place) = match work.scope {
        Scope::Staged => (repo.has_staged_changes()?, "staged"),
        Scope::Tracked => (repo.has_uncommitted_changes()?, "uncommitted"),
    };
    if left {
        let holds_everything = repo.tree("HEAD")? == work.snapshot.tree;
        match Left::after(outcome, holds_everything) {
            Left::NotCommitted => {
                ui::info(format!("The changes you didn't commit are still {place}."));
            }
            Left::ChangedMeanwhile => {
                ui::info(format!(
                    "What you changed during the split is still {place}."
                ));
            }
            Left::Missing => ui::warn(format!(
                "the commits don't hold all of the changes; the rest are still {place} \
                 (see `git status`)"
            )),
        }
    }
    if args.push && outcome.made > 0 {
        push(repo, !args.commit, checks).context(NOT_PUSHED)?;
    }
    Ok(())
}

/// What the changes still there after a split are.
#[derive(Debug, PartialEq)]
enum Left {
    /// Those of a commit the user skipped, or the ones after stopping.
    NotCommitted,
    /// The commits hold all that was planned, so these came during the split.
    ChangedMeanwhile,
    Missing,
}

impl Left {
    fn after(outcome: &Outcome, holds_everything: bool) -> Self {
        if outcome.skipped > 0 || outcome.stopped {
            Self::NotCommitted
        } else if holds_everything {
            Self::ChangedMeanwhile
        } else {
            Self::Missing
        }
    }
}

/// Says what catching up the index cost or changed.
fn report_caught_up(caught_up: &CaughtUp) {
    for path in &caught_up.unstaged {
        ui::warn(format!(
            "you staged {} during the split, and this commit touches it, so it's unstaged \
             again; the file is unchanged",
            names::shown(path)
        ));
    }
    for path in &caught_up.changed_by_hook {
        ui::warn(format!(
            "a commit hook changed {}, so the index now holds what the commit holds there",
            names::shown(path)
        ));
    }
}

/// Of the paths a commit touched, those whose index entry differs from both the commit and
/// its parent: the user staged something there that the commit doesn't hold.
fn staged_something_else(
    touched: &[String],
    against_parent: &[String],
    against_commit: &[String],
) -> Vec<String> {
    touched
        .iter()
        .filter(|path| against_parent.contains(path) && against_commit.contains(path))
        .cloned()
        .collect()
}

/// What making the commits of a split needs.
struct Splitter<'a, S> {
    repo: &'a Repo,
    config: &'a Config,
    args: &'a SplitArgs,
    work: &'a Work,
    units: &'a [Unit],
    server: &'a S,
    model: &'a Model,
    person: &'a dyn Person,
}

/// What happens to one commit once its message is written.
enum Decision {
    /// Make it, with this message.
    Commit(String),
    /// Leave its changes uncommitted, and go on to the next.
    Skip,
    /// Make no more commits.
    Stop,
}

/// How a split ended.
#[derive(Default)]
struct Outcome {
    made: usize,
    skipped: usize,
    /// Whether the user stopped before the last commit.
    stopped: bool,
    /// Paths the user staged during the split that a commit touched, so they're unstaged.
    unstaged: Vec<String>,
    /// Paths a commit hook changed, which the index now holds as the commit does.
    changed_by_hooks: Vec<String>,
}

/// How the real index caught up with a commit made in a temporary one.
#[derive(Default)]
struct CaughtUp {
    unstaged: Vec<String>,
    changed_by_hook: Vec<String>,
}

impl<S: ModelServer> Splitter<'_, S> {
    fn show(&self, plan: &Plan) -> String {
        split::show(plan, &self.work.files, self.units)
    }

    /// Shows the person `plan` under `heading`.
    fn show_plan(&self, heading: &str, plan: &Plan) -> Result<()> {
        let text = self.show(plan);
        self.person.tell(Told::Proposal {
            heading,
            text: &text,
        })
    }

    /// The plan to carry out, and how it was accepted, or `None` if nothing should be
    /// committed.
    async fn accepted_plan(
        &self,
        conversation: &[Message],
    ) -> Result<Option<(Plan, PlanAcceptance)>> {
        let plan = self.new_plan(conversation).await?;
        if self.args.commit {
            self.show_plan(PLAN_REVIEW.heading, &plan)?;
            return Ok(Some((plan, PlanAcceptance::CommitAll)));
        }
        if !io::stdin().is_terminal() {
            self.show_plan(PLAN_REVIEW.heading, &plan)?;
            ui::info(ui::dim(
                "Input is not a terminal, so not asking for review. \
                 Use --commit to make these commits directly.",
            ));
            return Ok(None);
        }
        let reviewed = self.review_plan(plan, conversation).await?;
        if reviewed.is_none() {
            ui::info("Nothing committed.");
        }
        Ok(reviewed)
    }

    /// A plan the user hasn't had a say in yet, with documentation last, except where
    /// a commit needs a new file that another one adds: that one comes before it.
    async fn new_plan(&self, conversation: &[Message]) -> Result<Plan> {
        let plan = self.ask_for_plan(conversation).await?;
        let plan = kinds::docs_last(plan, &self.work.files, self.units);
        let ordered = references::new_files_first(
            plan,
            &self.work.files,
            self.units,
            &self.work.names_in_head,
        );
        self.warn_merged(&ordered.notes, "they use each other's new files")?;
        Ok(ordered.plan)
    }

    /// Warns the person which commits of the plan, or of the commits to make, were merged, and
    /// `why`.
    fn warn_merged(&self, merged: &[String], why: &str) -> Result<()> {
        merged
            .iter()
            .try_for_each(|note| self.person.warn(format!("{note}: {why}")))
    }

    /// A plan revised with the user's feedback, in the order the model gives,
    /// because the feedback may have been about the order.
    async fn refined_plan(
        &self,
        conversation: &[Message],
        plan: &Plan,
        feedback: &str,
    ) -> Result<Plan> {
        let refined = prompt::refine_plan(conversation, &plan.to_json(), feedback);
        self.ask_for_plan(&refined).await
    }

    /// Asks the model for a plan, reminding it once of the form if its first
    /// reply can't be read, and once more of the parts if it leaves out several.
    async fn ask_for_plan(&self, conversation: &[Message]) -> Result<Plan> {
        let mut reply = generate_message(self.server, self.model, conversation).await?;
        let mut settled = match split::parse_plan(&reply, &self.work.files, self.units) {
            Ok(settled) => settled,
            Err(err) => {
                let retry = prompt::retry_plan(
                    conversation,
                    &reply,
                    &format!("{err:#}"),
                    "with every unit in exactly one commit",
                );
                reply = generate_message(self.server, self.model, &retry).await?;
                split::parse_plan(&reply, &self.work.files, self.units)
                    .context("the model didn't reply with a plan git-agent could read")?
            }
        };
        if settled.missing.len() >= ASK_AGAIN_MISSING {
            settled = self.completed(conversation, &reply, settled).await?;
        }
        for note in settled.notes {
            self.person.warn(note)?;
        }
        Ok(settled.plan)
    }

    /// `settled`, the plan of `reply`, or the plan the model makes when asked to place the parts
    /// `settled` left out, if that one leaves out fewer; on a tie, `settled`.
    async fn completed(
        &self,
        conversation: &[Message],
        reply: &str,
        settled: split::Settled,
    ) -> Result<split::Settled> {
        self.person.note(ui::dim(format!(
            "   The plan left out {} of {} parts; asking the model to place them.",
            settled.missing.len(),
            self.units.len()
        )))?;
        let again = prompt::complete_plan(conversation, reply, &settled.missing, &settled.repeated);
        let completed = generate_message(self.server, self.model, &again)
            .await
            .and_then(|reply| split::parse_plan(&reply, &self.work.files, self.units));
        match completed {
            Ok(completed) if completed.missing.len() < settled.missing.len() => Ok(completed),
            Ok(_) => Ok(settled),
            Err(err) => {
                self.person
                    .warn(format!("{err:#}; keeping the first plan"))?;
                Ok(settled)
            }
        }
    }

    /// Lets the user review the plan until they accept or quit it. Returns
    /// the accepted plan and how it was accepted, or `None` on quit.
    async fn review_plan(
        &self,
        mut plan: Plan,
        conversation: &[Message],
    ) -> Result<Option<(Plan, PlanAcceptance)>> {
        loop {
            self.show_plan(PLAN_REVIEW.heading, &plan)?;
            let revised = match review::ask_action(&PLAN_REVIEW, self.person)? {
                Action::Accept(acceptance) => return Ok(Some((plan, acceptance))),
                Action::Quit => return Ok(None),
                Action::Edit => self.edit_plan(&plan),
                Action::Regenerate => self.new_plan(conversation).await.map(Some),
                Action::Refine(feedback) => self
                    .refined_plan(conversation, &plan, &feedback)
                    .await
                    .map(Some),
            };
            plan = self.revised_or_kept(plan, revised)?;
        }
    }

    /// The `revised` plan, or else `plan`, after telling the person why: an edit that left no
    /// commits, or a revision that failed. Either way the review can go on.
    fn revised_or_kept(&self, plan: Plan, revised: Result<Option<Plan>>) -> Result<Plan> {
        match revised {
            Ok(Some(revised)) => Ok(revised),
            Ok(None) => {
                self.person
                    .warn("the edited plan has no commits; keeping the previous one")?;
                Ok(plan)
            }
            Err(err) => {
                self.person.tell(Told::Error(&err))?;
                Ok(plan)
            }
        }
    }

    fn edit_plan(&self, plan: &Plan) -> Result<Option<Plan>> {
        let text = review::edit_plan(
            self.repo,
            "GIT_AGENT_SPLIT_PLAN",
            &split::to_text(plan, &self.work.files, self.units),
        )?;
        self.edited_plan(&text)
    }

    /// The plan the person wrote in `text`, after warning them about what it got wrong, or
    /// `None` when it has no commits.
    fn edited_plan(&self, text: &str) -> Result<Option<Plan>> {
        let (edited, notes) = split::from_text(text, &self.work.files, self.units);
        for note in notes {
            self.person.warn(note)?;
        }
        Ok((!edited.commits.is_empty()).then_some(edited))
    }

    /// Finds out what the commits of an accepted plan will hold, and with
    /// `--check`, which of them pass the command, before any message is written.
    /// The commits that can't stand alone are merged.
    async fn prepare_commits(&self, plan: &Plan) -> Result<CommitPlan> {
        let rehearsed = dry_run(
            self.repo,
            &self.work.snapshot,
            plan,
            &self.work.files,
            self.units,
        )?;
        self.warn_merged(&rehearsed.merge_notes, "they can't be made one at a time")?;
        let prepared = match self.build_check() {
            Some(check) => self.run_check(&rehearsed, &check).await?,
            None => {
                if rehearsed.plan.commits.len() > 1 {
                    self.person.note(ui::dim(
                        "   These commits weren't built. `--check <COMMAND>` builds each one \
                         first, and merges those that fail.",
                    ))?;
                }
                rehearsed
            }
        };
        if prepared.plan.commits.len() < plan.commits.len() {
            self.show_plan("Commits to make", &prepared.plan)?;
        }
        Ok(prepared)
    }

    fn build_check(&self) -> Option<BuildCheck> {
        self.args.check.as_ref().map(|command| BuildCheck {
            command: command.clone(),
            timeout: Duration::from_secs(self.args.check_timeout),
        })
    }

    async fn run_check(
        &self,
        rehearsed: &CommitPlan,
        build_check: &BuildCheck,
    ) -> Result<CommitPlan> {
        ui::info(format!(
            "🔨 Checking the commits with `{}`, in a clean checkout…",
            build_check.command
        ));
        let head = &self.work.snapshot.head;
        let worktree = TempWorktree::add(self.repo, head)?;
        let checks = check::check_trees(&worktree, build_check, head, &rehearsed.trees, |step| {
            ui::info(ui::dim(check_progress(step)));
        })
        .await?;
        drop(worktree);
        for (commit, result) in rehearsed.plan.commits.iter().zip(&checks) {
            if let CommitCheck::Fail(output) = result {
                self.person.warn(format!(
                    "\"{}\" fails `{}`, so it joins the next commit: {}",
                    commit.title,
                    build_check.command,
                    check::reason(output)
                ))?;
            }
        }
        let passed: Vec<bool> = checks.iter().map(CommitCheck::passed).collect();
        let checked = rehearsed.after_check(&passed);
        self.warn_merged(
            &checked.merge_notes,
            "the earlier ones don't pass on their own",
        )?;
        Ok(checked)
    }

    /// Makes the planned commits one by one, each built in a temporary index
    /// from HEAD and its own changes, with the user reviewing each commit's message if the
    /// plan's `acceptance` says so. The run's `checks` keep what each made commit's check found.
    async fn make_commits(
        &self,
        prepared: &CommitPlan,
        acceptance: PlanAcceptance,
        checks: &mut Checks,
    ) -> Result<Outcome> {
        let path = self.repo.git_path("GIT_AGENT_SPLIT_INDEX")?;
        let index = self.repo.with_index(path.clone());
        let outcome = self
            .commit_each(
                prepared,
                &index,
                checks,
                async |message: String, conversation: &[Message], kind: Option<Kind>| {
                    if acceptance.reviews_each_message() {
                        self.reviewed(message, conversation, kind).await
                    } else {
                        Ok(Decision::Commit(message))
                    }
                },
            )
            .await;
        let _ = fs::remove_file(&path);
        outcome
    }

    /// Brings the real index up with a commit made in a temporary one. With tracked
    /// changes, nothing of the commit was staged, so the index gets all the paths the
    /// commit changed, and only those: what the user staged elsewhere during the split
    /// stays. With staged changes, the rest of them stay staged, so the index only gets
    /// what a hook changed, or a later commit would undo that. Such a path then follows
    /// each later commit that changes it, in `diverged`, or that commit would be undone.
    fn catch_up_index(
        &self,
        parent: &str,
        made: &str,
        planned_tree: &str,
        diverged: &mut Vec<String>,
    ) -> Result<CaughtUp> {
        match self.work.scope {
            Scope::Tracked => {
                let touched = self.repo.changed_between(parent, made)?;
                let unstaged = staged_something_else(
                    &touched,
                    &self.repo.staged_against(parent)?,
                    &self.repo.staged_against(made)?,
                );
                self.repo.reset_paths(made, &touched)?;
                Ok(CaughtUp {
                    unstaged,
                    changed_by_hook: Vec::new(),
                })
            }
            Scope::Staged => {
                let changed_by_hook = self.repo.changed_between(planned_tree, made)?;
                let mut paths: Vec<String> = self
                    .repo
                    .changed_between(parent, made)?
                    .into_iter()
                    .filter(|path| diverged.contains(path))
                    .collect();
                for path in &changed_by_hook {
                    if !paths.contains(path) {
                        paths.push(path.clone());
                    }
                    if !diverged.contains(path) {
                        diverged.push(path.clone());
                    }
                }
                self.repo.reset_paths(made, &paths)?;
                Ok(CaughtUp {
                    unstaged: Vec::new(),
                    changed_by_hook,
                })
            }
        }
    }

    /// Lets the user decide about a commit from its message.
    async fn reviewed(
        &self,
        message: String,
        conversation: &[Message],
        kind: Option<Kind>,
    ) -> Result<Decision> {
        let revisions = Revisions {
            server: self.server,
            model: self.model,
            conversation,
            edit: |message: &str| review::edit_message(self.repo, message),
            clean: |message| separated(message).map(|message| kinds::with_type(&message, kind)),
        };
        let reviewed =
            review::revise(&SPLIT_COMMIT_REVIEW, message, revisions, self.person).await?;
        Ok(match reviewed {
            Some((SplitCommitAcceptance::Commit, message)) => Decision::Commit(message),
            Some((SplitCommitAcceptance::Skip, _)) => Decision::Skip,
            None => Decision::Stop,
        })
    }

    /// Stops if something else has committed since `parent`: the commit about
    /// to be made holds the tree it was built on, so it would undo that work.
    fn ensure_head_is(&self, parent: &str) -> Result<()> {
        if self.repo.resolve("HEAD")?.as_deref() != Some(parent) {
            bail!("HEAD moved while the split was running, so it stopped; run it again");
        }
        Ok(())
    }

    /// Makes the commits of `prepared`, asking `decide` about each from its
    /// message, the conversation that wrote it and the kind of commit it is. The run's `checks`
    /// keep what each commit's check found.
    async fn commit_each(
        &self,
        prepared: &CommitPlan,
        index: &Repo,
        checks: &mut Checks,
        mut decide: impl AsyncFnMut(String, &[Message], Option<Kind>) -> Result<Decision>,
    ) -> Result<Outcome> {
        let mut committed = Committed::default();
        let mut outcome = Outcome::default();
        let mut parent = self.work.snapshot.head.clone();
        // A skipped commit, or a hook that changes one, changes what the later
        // ones hold, so they can no longer be held to what was planned.
        let mut follows_plan = true;
        let mut diverged = Vec::new();
        let total = prepared.plan.commits.len();
        for ((number, planned), planned_tree) in
            (1..).zip(&prepared.plan.commits).zip(&prepared.trees)
        {
            ui::info(format!(
                "\n📦 Commit {number} of {total}: {}",
                planned.title
            ));
            let files = split::files_of(planned, &self.work.files, self.units);
            ui::info(ui::dim(format!("   {}", files.join(", "))));
            self.ensure_head_is(&parent)?;
            let (patch, tree) = stage_commit(self, index, planned, &parent, &committed)
                .with_context(|| {
                    let cause = if follows_plan {
                        ""
                    } else {
                        ", maybe because of a commit you skipped or a hook changed"
                    };
                    format!("could not stage commit {number} of {total}{cause}")
                })?;
            if follows_plan && tree != *planned_tree {
                bail!(
                    "commit {number} of {total} doesn't hold what was planned, so it wasn't made"
                );
            }
            let Some((message, conversation)) = self.propose_message(planned, index).await? else {
                ui::warn("these changes are already committed; skipping them");
                continue;
            };
            let kind = kinds::kind_of(planned, &self.work.files, self.units);
            let message = match decide(message, &conversation, kind).await? {
                Decision::Commit(message) => message,
                Decision::Skip => {
                    ui::info(if self.args.check.is_some() {
                        "Skipped; these changes stay uncommitted, and the commits after this one \
                         weren't checked without them."
                    } else {
                        "Skipped; these changes stay uncommitted."
                    });
                    outcome.skipped += 1;
                    follows_plan = false;
                    continue;
                }
                Decision::Stop => {
                    outcome.stopped = true;
                    break;
                }
            };
            self.ensure_head_is(&parent)?;
            let new_commit = NewCommit {
                message: &message,
                scope: Scope::Staged,
                git_args: &self.args.git_args,
                leave_out: &[],
            };
            commit(index, &new_commit, &self.work.found, checks)?;
            committed.record(&patch);
            outcome.made += 1;
            let made = self
                .repo
                .resolve("HEAD")?
                .context("HEAD is gone after a commit")?;
            let caught_up = self.catch_up_index(&parent, &made, &tree, &mut diverged)?;
            report_caught_up(&caught_up);
            outcome.unstaged.extend(caught_up.unstaged);
            outcome.changed_by_hooks.extend(caught_up.changed_by_hook);
            parent = made;
            if self.repo.tree(&parent)? != tree {
                follows_plan = false;
                if self.args.check.is_some() {
                    ui::warn("a commit hook changed this commit, so it isn't what was checked");
                }
            }
        }
        Ok(outcome)
    }

    /// The model's message for the commit staged in `index`, of the right type,
    /// with the conversation that wrote it, or `None` if there's nothing staged.
    async fn propose_message(
        &self,
        planned: &Planned,
        index: &Repo,
    ) -> Result<Option<(String, Vec<Message>)>> {
        let Some((_, mut changes)) = index.changes(&self.config.exclude)? else {
            return Ok(None);
        };
        changes.diff = redact::diff(&changes.diff).text;
        let hint = prompt::split_commit_hint(&planned.title, self.args.hint.as_deref());
        let (conversation, fit) = initial_messages(
            &self.config.system_prompt,
            &changes,
            Some(&hint),
            self.model.budget(),
        );
        if !fit.is_complete() {
            report_fit(self.model, &fit, "message", None);
        }
        let kind = kinds::kind_of(planned, &self.work.files, self.units);
        let message = commit_message(self.server, self.model, &conversation).await?;
        let message = kinds::with_type(&message, kind);
        review::show_proposal(&SPLIT_COMMIT_REVIEW, &message, self.person)?;
        Ok(Some((message, conversation)))
    }
}

/// Stages one commit on `parent` in `index`, and returns its patch and its tree.
fn stage_commit<S>(
    splitter: &Splitter<'_, S>,
    index: &Repo,
    planned: &Planned,
    parent: &str,
    committed: &Committed,
) -> Result<(Patch, String)> {
    let patch = split::patch(
        &splitter.work.files,
        splitter.units,
        &planned.units,
        committed,
    );
    index.read_tree(parent)?;
    index.apply_to_index(&patch.text)?;
    let tree = index.write_tree()?;
    Ok((patch, tree))
}

fn check_progress(step: Progress) -> String {
    match step {
        Progress::WholeChange => "   The whole change".to_owned(),
        Progress::Commit { number, total } => format!("   Commit {number} of {total}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::OnSecrets;
    use crate::conversation::test_support::{Heard, ScriptedPerson, configured};
    use crate::git::test_support::{
        isolated_repo, numbered_lines, run, short_head, with_submodule,
    };
    use crate::review::test_support::{action_for, last_lines_of_help};
    use crate::secrets::test_support::{aws_key, push_warnings};
    use crate::server::test_support::FakeServer;
    use std::cell::{Cell, RefCell};
    use std::path::Path;
    use tempfile::TempDir;

    /// Whether `conversation` asks the model for a plan rather than a commit message.
    fn asks_for_a_plan(conversation: &[Message]) -> bool {
        conversation[0].content == prompt::SPLIT_PROMPT
    }

    /// A model for splits: it answers every request for a plan with `plan`, and every
    /// request for a message with `message`. It can do something while the user waits for a
    /// plan or a message.
    struct ScriptedModel<'a> {
        plan: &'a str,
        message: &'a str,
        during_plan: Cell<Option<Box<dyn FnOnce() + 'a>>>,
        during_message: Cell<Option<Box<dyn FnOnce() + 'a>>>,
    }

    impl<'a> ScriptedModel<'a> {
        fn new(plan: &'a str, message: &'a str) -> Self {
            Self {
                plan,
                message,
                during_plan: Cell::new(None),
                during_message: Cell::new(None),
            }
        }

        fn during_plan(self, action: impl FnOnce() + 'a) -> Self {
            self.during_plan.set(Some(Box::new(action)));
            self
        }

        fn during_message(self, action: impl FnOnce() + 'a) -> Self {
            self.during_message.set(Some(Box::new(action)));
            self
        }

        /// A server that answers as this model.
        fn server(self) -> FakeServer<'a> {
            FakeServer::answering(move |messages| Ok(self.reply(messages)))
        }

        fn reply(&self, conversation: &[Message]) -> String {
            let (waiting, reply) = if asks_for_a_plan(conversation) {
                (&self.during_plan, self.plan)
            } else {
                (&self.during_message, self.message)
            };
            if let Some(action) = waiting.take() {
                action();
            }
            reply.to_owned()
        }
    }

    #[test]
    fn yes_at_the_plan_keeps_the_review_of_each_message() {
        for (typed, acceptance) in [
            ("y", PlanAcceptance::ReviewEach),
            ("yes", PlanAcceptance::ReviewEach),
            ("c", PlanAcceptance::ReviewEach),
            ("commit", PlanAcceptance::ReviewEach),
            ("a", PlanAcceptance::CommitAll),
            ("all", PlanAcceptance::CommitAll),
            ("all commits", PlanAcceptance::CommitAll),
        ] {
            assert_eq!(
                review::accepted(&PLAN_REVIEW, typed),
                Some(acceptance),
                "{typed:?}"
            );
        }
    }

    #[test]
    fn only_the_first_choice_at_the_plan_reviews_each_message() {
        assert!(PlanAcceptance::ReviewEach.reviews_each_message());
        assert!(!PlanAcceptance::CommitAll.reviews_each_message());
    }

    #[test]
    fn both_reviews_of_a_split_can_be_typed() {
        review::test_support::assert_typable(&PLAN_REVIEW);
        review::test_support::assert_typable(&SPLIT_COMMIT_REVIEW);
    }

    #[test]
    fn yes_at_a_split_message_makes_the_commit() {
        for (typed, acceptance) in [
            ("y", SplitCommitAcceptance::Commit),
            ("yes", SplitCommitAcceptance::Commit),
            ("c", SplitCommitAcceptance::Commit),
            ("s", SplitCommitAcceptance::Skip),
        ] {
            assert_eq!(
                review::accepted(&SPLIT_COMMIT_REVIEW, typed),
                Some(acceptance),
                "{typed:?}"
            );
        }
    }

    #[test]
    fn n_and_no_quit_the_plan_of_a_split_and_skip_a_commit_of_it() {
        for typed in ["n", "no", "N", "No"] {
            assert_eq!(action_for(&PLAN_REVIEW, typed), Action::Quit, "{typed:?}");
            assert_eq!(
                action_for(&SPLIT_COMMIT_REVIEW, typed),
                Action::Accept(SplitCommitAcceptance::Skip),
                "{typed:?}"
            );
        }
    }

    #[test]
    fn helps_with_what_y_and_n_do_at_the_reviews_of_a_split() {
        assert_eq!(
            last_lines_of_help(&PLAN_REVIEW, 2),
            ["  y  the same as c (commit)", "  n  the same as q (quit)"]
        );
        assert_eq!(
            last_lines_of_help(&SPLIT_COMMIT_REVIEW, 2),
            ["  y  the same as c (commit)", "  n  the same as s (skip)"]
        );
    }

    /// Runs `with` on a splitter whose person types `lines`, and returns what is left.
    async fn with_a_person_typing<R>(
        lines: &[&str],
        with: impl AsyncFnOnce(&Splitter<'_, FakeServer<'_>>) -> R,
    ) -> (R, usize) {
        with_a_splitter(staged_three_parts(), DOCS_USES_DEFS, lines, with).await
    }

    /// Runs `with` on a splitter of the changes staged in `staged`, whose model plans
    /// `plan` and whose person types `lines`, and returns what is left.
    async fn with_a_splitter<R>(
        staged: (TempDir, Repo),
        plan: &str,
        lines: &[&str],
        with: impl AsyncFnOnce(&Splitter<'_, FakeServer<'_>>) -> R,
    ) -> (R, usize) {
        let server = planning(plan);
        let (result, person) = heard_by_a_splitter(staged, &server, lines, with).await;
        (result, person.lines_left())
    }

    /// Runs `with` as [`with_a_splitter`] does, with `server` as the model, and returns the
    /// person, who kept what they heard.
    async fn heard_by_a_splitter<R>(
        (_dir, repo): (TempDir, Repo),
        server: &FakeServer<'_>,
        lines: &[&str],
        with: impl AsyncFnOnce(&Splitter<'_, FakeServer<'_>>) -> R,
    ) -> (R, ScriptedPerson) {
        let args = args(true, None);
        let config = Config::default();
        let work = changes_to_split(&repo, &args, &config).unwrap().unwrap();
        let units = split::describe(&work.files, 100_000).unwrap().units;
        let person = ScriptedPerson::typing(lines);
        let splitter = Splitter {
            repo: &repo,
            config: &config,
            args: &args,
            work: &work,
            units: &units,
            server,
            model: &configured(100_000),
            person: &person,
        };
        let result = with(&splitter).await;
        (result, person)
    }

    /// What the person hears, and in what order, when they type `lines` at the review of the
    /// plan `server` makes for the changes `staged`.
    async fn heard_at_the_plan(
        staged: (TempDir, Repo),
        server: &FakeServer<'_>,
        lines: &[&str],
    ) -> Vec<Heard> {
        let (_, person) = heard_by_a_splitter(staged, server, lines, async |splitter| {
            let conversation = [Message::system(prompt::SPLIT_PROMPT)];
            let plan = splitter.new_plan(&conversation).await.unwrap();
            splitter.review_plan(plan, &conversation).await.unwrap()
        })
        .await;
        person.heard()
    }

    /// A model that plans `plan`, and writes "feat: x" for each message.
    fn planning(plan: &str) -> FakeServer<'_> {
        ScriptedModel::new(plan, "feat: x").server()
    }

    /// What was heard, a line each: the text of a note, a warning or an error after its kind, and
    /// the heading of what was shown.
    fn lines_heard(heard: &[Heard]) -> Vec<String> {
        heard
            .iter()
            .map(|heard| match heard {
                Heard::Shown { heading, .. } => format!("shown: {heading}"),
                Heard::Note(note) => format!("note: {note}"),
                Heard::Warning(warning) => format!("warning: {warning}"),
                Heard::Error(err) => format!("error: {err}"),
            })
            .collect()
    }

    #[tokio::test]
    async fn warns_about_a_plan_that_names_changes_twice_or_not_at_all_before_showing_it() {
        let plan = r#"{"commits":[{"title":"Update the readme","units":[1]},
            {"title":"Add uses","units":[3,1]},{"title":"Add defs","units":[2,9]}]}"#;
        let heard = heard_at_the_plan(staged_three_parts(), &planning(plan), &["q"]).await;
        assert_eq!(
            lines_heard(&heard),
            [
                "warning: the plan named changes that don't exist: 9",
                "warning: the plan put changes in more than one commit: 1; each stays in the first",
                &format!("shown: {}", PLAN_REVIEW.heading),
            ]
        );
    }

    #[tokio::test]
    async fn tells_the_person_it_asks_again_for_the_parts_a_plan_left_out() {
        let plan = r#"{"commits":[{"title":"Update the readme","units":[1]}]}"#;
        let heard = heard_at_the_plan(staged_two_more_parts(), &planning(plan), &["q"]).await;
        assert_eq!(
            lines_heard(&heard),
            [
                "note:    The plan left out 4 of 5 parts; asking the model to place them.",
                "warning: the plan left out changes 2, 3, 4, 5; they joined the commit with \
                 the rest of their file, or a last commit",
                &format!("shown: {}", PLAN_REVIEW.heading),
            ]
        );
    }

    #[tokio::test]
    async fn warns_about_commits_that_need_each_other_in_a_new_and_a_regenerated_plan() {
        let staged = staged_files_that_need_each_other();
        let heard = heard_at_the_plan(staged, &planning(A_THEN_B), &["r", "q"]).await;
        let merged = "warning: \"Add a\" and \"Add b\" became one commit: they use each \
                      other's new files";
        let shown = format!("shown: {}", PLAN_REVIEW.heading);
        assert_eq!(lines_heard(&heard), [merged, &shown, merged, &shown]);
    }

    #[tokio::test]
    async fn tells_the_person_a_new_plan_failed_and_keeps_showing_the_plan() {
        let server = FakeServer::replying_in_turn(&[DOCS_USES_DEFS]);
        let heard = heard_at_the_plan(staged_three_parts(), &server, &["r", "q"]).await;
        let shown = format!("shown: {}", PLAN_REVIEW.heading);
        let heard = lines_heard(&heard);
        assert_eq!(heard.len(), 3, "{heard:?}");
        assert_eq!((&heard[0], &heard[2]), (&shown, &shown));
        let failed = heard[1].starts_with("error: ") && heard[1].contains("the server went away");
        assert!(failed, "{heard:?}");
    }

    /// The plan that places more parts wins: the second when it places more, and otherwise the
    /// first: when the second places as many, quietly, and when it can't be read, with a warning.
    #[tokio::test]
    async fn keeps_the_plan_that_leaves_out_fewer_parts() {
        let whole = r#"{"commits":[{"title":"Add the rest","units":[2,3,4,5]},
            {"title":"Update the readme","units":[1]}]}"#;
        let (plan, heard) = planned_after_asking_again(whole).await;
        assert_eq!(plan.titles(), ["Add the rest", "Update the readme"]);
        assert_eq!(heard, [LEFT_OUT_4_OF_5]);

        let first_and_the_rest = ["Update the readme", "Commit the remaining changes"];
        let as_many = r#"{"commits":[{"title":"Add more","units":[2]}]}"#;
        let (plan, heard) = planned_after_asking_again(as_many).await;
        assert_eq!(plan.titles(), first_and_the_rest);
        assert_eq!(heard[0], LEFT_OUT_4_OF_5);
        let kept = |heard: &[String]| {
            heard
                .iter()
                .any(|line| line.ends_with("; keeping the first plan"))
        };
        assert!(!kept(&heard), "{heard:?}");

        let (plan, heard) = planned_after_asking_again("no plan here").await;
        assert_eq!(plan.titles(), first_and_the_rest);
        assert_eq!(heard[0], LEFT_OUT_4_OF_5);
        assert!(kept(&heard), "{heard:?}");
    }

    const LEFT_OUT_4_OF_5: &str =
        "note:    The plan left out 4 of 5 parts; asking the model to place them.";

    /// The plan the splitter of [`staged_two_more_parts`] settles on when the model first plans
    /// only the readme, and then answers `second` when asked to place the rest; and what the
    /// person heard.
    async fn planned_after_asking_again(second: &str) -> (Plan, Vec<String>) {
        let first = r#"{"commits":[{"title":"Update the readme","units":[1]}]}"#;
        let replies = [first, second];
        let server = FakeServer::replying_in_turn(&replies);
        let (plan, person) =
            heard_by_a_splitter(staged_two_more_parts(), &server, &[], async |splitter| {
                let conversation = [Message::system(prompt::SPLIT_PROMPT)];
                splitter.ask_for_plan(&conversation).await.unwrap()
            })
            .await;
        (plan, lines_heard(&person.heard()))
    }

    /// An edit that leaves no commits, and a revision that fails, keep the plan and tell the
    /// person why; a revised plan takes its place quietly.
    #[tokio::test]
    async fn keeps_the_plan_when_a_revision_leaves_no_commits_or_fails() {
        let server = planning(DOCS_USES_DEFS);
        let ((plan, empty, failed, revised), person) =
            heard_by_a_splitter(staged_three_parts(), &server, &[], async |splitter| {
                let conversation = [Message::system(prompt::SPLIT_PROMPT)];
                let plan = splitter.new_plan(&conversation).await.unwrap();
                let other = splitter.edited_plan("commit: All of it\n  1\n  2\n  3\n");
                let other = other.unwrap().unwrap();
                let empty = splitter.revised_or_kept(plan.clone(), Ok(None)).unwrap();
                let failed =
                    splitter.revised_or_kept(plan.clone(), Err(anyhow::anyhow!("no editor")));
                let revised = splitter
                    .revised_or_kept(plan.clone(), Ok(Some(other)))
                    .unwrap();
                (plan, empty, failed.unwrap(), revised)
            })
            .await;
        assert_eq!(empty, plan);
        assert_eq!(failed, plan);
        assert_eq!(revised.titles(), ["All of it"]);
        let heard = [
            Heard::Warning("the edited plan has no commits; keeping the previous one".to_owned()),
            Heard::Error("no editor".to_owned()),
        ];
        assert_eq!(person.heard(), heard);
    }

    #[tokio::test]
    async fn notes_that_the_commits_werent_built_without_a_check() {
        let (_dir, repo) = staged_three_parts();
        let person = ScriptedPerson::away();
        split_shown_to(&repo, &args(true, None), &planning(DOCS_USES_DEFS), &person)
            .await
            .unwrap();
        let heard = lines_heard(&person.heard());
        let hint = format!("note: {NOT_BUILT}");
        assert!(heard.contains(&hint), "{heard:?}");
    }

    /// The hint split gives when no `--check` command builds the commits.
    const NOT_BUILT: &str = "   These commits weren't built. `--check <COMMAND>` builds each one \
                             first, and merges those that fail.";

    #[tokio::test]
    async fn warns_about_commits_that_cant_be_made_one_at_a_time_before_the_commits_to_make() {
        let (dir, repo) = isolated_repo();
        write(dir.path(), "x", "a file that a folder takes the place of\n");
        run(dir.path(), &["add", "--all"]);
        run(dir.path(), &["commit", "-q", "-m", "add x"]);
        fs::remove_file(dir.path().join("x")).unwrap();
        fs::create_dir(dir.path().join("x")).unwrap();
        write(dir.path(), "x/inner", "something else entirely\n");
        run(dir.path(), &["add", "--all"]);
        let work = changes_to_split(&repo, &args(true, None), &Config::default());
        let work = work.unwrap().unwrap();
        let units = split::describe(&work.files, 100_000).unwrap().units;
        assert_eq!(units.len(), 2, "the removed file and the folder's file");
        let is_inner = |unit: &Unit| work.files[unit.file].path == "x/inner";
        let inner = 1 + units.iter().position(is_inner).unwrap();
        let removed = if inner == 1 { 2 } else { 1 };
        let plan = format!(
            r#"{{"commits":[{{"title":"Add the folder","units":[{inner}]}},
            {{"title":"Remove the file","units":[{removed}]}}]}}"#
        );
        let person = ScriptedPerson::away();

        split_shown_to(&repo, &args(true, None), &planning(&plan), &person)
            .await
            .unwrap();

        let heard = lines_heard(&person.heard());
        let merged = "warning: \"Add the folder\" and \"Remove the file\" became one commit: \
                      they can't be made one at a time";
        let at = heard.iter().position(|line| line == merged);
        let at = at.unwrap_or_else(|| panic!("no merge warning in {heard:?}"));
        assert_eq!(heard[at + 1], "shown: Commits to make");
    }

    #[tokio::test]
    async fn warns_about_the_commits_a_check_merged_before_showing_the_commits_to_make() {
        let (_dir, repo) = staged_three_parts();
        let server = planning(DOCS_USES_DEFS);
        let person = ScriptedPerson::away();
        split_shown_to(&repo, &args(true, Some(NEEDS_DEFS)), &server, &person)
            .await
            .unwrap();
        let heard = lines_heard(&person.heard());
        let merged = "warning: \"Add uses\" and \"Add defs\" became one commit: the earlier ones \
                      don't pass on their own";
        let at = heard.iter().position(|line| line == merged);
        let at = at.unwrap_or_else(|| panic!("no merge warning in {heard:?}"));
        assert!(at > 0, "the merge warning comes first in {heard:?}");
        assert!(
            heard[at - 1].starts_with("warning: \"Add uses\" fails `"),
            "{heard:?}"
        );
        assert_eq!(heard[at + 1], "shown: Commits to make");
        let hint = heard.iter().any(|line| line.contains(NOT_BUILT));
        assert!(!hint, "a hint about --check while it runs: {heard:?}");
    }

    #[tokio::test]
    async fn warns_about_an_edited_plan_and_keeps_none_without_commits() {
        let server = planning(DOCS_USES_DEFS);
        let (edited, person) =
            heard_by_a_splitter(staged_three_parts(), &server, &[], async |splitter| {
                let edited = splitter.edited_plan("commit: All of it\n  1\n  2\n  3\n  7\n");
                let empty = splitter.edited_plan("# nothing left\n");
                (edited.unwrap(), empty.unwrap())
            })
            .await;
        assert_eq!(edited.0.unwrap().titles(), ["All of it"]);
        assert_eq!(edited.1, None);
        let warned = "the plan named changes that don't exist: 7".to_owned();
        assert_eq!(person.heard(), [Heard::Warning(warned)]);
    }

    /// What the user decides about a commit when they type `lines` at the review of its
    /// message, and how many lines are left.
    async fn decided_typing(lines: &[&str]) -> (Decision, usize) {
        with_a_person_typing(lines, async |splitter| {
            let conversation = [Message::user("write it")];
            let reviewed = splitter.reviewed("feat: x".to_owned(), &conversation, None);
            reviewed.await.unwrap()
        })
        .await
    }

    /// The plan the user accepts when they type `lines` at the review of the plan, and how
    /// many lines are left.
    async fn planned_typing(lines: &[&str]) -> (Option<(Plan, PlanAcceptance)>, usize) {
        with_a_person_typing(lines, async |splitter| {
            let conversation = [Message::system(prompt::SPLIT_PROMPT)];
            let plan = splitter.new_plan(&conversation).await.unwrap();
            splitter.review_plan(plan, &conversation).await.unwrap()
        })
        .await
    }

    #[tokio::test]
    async fn n_and_no_at_the_message_of_a_commit_skip_it_and_go_on() {
        for typed in ["n", "no"] {
            let (decision, left) = decided_typing(&[typed, "c"]).await;
            assert!(matches!(decision, Decision::Skip), "{typed:?}");
            assert_eq!(left, 1, "{typed:?}");
        }
    }

    #[tokio::test]
    async fn q_at_the_message_of_a_commit_still_stops_the_split() {
        let (decision, left) = decided_typing(&["q", "c"]).await;
        assert!(matches!(decision, Decision::Stop));
        assert_eq!(left, 1);
    }

    /// What the split makes, and how many lines the user has left, when they type `lines` at
    /// the review of each message.
    async fn made_typing(lines: &[&str]) -> (Outcome, usize) {
        with_a_person_typing(lines, async |splitter| {
            let conversation = [Message::system(prompt::SPLIT_PROMPT)];
            let plan = splitter.new_plan(&conversation).await.unwrap();
            let prepared = splitter.prepare_commits(&plan).await.unwrap();
            let mut checks = Checks::new(splitter.config.on_secrets);
            splitter
                .make_commits(&prepared, PlanAcceptance::ReviewEach, &mut checks)
                .await
                .unwrap()
        })
        .await
    }

    #[tokio::test]
    async fn n_at_the_message_of_a_commit_skips_it_and_makes_the_others() {
        let (outcome, left) = made_typing(&["n", "c", "c"]).await;
        assert_eq!((outcome.made, outcome.skipped), (2, 1));
        assert!(!outcome.stopped);
        assert_eq!(left, 0);
    }

    #[tokio::test]
    async fn n_and_no_at_the_plan_of_a_split_stop_before_any_commit() {
        for typed in ["n", "no"] {
            let (reviewed, left) = planned_typing(&[typed, "c"]).await;
            assert!(reviewed.is_none(), "{typed:?}");
            assert_eq!(left, 1, "{typed:?}");
        }
    }

    fn args(commit: bool, check: Option<&str>) -> SplitArgs {
        SplitArgs {
            all: false,
            commit,
            push: false,
            hint: None,
            check: check.map(str::to_owned),
            check_timeout: 60,
            git_args: Vec::new(),
        }
    }

    async fn split(repo: &Repo, args: &SplitArgs, server: &FakeServer<'_>) -> Result<()> {
        split_shown_to(repo, args, server, &ScriptedPerson::away()).await
    }

    /// Splits as [`split`] does, for `person`, who sees what the split shows.
    async fn split_shown_to(
        repo: &Repo,
        args: &SplitArgs,
        server: &FakeServer<'_>,
        person: &ScriptedPerson,
    ) -> Result<()> {
        let config = Config::default();
        let work = changes_to_split(repo, args, &config)?.expect("changes to split");
        split_changes(
            repo,
            args,
            &config,
            &work,
            server,
            &configured(100_000),
            person,
        )
        .await
    }

    fn write(dir: &Path, name: &str, text: &str) {
        fs::write(dir.join(name), text).unwrap();
    }

    /// Stages a new README text, and new uses.txt and defs.txt files.
    fn staged_three_parts() -> (TempDir, Repo) {
        let (dir, repo) = isolated_repo();
        write(dir.path(), "README.md", "old\n");
        run(dir.path(), &["add", "--all"]);
        run(dir.path(), &["commit", "-q", "-m", "add the readme"]);
        write(dir.path(), "README.md", "new\n");
        write(dir.path(), "uses.txt", "u\n");
        write(dir.path(), "defs.txt", "d\n");
        run(dir.path(), &["add", "--all"]);
        (dir, repo)
    }

    /// Five parts, in five files: [`staged_three_parts`] and two more new files.
    fn staged_two_more_parts() -> (TempDir, Repo) {
        let (dir, repo) = staged_three_parts();
        write(dir.path(), "more.txt", "m\n");
        write(dir.path(), "notes.txt", "n\n");
        run(dir.path(), &["add", "--all"]);
        (dir, repo)
    }

    /// Stages new files a.rs and b.rs, each of which uses the other.
    fn staged_files_that_need_each_other() -> (TempDir, Repo) {
        let (dir, repo) = isolated_repo();
        write(dir.path(), "README.md", "old\n");
        run(dir.path(), &["add", "--all"]);
        run(dir.path(), &["commit", "-q", "-m", "add the readme"]);
        write(dir.path(), "a.rs", "use crate::b;\n");
        write(dir.path(), "b.rs", "use crate::a;\n");
        run(dir.path(), &["add", "--all"]);
        (dir, repo)
    }

    /// A plan for [`staged_files_that_need_each_other`], with a commit for each file.
    const A_THEN_B: &str =
        r#"{"commits":[{"title":"Add a","units":[1]},{"title":"Add b","units":[2]}]}"#;

    /// A plan for [`staged_three_parts`], whose units are README.md, defs.txt and
    /// uses.txt, in that order: the docs first, then uses.txt before defs.txt.
    const DOCS_USES_DEFS: &str = r#"{"commits":[{"title":"Update the readme","units":[1]},
        {"title":"Add uses","units":[3]},{"title":"Add defs","units":[2]}]}"#;

    /// Stages a new docs/guide.md, which main.rs includes, while HEAD has a guide.md of its
    /// own. Its units are docs/guide.md and main.rs.
    fn staged_guide_named_like_a_file_in_head() -> (TempDir, Repo) {
        let (dir, repo) = isolated_repo();
        write(dir.path(), "main.rs", "fn main() {}\n");
        write(dir.path(), "guide.md", "old\n");
        run(dir.path(), &["add", "--all"]);
        run(dir.path(), &["commit", "-q", "-m", "add the program"]);
        write(
            dir.path(),
            "main.rs",
            "const G: &str = include_str!(\"guide.md\");\n",
        );
        fs::create_dir(dir.path().join("docs")).unwrap();
        write(dir.path(), "docs/guide.md", "new\n");
        run(dir.path(), &["add", "--all"]);
        (dir, repo)
    }

    const GUIDE_AFTER_ITS_USE: &str = r#"{"commits":[{"title":"Use the guide","units":[2]},
        {"title":"Add the guide","units":[1]}]}"#;

    /// Stages main.rs declaring three modules, and their new files, of which report.rs and
    /// staging.rs use the modules of the others.
    fn staged_modules_that_use_each_other() -> (TempDir, Repo) {
        let (dir, repo) = isolated_repo();
        write(dir.path(), "main.rs", "fn main() {}\n");
        run(dir.path(), &["add", "--all"]);
        run(dir.path(), &["commit", "-q", "-m", "add the program"]);
        let declarations = "mod report;\nmod safe_text;\nmod staging;\n\
                            fn main() {\n    println!(\"{}\", staging::stage());\n}\n";
        write(dir.path(), "main.rs", declarations);
        write(
            dir.path(),
            "report.rs",
            "use crate::safe_text::escaped;\n\npub fn report() -> String {\n    escaped()\n}\n",
        );
        write(
            dir.path(),
            "safe_text.rs",
            "pub fn escaped() -> String {\n    String::new()\n}\n",
        );
        write(
            dir.path(),
            "staging.rs",
            "use crate::report::report;\n\npub fn stage() -> String {\n    report()\n}\n",
        );
        run(dir.path(), &["add", "--all"]);
        (dir, repo)
    }

    /// Stages a use of a new module in report.rs, its declaration in main.rs, and its file,
    /// on top of a program that has main.rs and report.rs. Its units are main.rs, report.rs and
    /// safe_text.rs, in that order.
    fn staged_use_of_a_new_module() -> (TempDir, Repo) {
        let (dir, repo) = isolated_repo();
        let main = "mod report;\n\nfn main() {\n    println!(\"{}\", report::report());\n}\n";
        write(dir.path(), "main.rs", main);
        let report = "pub fn report() -> String {\n    String::new()\n}\n";
        write(dir.path(), "report.rs", report);
        run(dir.path(), &["add", "--all"]);
        run(dir.path(), &["commit", "-q", "-m", "add the program"]);
        write(dir.path(), "main.rs", &format!("mod safe_text;\n{main}"));
        let report =
            "use crate::safe_text::escaped;\n\npub fn report() -> String {\n    escaped()\n}\n";
        write(dir.path(), "report.rs", report);
        let safe_text = "pub fn escaped() -> String {\n    String::new()\n}\n";
        write(dir.path(), "safe_text.rs", safe_text);
        run(dir.path(), &["add", "--all"]);
        (dir, repo)
    }

    /// A plan for [`staged_use_of_a_new_module`]: the use, the declaration, then the file.
    const USE_FIRST: &str = r#"{"commits":[{"title":"Use the module","units":[2]},
        {"title":"Declare the module","units":[1]},{"title":"Add the file","units":[3]}]}"#;

    /// A check that compiles main.rs and its modules with rustc, as a library, keeping what
    /// it makes in `out`, a folder that isn't in the repository.
    fn compiles_with_rustc(out: &TempDir) -> String {
        format!(
            "rustc --edition 2024 --crate-type lib --emit=metadata --out-dir '{}' main.rs",
            out.path().display()
        )
    }

    /// A plan for [`staged_modules_that_use_each_other`], whose units are main.rs, report.rs,
    /// safe_text.rs and staging.rs, in that order: the declarations first, the files after.
    const DECLARATIONS_FIRST: &str = r#"{"commits":[{"title":"Declare the modules","units":[1]},
        {"title":"Add staging","units":[4]},{"title":"Add report","units":[2]},
        {"title":"Add safe_text","units":[3]}]}"#;

    /// Stages a new README text, a `mod safe_text;` line in main.rs, and new report.rs and
    /// safe_text.rs files, of which report.rs uses safe_text.
    fn staged_new_module() -> (TempDir, Repo) {
        let (dir, repo) = isolated_repo();
        write(dir.path(), "README.md", "old\n");
        write(dir.path(), "main.rs", "fn main() {}\n");
        run(dir.path(), &["add", "--all"]);
        run(dir.path(), &["commit", "-q", "-m", "add the program"]);
        write(dir.path(), "README.md", "new\n");
        write(dir.path(), "main.rs", "mod safe_text;\nfn main() {}\n");
        write(dir.path(), "report.rs", "use crate::safe_text::escaped;\n");
        write(dir.path(), "safe_text.rs", "pub fn escaped() {}\n");
        run(dir.path(), &["add", "--all"]);
        (dir, repo)
    }

    /// A plan for [`staged_new_module`], whose units are README.md, main.rs, report.rs and
    /// safe_text.rs, in that order: the readme first, then the users of safe_text, then its
    /// file.
    const MODULE_LAST: &str = r#"{"commits":[{"title":"Update the readme","units":[1]},
        {"title":"Add the report","units":[3]},{"title":"Declare the module","units":[2]},
        {"title":"Add safe_text","units":[4]}]}"#;

    /// Passes unless main.rs declares safe_text without its file, or report.rs is there
    /// while main.rs doesn't declare the module it uses.
    const NEEDS_FILE_AND_DECLARATION: &str = r#"! grep -q "mod safe_text" main.rs || test -f safe_text.rs || { echo "error: no file for safe_text"; exit 1; }; test ! -f report.rs || grep -q "mod safe_text" main.rs || { echo "error: safe_text isn't declared"; exit 1; }"#;

    /// Passes unless uses.txt is there without defs.txt.
    const NEEDS_DEFS: &str =
        r#"test ! -f uses.txt || test -f defs.txt || { echo "error: needs defs"; exit 1; }"#;

    fn subjects(dir: &Path, count: usize) -> Vec<String> {
        run(
            dir,
            &["log", "--format=%s", &format!("--max-count={count}")],
        )
        .lines()
        .rev()
        .map(str::to_owned)
        .collect()
    }

    fn files_of_commit(dir: &Path, revision: &str) -> Vec<String> {
        run(dir, &["show", "--format=", "--name-only", revision])
            .lines()
            .map(str::to_owned)
            .collect()
    }

    /// With the output gone when `split -c` shows the plan, it commits nothing and leaves the
    /// changes staged.
    #[tokio::test]
    async fn commits_nothing_when_the_output_is_gone_at_the_plan() {
        let (dir, repo) = staged_three_parts();
        let path = dir.path();
        let before = run(path, &["rev-parse", "HEAD"]);
        let staged = run(path, &["diff", "--cached", "--name-only"]);
        let server = ScriptedModel::new(DOCS_USES_DEFS, "feat: change something").server();
        let person = ScriptedPerson::away().closed_after_showing(0);

        let error = split_shown_to(&repo, &args(true, None), &server, &person)
            .await
            .unwrap_err();

        assert!(error.is::<ui::OutputClosed>(), "{error:#}");
        assert_eq!(run(path, &["rev-parse", "HEAD"]), before);
        assert_eq!(run(path, &["diff", "--cached", "--name-only"]), staged);
        assert_eq!(server.received.borrow().len(), 1, "asked only for the plan");
    }

    /// With the output gone when `split -c` shows the second message, it keeps the first commit
    /// and leaves the rest of the changes staged.
    #[tokio::test]
    async fn keeps_the_first_commit_when_the_output_is_gone_at_the_second_message() {
        let (dir, repo) = staged_three_parts();
        let path = dir.path();
        let before = run(path, &["rev-parse", "HEAD"]);
        let server = ScriptedModel::new(DOCS_USES_DEFS, "feat: change something").server();
        let person = ScriptedPerson::away().closed_after_showing(2);

        let error = split_shown_to(&repo, &args(true, None), &server, &person)
            .await
            .unwrap_err();

        assert!(error.is::<ui::OutputClosed>(), "{error:#}");
        assert_eq!(run(path, &["rev-parse", "HEAD~1"]), before);
        let mut files = files_of_commit(path, "HEAD");
        assert_eq!(files.len(), 1, "{files:?}");
        let staged = run(path, &["diff", "--cached", "--name-only"]);
        files.extend(staged.lines().map(str::to_owned));
        files.sort();
        assert_eq!(files, ["README.md", "defs.txt", "uses.txt"]);
        let headings = [PLAN_REVIEW.heading, SPLIT_COMMIT_REVIEW.heading];
        assert_eq!(person.headings(), headings);
    }

    #[tokio::test]
    async fn makes_the_commits_with_documentation_last_and_of_the_right_type() {
        let (dir, repo) = staged_three_parts();
        let server = ScriptedModel::new(DOCS_USES_DEFS, "feat: change something").server();
        split(&repo, &args(true, None), &server).await.unwrap();
        assert_eq!(
            subjects(dir.path(), 3),
            [
                "feat: change something",
                "feat: change something",
                "docs: change something"
            ]
        );
        assert_eq!(files_of_commit(dir.path(), "HEAD"), ["README.md"]);
        assert_eq!(files_of_commit(dir.path(), "HEAD~1"), ["defs.txt"]);
        assert_eq!(files_of_commit(dir.path(), "HEAD~2"), ["uses.txt"]);
        assert!(run(dir.path(), &["status", "--porcelain"]).is_empty());
    }

    #[tokio::test]
    async fn merges_a_commit_that_fails_the_check_and_every_commit_then_passes() {
        let (dir, repo) = staged_three_parts();
        let server = ScriptedModel::new(DOCS_USES_DEFS, "feat: change something").server();
        split(&repo, &args(true, Some(NEEDS_DEFS)), &server)
            .await
            .unwrap();
        assert_eq!(subjects(dir.path(), 2).len(), 2);
        assert_eq!(files_of_commit(dir.path(), "HEAD"), ["README.md"]);
        assert_eq!(
            files_of_commit(dir.path(), "HEAD~1"),
            ["defs.txt", "uses.txt"]
        );
        // The first commit of the repository's own is two further back.
        assert_eq!(
            run(dir.path(), &["log", "-1", "--format=%s", "HEAD~2"]).trim(),
            "add the readme"
        );
    }

    #[tokio::test]
    async fn commits_nothing_when_the_whole_change_fails_the_check() {
        let (dir, repo) = staged_three_parts();
        fs::remove_file(dir.path().join("defs.txt")).unwrap();
        run(dir.path(), &["add", "--all"]);
        let plan = r#"{"commits":[{"title":"Readme","units":[1]},{"title":"Uses","units":[2]}]}"#;
        let head = run(dir.path(), &["rev-parse", "HEAD"]);
        let server = ScriptedModel::new(plan, "feat: change something").server();
        let error = split(&repo, &args(true, Some(NEEDS_DEFS)), &server)
            .await
            .err()
            .unwrap();
        assert!(format!("{error:#}").contains("fails with your changes"));
        assert_eq!(run(dir.path(), &["rev-parse", "HEAD"]), head);
        assert_eq!(
            run(dir.path(), &["diff", "--cached", "--name-only"])
                .lines()
                .count(),
            2
        );
    }

    #[tokio::test]
    async fn stops_rather_than_undo_a_commit_made_while_it_waits() {
        let (dir, repo) = staged_three_parts();
        let path = dir.path();
        let elsewhere = move || {
            run(path, &["stash", "-q"]);
            write(path, "elsewhere.txt", "x\n");
            run(path, &["add", "elsewhere.txt"]);
            run(path, &["commit", "-q", "-m", "made elsewhere"]);
        };
        let server = ScriptedModel::new(DOCS_USES_DEFS, "feat: change something")
            .during_message(elsewhere)
            .server();
        let error = split(&repo, &args(true, None), &server)
            .await
            .err()
            .unwrap();
        assert!(format!("{error:#}").contains("HEAD moved"), "{error:#}");
        assert_eq!(
            run(path, &["log", "-1", "--format=%s"]).trim(),
            "made elsewhere"
        );
        assert!(run(path, &["ls-files"]).contains("elsewhere.txt"));
    }

    #[tokio::test]
    async fn stops_when_head_moves_while_the_plan_is_made() {
        let (dir, repo) = staged_three_parts();
        let path = dir.path();
        let elsewhere = move || {
            run(
                path,
                &["commit", "-q", "--allow-empty", "-m", "made elsewhere"],
            );
        };
        let server = ScriptedModel::new(DOCS_USES_DEFS, "feat: x")
            .during_plan(elsewhere)
            .server();
        let error = split(&repo, &args(true, None), &server)
            .await
            .err()
            .unwrap();
        assert!(format!("{error:#}").contains("HEAD moved"), "{error:#}");
        assert_eq!(
            run(path, &["log", "-1", "--format=%s"]).trim(),
            "made elsewhere"
        );
        let messages_asked = server
            .received
            .borrow()
            .iter()
            .filter(|sent| !asks_for_a_plan(sent))
            .count();
        assert_eq!(messages_asked, 0, "it stopped before the wait");
    }

    /// A tracked file with two changes, not staged, for a two-commit plan.
    fn tracked_two_places() -> (TempDir, Repo) {
        let (dir, repo) = isolated_repo();
        write(dir.path(), "lib.txt", &numbered_lines(40));
        run(dir.path(), &["add", "--all"]);
        run(dir.path(), &["commit", "-q", "-m", "add the file"]);
        let changed = numbered_lines(40)
            .replace("line 2\n", "two\nand a half\n")
            .replace("line 37\n", "thirty-seven\n");
        write(dir.path(), "lib.txt", &changed);
        (dir, repo)
    }

    const TWO_COMMITS: &str =
        r#"{"commits":[{"title":"First","units":[1]},{"title":"Second","units":[2]}]}"#;

    #[tokio::test]
    async fn commits_what_was_there_when_a_file_is_saved_during_the_wait() {
        let (dir, repo) = tracked_two_places();
        let path = dir.path();
        let save = move || {
            let text = fs::read_to_string(path.join("lib.txt")).unwrap();
            write(path, "lib.txt", &format!("{text}saved while waiting\n"));
        };
        let server = ScriptedModel::new(TWO_COMMITS, "feat: change")
            .during_plan(save)
            .server();
        split(&repo, &args(true, None), &server).await.unwrap();
        let committed = run(path, &["show", "HEAD:lib.txt"]);
        assert!(committed.contains("two\n") && committed.contains("thirty-seven\n"));
        assert!(!committed.contains("saved while waiting"));
        assert!(
            fs::read_to_string(path.join("lib.txt"))
                .unwrap()
                .contains("saved while waiting")
        );
        assert!(run(path, &["diff", "--name-only"]).contains("lib.txt"));
    }

    #[tokio::test]
    async fn commits_what_was_staged_when_more_is_staged_during_the_wait() {
        let (dir, repo) = tracked_two_places();
        let path = dir.path();
        run(path, &["add", "--all"]);
        let stage = move || {
            write(path, "lib.rs", "fn staged_later() {}\n");
            run(path, &["add", "lib.rs"]);
        };
        let server = ScriptedModel::new(TWO_COMMITS, "feat: change")
            .during_plan(stage)
            .server();
        split(&repo, &args(true, None), &server).await.unwrap();
        assert!(!run(path, &["show", "HEAD:lib.rs"]).contains("staged_later"));
        assert!(run(path, &["diff", "--cached", "--name-only"]).contains("lib.rs"));
    }

    #[tokio::test]
    async fn splits_with_intent_to_add_skip_worktree_and_assume_unchanged_files() {
        for flag in ["intent-to-add", "skip-worktree", "assume-unchanged"] {
            let (dir, repo) = tracked_two_places();
            let path = dir.path();
            match flag {
                "intent-to-add" => {
                    write(path, "planned.txt", "later\n");
                    run(path, &["add", "-N", "planned.txt"]);
                }
                other => {
                    write(path, "local.conf", "committed\n");
                    run(path, &["add", "local.conf"]);
                    run(path, &["commit", "-q", "-m", "a local file"]);
                    run(path, &["update-index", &format!("--{other}"), "local.conf"]);
                    write(path, "local.conf", "local edit\n");
                }
            }
            let plan = if flag == "intent-to-add" {
                r#"{"commits":[{"title":"First","units":[1]},
                   {"title":"Second","units":[2,3]}]}"#
            } else {
                TWO_COMMITS
            };
            let server = ScriptedModel::new(plan, "feat: change").server();
            split(&repo, &args(true, None), &server)
                .await
                .unwrap_or_else(|error| panic!("{flag}: {error:#}"));
            assert!(
                run(path, &["show", "HEAD:lib.txt"]).contains("thirty-seven"),
                "{flag}"
            );
        }
    }

    #[tokio::test]
    async fn fails_early_without_a_first_commit() {
        let dir = TempDir::new().unwrap();
        run(dir.path(), &["init", "-q", "--initial-branch", "main"]);
        write(dir.path(), "a.txt", "a\n");
        run(dir.path(), &["add", "--all"]);
        let repo = Repo::open(dir.path()).unwrap();
        let error = changes_to_split(&repo, &args(true, None), &Config::default())
            .err()
            .unwrap();
        assert!(format!("{error:#}").contains("no commits yet"), "{error:#}");
    }

    #[tokio::test]
    async fn splits_from_a_subfolder() {
        let (dir, _) = staged_three_parts();
        fs::create_dir(dir.path().join("sub")).unwrap();
        let repo = Repo::open_at_top(dir.path().join("sub")).unwrap();
        let server = ScriptedModel::new(DOCS_USES_DEFS, "feat: change something").server();
        split(&repo, &args(true, Some(NEEDS_DEFS)), &server)
            .await
            .unwrap();
        assert!(run(dir.path(), &["diff", "--cached", "--name-only"]).is_empty());
    }

    #[tokio::test]
    async fn moves_docs_last_in_a_new_plan_but_keeps_the_order_of_a_refined_one() {
        let conversation = [Message::system(prompt::SPLIT_PROMPT)];

        let ((new, refined), _) = with_a_person_typing(&[], async |splitter| {
            let new = splitter.new_plan(&conversation).await.unwrap();
            let refined = splitter
                .refined_plan(&conversation, &new, "put the readme first")
                .await
                .unwrap();
            (new, refined)
        })
        .await;

        assert_eq!(new.titles(), ["Add uses", "Add defs", "Update the readme"]);
        assert_eq!(
            refined.titles(),
            ["Update the readme", "Add uses", "Add defs"]
        );
    }

    #[tokio::test]
    async fn puts_a_new_file_before_its_users_in_a_new_plan_but_not_in_a_refined_one() {
        let conversation = [Message::system(prompt::SPLIT_PROMPT)];
        let ((new, refined), _) =
            with_a_splitter(staged_new_module(), MODULE_LAST, &[], async |splitter| {
                let new = splitter.new_plan(&conversation).await.unwrap();
                let refined = splitter
                    .refined_plan(&conversation, &new, "keep it")
                    .await
                    .unwrap();
                (new, refined)
            })
            .await;

        assert_eq!(
            new.titles(),
            [
                "Add safe_text",
                "Declare the module",
                "Add the report",
                "Update the readme"
            ]
        );
        assert_eq!(
            refined.titles(),
            [
                "Update the readme",
                "Add the report",
                "Declare the module",
                "Add safe_text"
            ]
        );
    }

    #[tokio::test]
    async fn keeps_the_order_when_a_file_in_head_has_the_name_a_line_mentions() {
        let conversation = [Message::system(prompt::SPLIT_PROMPT)];
        let (plan, _) = with_a_splitter(
            staged_guide_named_like_a_file_in_head(),
            GUIDE_AFTER_ITS_USE,
            &[],
            async |splitter| splitter.new_plan(&conversation).await.unwrap(),
        )
        .await;
        assert_eq!(plan.titles(), ["Use the guide", "Add the guide"]);
    }

    #[tokio::test]
    async fn puts_a_new_file_before_its_users_in_a_regenerated_plan() {
        let (reviewed, left) = with_a_splitter(
            staged_new_module(),
            MODULE_LAST,
            &["r", "c"],
            async |splitter| {
                let conversation = [Message::system(prompt::SPLIT_PROMPT)];
                let plan = splitter.new_plan(&conversation).await.unwrap();
                splitter.review_plan(plan, &conversation).await.unwrap()
            },
        )
        .await;
        let (plan, _) = reviewed.unwrap();
        assert_eq!(left, 0);
        assert_eq!(plan.titles()[0], "Add safe_text");
    }

    #[tokio::test]
    async fn makes_four_commits_of_files_that_use_each_other_before_the_declarations() {
        let (dir, repo) = staged_modules_that_use_each_other();
        let server = ScriptedModel::new(DECLARATIONS_FIRST, "feat: change something").server();
        let out = TempDir::new().unwrap();
        let check = compiles_with_rustc(&out);
        split(&repo, &args(true, Some(&check)), &server)
            .await
            .unwrap();
        assert_eq!(files_of_commit(dir.path(), "HEAD~3"), ["staging.rs"]);
        assert_eq!(files_of_commit(dir.path(), "HEAD~2"), ["report.rs"]);
        assert_eq!(files_of_commit(dir.path(), "HEAD~1"), ["safe_text.rs"]);
        assert_eq!(files_of_commit(dir.path(), "HEAD"), ["main.rs"]);
        assert!(run(dir.path(), &["status", "--porcelain"]).is_empty());
    }

    #[tokio::test]
    async fn makes_the_file_then_the_declaration_then_the_use_and_the_compiler_passes_each() {
        let (dir, repo) = staged_use_of_a_new_module();
        let server = ScriptedModel::new(USE_FIRST, "feat: change something").server();
        let out = TempDir::new().unwrap();
        let check = compiles_with_rustc(&out);
        split(&repo, &args(true, Some(&check)), &server)
            .await
            .unwrap();
        assert_eq!(files_of_commit(dir.path(), "HEAD~2"), ["safe_text.rs"]);
        assert_eq!(files_of_commit(dir.path(), "HEAD~1"), ["main.rs"]);
        assert_eq!(files_of_commit(dir.path(), "HEAD"), ["report.rs"]);
        assert!(run(dir.path(), &["status", "--porcelain"]).is_empty());
    }

    #[tokio::test]
    async fn makes_the_file_then_the_declaration_then_the_use_and_every_commit_passes() {
        let (dir, repo) = staged_new_module();
        let server = ScriptedModel::new(MODULE_LAST, "feat: change something").server();
        split(
            &repo,
            &args(true, Some(NEEDS_FILE_AND_DECLARATION)),
            &server,
        )
        .await
        .unwrap();
        assert_eq!(files_of_commit(dir.path(), "HEAD~3"), ["safe_text.rs"]);
        assert_eq!(files_of_commit(dir.path(), "HEAD~2"), ["main.rs"]);
        assert_eq!(files_of_commit(dir.path(), "HEAD~1"), ["report.rs"]);
        assert_eq!(files_of_commit(dir.path(), "HEAD"), ["README.md"]);
        assert!(run(dir.path(), &["status", "--porcelain"]).is_empty());
    }

    #[tokio::test]
    async fn leaves_the_index_at_head_after_a_split_of_tracked_changes() {
        let (dir, repo) = tracked_two_places();
        let server = ScriptedModel::new(TWO_COMMITS, "feat: change").server();
        split(&repo, &args(true, None), &server).await.unwrap();
        assert!(run(dir.path(), &["diff", "--cached", "--name-only"]).is_empty());
        assert!(run(dir.path(), &["status", "--porcelain"]).is_empty());
        let first = run(dir.path(), &["show", "HEAD~1:lib.txt"]);
        assert!(first.contains("two\nand a half\n") && !first.contains("thirty-seven"));
    }

    /// A pre-commit hook that changes what's committed, as a formatter that stages
    /// its work does.
    fn hook_that_rewrites(dir: &Path) {
        let hooks = dir.join("hooks");
        fs::create_dir(&hooks).unwrap();
        let script = "#!/bin/sh\n\
                      blob=$(echo formatted | git hash-object -w --stdin)\n\
                      git update-index --add --cacheinfo 100644,$blob,formatted.txt\n";
        write(&hooks, "pre-commit", script);
        let executable = std::os::unix::fs::PermissionsExt::from_mode(0o755);
        fs::set_permissions(hooks.join("pre-commit"), executable).unwrap();
        run(dir, &["config", "core.hooksPath", "hooks"]);
    }

    #[tokio::test]
    async fn goes_on_when_a_hook_changes_a_commit() {
        for check in [None, Some("true")] {
            let (dir, repo) = staged_three_parts();
            hook_that_rewrites(dir.path());
            let server = ScriptedModel::new(DOCS_USES_DEFS, "feat: change").server();
            split(&repo, &args(true, check), &server)
                .await
                .unwrap_or_else(|error| panic!("{check:?}: {error:#}"));
            assert_eq!(
                run(dir.path(), &["rev-list", "--count", "HEAD~3..HEAD"]).trim(),
                "3",
                "{check:?}"
            );
        }
    }

    /// Runs `commit_each` on two-commit changes with scripted decisions, and returns
    /// the outcome.
    async fn commit_with_decisions(
        repo: &Repo,
        args: &SplitArgs,
        decisions: Vec<Decision>,
    ) -> Result<Outcome> {
        let server = ScriptedModel::new(TWO_COMMITS, "feat: change").server();
        commit_with_server(repo, args, decisions, &server).await
    }

    #[tokio::test]
    async fn goes_on_after_a_skip_with_a_commit_that_no_longer_holds_what_was_planned() {
        let (dir, repo) = tracked_two_places();
        run(dir.path(), &["add", "--all"]);
        let outcome = commit_with_decisions(
            &repo,
            &args(true, None),
            vec![Decision::Skip, Decision::Commit("feat: second".to_owned())],
        )
        .await
        .unwrap();
        assert_eq!(
            (outcome.made, outcome.skipped, outcome.stopped),
            (1, 1, false)
        );
        let committed = run(dir.path(), &["show", "HEAD:lib.txt"]);
        assert!(committed.contains("thirty-seven") && !committed.contains("and a half"));
    }

    #[tokio::test]
    async fn stops_when_the_user_stops_and_keeps_what_it_made() {
        let (dir, repo) = tracked_two_places();
        run(dir.path(), &["add", "--all"]);
        let outcome = commit_with_decisions(
            &repo,
            &args(true, None),
            vec![Decision::Commit("feat: first".to_owned()), Decision::Stop],
        )
        .await
        .unwrap();
        assert_eq!(
            (outcome.made, outcome.skipped, outcome.stopped),
            (1, 0, true)
        );
        assert_eq!(
            run(dir.path(), &["log", "-1", "--format=%s"]).trim(),
            "feat: first"
        );
    }

    #[tokio::test]
    async fn refuses_changes_with_unresolved_conflicts_before_asking_the_model() {
        let (dir, repo) = tracked_two_places();
        let blob = run(dir.path(), &["rev-parse", "HEAD:lib.txt"]);
        let mut child = std::process::Command::new("git")
            .current_dir(dir.path())
            .args(["update-index", "--index-info"])
            .stdin(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let unmerged = format!(
            "0 {} 0\tlib.txt\n100644 {} 2\tlib.txt\n",
            "0".repeat(40),
            blob.trim()
        );
        std::io::Write::write_all(child.stdin.as_mut().unwrap(), unmerged.as_bytes()).unwrap();
        assert!(child.wait().unwrap().success());
        let error = changes_to_split(&repo, &args(true, None), &Config::default())
            .err()
            .unwrap();
        assert!(
            format!("{error:#}").contains("unresolved conflicts"),
            "{error:#}"
        );
    }

    #[test]
    fn all_leaves_a_hidden_pointer_staged_at_the_commit_the_user_staged() {
        let (dir, repo, _library, moved) = with_submodule();
        run(dir.path(), &["config", "diff.ignoreSubmodules", "all"]);
        let in_head = run(dir.path(), &["rev-parse", "HEAD:library"]);
        crate::git::test_support::move_pointer(dir.path(), &moved);
        run(dir.path(), &["add", "library"]);
        run(
            &dir.path().join("library"),
            &["checkout", "-q", in_head.trim()],
        );
        write(dir.path(), "notes.txt", "new\n");
        let with_all = SplitArgs {
            all: true,
            ..args(true, None)
        };

        let work = changes_to_split(&repo, &with_all, &Config::default()).unwrap();
        assert!(work.is_some());
        assert_eq!(run(dir.path(), &["rev-parse", ":library"]).trim(), moved);
    }

    #[tokio::test]
    async fn has_nothing_to_split_when_only_a_submodule_is_dirty() {
        let (dir, repo, _library, _) = with_submodule();
        write(&dir.path().join("library"), "loose.txt", "x\n");
        let work = changes_to_split(&repo, &args(true, None), &Config::default()).unwrap();
        assert!(work.is_none());
    }

    /// The staged paths, as git lists them.
    fn staged(dir: &Path) -> Vec<String> {
        run(dir, &["diff", "--cached", "--name-only", "-z"])
            .split('\0')
            .filter(|name| !name.is_empty())
            .map(str::to_owned)
            .collect()
    }

    /// Runs the commits of `server`'s plan with scripted decisions, and returns the outcome.
    async fn commit_with_server(
        repo: &Repo,
        args: &SplitArgs,
        decisions: Vec<Decision>,
        server: &FakeServer<'_>,
    ) -> Result<Outcome> {
        let checked = commit_with_checks(repo, args, decisions, server, OnSecrets::Reject).await;
        checked.map(|(outcome, _)| outcome)
    }

    /// Runs the commits of `server`'s plan with scripted decisions, with the secret checks set to
    /// `on_secrets`, and returns the outcome and the run's checks.
    async fn commit_with_checks(
        repo: &Repo,
        args: &SplitArgs,
        decisions: Vec<Decision>,
        server: &FakeServer<'_>,
        on_secrets: OnSecrets,
    ) -> Result<(Outcome, Checks)> {
        let config = Config {
            on_secrets,
            ..Config::default()
        };
        let work = changes_to_split(repo, args, &config)?.expect("changes to split");
        let units = split::describe(&work.files, 100_000)?.units;
        let model = configured(100_000);
        let splitter = Splitter {
            repo,
            config: &config,
            args,
            work: &work,
            units: &units,
            server,
            model: &model,
            person: &ScriptedPerson::away(),
        };
        let conversation = [Message::system(prompt::SPLIT_PROMPT)];
        let plan = splitter.new_plan(&conversation).await?;
        let prepared = splitter.prepare_commits(&plan).await?;
        let index = repo.with_index(repo.git_path("test-split-index")?);
        let decisions = RefCell::new(decisions.into_iter());
        let mut checks = Checks::new(config.on_secrets);
        let outcome = splitter
            .commit_each(
                &prepared,
                &index,
                &mut checks,
                async |_: String, _: &[Message], _: Option<Kind>| {
                    Ok(decisions.borrow_mut().next().expect("a decision"))
                },
            )
            .await?;
        Ok((outcome, checks))
    }

    /// Each commit's check lists the secret its message adds, though the commit before it had
    /// the same one, and the push leaves out what the commits' checks found.
    #[tokio::test]
    async fn lists_the_secret_of_each_commits_message_and_the_push_leaves_them_out() {
        let (dir, repo) = isolated_repo();
        write(dir.path(), "a.txt", "a\n");
        write(dir.path(), "b.txt", "b\n");
        run(dir.path(), &["add", "--all"]);
        run(dir.path(), &["commit", "-q", "-m", "add both"]);
        write(dir.path(), "a.txt", "a2\n");
        write(dir.path(), "b.txt", "b2\n");
        run(dir.path(), &["add", "--all"]);
        let typed = format!("feat: change\n\naws {}", aws_key());
        let decisions = vec![Decision::Commit(typed.clone()), Decision::Commit(typed)];
        let server = ScriptedModel::new(TWO_COMMITS, "feat: change").server();

        let said = ui::test_support::listen();
        let (outcome, checks) = commit_with_checks(
            &repo,
            &args(true, None),
            decisions,
            &server,
            OnSecrets::Warn,
        )
        .await
        .unwrap();

        let listed = "committing what look like secrets:\n   message  AWS access key";
        assert_eq!(said.warnings(), [listed, listed]);
        drop(said);
        assert_eq!(outcome.made, 2);
        assert_eq!(push_warnings(&repo, &checks), Vec::<String>::new());
        assert_eq!(push_warnings(&repo, &Checks::new(OnSecrets::Warn)).len(), 1);
    }

    /// A skipped commit's check found nothing in a commit, so the push lists an older commit's
    /// copy of the secret it held.
    #[tokio::test]
    async fn lists_at_the_push_an_older_commits_secret_whose_commit_was_skipped() {
        let (dir, repo) = isolated_repo();
        let key = format!("aws {}\n", aws_key());
        write(dir.path(), "a.env", &key);
        write(dir.path(), "b.txt", "b\n");
        run(dir.path(), &["add", "--all"]);
        run(dir.path(), &["commit", "-q", "-m", "add the settings"]);
        let older = short_head(dir.path());
        write(dir.path(), "a.env", "plain\n");
        run(dir.path(), &["commit", "-q", "-am", "take the key out"]);
        write(dir.path(), "a.env", &key);
        write(dir.path(), "b.txt", "b2\n");
        run(dir.path(), &["add", "--all"]);
        let decisions = vec![Decision::Skip, Decision::Commit("feat: b".to_owned())];
        let server = ScriptedModel::new(TWO_COMMITS, "feat: change").server();

        let (outcome, checks) = commit_with_checks(
            &repo,
            &args(true, None),
            decisions,
            &server,
            OnSecrets::Warn,
        )
        .await
        .unwrap();

        assert_eq!((outcome.made, outcome.skipped), (1, 1));
        let shown = format!(
            "pushing commits that add what look like secrets:\n   commit {older} a.env:1  AWS \
             access key"
        );
        assert_eq!(push_warnings(&repo, &checks), [shown]);
    }

    fn commit_all() -> Vec<Decision> {
        vec![
            Decision::Commit("feat: first".to_owned()),
            Decision::Commit("feat: second".to_owned()),
        ]
    }

    #[tokio::test]
    async fn keeps_a_file_staged_during_the_wait_for_a_plan_or_a_message() {
        for during_plan in [true, false] {
            let (dir, repo) = tracked_two_places();
            let stage = || {
                write(dir.path(), "other.txt", "other\n");
                run(dir.path(), &["add", "other.txt"]);
            };
            let scripted = ScriptedModel::new(TWO_COMMITS, "feat: change");
            let server = if during_plan {
                scripted.during_plan(stage)
            } else {
                scripted.during_message(stage)
            }
            .server();
            split(&repo, &args(true, None), &server).await.unwrap();
            assert_eq!(staged(dir.path()), ["other.txt"], "plan: {during_plan}");
            let in_head = run(dir.path(), &["show", "HEAD:lib.txt"]);
            assert!(in_head.contains("thirty-seven") && in_head.contains("and a half"));
            assert_eq!(
                fs::read_to_string(dir.path().join("lib.txt")).unwrap(),
                in_head
            );
        }
    }

    #[tokio::test]
    async fn keeps_a_selection_staged_in_another_file() {
        let (dir, repo) = tracked_two_places();
        write(dir.path(), "notes.txt", "one\n");
        run(dir.path(), &["add", "notes.txt"]);
        run(dir.path(), &["commit", "-q", "-m", "add notes"]);
        let stage = || {
            write(dir.path(), "notes.txt", "one\nstaged\n");
            run(dir.path(), &["add", "notes.txt"]);
            write(dir.path(), "notes.txt", "one\nstaged\nnot staged\n");
        };
        let server = ScriptedModel::new(TWO_COMMITS, "feat: change")
            .during_plan(stage)
            .server();
        split(&repo, &args(true, None), &server).await.unwrap();
        assert_eq!(run(dir.path(), &["show", ":notes.txt"]), "one\nstaged\n");
        assert_eq!(
            fs::read_to_string(dir.path().join("notes.txt")).unwrap(),
            "one\nstaged\nnot staged\n"
        );
    }

    #[tokio::test]
    async fn unstages_and_reports_another_hunk_of_a_file_the_commit_touches() {
        let (dir, repo) = tracked_two_places();
        let in_work_tree = fs::read_to_string(dir.path().join("lib.txt")).unwrap();
        let stage = || {
            let other = numbered_lines(40).replace("line 20\n", "twenty\n");
            write(dir.path(), "lib.txt", &other);
            run(dir.path(), &["add", "lib.txt"]);
            write(dir.path(), "lib.txt", &in_work_tree);
        };
        let server = ScriptedModel::new(TWO_COMMITS, "feat: change")
            .during_plan(stage)
            .server();
        let outcome = commit_with_server(&repo, &args(true, None), commit_all(), &server)
            .await
            .unwrap();
        assert_eq!(outcome.unstaged, ["lib.txt"]);
        assert_eq!(staged(dir.path()), Vec::<String>::new());
        assert_eq!(
            fs::read_to_string(dir.path().join("lib.txt")).unwrap(),
            in_work_tree
        );
    }

    #[tokio::test]
    async fn says_nothing_when_what_was_staged_is_what_the_commit_holds() {
        let (dir, repo) = isolated_repo();
        write(dir.path(), "a.txt", "a\n");
        write(dir.path(), "b.txt", "b\n");
        run(dir.path(), &["add", "--all"]);
        run(dir.path(), &["commit", "-q", "-m", "add both"]);
        write(dir.path(), "a.txt", "a2\n");
        write(dir.path(), "b.txt", "b2\n");
        let stage = || {
            run(dir.path(), &["add", "a.txt"]);
        };
        let server = ScriptedModel::new(TWO_COMMITS, "feat: change")
            .during_plan(stage)
            .server();
        let outcome = commit_with_server(&repo, &args(true, None), commit_all(), &server)
            .await
            .unwrap();
        assert_eq!(outcome.made, 2);
        assert_eq!(outcome.unstaged, Vec::<String>::new());
        assert_eq!(staged(dir.path()), Vec::<String>::new());
    }

    #[tokio::test]
    async fn keeps_an_intent_to_add_entry_and_a_rename_outside_the_commits() {
        let (dir, repo) = tracked_two_places();
        write(dir.path(), "old.txt", "stays the same\n");
        run(dir.path(), &["add", "old.txt"]);
        run(dir.path(), &["commit", "-q", "-m", "add old"]);
        let stage = || {
            write(dir.path(), "new.txt", "new\n");
            run(dir.path(), &["add", "-N", "new.txt"]);
            run(dir.path(), &["mv", "old.txt", "moved.txt"]);
        };
        let server = ScriptedModel::new(TWO_COMMITS, "feat: change")
            .during_plan(stage)
            .server();
        split(&repo, &args(true, None), &server).await.unwrap();
        let status = run(dir.path(), &["status", "--porcelain"]);
        assert!(status.contains(" A new.txt"), "{status}");
        assert!(status.contains("R  old.txt -> moved.txt"), "{status}");
    }

    #[tokio::test]
    async fn resets_both_paths_of_a_rename_inside_a_commit() {
        let (dir, repo) = tracked_two_places();
        write(dir.path(), "old.txt", "stays the same\n");
        run(dir.path(), &["add", "old.txt"]);
        run(dir.path(), &["commit", "-q", "-m", "add old"]);
        fs::rename(dir.path().join("old.txt"), dir.path().join("moved.txt")).unwrap();
        run(dir.path(), &["add", "-N", "moved.txt"]);
        let server = ScriptedModel::new(TWO_COMMITS, "feat: change").server();
        split(&repo, &args(true, None), &server).await.unwrap();
        assert_eq!(run(dir.path(), &["status", "--porcelain"]), "");
        assert_eq!(
            run(dir.path(), &["show", "HEAD:moved.txt"]),
            "stays the same\n"
        );
    }

    #[tokio::test]
    async fn reads_the_names_of_a_commit_literally() {
        let (dir, repo) = isolated_repo();
        let names = ["a*.txt", "blå bær.txt", ":colon.txt"];
        for name in names {
            write(dir.path(), name, "one\n");
        }
        write(dir.path(), "a1.txt", "one\n");
        run(dir.path(), &["add", "--all"]);
        run(dir.path(), &["commit", "-q", "-m", "add them"]);
        for name in names {
            write(dir.path(), name, "two\n");
        }
        let stage = || {
            write(dir.path(), "a1.txt", "two\n");
            run(dir.path(), &["add", "a1.txt"]);
        };
        let server = ScriptedModel::new(TWO_COMMITS, "feat: change")
            .during_plan(stage)
            .server();
        split(&repo, &args(true, None), &server).await.unwrap();
        assert_eq!(staged(dir.path()), ["a1.txt"]);
        for name in names {
            assert_eq!(
                run(dir.path(), &["show", &format!("HEAD:./{name}")]),
                "two\n"
            );
        }
    }

    /// A pre-commit hook that lets the first commit through and rejects the next.
    fn hook_that_rejects_the_second_commit(dir: &Path) {
        let hooks = dir.join("hooks");
        fs::create_dir(&hooks).unwrap();
        let script = "#!/bin/sh\n\
                      test -f .git/hook-ran && exit 1\n\
                      touch .git/hook-ran\n";
        write(&hooks, "pre-commit", script);
        let executable = std::os::unix::fs::PermissionsExt::from_mode(0o755);
        fs::set_permissions(hooks.join("pre-commit"), executable).unwrap();
        run(dir, &["config", "core.hooksPath", "hooks"]);
    }

    #[tokio::test]
    async fn keeps_what_is_staged_when_a_hook_rejects_a_commit() {
        let (dir, repo) = tracked_two_places();
        hook_that_rejects_the_second_commit(dir.path());
        let stage = || {
            write(dir.path(), "other.txt", "other\n");
            run(dir.path(), &["add", "other.txt"]);
        };
        let server = ScriptedModel::new(TWO_COMMITS, "feat: change")
            .during_plan(stage)
            .server();
        let error = commit_with_server(&repo, &args(true, None), commit_all(), &server)
            .await
            .map(|_| ())
            .unwrap_err();
        assert!(
            format!("{error:#}").contains("git commit failed"),
            "{error:#}"
        );
        assert_eq!(staged(dir.path()), ["other.txt"]);
    }

    #[tokio::test]
    async fn keeps_what_is_staged_when_head_moves() {
        let (dir, repo) = tracked_two_places();
        let during = || {
            write(dir.path(), "other.txt", "other\n");
            run(dir.path(), &["add", "other.txt"]);
            run(
                dir.path(),
                &["commit", "-q", "--allow-empty", "-m", "elsewhere", "--only"],
            );
        };
        let server = ScriptedModel::new(TWO_COMMITS, "feat: change")
            .during_message(during)
            .server();
        let error = commit_with_server(&repo, &args(true, None), commit_all(), &server)
            .await
            .map(|_| ())
            .unwrap_err();
        assert!(error.to_string().contains("HEAD moved"), "{error:#}");
        assert_eq!(staged(dir.path()), ["other.txt"]);
    }

    #[tokio::test]
    async fn keeps_what_is_staged_when_a_commit_is_skipped_or_the_split_stops() {
        for decisions in [
            vec![Decision::Skip, Decision::Skip],
            vec![Decision::Stop],
            vec![Decision::Commit("feat: first".to_owned()), Decision::Stop],
        ] {
            let (dir, repo) = tracked_two_places();
            let stage = || {
                write(dir.path(), "other.txt", "other\n");
                run(dir.path(), &["add", "other.txt"]);
            };
            let server = ScriptedModel::new(TWO_COMMITS, "feat: change")
                .during_plan(stage)
                .server();
            commit_with_server(&repo, &args(true, None), decisions, &server)
                .await
                .unwrap();
            assert_eq!(staged(dir.path()), ["other.txt"]);
        }
    }

    #[tokio::test]
    async fn a_later_commit_doesnt_undo_what_a_hook_did() {
        let (dir, repo) = staged_three_parts();
        hook_that_rewrites(dir.path());
        let server = ScriptedModel::new(DOCS_USES_DEFS, "feat: change").server();
        split(&repo, &args(true, None), &server).await.unwrap();
        assert_eq!(staged(dir.path()), Vec::<String>::new());

        let (dir, repo) = tracked_two_places();
        hook_that_rewrites(dir.path());
        let server = ScriptedModel::new(TWO_COMMITS, "feat: change").server();
        split(&repo, &args(true, None), &server).await.unwrap();
        assert_eq!(staged(dir.path()), Vec::<String>::new());
        assert_eq!(
            run(dir.path(), &["show", "HEAD:formatted.txt"]),
            "formatted\n"
        );
    }

    #[tokio::test]
    async fn keeps_the_rest_of_staged_changes_staged_when_a_hook_changes_a_commit() {
        let (dir, repo) = staged_three_parts();
        hook_that_rewrites(dir.path());
        let server = ScriptedModel::new(DOCS_USES_DEFS, "feat: change").server();
        let decisions = vec![Decision::Commit("feat: first".to_owned()), Decision::Stop];
        commit_with_server(&repo, &args(true, None), decisions, &server)
            .await
            .unwrap();
        let left = staged(dir.path());
        assert!(!left.contains(&"formatted.txt".to_owned()), "{left:?}");
        assert_eq!(left.len(), 2, "{left:?}");
    }

    /// A pre-commit hook that rewrites line 20 of lib.txt in the commit, the first time only.
    fn hook_that_formats_once(dir: &Path) {
        let hooks = dir.join("hooks");
        fs::create_dir(&hooks).unwrap();
        let script = "#!/bin/sh\n\
                      test -f .git/formatted && exit 0\n\
                      touch .git/formatted\n\
                      blob=$(git show :lib.txt | sed 's/^line 20$/formatted 20/' | \
                      git hash-object -w --stdin)\n\
                      git update-index --cacheinfo 100644,$blob,lib.txt\n";
        write(&hooks, "pre-commit", script);
        let executable = std::os::unix::fs::PermissionsExt::from_mode(0o755);
        fs::set_permissions(hooks.join("pre-commit"), executable).unwrap();
        run(dir, &["config", "core.hooksPath", "hooks"]);
    }

    #[tokio::test]
    async fn keeps_a_later_commit_of_a_file_a_hook_formatted_from_being_undone() {
        let (dir, repo) = tracked_two_places();
        run(dir.path(), &["add", "--all"]);
        hook_that_formats_once(dir.path());
        let server = ScriptedModel::new(TWO_COMMITS, "feat: change").server();
        let outcome = commit_with_server(&repo, &args(true, None), commit_all(), &server)
            .await
            .unwrap();
        assert_eq!(outcome.made, 2);
        assert_eq!(outcome.changed_by_hooks, ["lib.txt"]);
        let in_head = run(dir.path(), &["show", "HEAD:lib.txt"]);
        assert!(in_head.contains("formatted 20") && in_head.contains("thirty-seven"));
        assert_eq!(staged(dir.path()), Vec::<String>::new());
    }

    #[test]
    fn finds_what_the_user_staged_that_the_commit_doesnt_hold() {
        let names = |list: &[&str]| -> Vec<String> { list.iter().map(|n| n.to_string()).collect() };
        assert_eq!(
            staged_something_else(
                &names(&["same.txt", "other.txt", "untouched.txt"]),
                &names(&["same.txt", "other.txt"]),
                &names(&["other.txt", "untouched.txt"]),
            ),
            ["other.txt"]
        );
        assert!(staged_something_else(&[], &names(&["a"]), &names(&["a"])).is_empty());
    }

    #[test]
    fn tells_what_is_left_after_a_split() {
        let outcome = |skipped, stopped| Outcome {
            made: 1,
            skipped,
            stopped,
            unstaged: Vec::new(),
            changed_by_hooks: Vec::new(),
        };
        assert_eq!(Left::after(&outcome(1, false), true), Left::NotCommitted);
        assert_eq!(Left::after(&outcome(0, true), false), Left::NotCommitted);
        assert_eq!(
            Left::after(&outcome(0, false), true),
            Left::ChangedMeanwhile
        );
        assert_eq!(Left::after(&outcome(0, false), false), Left::Missing);
    }

    #[tokio::test]
    async fn refuses_conflicts_before_all_can_mark_them_resolved() {
        let (dir, repo) = tracked_two_places();
        run(dir.path(), &["checkout", "-q", "--", "lib.txt"]);
        let stash_change = || write(dir.path(), "lib.txt", "stashed\n");
        stash_change();
        run(dir.path(), &["stash", "-q"]);
        write(dir.path(), "lib.txt", "theirs\n");
        run(dir.path(), &["commit", "-q", "-a", "-m", "theirs"]);
        let popped = std::process::Command::new("git")
            .current_dir(dir.path())
            .args(["stash", "pop", "-q"])
            .output()
            .unwrap();
        assert!(!popped.status.success());
        let mut with_all = args(true, None);
        with_all.all = true;
        let error = changes_to_split(&repo, &with_all, &Config::default())
            .map(|_| ())
            .unwrap_err();
        assert!(
            format!("{error:#}").starts_with("1 file has unresolved conflicts"),
            "{error:#}"
        );
        assert_eq!(repo.unmerged_paths().unwrap(), ["lib.txt"]);
    }
}
