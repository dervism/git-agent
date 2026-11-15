//! Showing a proposal, and revising it until the user accepts it or quits.

use super::{Action, Person, Review, Told, ask_action};
use crate::conversation::models::Model;
use crate::conversation::{generate_message, refine_messages};
use crate::server::{Message, ModelServer};
use anyhow::Result;

const SUBJECT_LIMIT: usize = 72;

/// Shows `person` the proposal `text` under the review's heading, and warns them about a first
/// line longer than is conventional.
pub fn show_proposal<T>(review: &Review<T>, text: &str, person: &dyn Person) -> Result<()> {
    let heading = review.heading;
    person.tell(Told::Proposal { heading, text })?;
    let first_len = text.lines().next().unwrap_or_default().chars().count();
    if first_len > SUBJECT_LIMIT {
        person.warn(format!(
            "the {} is {first_len} characters; {SUBJECT_LIMIT} or fewer is conventional",
            review.first_line
        ))?;
    }
    Ok(())
}

/// Where new versions of a proposal come from: the model, asked with `conversation`, whose
/// replies `clean` checks and tidies, and the person's own changes in `edit`.
pub struct Revisions<'a, S, E, C> {
    pub server: &'a S,
    pub model: &'a Model,
    pub conversation: &'a [Message],
    pub edit: E,
    pub clean: C,
}

impl<S, E, C> Revisions<'_, S, E, C>
where
    S: ModelServer,
    C: Fn(String) -> Result<String>,
{
    async fn regenerated(&self) -> Result<String> {
        generate_message(self.server, self.model, self.conversation)
            .await
            .and_then(&self.clean)
    }

    async fn refined(&self, text: &str, feedback: &str, what: &str) -> Result<String> {
        let refined = refine_messages(self.conversation, text, feedback, what);
        generate_message(self.server, self.model, &refined)
            .await
            .and_then(&self.clean)
    }
}

/// Lets `person` review `text` until they accept or quit it, revising it as they ask.
/// Returns the accept choice and the final text, or `None` on quit.
pub async fn revise<T, S, E, C>(
    review: &Review<T>,
    mut text: String,
    revisions: Revisions<'_, S, E, C>,
    person: &dyn Person,
) -> Result<Option<(T, String)>>
where
    T: Copy + PartialEq,
    S: ModelServer,
    E: Fn(&str) -> Result<Option<String>>,
    C: Fn(String) -> Result<String>,
{
    loop {
        let revised = match ask_action(review, person)? {
            Action::Accept(choice) => return Ok(Some((choice, text))),
            Action::Quit => return Ok(None),
            Action::Edit => (revisions.edit)(&text),
            Action::Regenerate => revisions.regenerated().await.map(Some),
            Action::Refine(feedback) => revisions
                .refined(&text, &feedback, review.what)
                .await
                .map(Some),
        };
        // A failed edit or generation keeps the current text so the review can go on.
        match revised {
            Ok(Some(revised)) => text = revised,
            Ok(None) => person.warn(format!(
                "the edited {} was empty; keeping the previous one",
                review.noun
            ))?,
            Err(err) => person.tell(Told::Error(&err))?,
        }
        show_proposal(review, &text, person)?;
    }
}

#[cfg(test)]
mod tests {
    use super::super::test_support::{Heard, REVIEW, declining_with};
    use super::*;
    use crate::conversation::test_support::{ScriptedPerson, configured};
    use crate::server::Role;
    use crate::server::test_support::FakeServer;
    use anyhow::anyhow;
    use std::cell::Cell;

    /// A proposal is shown to the person under the review's heading, and a first line longer than
    /// is conventional is a warning to them.
    #[test]
    fn shows_the_person_the_proposal_and_warns_about_a_long_first_line() {
        let person = ScriptedPerson::away();
        let long = "x".repeat(SUBJECT_LIMIT + 1);

        show_proposal(&REVIEW, "a short title", &person).unwrap();
        show_proposal(&REVIEW, &long, &person).unwrap();

        let shown = |text: &str| Heard::Shown {
            heading: REVIEW.heading.to_owned(),
            text: text.to_owned(),
        };
        let warned = format!(
            "the title is {} characters; {SUBJECT_LIMIT} or fewer is conventional",
            SUBJECT_LIMIT + 1
        );
        let heard = [shown("a short title"), shown(&long), Heard::Warning(warned)];
        assert_eq!(person.heard(), heard);
    }

    /// The first line counts in characters, not bytes, and only a first line longer than the
    /// limit is a warning.
    #[test]
    fn warns_only_about_a_first_line_longer_than_the_limit_in_characters() {
        let body = "x".repeat(SUBJECT_LIMIT * 2);
        for (text, warned) in [
            ("x".repeat(SUBJECT_LIMIT), false),
            ("ø".repeat(SUBJECT_LIMIT), false),
            ("ø".repeat(SUBJECT_LIMIT + 1), true),
            (format!("a short title\n\n{body}"), false),
        ] {
            let person = ScriptedPerson::away();
            show_proposal(&REVIEW, &text, &person).unwrap();
            let warnings = person.heard().into_iter();
            let warnings = warnings.filter(|heard| matches!(heard, Heard::Warning(_)));
            assert_eq!(warnings.count(), usize::from(warned), "{text:?}");
        }
    }

    /// Runs a review of "draft" that `person` types through, with a model whose replies are
    /// numbered versions, or fail if `failing`, and an editor that adds ", edited" or fails
    /// as `edits` says in turn.
    async fn reviewed(
        person: &ScriptedPerson,
        server: &FakeServer<'_>,
        edits: &[Option<bool>],
    ) -> Option<(u8, String)> {
        reviewed_at(&REVIEW, person, server, edits).await
    }

    /// [`reviewed`], at `review`.
    async fn reviewed_at(
        review: &Review<u8>,
        person: &ScriptedPerson,
        server: &FakeServer<'_>,
        edits: &[Option<bool>],
    ) -> Option<(u8, String)> {
        let edited = Cell::new(0);
        let revisions = Revisions {
            server,
            model: &configured(100_000),
            conversation: &[Message::user("write it")],
            edit: |text: &str| {
                let turn = edited.replace(edited.get() + 1);
                match edits[turn] {
                    Some(true) => Ok(Some(format!("{text}, edited"))),
                    Some(false) => Ok(None),
                    None => Err(anyhow!("the editor failed")),
                }
            },
            clean: |reply: String| Ok(format!("{reply}.")),
        };
        revise(review, "draft".to_owned(), revisions, person)
            .await
            .unwrap()
    }

    fn versions() -> FakeServer<'static> {
        let asked = Cell::new(0);
        FakeServer::answering(move |_| {
            asked.set(asked.get() + 1);
            Ok(format!("version {}", asked.get()))
        })
    }

    #[tokio::test(flavor = "current_thread")]
    async fn regenerates_refines_and_edits_until_the_person_accepts() {
        let person = ScriptedPerson::typing(&["r", "f shorter", "e", "d"]);
        let server = versions();

        let accepted = reviewed(&person, &server, &[Some(true)]).await;

        assert_eq!(accepted, Some((2, "version 2., edited".to_owned())));
        let sent = server.received.borrow();
        assert_eq!(sent.len(), 2);
        let refining = &sent[1];
        assert_eq!(
            (refining[1].role, refining[1].content.as_str()),
            (Role::Assistant, "version 1.")
        );
        assert!(refining[2].content.contains("feedback:\nshorter"));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn keeps_the_text_when_an_edit_is_empty_or_fails() {
        let person = ScriptedPerson::typing(&["e", "e", "c"]);

        let accepted = reviewed(&person, &versions(), &[Some(false), None]).await;

        assert_eq!(accepted, Some((1, "draft".to_owned())));
        let draft = Heard::Shown {
            heading: REVIEW.heading.to_owned(),
            text: "draft".to_owned(),
        };
        let heard = [
            Heard::Warning("the edited thing was empty; keeping the previous one".to_owned()),
            draft.clone(),
            Heard::Error("the editor failed".to_owned()),
            draft,
        ];
        assert_eq!(person.heard(), heard);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn keeps_the_text_when_the_model_fails() {
        let person = ScriptedPerson::typing(&["r", "f longer", "y"]);
        let server = FakeServer::answering(|_| Err(anyhow!("the server went away")));

        let accepted = reviewed(&person, &server, &[]).await;

        assert_eq!(accepted, Some((1, "draft".to_owned())));
        assert_eq!(server.received.borrow().len(), 2);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn quits_when_the_person_quits_or_input_ends() {
        for lines in [&["q"][..], &["e", "q"], &[]] {
            let person = ScriptedPerson::typing(lines);
            assert_eq!(reviewed(&person, &versions(), &[Some(true)]).await, None);
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn ends_with_the_choice_n_picks_and_the_text_as_it_stands() {
        for typed in ["n", "no"] {
            let person = ScriptedPerson::typing(&["r", typed, "c"]);

            let reviewed = reviewed_at(&declining_with(2), &person, &versions(), &[]).await;

            assert_eq!(reviewed, Some((2, "version 1.".to_owned())), "{typed:?}");
            assert_eq!(person.lines_left(), 1, "{typed:?}");
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn quits_on_n_and_no_when_the_review_has_no_choice_to_decline_with() {
        for typed in ["n", "no"] {
            let person = ScriptedPerson::typing(&["e", typed, "c"]);
            assert_eq!(reviewed(&person, &versions(), &[Some(true)]).await, None);
            assert_eq!(person.lines_left(), 1, "{typed:?}");
        }
    }
}
