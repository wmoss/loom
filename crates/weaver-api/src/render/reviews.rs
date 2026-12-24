//! Text rendering for review operations.
//!
//! A renderer is a pure function of the operation's `Output`, so these say what
//! the review now is rather than naming the comment or revision the caller
//! passed in — `reviews.comments.delete` answers with the whole review, and the
//! deleted comment is precisely what it no longer contains.

use crate::dto::ReviewDto;
use crate::operations::reviews;
use crate::operations::{NoView, Render};

fn summary(review: &ReviewDto) -> String {
    format!(
        "review {} · revision {} · {} pending · {} rounds · {} threads",
        review.id,
        review.revision,
        review.pending_count,
        review.rounds.len(),
        review.threads.len()
    )
}

fn delivery_line(review: &ReviewDto) -> String {
    match review.rounds.iter().rev().find(|round| {
        matches!(
            round.delivery_state.as_str(),
            "queued" | "delivering" | "retrying" | "failed"
        )
    }) {
        Some(round) => format!(
            "{} · round {} {}",
            summary(review),
            round.round_number,
            round.delivery_state
        ),
        None => summary(review),
    }
}

impl Render for reviews::comments::delete::Op {
    fn text(output: &ReviewDto, _: &NoView) -> String {
        summary(output)
    }
}

impl Render for reviews::discard::Op {
    fn text(output: &reviews::discard::Output, _: &NoView) -> String {
        if output.discarded {
            "review discarded".to_string()
        } else {
            "pending words discarded; the open review's history stays".to_string()
        }
    }
}

impl Render for reviews::rounds::retry::Op {
    fn text(output: &ReviewDto, _: &NoView) -> String {
        delivery_line(output)
    }
}
