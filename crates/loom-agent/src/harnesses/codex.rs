//! The Codex harness: availability, adapter command, launch stages, the
//! `CODEX_CONFIG` sandbox policy, mode vocabulary, and credentials.

use std::collections::HashSet;
use std::path::Path;

use anyhow::{anyhow, Context, Result};
use serde_json::{json, Map, Value};

use super::{acp_cmd_override, binary_on_path, npm_adapter_cmd, Harness, HookTrust};
use crate::agent::{
    join_args, start_terminal, AgentLaunchContext, AgentMetadata, AgentType, CodexAgentType,
};
use crate::agent_kind::BuiltinAgentKind;
use crate::db::Db;

pub(crate) static CODEX_AGENT_TYPE: CodexAgentType = CodexAgentType;

/// Codex's workspace-write mode, with approvals owned by Loom.
pub const CODEX_AGENT_MODE: &str = "agent";

/// The codex-acp extension methods for hook review: `list` reports the hooks
/// Codex loaded for a directory (with their trust status), `trust` records
/// trust for exact key+hash pairs in the user's Codex config.
pub(crate) const HOOKS_LIST_METHOD: &str = "_codex/hooks/list";
pub(crate) const HOOKS_TRUST_METHOD: &str = "_codex/hooks/trust";

/// The `SessionStart` hook command Loom installs for Codex — the same
/// `loom hook --event session-start` Claude Code runs, so both harnesses
/// inject the identical primer and post-compaction re-orientation. Codex's
/// SessionStart contract matches Claude's: the hook JSON on stdin carries
/// `source` (`startup`/`resume`/`clear`/`compact`/`fork`) and stdout's
/// `hookSpecificOutput.additionalContext` reaches the model.
pub fn session_hook_command(loom_bin: &str) -> String {
    format!("{loom_bin} hook --event session-start")
}

/// Whether a hook command Codex reports is one of Loom's own SessionStart
/// hooks — including an earlier launch's, whose binary path may since have
/// moved. The command must name a `loom` executable (`loom`/`loom.exe`) before
/// the SessionStart suffix, so a foreign hook whose name merely ends the same
/// way (`myhook --event session-start`) is not Loom's to replace. Used to
/// replace Loom's own hook handlers on (re)install; the trust handshake
/// matches the exact installed command instead.
pub(crate) fn is_session_hook(command: &str) -> bool {
    let command = command.trim();
    let Some(binary) = command.strip_suffix(" hook --event session-start") else {
        return false;
    };
    let stem = binary.rsplit(['/', '\\']).next().unwrap_or(binary);
    matches!(stem, "loom" | "loom.exe")
}

/// Codex's hook-review wire plan (see [`super::HookTrust`]): hooks are listed
/// per directory as `key` + `currentHash` + `trustStatus` entries, and trust
/// is recorded for exact key+hash pairs. Only the launch's own installed hook
/// command is selected, and only while it awaits review — an operator's own
/// hooks, already-trusted entries, and policy-managed hooks keep their state.
pub(super) static HOOK_TRUST: HookTrust = HookTrust {
    list_method: HOOKS_LIST_METHOD,
    trust_method: HOOKS_TRUST_METHOD,
    list_params: |cwd| json!({ "cwd": cwd }),
    trust_params: |cwd, hooks| json!({ "cwd": cwd, "hooks": hooks }),
    select: select_pending_trust,
    is_trusted: |result| result["trusted"].as_bool().unwrap_or(false),
};

fn select_pending_trust(listed: &Value, hook: &str) -> Vec<Value> {
    listed["hooks"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|entry| {
            entry["command"].as_str() == Some(hook)
                && !matches!(
                    entry["trustStatus"].as_str(),
                    Some("trusted") | Some("managed")
                )
        })
        .map(|entry| {
            json!({
                "key": entry["key"].clone(),
                "currentHash": entry["currentHash"].clone(),
            })
        })
        .collect()
}

/// The `codex-acp` adapter command: `WEAVER_CODEX_ACP_CMD` (env) wins, then the
/// `acp.codex_cmd` setting, else the npm default (the package bundles a
/// compatible `@openai/codex`).
pub async fn acp_cmd(db: &Db) -> String {
    if let Some(cmd) = acp_cmd_override(db, "WEAVER_CODEX_ACP_CMD", "acp.codex_cmd").await {
        return cmd;
    }
    npm_adapter_cmd("codex-acp", "@agentclientprotocol/codex-acp")
}

impl AgentType for CodexAgentType {
    fn metadata(&self) -> AgentMetadata {
        AgentMetadata {
            kind: "codex".to_string(),
            label: "Codex".to_string(),
            // No code-shipped model list: the picker renders whatever the
            // catalogue probe stored, and a raw id passes validation.
            models: Vec::new(),
            efforts: Vec::new(),
            accepts_raw_model: true,
            supports_hooks: false,
            builtin: true,
            supports_acp: true,
            protocol: "acp".to_string(),
            available: None,
            modes: super::for_kind(BuiltinAgentKind::Codex)
                .acp_modes()
                .into_iter()
                .map(str::to_string)
                .collect(),
        }
    }

    fn create<'a>(&'a self, ctx: AgentLaunchContext<'a>) -> crate::agent::AgentFuture<'a> {
        Box::pin(async move { start_terminal(&ctx, "codex", &command(&ctx)).await })
    }

    fn adopt<'a>(&'a self, ctx: AgentLaunchContext<'a>) -> crate::agent::AgentFuture<'a> {
        Box::pin(async move { start_terminal(&ctx, "codex", &command(&ctx)).await })
    }
}

fn model_arg(model: &str) -> Option<String> {
    let model = model.trim();
    if model.is_empty() {
        return None;
    }
    Some(format!("--model {model}"))
}

fn effort_value(effort: &str) -> Option<String> {
    let trimmed = effort.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

fn effort_arg(effort: &str) -> Option<String> {
    effort_value(effort).map(|e| format!("-c model_reasoning_effort=\\\"{e}\\\""))
}

/// The terminal-protocol command for a Codex session.
pub fn command(ctx: &AgentLaunchContext<'_>) -> String {
    let args = join_args([model_arg(ctx.model), effort_arg(ctx.effort)]);
    let args = if args.is_empty() {
        String::new()
    } else {
        format!(" {args}")
    };
    match ctx.goal_file.or(ctx.primer_file) {
        Some(f) => format!(
            "codex --disable apps{args} \"$(cat {})\"",
            crate::agent::sh_single_quote_path(f)
        ),
        None => format!("codex --disable apps{args}"),
    }
}

/// Apply Loom's Codex policy on top of the shared provider login and any
/// operator-supplied adapter config.
///
/// `agent` mode's on-request approval policy needs Loom in the loop to apply
/// its deterministic one-shot decisions, so the default reviewer is `user`
/// unless `CODEX_CONFIG` already names one. Weaver commands still need to
/// reach Loom from inside that sandbox, so `agent` mode also enables Codex's
/// network proxy for the control plane and, when GitHub auth is enabled, GitHub.
///
/// `session_hook` (the exact command of a Weaver-prelude launch's
/// SessionStart hook — see [`session_hook_command`]) installs the
/// Claude-Code-equivalent SessionStart hook, which injects the primer on a
/// genuine start/resume/clear and the concise re-orientation after a
/// compaction. Harnesses that only run trusted hooks review this exact
/// command over ACP extension requests right after `initialize` (see
/// [`HOOK_TRUST`]).
pub fn configure_acp(
    env: &mut Vec<(String, String)>,
    model: &str,
    effort: &str,
    codex_mode: &str,
    session_hook: Option<&str>,
) -> Result<Vec<String>> {
    let mut config = match env
        .iter()
        .rev()
        .find_map(|(name, value)| (name == "CODEX_CONFIG").then_some(value))
    {
        Some(value) => serde_json::from_str::<Value>(value).context("invalid CODEX_CONFIG JSON")?,
        None => Value::Object(acp_config(model, effort)),
    };
    let config = config
        .as_object_mut()
        .ok_or_else(|| anyhow!("CODEX_CONFIG must be a JSON object"))?;
    if let Some(hook) = session_hook {
        install_session_hook(config, hook);
    }
    if codex_mode.trim() == CODEX_AGENT_MODE {
        config
            .entry("approvals_reviewer".to_string())
            .or_insert_with(|| json!("user"));

        let sandbox = config
            .entry("sandbox_workspace_write".to_string())
            .or_insert_with(|| json!({}));
        let sandbox = sandbox
            .as_object_mut()
            .ok_or_else(|| anyhow!("CODEX_CONFIG.sandbox_workspace_write must be a JSON object"))?;
        sandbox.insert("network_access".to_string(), json!(true));
    }
    let features = config
        .entry("features".to_string())
        .or_insert_with(|| json!({}));
    let features = features
        .as_object_mut()
        .ok_or_else(|| anyhow!("CODEX_CONFIG.features must be a JSON object"))?;
    features.insert("apps".to_string(), json!(false));
    if codex_mode.trim() == CODEX_AGENT_MODE {
        let proxy = features
            .entry("network_proxy".to_string())
            .or_insert_with(|| json!({}));
        if proxy.is_boolean() {
            *proxy = json!({});
        }
        let proxy = proxy
            .as_object_mut()
            .ok_or_else(|| anyhow!("CODEX_CONFIG.features.network_proxy must be a JSON object"))?;
        proxy.insert("enabled".to_string(), json!(true));
        // The Docker control-plane alias resolves to a private address. Domain
        // allow rules alone do not bypass Codex's separate private-network gate.
        proxy.insert("allow_local_binding".to_string(), json!(true));
        let api_host = env
            .iter()
            .rev()
            .find_map(|(name, value)| (name == "WEAVER_API").then_some(value))
            .map(|value| reqwest::Url::parse(value))
            .transpose()
            .context("invalid session WEAVER_API URL")?
            .and_then(|url| url.host_str().map(str::to_string));
        let domains = proxy
            .entry("domains".to_string())
            .or_insert_with(|| json!({}));
        let domains = domains.as_object_mut().ok_or_else(|| {
            anyhow!("CODEX_CONFIG.features.network_proxy.domains must be a JSON object")
        })?;
        for host in ["127.0.0.1", "localhost"]
            .into_iter()
            .chain(api_host.as_deref())
        {
            domains.insert(host.to_string(), json!("allow"));
        }
        if env.iter().any(|(name, value)| {
            name == "LOOM_GITHUB_AUTH_MODE" && matches!(value.as_str(), "broker" | "direct")
        }) {
            // Credential brokerage and GitHub transport need separate network
            // access. Preserve an operator's explicit GitHub deny rule.
            for host in ["github.com", "api.github.com"] {
                domains.entry(host.to_string()).or_insert(json!("allow"));
            }
        }
    }

    // The adapter supplies its own sandbox policy on every turn. Configured
    // writable roots must also travel in the ACP session's additionalDirectories.
    let mut additional_directories: Vec<String> = config
        .get("sandbox_workspace_write")
        .and_then(|sandbox| sandbox.get("writable_roots"))
        .map(|roots| serde_json::from_value(roots.clone()))
        .transpose()
        .context("CODEX_CONFIG.sandbox_workspace_write.writable_roots must be an array of paths")?
        .unwrap_or_default();
    anyhow::ensure!(
        additional_directories
            .iter()
            .all(|root| Path::new(root).is_absolute()),
        "CODEX_CONFIG.sandbox_workspace_write.writable_roots must contain absolute paths"
    );
    let mut seen = HashSet::new();
    additional_directories.retain(|root| seen.insert(root.clone()));

    env.retain(|(name, _)| name != "CODEX_CONFIG");
    env.push((
        "CODEX_CONFIG".to_string(),
        Value::Object(config.clone()).to_string(),
    ));
    Ok(additional_directories)
}

/// Merge Loom's SessionStart hook into the adapter config's `hooks` object.
/// Operator hook groups are preserved — only Loom's own handlers (matched by
/// [`is_session_hook`], so an earlier launch's moved binary is still replaced)
/// are removed, and a group is dropped only once empty — then Loom's group is
/// appended. A malformed operator shape is left untouched with a warning
/// rather than clobbered: Codex rejects the whole config otherwise, and the
/// operator's value is theirs to fix. `additionalContextLimit: 0` disables
/// Codex's output spill-to-disk so the primer/re-orientation always reaches
/// the model whole — the hook's output is Loom-authored and bounded.
fn install_session_hook(config: &mut Map<String, Value>, command: &str) {
    let Some(hooks) = config
        .entry("hooks".to_string())
        .or_insert_with(|| json!({}))
        .as_object_mut()
    else {
        tracing::warn!(
            command = command,
            "CODEX_CONFIG.hooks is not an object; leaving the operator's config untouched"
        );
        return;
    };
    let Some(starts) = hooks
        .entry("SessionStart".to_string())
        .or_insert_with(|| json!([]))
        .as_array_mut()
    else {
        tracing::warn!(
            command = command,
            "CODEX_CONFIG.hooks.SessionStart is not an array; \
             leaving the operator's config untouched"
        );
        return;
    };
    // Drop Loom's own handlers wherever they appear, keeping every other
    // handler (including siblings sharing a group with Loom's). A group Loom
    // cannot read — not an object, or its `hooks` not an array — is the
    // operator's to fix: it is skipped, never reshaped or augmented, so the
    // operator's config never gains keys it did not have.
    let mut emptied = Vec::new();
    for (index, group) in starts.iter_mut().enumerate() {
        let Some(handlers) = group
            .as_object_mut()
            .and_then(|object| object.get_mut("hooks"))
            .and_then(Value::as_array_mut)
        else {
            continue;
        };
        let before = handlers.len();
        handlers.retain(|handler| !handler["command"].as_str().is_some_and(is_session_hook));
        if before != handlers.len() && handlers.is_empty() {
            emptied.push(index);
        }
    }
    // Drop only the groups Loom emptied; a group that was already empty, or
    // one Loom cannot read, stays exactly as the operator wrote it.
    for index in emptied.iter().rev() {
        starts.remove(*index);
    }
    starts.push(json!({
        "hooks": [{
            "type": "command",
            "command": command,
            "timeout": 30,
            "additionalContextLimit": 0,
        }]
    }));
}

pub(crate) fn acp_config(model: &str, effort: &str) -> Map<String, Value> {
    let mut cfg = Map::new();
    let model = model.trim();
    if !model.is_empty() {
        cfg.insert("model".to_string(), json!(model));
    }
    if let Some(e) = effort_value(effort) {
        cfg.insert("model_reasoning_effort".to_string(), json!(e));
    }
    cfg
}

/// Map the launch mode onto a codex-acp `INITIAL_AGENT_MODE` id. The create API
/// speaks the claude-flavored vocabulary; codex's own ids pass through, so an
/// operator can name `read-only`/`agent`/`agent-full-access` directly. An id
/// codex has no equivalent for is rejected rather than silently booting in
/// `agent` — a different permission posture than the caller asked for.
pub fn acp_mode(mode: &str) -> Result<String> {
    match super::for_kind(BuiltinAgentKind::Codex).acp_mode_for(mode) {
        Some(mapped) => Ok(mapped.to_string()),
        None => Err(anyhow!(
            "codex has no '{mode}' mode (modes: {})",
            super::for_kind(BuiltinAgentKind::Codex)
                .acp_modes()
                .join(", ")
        )),
    }
}

pub(super) static HARNESS: CodexHarness = CodexHarness;

pub(super) struct CodexHarness;

impl Harness for CodexHarness {
    fn kind(&self) -> BuiltinAgentKind {
        BuiltinAgentKind::Codex
    }

    fn label(&self) -> &'static str {
        "Codex"
    }

    fn agent_type(&self) -> &'static dyn AgentType {
        &CODEX_AGENT_TYPE
    }

    fn credentials(&self) -> &'static [&'static str] {
        &["OPENAI_API_KEY"]
    }

    fn acp_mode_for(&self, posture: &str) -> Option<&'static str> {
        let posture = posture.trim();
        Some(match posture {
            "bypassPermissions" => "agent-full-access",
            // codex-acp has no distinct auto-approve mode. `agent` supplies the
            // workspace sandbox; Loom answers its one-shot approval requests.
            "acceptEdits" | "default" | "auto" | "" => CODEX_AGENT_MODE,
            "plan" => "read-only",
            other => return codex_passthrough(other),
        })
    }

    fn auto_approves_permissions(&self, mode: &str) -> bool {
        matches!(
            mode.trim(),
            "bypassPermissions" | "agent-full-access" | CODEX_AGENT_MODE
        )
    }

    /// Codex runs only hooks the user has trusted; the session task executes
    /// this plan right after `initialize` to trust the exact SessionStart
    /// hook the launch installed.
    fn hook_trust(&self) -> Option<&'static HookTrust> {
        Some(&HOOK_TRUST)
    }

    /// The SessionStart hook a Weaver-prelude launch declares in
    /// `CODEX_CONFIG` — Codex's contract matches Claude's, so the same
    /// `loom hook --event session-start` serves both.
    fn session_hook(&self, loom_bin: &str) -> Option<String> {
        Some(session_hook_command(loom_bin))
    }

    fn available(&self) -> super::BoxFut<bool> {
        Box::pin(binary_on_path("codex"))
    }

    fn acp_command<'a>(&'a self, db: &'a Db) -> super::AcpCommandFut<'a> {
        Box::pin(acp_cmd(db))
    }
}

/// Codex's own mode ids pass through so an operator can name one directly —
/// `agent` is the id a live session persists for its ordinary posture.
fn codex_passthrough(mode: &str) -> Option<&'static str> {
    match mode {
        "agent" => Some(CODEX_AGENT_MODE),
        "read-only" => Some("read-only"),
        "agent-full-access" => Some("agent-full-access"),
        _ => None,
    }
}
