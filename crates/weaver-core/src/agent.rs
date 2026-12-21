//! Agent-facing helpers that are pure (no terminal management, no process spawning): the
//! Claude Code hook config and the compact SessionStart primer.

use serde_json::{json, Map, Value};

/// Which hook bundle [`hooks_json`] installs, chosen by the session's execution
/// backend.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HookMode {
    /// The full lifecycle bundle for a terminal (PTY) session: `SessionStart`
    /// (primer) plus the work-cycle hooks (`UserPromptSubmit`/`Notification`/
    /// `Stop`) that drive working/waiting/idle.
    Terminal,
    /// Only `SessionStart` (primer + compaction re-orientation). An ACP
    /// session's turn boundaries come from the protocol itself, so loom drives
    /// status/idle from the ACP turn edges instead (see `loom::acp` /
    /// `loom::monitor`).
    Acp,
}

/// Claude Code hook config that reports session status to Loom.
///
/// Hooks shell out to `loom hook --event <name>`. The CLI itself resolves the
/// current branch (from `$WEAVER_BRANCH` or cwd) and writes an `events` row;
/// the orchestrator picks it up on its monitor tick. No daemon required.
///
/// `mode` selects the bundle — see [`HookMode`].
pub fn hooks_json(loom_bin: &str, mode: HookMode) -> Value {
    let hook = |event: &str| {
        json!([{
            "hooks": [{
                "type": "command",
                "command": format!("{loom_bin} hook --event {event}")
            }]
        }])
    };
    let mut hooks = Map::new();
    hooks.insert("SessionStart".into(), hook("session-start"));
    if mode == HookMode::Terminal {
        hooks.insert("UserPromptSubmit".into(), hook("working"));
        hooks.insert("Notification".into(), hook("waiting"));
        hooks.insert("Stop".into(), hook("idle"));
    }
    json!({ "hooks": hooks })
}

/// Compact builtin orientation. Full command reference belongs to `loom help`.
const BUILTIN_WEAVER_MD: &str = r#"# Loom session

You are working in a detached Loom session. Your opening task is the goal.

- Discover commands: `loom help`, then `loom help channels` or `loom sessions launch --help`.
- Recover context after interruption or compaction: `loom summary`.
- Check access: `loom permissions show`. For another GitHub repository, run `loom permissions request github-repository owner/repo --reason "..."`; the request reaches a person in the web UI. Do not ask them to run a shell command.
- Report progress or a need for help: `loom status set --tag ok --message "tests running"` (use `attention` or `blocked` when a person must act).
- Read and send durable messages: `loom channels read`; `loom channels send "question or update"`.
- Save a deliverable: `loom artifacts write plan plan.md`. Delegate: `loom sessions launch "implement the parser"`.
- Link a worktree file: `loom sessions url --path reports/index.md` (uses the public Loom URL).
- Read a child's result: `loom channels read --channel <child-id> --kinds result`. A child's typed result also notifies its parent channel.
- Wait for a result: `loom channels wait --channel <child-id> --kind result --after <last-seen-seq>` (use 0 for a new child's first result). `sessions wait` waits for lifecycle changes, not results.
- Finish delegated work: `loom channels send --kind result --idempotency-key <task-id>:result:1 "<outcome or PR>"`. Reuse the key on retries; increment the revision for a changed result. ACP updates interrupt ordinary work after 60s; `--urgency attention` or `blocked` interrupts immediately, `debug` waits for idle. Updates preserve human Stop and carry their sender's session ID.

Repository-specific engineering and landing rules live in `AGENTS.md`.
"#;

/// The builtin WEAVER.md, used when the repo doesn't ship its own.
pub fn builtin_weaver_md() -> &'static str {
    BUILTIN_WEAVER_MD
}

/// Maximum accepted size of a user's personal instructions, in bytes — the
/// same cap a profile's opening instructions carry.
pub const MAX_USER_INSTRUCTIONS_BYTES: usize = 64 * 1024;

/// A user's personal instructions as the prompt section injected at session
/// start, provider handoff, and after compaction. `None` when the instructions
/// are empty, so an unset preference adds nothing to any prompt.
///
/// Unlike profile opening instructions, the markdown is passed through
/// verbatim — `{{ goal }}` and `{{ loom }}` are the user's own text, never
/// placeholders.
pub fn user_instructions_section(instructions: &str) -> Option<String> {
    let instructions = instructions.trim();
    (!instructions.is_empty()).then(|| {
        format!(
            "## User instructions\n\
             \n\
             These are the launching user's personal preferences across repositories. \
             If they conflict with the task goal, repository `AGENTS.md`, or profile \
             instructions, follow the more specific instructions.\n\
             \n\
             {instructions}"
        )
    })
}

/// Wrap `context` as the JSON a SessionStart hook prints to inject it into the
/// agent's context (`hookSpecificOutput.additionalContext`). On a genuine
/// start/resume/clear this carries the full WEAVER.md primer (the repo's own
/// when present, else [`builtin_weaver_md`]); after a compaction the Loom hook
/// passes a concise re-orientation instead, so the agent isn't re-fed the whole
/// guide every time its context is summarized.
pub fn session_primer(context: &str) -> String {
    json!({
        "hookSpecificOutput": {
            "hookEventName": "SessionStart",
            "additionalContext": context,
        }
    })
    .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hooks_point_at_the_loom_binary() {
        let hooks = hooks_json("/usr/bin/loom", HookMode::Terminal);
        let stop = hooks["hooks"]["Stop"][0]["hooks"][0]["command"]
            .as_str()
            .unwrap();
        assert_eq!(stop, "/usr/bin/loom hook --event idle");
    }

    #[test]
    fn session_start_hook_uses_a_distinct_event() {
        let hooks = hooks_json("/usr/bin/loom", HookMode::Terminal);
        let cmd = hooks["hooks"]["SessionStart"][0]["hooks"][0]["command"]
            .as_str()
            .unwrap();
        assert_eq!(cmd, "/usr/bin/loom hook --event session-start");
    }

    #[test]
    fn acp_mode_installs_only_the_session_start_hook() {
        let hooks = hooks_json("/usr/bin/loom", HookMode::Acp);
        let obj = hooks["hooks"].as_object().unwrap();
        assert_eq!(
            obj.keys().collect::<Vec<_>>(),
            vec!["SessionStart"],
            "only SessionStart is installed for acp: {hooks}"
        );
        assert!(obj.get("UserPromptSubmit").is_none());
        assert!(obj.get("Stop").is_none());
        assert!(obj.get("Notification").is_none());
    }

    #[test]
    fn session_primer_wraps_the_builtin_weaver_md() {
        let v: Value = serde_json::from_str(&session_primer(builtin_weaver_md())).unwrap();
        assert_eq!(v["hookSpecificOutput"]["hookEventName"], "SessionStart");
        assert!(v["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .unwrap()
            .contains("loom status"));
    }

    #[test]
    fn session_primer_passes_a_repo_override_through_verbatim() {
        let custom = "# Our team's weaver workflow\nrun `make ci` before any PR.";
        let v: Value = serde_json::from_str(&session_primer(custom)).unwrap();
        assert_eq!(v["hookSpecificOutput"]["additionalContext"], custom);
    }

    #[test]
    fn user_instructions_section_carries_the_precedence_framing() {
        let section = user_instructions_section("Prefer concise PR descriptions.").unwrap();
        assert!(
            section.starts_with("## User instructions\n\n"),
            "unexpected heading: {section}"
        );
        assert!(section.contains(
            "These are the launching user's personal preferences across repositories. \
             If they conflict with the task goal, repository `AGENTS.md`, or profile \
             instructions, follow the more specific instructions."
        ));
        assert!(section.ends_with("Prefer concise PR descriptions."));
    }

    #[test]
    fn user_instructions_section_trims_surrounding_whitespace() {
        let section = user_instructions_section("\n\n  hello  \n\n").unwrap();
        assert!(section.ends_with("hello"));
        assert!(!section.ends_with("hello  \n"));
    }

    #[test]
    fn empty_user_instructions_render_no_section() {
        assert!(user_instructions_section("").is_none());
        assert!(user_instructions_section(" \n\t \n").is_none());
    }

    #[test]
    fn user_instructions_keep_template_markers_verbatim() {
        let section =
            user_instructions_section("Mention {{ goal }} and {{ loom }} literally.").unwrap();
        assert!(section.contains("{{ goal }} and {{ loom }}"));
    }
}
