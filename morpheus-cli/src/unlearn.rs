//! `morpheus unlearn` and `/unlearn`: forget one card.
//!
//! Deleting memory is deliberately narrow: an exact slug wins, a summary
//! substring is accepted only when it matches a single card, and ambiguity is
//! listed instead of guessed. Forgetting a card never touches the ledger, so a
//! verified Mark is still there and `learn --mark` can rebuild the card.

use crate::commands::CliError;
use morpheus_runtime::{Card, MorpheusEngine};

pub enum UnlearnTarget {
    /// The most recently created card.
    Last,
    /// A slug, or text that appears in exactly one summary.
    Reference(String),
}

pub enum UnlearnOutcome {
    Removed(Box<Card>),
    NoMatch(String),
    /// More than one card matched; nothing was deleted.
    Ambiguous(Vec<Card>),
}

pub fn unlearn(
    engine: &MorpheusEngine,
    target: &UnlearnTarget,
) -> Result<UnlearnOutcome, CliError> {
    match target {
        UnlearnTarget::Last => match engine.newest_card()? {
            Some(card) => Ok(UnlearnOutcome::Removed(Box::new(
                engine.forget_card(&card.slug)?,
            ))),
            None => Ok(UnlearnOutcome::NoMatch("no cards to forget".into())),
        },
        UnlearnTarget::Reference(reference) => {
            let matches = engine.find_cards(reference)?;
            match matches.len() {
                0 => Ok(UnlearnOutcome::NoMatch(format!(
                    "no card matches {reference:?}"
                ))),
                1 => {
                    let card = engine.forget_card(&matches[0].slug)?;
                    Ok(UnlearnOutcome::Removed(Box::new(card)))
                }
                _ => Ok(UnlearnOutcome::Ambiguous(matches)),
            }
        }
    }
}

/// One line per card, for the "more than one match" answer.
pub fn describe(cards: &[Card]) -> String {
    cards
        .iter()
        .map(|card| format!("{}  [{}]  {}", card.slug, card.origin, card.summary))
        .collect::<Vec<_>>()
        .join("\n")
}
