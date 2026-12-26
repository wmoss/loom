//! `loom review` — the review envelope's command surface.
//!
//! `ls` pins `subject_kind` to `artifact` and names a session `reviews.list`
//! takes from context. `add` and `note` each run two operations in sequence.
//! `submit` saves a dirty note first so the round always carries what was
//! typed. `resolve` and `reopen` are two spellings of one operation differing
//! only in the `resolved` they send. The rest — `show`, `discard`,
//! `delete-comment`, `retry` — are declared in
//! `weaver_api::operations::reviews` and merge in beside these.

use crate::client;
use anyhow::{anyhow, bail, Result};
use clap::Subcommand;
use weaver_api::operations::reviews;
use weaver_api::{ArtifactTextAnchorDto, CommentAnchorInputDto, ReviewSubjectKindDto};

#[derive(Subcommand)]
pub enum ReviewCmd {
    /// List reviews for one artifact in a session.
    Ls { session: String, artifact: String },
    /// Add a pending comment, creating the caller's envelope when needed.
    Add {
        session: String,
        artifact: String,
        #[arg(long)]
        rev: i64,
        #[arg(long)]
        quote: String,
        #[arg(long, default_value = "")]
        prefix: String,
        #[arg(long, default_value = "")]
        suffix: String,
        #[arg(long)]
        block: Option<i64>,
        #[arg(required = true)]
        body: Vec<String>,
    },
    /// Edit a pending comment body.
    Edit {
        review_id: i64,
        comment_id: i64,
        /// Revision shown by `loom review ls` or the previous mutation.
        #[arg(long)]
        revision: i64,
        #[arg(required = true)]
        body: Vec<String>,
    },
    /// Move a pending comment to a new text/block anchor and revision.
    Reanchor {
        review_id: i64,
        comment_id: i64,
        /// Revision shown by `loom review ls` or the previous mutation.
        #[arg(long)]
        revision: i64,
        #[arg(long)]
        rev: i64,
        #[arg(long)]
        quote: String,
        #[arg(long, default_value = "")]
        prefix: String,
        #[arg(long, default_value = "")]
        suffix: String,
        #[arg(long)]
        block: Option<i64>,
    },
    /// Create the caller's envelope and set its pending overall note.
    Note {
        session: String,
        artifact: String,
        #[arg(required = true)]
        body: Vec<String>,
    },
    /// Answer a delivered thread, queueing the reply as pending words.
    Reply {
        review_id: i64,
        comment_id: i64,
        /// Revision shown by `loom review ls` or the previous mutation.
        #[arg(long)]
        revision: i64,
        #[arg(required = true)]
        body: Vec<String>,
    },
    /// Edit a pending reply.
    EditReply {
        review_id: i64,
        reply_id: i64,
        /// Revision shown by `loom review ls` or the previous mutation.
        #[arg(long)]
        revision: i64,
        #[arg(required = true)]
        body: Vec<String>,
    },
    /// Delete a pending reply.
    DeleteReply {
        review_id: i64,
        reply_id: i64,
        /// Revision shown by `loom review ls` or the previous mutation.
        #[arg(long)]
        revision: i64,
    },
    /// Resolve one delivered review thread.
    Resolve { review_id: i64, comment_id: i64 },
    /// Reopen one resolved review thread.
    Reopen { review_id: i64, comment_id: i64 },
    /// Freeze every pending word into a round and deliver it.
    Submit {
        review_id: i64,
        /// Revision shown by `loom review ls` or the previous mutation.
        #[arg(long)]
        revision: i64,
        /// Save this note with the round before submitting.
        #[arg(long, default_value = "")]
        note: String,
    },
}

fn text_anchor(
    quote: String,
    prefix: String,
    suffix: String,
    block: Option<i64>,
) -> ArtifactTextAnchorDto {
    ArtifactTextAnchorDto {
        quote,
        prefix,
        suffix,
        block_index: block,
    }
}

pub async fn run_review(cmd: ReviewCmd) -> Result<()> {
    let client = client::default()?;
    match cmd {
        ReviewCmd::Ls { session, artifact } => {
            let reviews = client
                .invoke::<reviews::list::Op>(&reviews::list::Input {
                    subject_kind: "artifact".parse().map_err(anyhow::Error::msg)?,
                    subject_key: artifact.to_string(),
                    session: session.to_string(),
                })
                .await?;
            if reviews.is_empty() {
                println!("(no reviews)");
                return Ok(());
            }
            for review in reviews {
                println!(
                    "#{} {} · revision {} · {} pending · {} rounds · {} threads",
                    review.id,
                    review.subject.key,
                    review.revision,
                    review.pending_count,
                    review.rounds.len(),
                    review.threads.len()
                );
                for thread in review.threads {
                    let state = match (thread.round_id.is_none(), thread.resolved) {
                        (true, _) => "pending",
                        (false, false) => "delivered",
                        (false, true) => "resolved",
                    };
                    println!(
                        "  {}  {}  {}",
                        thread.id,
                        state,
                        thread.body.replace('\n', " ")
                    );
                }
            }
            Ok(())
        }
        ReviewCmd::Add {
            session,
            artifact,
            rev,
            quote,
            prefix,
            suffix,
            block,
            body,
        } => {
            let body = body.join(" ").trim().to_string();
            if body.is_empty() {
                bail!("a comment body is required");
            }
            let draft = client
                .invoke::<reviews::create::Op>(&reviews::create::Input {
                    session: session.to_string(),
                    subject_kind: ReviewSubjectKindDto::Artifact,
                    subject_key: artifact.clone(),
                })
                .await?;
            let updated = client
                .invoke::<reviews::comments::create::Op>(&reviews::comments::create::Input {
                    id: draft.id,
                    expected_revision: draft.revision,
                    anchor: CommentAnchorInputDto::Document(text_anchor(
                        quote, prefix, suffix, block,
                    )),
                    subject_version: Some(rev.to_string()),
                    body,
                })
                .await?;
            let comment_id = updated
                .threads
                .iter()
                .filter(|thread| thread.round_id.is_none())
                .map(|thread| thread.id)
                .max()
                .ok_or_else(|| anyhow!("server returned a draft without the added comment"))?;
            println!(
                "review #{} · revision {} · comment {} pending",
                updated.id, updated.revision, comment_id
            );
            Ok(())
        }
        ReviewCmd::Edit {
            review_id,
            comment_id,
            revision,
            body,
        } => {
            let body = body.join(" ").trim().to_string();
            if body.is_empty() {
                bail!("a comment body is required");
            }
            let updated = client
                .invoke::<reviews::comments::update::Op>(&reviews::comments::update::Input {
                    id: review_id,
                    comment_id,
                    expected_revision: revision,
                    body: Some(body),
                    anchor: None,
                    subject_version: None,
                    refresh_anchor_input: None,
                })
                .await?;
            println!(
                "updated comment {comment_id} · review revision {}",
                updated.revision
            );
            Ok(())
        }
        ReviewCmd::Reanchor {
            review_id,
            comment_id,
            revision,
            rev,
            quote,
            prefix,
            suffix,
            block,
        } => {
            let updated = client
                .invoke::<reviews::comments::update::Op>(&reviews::comments::update::Input {
                    id: review_id,
                    comment_id,
                    expected_revision: revision,
                    body: None,
                    anchor: Some(CommentAnchorInputDto::Document(text_anchor(
                        quote, prefix, suffix, block,
                    ))),
                    subject_version: Some(rev.to_string()),
                    refresh_anchor_input: None,
                })
                .await?;
            println!(
                "re-anchored comment {comment_id} to revision {rev} · review revision {}",
                updated.revision
            );
            Ok(())
        }
        ReviewCmd::Note {
            session,
            artifact,
            body,
        } => {
            let note = body.join(" ").trim().to_string();
            if note.is_empty() {
                bail!("an overall note is required");
            }
            let draft = client
                .invoke::<reviews::create::Op>(&reviews::create::Input {
                    session: session.to_string(),
                    subject_kind: ReviewSubjectKindDto::Artifact,
                    subject_key: artifact.clone(),
                })
                .await?;
            let draft = client
                .invoke::<reviews::update_note::Op>(&reviews::update_note::Input {
                    id: draft.id,
                    expected_revision: draft.revision,
                    note,
                })
                .await?;
            println!(
                "review #{} · revision {} · overall note saved",
                draft.id, draft.revision
            );
            Ok(())
        }
        ReviewCmd::Reply {
            review_id,
            comment_id,
            revision,
            body,
        } => {
            let body = body.join(" ").trim().to_string();
            if body.is_empty() {
                bail!("a reply body is required");
            }
            let updated = client
                .invoke::<reviews::comments::reply::Op>(&reviews::comments::reply::Input {
                    id: review_id,
                    comment_id,
                    expected_revision: Some(revision),
                    body,
                })
                .await?;
            println!(
                "queued reply on thread {comment_id} · review revision {}",
                updated.revision
            );
            Ok(())
        }
        ReviewCmd::EditReply {
            review_id,
            reply_id,
            revision,
            body,
        } => {
            let body = body.join(" ").trim().to_string();
            if body.is_empty() {
                bail!("a reply body is required");
            }
            let updated = client
                .invoke::<reviews::replies::update::Op>(&reviews::replies::update::Input {
                    id: review_id,
                    reply_id,
                    expected_revision: revision,
                    body,
                })
                .await?;
            println!(
                "updated reply {reply_id} · review revision {}",
                updated.revision
            );
            Ok(())
        }
        ReviewCmd::DeleteReply {
            review_id,
            reply_id,
            revision,
        } => {
            let updated = client
                .invoke::<reviews::replies::delete::Op>(&reviews::replies::delete::Input {
                    id: review_id,
                    reply_id,
                    expected_revision: revision,
                })
                .await?;
            println!(
                "deleted reply {reply_id} · review revision {}",
                updated.revision
            );
            Ok(())
        }
        ReviewCmd::Resolve {
            review_id,
            comment_id,
        } => {
            let updated = client
                .invoke::<reviews::comments::resolve::Op>(&reviews::comments::resolve::Input {
                    id: review_id,
                    comment_id,
                    resolved: true,
                })
                .await?;
            println!("resolved thread {comment_id} on review {}", updated.id);
            Ok(())
        }
        ReviewCmd::Reopen {
            review_id,
            comment_id,
        } => {
            let updated = client
                .invoke::<reviews::comments::resolve::Op>(&reviews::comments::resolve::Input {
                    id: review_id,
                    comment_id,
                    resolved: false,
                })
                .await?;
            println!("reopened thread {comment_id} on review {}", updated.id);
            Ok(())
        }
        ReviewCmd::Submit {
            review_id,
            revision,
            note,
        } => {
            let revision = if note.trim().is_empty() {
                revision
            } else {
                client
                    .invoke::<reviews::update_note::Op>(&reviews::update_note::Input {
                        id: review_id,
                        expected_revision: revision,
                        note,
                    })
                    .await?
                    .revision
            };
            let review = client
                .invoke::<reviews::submit::Op>(&reviews::submit::Input {
                    id: review_id,
                    expected_revision: revision,
                })
                .await?;
            match review.rounds.last() {
                Some(round) => println!(
                    "submitted review {} · round {} · delivery {}",
                    review.id, round.round_number, round.delivery_state
                ),
                None => println!("submitted review {} · nothing pending", review.id),
            }
            Ok(())
        }
    }
}
