//! Talking to the model: choosing it and the context to fit into, keeping room in that
//! context for the reply, fitting the changes in, building the conversation, sending it,
//! cleaning up the reply, and telling the user what was sent.

mod budget;
mod exchange;
pub mod fit;
mod messages;
pub mod models;
mod reply;
mod report;

pub use budget::{Budget, tokens_in};
pub use exchange::{Discussant, commit_message, connect, discuss, generate_message};
pub use messages::{
    Fit, asks, describe_changes, initial_messages, notes, notes_bytes, question_bytes,
    refine_messages, with_commits,
};
pub use reply::separated;
pub use report::{report_fit, report_model};

/// What tests elsewhere build a conversation from: changes, their diff, a model, and a
/// person to discuss with.
#[cfg(test)]
pub mod test_support {
    pub use super::exchange::test_support::{Heard, ScriptedPerson};
    pub use super::messages::test_support::{changes, diff};
    pub use super::models::test_support::configured;
}
