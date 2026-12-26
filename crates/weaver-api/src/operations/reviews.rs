//! One review envelope per (reviewer, session, subject): pending words the
//! creator may still edit, and immutable rounds once submitted.
//!
//! Draft-mutating operations (`update_note`, `comments.*`, `replies.*`,
//! `discard`, `submit`) are limited to the review's own creator and guarded by
//! the envelope's optimistic revision. Resolution is deliberately different:
//! any human operator may resolve or reopen any delivered thread, and it never
//! bumps the revision, so a peer's resolution can never conflict with the
//! reviewer's active draft. The reviewed session may read submitted reviews and
//! reply to delivered threads — and nothing else.

use super::registry::OperationSpec;
use super::OperationBundle;

pub(super) use super::prelude;
pub mod comments {
    //! Anchored comment threads on a review.
    pub(super) use super::prelude;
    pub mod create {
        use super::prelude::*;

        /// Append a pending anchored comment to the caller's review.
        ///
        /// The anchor is re-derived server-side against the exact snapshot it
        /// names — positions and text from the client are never trusted — and
        /// stays private to the creator until `reviews.submit` freezes it.
        #[operation(id = "reviews.comments.create", actor = User, scope = Global, risk = Write,
                    default = custom)]
        pub struct Input {
            /// The review to comment on.
            #[operand(positional)]
            pub id: i64,
            /// Optimistic-concurrency guard on the review's revision.
            pub expected_revision: i64,
            #[operand(json)]
            pub anchor: CommentAnchorInputDto,
            /// The artifact revision a document anchor was taken against;
            /// required for `kind = "document"` (change anchors derive their
            /// own snapshot identity).
            pub subject_version: Option<String>,
            pub body: String,
        }

        impl Default for Input {
            fn default() -> Self {
                Self {
                    id: 0,
                    expected_revision: 0,
                    anchor: CommentAnchorInputDto::Document(ArtifactTextAnchorDto {
                        quote: String::new(),
                        prefix: String::new(),
                        suffix: String::new(),
                        block_index: None,
                    }),
                    subject_version: None,
                    body: String::new(),
                }
            }
        }

        pub type Output = ReviewDto;
    }

    pub mod delete {
        use super::prelude::*;

        /// Remove a pending comment. Delivered comments are history.
        #[operation(id = "reviews.comments.delete", actor = User, scope = Global, risk = Write,
                    render = custom, cli = "review delete-comment")]
        pub struct Input {
            /// The review the comment belongs to.
            #[operand(positional)]
            pub id: i64,
            /// The comment to delete.
            #[operand(positional)]
            pub comment_id: i64,
            /// Optimistic-concurrency guard on the review's revision, as
            /// `loom review ls` or the previous mutation reported it.
            #[operand(long = "revision")]
            pub expected_revision: i64,
        }

        pub type Output = ReviewDto;
    }

    pub mod resolve {
        use super::prelude::*;

        /// Mark a delivered thread resolved or unresolved.
        ///
        /// Any operator may resolve a thread on any review — unlike the other
        /// `reviews.comments.*` operations, this one is not limited to the
        /// creator, and it never moves the review's revision so it can never
        /// conflict with a reviewer's pending draft.
        #[operation(id = "reviews.comments.resolve", actor = User, scope = Global, risk = Write)]
        pub struct Input {
            /// The review the thread belongs to.
            #[operand(positional)]
            pub id: i64,
            /// The delivered thread to resolve or reopen.
            #[operand(positional)]
            pub comment_id: i64,
            pub resolved: bool,
        }

        pub type Output = ReviewDto;
    }

    pub mod reply {
        use super::prelude::*;

        /// Answer a delivered thread.
        ///
        /// Reachable by both sides of the conversation with different rights:
        /// the review's creator queues a pending reply (frozen by the next
        /// submit, guarded by `expected_revision`), while the reviewed session
        /// appends an immediately-visible immutable reply. Any reply on a
        /// resolved thread reopens it.
        ///
        /// `scope = Global` only because the Input carries no session operand
        /// to bind central scope checking to — the review id alone names the
        /// target. The handler enforces the tighter rule itself: a session
        /// credential may answer only a review of its own session, and a
        /// human only their own envelope.
        #[operation(id = "reviews.comments.reply", actor = SessionSelf, scope = Global,
                    risk = Write, grants = ["loom/reviews/reply@v1"])]
        pub struct Input {
            /// The review the thread belongs to.
            #[operand(positional)]
            pub id: i64,
            /// The delivered thread to answer.
            #[operand(positional)]
            pub comment_id: i64,
            /// Optimistic-concurrency guard, required from the review's
            /// creator; ignored for the reviewed session.
            pub expected_revision: Option<i64>,
            #[operand(default = "")]
            pub body: String,
        }

        pub type Output = ReviewDto;
    }

    pub mod update {
        use super::prelude::*;

        /// Edit a pending comment's body and/or re-anchor it.
        ///
        /// Re-anchoring replaces the stored anchor wholesale (server-validated
        /// against the snapshot it names). A body edit without a new anchor
        /// refreshes a change comment's recorded text where its lines still
        /// render, clearing staleness — and never invents a range when they
        /// do not.
        #[operation(id = "reviews.comments.update", actor = User, scope = Global, risk = Write)]
        pub struct Input {
            /// The review the comment belongs to.
            #[operand(positional)]
            pub id: i64,
            /// The comment to update.
            #[operand(positional)]
            pub comment_id: i64,
            /// Optimistic-concurrency guard on the review's revision.
            pub expected_revision: i64,
            pub body: Option<String>,
            /// A replacement anchor, validated server-side like `create`.
            #[operand(json, default = None)]
            pub anchor: Option<CommentAnchorInputDto>,
            /// The artifact revision a replacement document anchor was taken
            /// against; required together with a document anchor.
            pub subject_version: Option<String>,
            /// The client's current view of a change comment's selection
            /// (same shape `create` takes): when the body is edited without a
            /// replacement anchor, the server re-reads and refreshes the
            /// stored anchor from it, or from the anchor's own lines when
            /// omitted.
            #[operand(json, default = None)]
            pub refresh_anchor_input: Option<ChangeAnchorInputDto>,
        }

        pub type Output = ReviewDto;
    }
}

pub mod replies {
    //! Replies under review threads.
    pub(super) use super::prelude;
    pub mod delete {
        use super::prelude::*;

        /// Delete a pending reviewer reply. Once submitted it is history.
        #[operation(id = "reviews.replies.delete", actor = User, scope = Global, risk = Write)]
        pub struct Input {
            /// The review the reply belongs to.
            #[operand(positional)]
            pub id: i64,
            /// The pending reply to delete.
            #[operand(positional)]
            pub reply_id: i64,
            /// Optimistic-concurrency guard on the review's revision, as
            /// `loom review ls` or the previous mutation reported it.
            #[operand(long = "revision")]
            pub expected_revision: i64,
        }

        pub type Output = ReviewDto;
    }

    pub mod update {
        use super::prelude::*;

        /// Edit a pending reviewer reply. Once submitted it is history.
        #[operation(id = "reviews.replies.update", actor = User, scope = Global, risk = Write)]
        pub struct Input {
            /// The review the reply belongs to.
            #[operand(positional)]
            pub id: i64,
            /// The pending reply to edit.
            #[operand(positional)]
            pub reply_id: i64,
            /// Optimistic-concurrency guard on the review's revision, as
            /// `loom review ls` or the previous mutation reported it.
            #[operand(long = "revision")]
            pub expected_revision: i64,
            #[operand(default = "")]
            pub body: String,
        }

        pub type Output = ReviewDto;
    }
}

pub mod rounds {
    //! Delivered rounds and their delivery state.
    pub(super) use super::prelude;
    pub mod retry {
        use super::prelude::*;

        /// Reset one failed round's delivery and retry it at once.
        ///
        /// Any operator may retry any round — delivery health is everyone's
        /// business, and this never touches the reviewer's pending words.
        #[operation(id = "reviews.rounds.retry", actor = User, scope = Global, risk = Write,
                    render = custom, cli = "review retry")]
        pub struct Input {
            /// The review whose round failed to deliver.
            #[operand(positional)]
            pub id: i64,
            /// The failed round to retry.
            #[operand(positional)]
            pub round_id: i64,
        }

        pub type Output = ReviewDto;
    }
}

pub mod create {
    use super::prelude::*;

    /// Get-or-create the caller's single review envelope for a session's
    /// subject — an artifact, or the session's change-set as a whole.
    ///
    /// The subject identity is scope-agnostic: one envelope per reviewer and
    /// subject, no matter which lens the words were drafted under.
    #[operation(id = "reviews.create", actor = User, scope = Session, risk = Write,
                default = custom)]
    pub struct Input {
        /// The session whose artifact or change-set is under review.
        #[operand(positional)]
        pub session: String,
        pub subject_kind: ReviewSubjectKindDto,
        /// Artifact name for `subject_kind = "artifact"`, or `"changes"` for
        /// `subject_kind = "changes"`.
        pub subject_key: String,
    }

    impl Default for Input {
        fn default() -> Self {
            Self {
                session: String::new(),
                subject_kind: ReviewSubjectKindDto::Artifact,
                subject_key: String::new(),
            }
        }
    }

    pub type Output = ReviewDto;
}

pub mod discard {
    use super::prelude::*;

    /// Permanently discard the review's pending words: the pending note, all
    /// pending comments, and all pending reviewer replies.
    ///
    /// The envelope itself is deleted only when it has never carried a
    /// submitted round; an open review's history stays.
    #[operation(id = "reviews.discard", actor = User, scope = Global, risk = Destructive,
                render = custom, cli = "review discard")]
    pub struct Input {
        /// The review whose pending words are discarded.
        #[operand(positional)]
        pub id: i64,
        /// Optimistic-concurrency guard on the review's revision, as
        /// `loom review ls` or the previous mutation reported it.
        #[operand(long = "revision")]
        pub expected_revision: i64,
    }

    #[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
    pub struct Output {
        pub discarded: bool,
    }
}

pub mod get {
    use super::prelude::*;

    /// Fetch one review by id.
    ///
    /// A review with delivered rounds is visible to any operator; the
    /// creator's pending words are visible only to the creator, and a
    /// never-submitted draft is no one else's business.
    #[operation(id = "reviews.get", actor = User, scope = Global, risk = Read,
                cli = "review show")]
    pub struct Input {
        /// The review to fetch.
        #[operand(positional)]
        pub id: i64,
    }

    pub type Output = ReviewDto;
}

pub mod list {
    use super::prelude::*;

    /// List a session's reviews for one subject — an artifact, or its
    /// change-set.
    ///
    /// Reachable by both the reviewed session's own credential and a human
    /// operator: sessions may see submitted feedback on their own work, but
    /// never another operator's pending words.
    #[operation(id = "reviews.list", actor = SessionSelf, scope = Session, risk = Read,
                grants = ["loom/reviews/read@v1"], default = custom)]
    pub struct Input {
        pub subject_kind: ReviewSubjectKindDto,
        /// The artifact name for `subject_kind = "artifact"`, or `"changes"`
        /// for `subject_kind = "changes"`.
        pub subject_key: String,
        #[operand(context)]
        pub session: String,
    }

    impl Default for Input {
        fn default() -> Self {
            Self {
                subject_kind: ReviewSubjectKindDto::Artifact,
                subject_key: String::new(),
                session: String::new(),
            }
        }
    }

    pub type Output = Vec<ReviewDto>;
}

pub mod send {
    use super::prelude::*;

    /// Send one anchored comment on a document to the session's agent at
    /// once, as a review of its own.
    ///
    /// Creates, fills, and submits the review in one step. Refused while the
    /// caller has any pending words on the document's envelope: new words
    /// join that review and go with `reviews.submit`.
    #[operation(id = "reviews.send", actor = User, scope = Session, risk = Write,
                default = custom)]
    pub struct Input {
        /// The session whose document the comment is on.
        #[operand(positional)]
        pub session: String,
        /// The document's artifact name.
        pub subject_key: String,
        /// The document revision the person read, which the anchor was taken
        /// against.
        pub subject_version: String,
        #[operand(json)]
        pub anchor: ArtifactTextAnchorDto,
        pub body: String,
    }

    impl Default for Input {
        fn default() -> Self {
            Self {
                session: String::new(),
                subject_key: String::new(),
                subject_version: String::new(),
                anchor: ArtifactTextAnchorDto {
                    quote: String::new(),
                    prefix: String::new(),
                    suffix: String::new(),
                    block_index: None,
                },
                body: String::new(),
            }
        }
    }

    pub type Output = ReviewDto;
}

pub mod submit {
    use super::prelude::*;

    /// Freeze every pending word on the review into a new round and queue it
    /// for delivery into the reviewed session's conversation.
    ///
    /// Limited to the review's own creator. Nothing pending makes the call a
    /// harmless read: no round, no revision change, no duplicate delivery.
    /// Submission never gates on staleness — a stale comment submits as it
    /// stands, with its warning.
    #[operation(id = "reviews.submit", actor = User, scope = Global, risk = Write)]
    pub struct Input {
        /// The review to submit.
        #[operand(positional)]
        pub id: i64,
        /// Optimistic-concurrency guard on the review's revision.
        pub expected_revision: i64,
    }

    pub type Output = ReviewDto;
}

pub mod update_note {
    use super::prelude::*;

    /// Set (or clear) the review's pending overall note — the free-text word
    /// speaking to the review as a whole, submitted with the next batch.
    #[operation(id = "reviews.update_note", actor = User, scope = Global, risk = Write)]
    pub struct Input {
        /// The review the note belongs to.
        #[operand(positional)]
        pub id: i64,
        /// Optimistic-concurrency guard on the review's revision.
        pub expected_revision: i64,
        #[operand(default = "")]
        pub note: String,
    }

    pub type Output = ReviewDto;
}

static OPERATIONS: &[&OperationSpec] = &[
    get::SPEC,
    update_note::SPEC,
    discard::SPEC,
    list::SPEC,
    create::SPEC,
    comments::create::SPEC,
    comments::update::SPEC,
    comments::delete::SPEC,
    comments::resolve::SPEC,
    comments::reply::SPEC,
    replies::update::SPEC,
    replies::delete::SPEC,
    rounds::retry::SPEC,
    send::SPEC,
    submit::SPEC,
];

pub(super) const fn bundle() -> OperationBundle {
    OperationBundle {
        name: "reviews",
        label: "Reviews",
        operations: OPERATIONS,
    }
}
