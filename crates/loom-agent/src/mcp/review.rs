//! The reviewed session's half of the code-review loop.
//!
//! Exactly two tools, and deliberately no more: the session may read its own
//! submitted reviews in full and reply to a delivered thread by id. Creating,
//! editing, deleting, resolving, and submitting are the reviewer's actions —
//! they have no session-facing tool, and the operations behind them reject
//! session credentials outright.

use std::sync::OnceLock;

use serde_json::Value;
use weaver_api::operations::reviews;

use super::dispatch::{export, Export};
use super::{Adapter, CapabilitySet, ToolFuture};

/// The tools this server exports, in the order it advertises them.
fn exports() -> &'static [Export] {
    static EXPORTS: OnceLock<Vec<Export>> = OnceLock::new();
    EXPORTS.get_or_init(|| {
        vec![
            export::<reviews::list::Op>("list"),
            export::<reviews::comments::reply::Op>("comment_reply"),
        ]
    })
}

pub(super) const ADAPTER: Adapter = Adapter {
    name: "review",
    description: "Read submitted code reviews and reply to their threads.",
    capability_sets,
    exports,
    expand_tool_set,
    tools,
    call: call_boxed,
};

fn capability_sets() -> &'static [CapabilitySet] {
    static SETS: OnceLock<Vec<CapabilitySet>> = OnceLock::new();
    SETS.get_or_init(|| super::dispatch::capability_sets(exports(), "review", describe_capability))
}

fn describe_capability(grant: &str) -> &'static str {
    match grant {
        "loom/reviews/read@v1" => {
            "Read this session's submitted code reviews: comments, anchors, threads, and rounds."
        }
        "loom/reviews/reply@v1" => {
            "Reply to a delivered review comment by id, answering the reviewer's feedback."
        }
        _ => "Read and answer this session's code reviews.",
    }
}

fn expand_tool_set(name: &str) -> Option<Vec<String>> {
    super::dispatch::expand_tool_set("review", capability_sets(), name)
}

fn tools() -> Value {
    super::dispatch::tools(exports())
}

fn call_boxed(name: &str, arguments: Value) -> ToolFuture {
    let name = name.to_string();
    Box::pin(async move {
        super::dispatch::call_adapter_tool("review", exports(), &name, arguments).await
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capability_sets_are_grouped_by_grant() {
        let read = expand_tool_set("loom/reviews/read@v1").unwrap();
        let reply = expand_tool_set("loom/reviews/reply@v1").unwrap();
        assert_eq!(read, ["mcp__loom__review_list"]);
        assert_eq!(reply, ["mcp__loom__review_comment_reply"]);
        assert!(expand_tool_set("loom/reviews/write@v1").is_none());
    }
}
