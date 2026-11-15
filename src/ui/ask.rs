//! The prompts drawn with `inquire`: the settings menu's, and editing a line in place. `inquire`
//! draws them itself, past `ui`'s gate, so every text they show is a [`Label`], which only
//! `safe_text` makes, or a number.

use crate::safe_text::Label;
use anyhow::Result;
use inquire::validator::{CustomTypeValidator, StringValidator, Validation};
use inquire::{
    Confirm, CustomType, CustomUserError, InquireError, Password, PasswordDisplayMode, Select, Text,
};
use std::process;
use std::str::FromStr;

/// The numbers [`number`] asks for, which show as digits.
pub trait Number: Clone + FromStr + ToString + sealed::Sealed + 'static {}

impl Number for usize {}
impl Number for u64 {}
impl Number for f32 {}

mod sealed {
    pub trait Sealed {}
    impl Sealed for usize {}
    impl Sealed for u64 {}
    impl Sealed for f32 {}
}

/// The answer to a prompt, or `None` if the user pressed Esc. Ctrl-C quits at once, as it does
/// elsewhere, and loses nothing: the menu saves each change as it is made, and a branch is made
/// only once its name is accepted.
fn answer<T>(result: Result<Option<T>, InquireError>) -> Result<Option<T>> {
    match result {
        Err(InquireError::OperationInterrupted) => process::exit(130),
        result => Ok(result?),
    }
}

/// A check of what the user types: it accepts the values for which `valid` holds and shows
/// `error` for the others. [`text`] and [`number`] take only this, so a validator's message is a
/// [`Label`] too.
pub struct Accept<T: ?Sized> {
    valid: fn(&T) -> bool,
    error: Label,
}

/// Accepts the values for which `valid` holds, and shows `error` for the others.
pub fn accept<T: ?Sized>(valid: fn(&T) -> bool, error: Label) -> Accept<T> {
    Accept { valid, error }
}

impl<T: ?Sized> Accept<T> {
    fn judge(&self, value: &T) -> Validation {
        if (self.valid)(value) {
            Validation::Valid
        } else {
            Validation::Invalid(self.error.to_string().into())
        }
    }
}

impl<T: ?Sized> Clone for Accept<T> {
    fn clone(&self) -> Self {
        Self {
            valid: self.valid,
            error: self.error.clone(),
        }
    }
}

impl StringValidator for Accept<str> {
    fn validate(&self, input: &str) -> Result<Validation, CustomUserError> {
        Ok(self.judge(input))
    }
}

impl<T: Number> CustomTypeValidator<T> for Accept<T> {
    fn validate(&self, input: &T) -> Result<Validation, CustomUserError> {
        Ok(self.judge(input))
    }
}

/// The position of the option the user picks from `options`, with the cursor starting at `start`,
/// `page` of them shown at once, and `help` under them; `None` if they went back.
pub fn select(
    message: &Label,
    options: Vec<Label>,
    start: usize,
    page: usize,
    help: Option<&Label>,
) -> Result<Option<usize>> {
    let mut prompt = Select::new(message.as_str(), options)
        .with_starting_cursor(start)
        .with_page_size(page);
    if let Some(help) = help {
        prompt = prompt.with_help_message(help.as_str());
    }
    Ok(answer(prompt.raw_prompt_skippable())?.map(|choice| choice.index))
}

/// What the user types at `message`, starting from `initial`, once `validator` takes it; `None`
/// if they went back.
pub fn text(
    message: &Label,
    initial: Option<&Label>,
    validator: Accept<str>,
) -> Result<Option<String>> {
    let mut prompt = Text::new(message.as_str()).with_validator(validator);
    if let Some(initial) = initial {
        prompt = prompt.with_initial_value(initial.as_str());
    }
    answer(prompt.prompt_skippable())
}

/// Whether the user says yes to `question`, which `default` answers on Enter; `None` if they went
/// back.
pub fn confirm(question: &Label, default: bool) -> Result<Option<bool>> {
    answer(
        Confirm::new(question.as_str())
            .with_default(default)
            .prompt_skippable(),
    )
}

/// A secret the user types at `message`, masked, with `help` under it; `None` if they went back.
pub fn password(message: &Label, help: &Label) -> Result<Option<String>> {
    let prompt = Password::new(message.as_str())
        .without_confirmation()
        .with_display_mode(PasswordDisplayMode::Masked)
        .with_help_message(help.as_str());
    answer(prompt.prompt_skippable())
}

/// A number the user types at `message`, starting from `default`, with `help` under it, `error`
/// for what isn't a number, and `validator` for what is; `None` if they went back.
pub fn number<T: Number>(
    message: &Label,
    default: Option<T>,
    help: Option<&Label>,
    error: &Label,
    validator: Accept<T>,
) -> Result<Option<T>> {
    let mut prompt = CustomType::<T>::new(message.as_str())
        .with_error_message(error.as_str())
        .with_validator(validator);
    if let Some(default) = default {
        prompt = prompt.with_default(default);
    }
    if let Some(help) = help {
        prompt = prompt.with_help_message(help.as_str());
    }
    answer(prompt.prompt_skippable())
}

/// Lets the user edit `text` in place on one line. Returns `None` if they emptied it or pressed
/// Esc.
pub fn edit_line(label: &Label, text: &Label) -> Result<Option<String>> {
    let prompt = Text::new(label.as_str()).with_initial_value(text.as_str());
    let edited = answer(prompt.prompt_skippable())?;
    Ok(edited
        .map(|edited| edited.trim().to_owned())
        .filter(|edited| !edited.is_empty()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::safe_text::label;

    /// A validator from `accept` takes what `valid` holds for, and shows its label for the rest.
    #[test]
    fn accepts_valid_values_and_shows_the_label_for_the_rest() {
        let positive = accept(
            |number: &u64| *number > 0,
            label("Use a\na positive number"),
        );
        assert!(matches!(
            CustomTypeValidator::validate(&positive, &1),
            Ok(Validation::Valid)
        ));
        let Ok(Validation::Invalid(error)) = CustomTypeValidator::validate(&positive, &0) else {
            panic!("0 isn't positive");
        };
        let shown = inquire::validator::ErrorMessage::Custom("Use a\\na positive number".into());
        assert_eq!(error, shown);

        let named = accept(|text: &str| !text.trim().is_empty(), label("Type a name"));
        assert!(matches!(
            StringValidator::validate(&named.clone(), "x"),
            Ok(Validation::Valid)
        ));
        let Ok(Validation::Invalid(error)) = StringValidator::validate(&named, " ") else {
            panic!("a blank isn't a name");
        };
        assert_eq!(
            error,
            inquire::validator::ErrorMessage::Custom("Type a name".into())
        );
    }
}
