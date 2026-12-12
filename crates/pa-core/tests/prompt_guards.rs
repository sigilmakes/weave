// Pedantic-gate dispositions as src/lib.rs (large_futures/too_many_lines/casts).
#![allow(
    clippy::large_futures,
    clippy::too_many_lines,
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_sign_loss,
    clippy::cast_precision_loss
)]

//! Prompt guard tests: cache safety (static layers never contain dynamic content; the cached prefix
//! is byte-identical across sessions) and tool surface (the core layer's documented tools match the
//! real registered surface; a tool change without a prompt update fails here).

use pa_test_scratch as _; // a private TMPDIR for this test binary, deleted on exit
use std::collections::BTreeSet;
use std::path::Path;

use pa_core::prompts::layers::{CORE_LAYER, OPINIONATED_LAYER, USAGE_LAYER};
use pa_core::prompts::model_prompts::MODEL_PROMPTS_TOML;
use pa_core::prompts::system_prompt::{
    system_prompt_breakdown, BuildSystemPromptOptions, SegmentKind,
};
use pa_core::session_engine::compaction::DEFAULT_THRESHOLD_PERCENT;
use pa_core::skills::load_skills_from_dir;

/// The source checkout root: pa-core lives at `<root>/crates/pa-core`.
fn workspace_root() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .expect("workspace root")
}

fn read_workspace_file(relative: &str) -> String {
    std::fs::read_to_string(workspace_root().join(relative))
        .unwrap_or_else(|error| panic!("read {relative}: {error}"))
}

/// The workspace bundled skills directory (source-checkout layout).
fn bundled_skills_dir() -> std::path::PathBuf {
    workspace_root().join("skills")
}

fn sorted_bundled_skills() -> Vec<pa_core::skills::Skill> {
    let skills_dir = bundled_skills_dir();
    let mut loaded = load_skills_from_dir(&skills_dir, "package");
    loaded
        .skills
        .sort_by(|left, right| left.name.cmp(&right.name));
    loaded.skills
}

// Cache safety

/// Strings that only dynamic segments generate. If one of these ever appears in a static layer
/// file, the cached prefix has started leaking per-session content.
const DYNAMIC_ONLY_MARKERS: &[&str] = &[
    "Working directory:",
    "Conversation log:",
    "Recursive agent depth:",
    "Current date:",
    "<available_skills>",
    "Enabled generic MCP servers:",
    "# Project Context",
    "Pre-installed Python packages:",
    "You are a child agent spawned by",
];

#[pa_test_scratch::pa_test]
#[test]
fn static_layers_contain_no_dynamic_content() {
    let mut layers: Vec<(String, String)> = vec![
        ("core".to_string(), CORE_LAYER.to_string()),
        ("usage".to_string(), USAGE_LAYER.to_string()),
        ("opinionated".to_string(), OPINIONATED_LAYER.to_string()),
        ("model-prompts".to_string(), MODEL_PROMPTS_TOML.to_string()),
    ];
    let layers_dir = workspace_root().join("crates/pa-core/src/prompts/layers");
    for entry in std::fs::read_dir(&layers_dir).expect("read the layer directory") {
        let path = entry.expect("layer entry").path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("md") {
            continue;
        }
        let name = path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .to_string();
        layers.push((
            name,
            std::fs::read_to_string(&path).expect("read layer file"),
        ));
    }
    for (name, text) in &layers {
        for marker in DYNAMIC_ONLY_MARKERS {
            assert!(
                !text.contains(marker),
                "static layer {name} contains dynamic-only marker {marker:?}: \
                 dynamic content must stay in the tail, not the cacheable prefix"
            );
        }
    }
}

#[pa_test_scratch::pa_test]
#[test]
fn cached_prefix_is_stable_across_sessions() {
    let mut options = BuildSystemPromptOptions {
        cwd: "/first/cwd".to_string(),
        messages_path: Some("/first/session.jsonl".to_string()),
        model_prompt_extras: Some("model guidance."),
        skills: sorted_bundled_skills(),
        selected_tools: Some(vec!["python_repl"]),
        ..Default::default()
    };
    let first = system_prompt_breakdown(&options);

    options.cwd = "/completely/different".into();
    options.messages_path = None;
    options.rlm_depth = Some(3);
    options.rlm_parent_agent = Some("orchestrator");
    options.generic_mcp_servers = vec!["slack".into(), "github".into()];
    options.context_files = vec![("AGENTS.md".into(), "Never commit main.".into())];
    options.append_system_prompt = Some("And one more thing.".into());
    let second = system_prompt_breakdown(&options);

    assert_eq!(first.cached_prefix_len, second.cached_prefix_len);
    assert_eq!(
        &first.assembled[..first.cached_prefix_len],
        &second.assembled[..second.cached_prefix_len]
    );
    assert_eq!(
        &first.assembled[..first.cached_prefix_len],
        &format!(
            "{}\n\n{}\n\n{}\n\nmodel guidance.",
            CORE_LAYER.trim(),
            USAGE_LAYER.trim(),
            OPINIONATED_LAYER.trim()
        )
    );

    let first_tail = &first.assembled[first.cached_prefix_len..];
    assert!(first_tail.contains("Current date: "));
    assert!(first_tail.contains("Working directory: /first/cwd"));
    assert!(first_tail.contains("Recursive agent depth: 0 (root)"));
    assert!(first_tail.contains("<available_skills>"));
    assert!(first_tail.contains("Pre-installed Python packages:"));
    let second_tail = &second.assembled[second.cached_prefix_len..];
    assert!(second_tail.contains("/completely/different"));
    assert!(second_tail.contains("Enabled generic MCP servers: `github`, `slack`."));
    assert!(second_tail.contains("Recursive agent depth: 3 (not root)"));
    assert!(second_tail.contains("You are a child agent spawned by orchestrator."));
    assert!(second_tail.contains("# Project Context"));
    assert!(second_tail.ends_with("And one more thing."));

    for segment in &first.segments {
        let inside = first
            .assembled
            .find(&segment.text)
            .is_some_and(|at| at < first.cached_prefix_len);
        assert_eq!(
            inside,
            segment.kind == SegmentKind::Static,
            "segment {} on the wrong side of the cache boundary",
            segment.name
        );
    }
}

// Tool surface

/// Host-request types that are host-internal plumbing, not model-facing
/// programmatic tools (the prompt must not document them).
const INTERNAL_HOST_REQUESTS: &[&str] =
    &["model.info", "mcp.config", "mcp.refresh", "mcp.begin_login"];

/// Map one registered host-request type to the prompt token that documents
/// it. `None` when the request is host-internal.
fn prompt_token_for_host_request(request: &str) -> Option<String> {
    if INTERNAL_HOST_REQUESTS.contains(&request) {
        return None;
    }
    Some(
        match request {
            "rlm.run" => "rlm.spawn",
            "rlm.progress.note" => "rlm.progress_note",
            "plugin.catalog" => "plugin.refresh",
            "plugin.invoke" => "plugin",
            "agent_observe.list" | "agent_message.list_agents" => "agent_observe.list_agents",
            "agent_observe.get" => "agent_observe.get_agent",
            "agent_observe.recent" => "agent_observe.recent_messages",
            other => other,
        }
        .to_string(),
    )
}

/// Kernel-side programmatic tools implemented by the vendored `prime-agent-runtime` package
/// (generic MCP calls). Update together with the runtime sidecar.
const KERNEL_LOCAL_TOKENS: &[&str] = &[
    "mcp.list_tools",
    "mcp.call_tool",
    "mcp.search_tools",
    "mcp.describe_tool",
];

/// Session-bound generic plugin namespace; actual plugin exports are optional and dynamic.
const PLUGIN_NAMESPACE_TOKENS: &[&str] = &[
    "plugin",
    "plugin.refresh",
    "plugin.inventory",
    "plugin.session",
    "plugin.revision",
];

/// A host-request type literal: lowercase dotted name (`rlm.collect`).
fn is_request_type_literal(literal: &str) -> bool {
    !literal.is_empty()
        && literal
            .chars()
            .next()
            .is_some_and(|ch| ch.is_ascii_lowercase())
        && literal
            .chars()
            .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '_' || ch == '.')
        && literal.contains('.')
}

/// Scan the pa-core sources for every host-request type the session engine
/// registers: `handlers.register("<type>", ...)` literals plus
/// `for request_type in [ "<type>", ... ]` loop tables.
fn registered_host_requests() -> BTreeSet<String> {
    let src_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut found = BTreeSet::new();
    let mut stack = vec![src_root];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
                continue;
            }
            if path.extension().and_then(|ext| ext.to_str()) != Some("rs") {
                continue;
            }
            let source = std::fs::read_to_string(&path).expect("read source");
            // Direct registrations: the first string literal after each
            // `.register(` (the request type comes first in the call).
            for remainder in source.split(".register(").skip(1) {
                if let Some(literal) = first_string_literal(remainder) {
                    if is_request_type_literal(&literal) {
                        found.insert(literal);
                    }
                }
            }
            // Loop tables: `for request_type in [ "a.b", ... ]`.
            for remainder in source.split("for request_type in").skip(1) {
                let Some(open) = remainder.find('[') else {
                    continue;
                };
                let Some(close) = remainder[open..].find(']') else {
                    continue;
                };
                for literal in all_string_literals(&remainder[open..open + close]) {
                    if is_request_type_literal(&literal) {
                        found.insert(literal);
                    }
                }
            }
        }
    }
    found
}

fn first_string_literal(text: &str) -> Option<String> {
    let open = text.find('"')?;
    let tail = &text[open + 1..];
    let close = tail.find('"')?;
    Some(tail[..close].to_string())
}

fn all_string_literals(text: &str) -> Vec<String> {
    let mut literals = Vec::new();
    let mut rest = text;
    while let Some(open) = rest.find('"') {
        let tail = &rest[open + 1..];
        match tail.find('"') {
            Some(close) => {
                literals.push(tail[..close].to_string());
                rest = &tail[close + 1..];
            }
            None => break,
        }
    }
    literals
}

/// Kernel-bound REPL names from the real bootstrap code (`rlm`, `bash`,
/// `mcp`), derived from `build_rlm_bootstrap_code`.
fn kernel_bound_names() -> BTreeSet<String> {
    let code = pa_core::kernel::bootstrap::build_rlm_bootstrap_code(&[]);
    let mut names = BTreeSet::new();
    for line in code.lines() {
        let line = line.trim_start();
        if line.starts_with("rlm = ") {
            names.insert("rlm".to_string());
        }
        if line.starts_with("bash = ") {
            names.insert("bash".to_string());
        }
        if line.starts_with("plugin = ") {
            names.insert("plugin".to_string());
        }
        if line.starts_with("history = ") {
            names.insert("history".to_string());
        }
        if let Some(rest) = line.strip_prefix("import rlm.mcp as ") {
            names.insert(rest.trim().to_string());
        }
    }
    names
}

/// One bundled Python skill's public module-level functions (column-zero
/// `def`/`async def` only, so nested helpers stay out).
fn python_skill_functions(package_path: &Path) -> Vec<String> {
    let mut functions = Vec::new();
    let mut stack = vec![package_path.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                // Tests are not importable skill surface.
                if path.file_name().and_then(|name| name.to_str()) != Some("tests") {
                    stack.push(path);
                }
                continue;
            }
            if path.extension().and_then(|ext| ext.to_str()) != Some("py") {
                continue;
            }
            if path
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("test_"))
            {
                continue;
            }
            let Ok(source) = std::fs::read_to_string(&path) else {
                continue;
            };
            for line in source.lines() {
                let after = line
                    .strip_prefix("async def ")
                    .or_else(|| line.strip_prefix("def "));
                if let Some(signature) = after {
                    if let Some(name) = signature.split(['(', ':']).next() {
                        functions.push(name.trim().to_string());
                    }
                }
            }
        }
    }
    functions
}

/// Bundled skills that are auth-gated builtin MCP integrations: they are disabled in sessions whose
/// user is not logged into the integration, so the prompt documents them only through the dynamic
/// skills inventory (and its generic "additional skills may exist" note), not as API surface.
fn auth_gated_bundled_skills() -> BTreeSet<String> {
    pa_core::mcp::BUILTIN_MCP_CATALOG
        .iter()
        .map(|(server, _, _)| server.to_string())
        .collect()
}

/// (import name, public functions) for every bundled Python skill that is
/// always available (auth-gated integrations excluded).
fn bundled_python_skills() -> Vec<(String, Vec<String>)> {
    let gated = auth_gated_bundled_skills();
    sorted_bundled_skills()
        .into_iter()
        .filter(|skill| {
            skill
                .python
                .as_ref()
                .is_none_or(|python| !gated.contains(&python.import_name))
        })
        .filter_map(|skill| {
            let python = skill.python?;
            let mut functions = python_skill_functions(&python.package_path)
                .into_iter()
                .filter(|name| !name.starts_with('_'))
                .collect::<Vec<_>>();
            functions.sort();
            Some((python.import_name, functions))
        })
        .collect()
}

/// The surface tokens the prompt is allowed to document: kernel-bound names, registered host
/// requests, bundled Python skills, and the runtime-package generic MCP and plugin namespace API.
fn allowed_surface_tokens() -> BTreeSet<String> {
    let mut allowed = BTreeSet::new();
    allowed.extend(kernel_bound_names());
    for request in registered_host_requests() {
        if let Some(token) = prompt_token_for_host_request(&request) {
            allowed.insert(token);
        }
    }
    for (import, functions) in bundled_python_skills() {
        allowed.insert(import.clone());
        for function in functions {
            allowed.insert(format!("{import}.{function}"));
        }
    }
    for token in KERNEL_LOCAL_TOKENS.iter().chain(PLUGIN_NAMESPACE_TOKENS) {
        allowed.insert(token.to_string());
    }
    allowed
}

/// Public skill functions the host calls, never the model: they are importable surface, but the
/// model prompt does not document them.
const HOST_ONLY_SKILL_FUNCTIONS: &[(&str, &str)] = &[("read_video", "expand_for_prompt")];

/// The surface tokens the prompt MUST document. Stricter than the allowed set: skill entry points
/// (`run`/`status`) are callable through the module itself, so the module bullet suffices for them.
fn required_surface_tokens() -> BTreeSet<String> {
    let mut required = BTreeSet::new();
    for request in registered_host_requests() {
        if let Some(token) = prompt_token_for_host_request(&request) {
            required.insert(token);
        }
    }
    for (import, functions) in bundled_python_skills() {
        required.insert(import.clone());
        for function in functions {
            if function == "run"
                || function == "status"
                || HOST_ONLY_SKILL_FUNCTIONS.contains(&(import.as_str(), function.as_str()))
            {
                continue;
            }
            required.insert(format!("{import}.{function}"));
        }
    }
    for token in KERNEL_LOCAL_TOKENS.iter().chain(PLUGIN_NAMESPACE_TOKENS) {
        required.insert(token.to_string());
    }
    required
}

/// Surface tokens documented in the core layer: bullet entries whose first
/// backtick token is a lowercase module path.
fn documented_surface_tokens() -> BTreeSet<String> {
    let mut documented = BTreeSet::new();
    for line in CORE_LAYER.lines() {
        let Some(rest) = line.trim_start().strip_prefix("- `") else {
            continue;
        };
        let Some(end) = rest.find('`') else {
            continue;
        };
        let token = rest[..end]
            .split('(')
            .next()
            .unwrap_or_default()
            .trim()
            .trim_start_matches("await ")
            .trim();
        let valid = token
            .chars()
            .next()
            .is_some_and(|ch| ch.is_ascii_lowercase())
            && token
                .chars()
                .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '_' || ch == '.')
            && !token.is_empty();
        if valid {
            documented.insert(token.to_string());
        }
    }
    documented
}

#[pa_test_scratch::pa_test]
#[test]
fn core_layer_documents_the_real_tool_surface() {
    let documented = documented_surface_tokens();
    let allowed = allowed_surface_tokens();
    let required = required_surface_tokens();

    assert!(
        !required.is_empty() && !documented.is_empty(),
        "surface extraction produced nothing; the guard would be vacuous"
    );

    for token in &documented {
        let root = token.split('.').next().expect("non-empty token");
        let known = allowed.contains(token)
            || allowed.contains(root)
            || allowed
                .iter()
                .any(|candidate| candidate.starts_with(&format!("{root}.")));
        assert!(
            known,
            "prompt documents unknown tool {token:?}: a tool-surface change must \
             update prompts/layers/core.md (and this test's token mapping)"
        );
    }

    for token in &required {
        let documented_form = documented.contains(token)
            || documented
                .iter()
                .any(|entry| entry.starts_with(&format!("{token}.")))
            || documented
                .iter()
                .any(|entry| entry.starts_with(token.as_str()) && entry.contains('.'));
        assert!(
            documented_form,
            "tool {token:?} is on the registered surface but the prompt does not \
             document it: update prompts/layers/core.md"
        );
    }
}

// Packaged-set inventory

/// The loadable packaged skill set: the historical TS set at `f62dae4d0` plus fork-owned media
/// readers. The generic `mcp` doc skill is in; the per-service linear/notion pair is out (TS
/// removed theirs when the generic MCP surface landed); the Prime Intellect product skill is out
/// (Weave keeps that inference provider, not its training, sandbox, and compute product surface).
const PACKAGED_SKILL_SET: &[&str] = &[
    "agent-message",
    "agent-observe",
    "attach-image",
    "compact",
    "edit",
    "goal",
    "mcp",
    "read-audio",
    "read-image",
    "read-video",
    "rlm-heartbeat",
    "skill-creator",
    "websearch",
];

/// The loadable skill set is exactly the packaged inventory: the historical TS set plus the media
/// readers this fork ships. The generic `mcp` skill stays markdown-only, and the retired
/// per-service pair stays gone.
#[pa_test_scratch::pa_test]
#[test]
fn bundled_skills_match_the_packaged_set() {
    let skills = sorted_bundled_skills();
    let names: Vec<&str> = skills.iter().map(|skill| skill.name.as_str()).collect();
    let mut expected = PACKAGED_SKILL_SET.to_vec();
    expected.sort_unstable();
    assert_eq!(
        names, expected,
        "the loadable skill set must be exactly the packaged set"
    );
    assert!(
        !names.contains(&"linear") && !names.contains(&"notion"),
        "the per-service MCP skills retired with the generic mcp skill"
    );
    let mcp_skill = skills
        .iter()
        .find(|skill| skill.name == "mcp")
        .expect("the generic mcp skill is packaged");
    assert!(
        mcp_skill.python.is_none(),
        "the mcp skill is documentation for the pre-imported runtime module, not a Python package"
    );
    assert_eq!(
        mcp_skill.description,
        "Use external MCP servers configured in `mcpServers` generically from Python - inspect the configured connections, discover live tool schemas, and call tools without per-service packages."
    );
}

/// The generic mcp skill loads through the normal markdown discovery and renders in the
/// `<available_skills>` inventory exactly like any other markdown skill: the `[skill name
/// location]`-style XML the TS `formatSkillsForPrompt` emits, without a `python_import` line.
#[pa_test_scratch::pa_test]
#[test]
fn generic_mcp_skill_renders_in_the_prompt_inventory() {
    let mut options = BuildSystemPromptOptions {
        cwd: "/w".to_string(),
        messages_path: Some("/log.jsonl".to_string()),
        skills: sorted_bundled_skills(),
        selected_tools: Some(vec!["python_repl"]),
        ..Default::default()
    };
    let breakdown = system_prompt_breakdown(&options);
    let inventory = breakdown
        .segments
        .iter()
        .find(|segment| {
            matches!(segment.kind, SegmentKind::Dynamic)
                && segment.text.contains("<available_skills>")
        })
        .map(|segment| segment.text.clone())
        .expect("the skills inventory segment renders");
    assert!(inventory.contains("<name>mcp</name>"));
    assert!(inventory.contains("<type>markdown</type>"));
    let mcp_block_start = inventory
        .find("<name>mcp</name>")
        .expect("the mcp skill block");
    let mcp_block_end = inventory[mcp_block_start..]
        .find("</skill>")
        .map_or(inventory.len(), |end| mcp_block_start + end);
    let mcp_block = &inventory[mcp_block_start..mcp_block_end];
    assert!(
        !mcp_block.contains("python_import"),
        "a markdown skill never carries a python_import line"
    );
    options.generic_mcp_servers = vec!["notion".into()];
    let second = system_prompt_breakdown(&options);
    assert!(second
        .assembled
        .contains("await mcp.list_tools(\"notion\")"));
}

// Runtime signature and field parity

/// One documented programmatic tool: the core-layer token, the Python source
/// that defines it, and the function name inside that source.
const DOCUMENTED_FUNCTION_SURFACE: &[(&str, &str, &str)] = &[
    ("bash", "prime-agent-runtime/src/rlm/bash.py", "bash"),
    ("edit.run", "skills/edit/src/edit/__init__.py", "run"),
    (
        "websearch.run",
        "skills/websearch/src/websearch/websearch.py",
        "run",
    ),
    (
        "attach_image",
        "skills/attach-image/src/attach_image/attach_image.py",
        "run",
    ),
    (
        "history.status",
        "prime-agent-runtime/src/rlm/history.py",
        "status",
    ),
    (
        "history.read",
        "prime-agent-runtime/src/rlm/history.py",
        "read",
    ),
    (
        "history.search",
        "prime-agent-runtime/src/rlm/history.py",
        "search",
    ),
    (
        "history.edit",
        "prime-agent-runtime/src/rlm/history.py",
        "edit",
    ),
    (
        "rlm.spawn",
        "prime-agent-runtime/src/rlm/__init__.py",
        "spawn",
    ),
    (
        "rlm.create_session",
        "prime-agent-runtime/src/rlm/__init__.py",
        "create_session",
    ),
    (
        "rlm.find_models",
        "prime-agent-runtime/src/rlm/__init__.py",
        "find_models",
    ),
    (
        "rlm.list_subagents",
        "prime-agent-runtime/src/rlm/__init__.py",
        "list_subagents",
    ),
    (
        "rlm.delete_subagent",
        "prime-agent-runtime/src/rlm/__init__.py",
        "delete_subagent",
    ),
    (
        "rlm.rename",
        "prime-agent-runtime/src/rlm/__init__.py",
        "rename",
    ),
    (
        "rlm.collect",
        "prime-agent-runtime/src/rlm/__init__.py",
        "collect",
    ),
    (
        "rlm.progress_note",
        "prime-agent-runtime/src/rlm/__init__.py",
        "progress_note",
    ),
    (
        "agent_message.send",
        "skills/agent-message/src/agent_message/__init__.py",
        "send",
    ),
    (
        "agent_observe.list_agents",
        "skills/agent-observe/src/agent_observe/__init__.py",
        "list_agents",
    ),
    (
        "agent_observe.get_agent",
        "skills/agent-observe/src/agent_observe/__init__.py",
        "get_agent",
    ),
    (
        "agent_observe.recent_messages",
        "skills/agent-observe/src/agent_observe/__init__.py",
        "recent_messages",
    ),
    (
        "compact.run",
        "skills/compact/src/compact/__init__.py",
        "run",
    ),
    (
        "compact.status",
        "skills/compact/src/compact/__init__.py",
        "status",
    ),
    ("goal.create", "skills/goal/src/goal/__init__.py", "create"),
    ("goal.get", "skills/goal/src/goal/__init__.py", "get"),
    (
        "goal.complete",
        "skills/goal/src/goal/__init__.py",
        "complete",
    ),
    (
        "rlm_heartbeat.create",
        "skills/rlm-heartbeat/src/rlm_heartbeat/__init__.py",
        "create",
    ),
    (
        "rlm_heartbeat.list",
        "skills/rlm-heartbeat/src/rlm_heartbeat/__init__.py",
        "list",
    ),
    (
        "rlm_heartbeat.update",
        "skills/rlm-heartbeat/src/rlm_heartbeat/__init__.py",
        "update",
    ),
    (
        "rlm_heartbeat.delete",
        "skills/rlm-heartbeat/src/rlm_heartbeat/__init__.py",
        "delete",
    ),
    (
        "mcp.list_tools",
        "prime-agent-runtime/src/rlm/mcp.py",
        "list_tools",
    ),
    (
        "mcp.call_tool",
        "prime-agent-runtime/src/rlm/mcp.py",
        "call_tool",
    ),
    (
        "mcp.search_tools",
        "prime-agent-runtime/src/rlm/mcp.py",
        "search_tools",
    ),
    (
        "mcp.describe_tool",
        "prime-agent-runtime/src/rlm/mcp.py",
        "describe_tool",
    ),
    ("mcp.reload", "prime-agent-runtime/src/rlm/mcp.py", "reload"),
];

/// The runtime and skill dataclasses whose fields the core layer documents.
const DOCUMENTED_DATACLASSES: &[(&str, &str)] = &[
    ("RLMSpawnHandle", "prime-agent-runtime/src/rlm/__init__.py"),
    (
        "RLMCreateSessionHandle",
        "prime-agent-runtime/src/rlm/__init__.py",
    ),
    ("RLMSubagent", "prime-agent-runtime/src/rlm/__init__.py"),
    (
        "RLMSubagentActivity",
        "prime-agent-runtime/src/rlm/__init__.py",
    ),
    ("RLMChildResult", "prime-agent-runtime/src/rlm/__init__.py"),
    (
        "RLMProgressNoteResult",
        "prime-agent-runtime/src/rlm/__init__.py",
    ),
    ("RLMModel", "prime-agent-runtime/src/rlm/__init__.py"),
];

/// The text between the `(` at `open` and its matching `)`.
fn parenthesized(source: &str, open: usize) -> Option<&str> {
    let mut depth = 0usize;
    for (offset, character) in source[open..].char_indices() {
        match character {
            '(' => depth += 1,
            ')' => {
                depth = depth.checked_sub(1)?;
                if depth == 0 {
                    return Some(&source[open + 1..open + offset]);
                }
            }
            _ => {}
        }
    }
    None
}

fn split_top_level(text: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let mut current = String::new();
    let mut depth = 0usize;
    for character in text.chars() {
        match character {
            '(' | '[' | '{' => {
                depth += 1;
                current.push(character);
            }
            ')' | ']' | '}' => {
                depth = depth.saturating_sub(1);
                current.push(character);
            }
            ',' if depth == 0 => parts.push(std::mem::take(&mut current)),
            _ => current.push(character),
        }
    }
    if !current.trim().is_empty() {
        parts.push(current);
    }
    parts
}

/// Parameter names in declaration order, without `self`, `*`, or `**`.
fn parameter_names(parameters: &str) -> Vec<String> {
    split_top_level(parameters)
        .into_iter()
        .filter_map(|part| {
            let part = part.trim();
            if part.is_empty() || part == "*" || part == "/" {
                return None;
            }
            let name = part
                .split([':', '='])
                .next()
                .unwrap_or_default()
                .trim()
                .trim_start_matches('*')
                .trim();
            if name.is_empty() || name == "self" || name == "cls" {
                return None;
            }
            Some(name.to_string())
        })
        .collect()
}

fn documented_signature(token: &str) -> Option<String> {
    for line in CORE_LAYER.lines() {
        let Some(rest) = line.strip_prefix("- `") else {
            continue;
        };
        let Some(end) = rest.find('`') else {
            continue;
        };
        let signature = &rest[..end];
        if signature.split('(').next() == Some(token) {
            return Some(signature.to_string());
        }
    }
    None
}

fn documented_parameters(token: &str) -> Vec<String> {
    let signature = documented_signature(token)
        .unwrap_or_else(|| panic!("the core layer documents no signature for {token}"));
    let open = signature
        .find('(')
        .unwrap_or_else(|| panic!("the {token} signature has no parameter list"));
    parameter_names(parenthesized(&signature, open).expect("a closed parameter list"))
}

fn python_function_parameters(source: &str, function: &str) -> Option<Vec<String>> {
    let needle = format!("def {function}(");
    let at = source.find(&needle)?;
    let open = at + needle.len() - 1;
    Some(parameter_names(
        parenthesized(source, open).expect("a closed parameter list"),
    ))
}

/// Dataclass field names in declaration order; a docstring and any nested
/// block are skipped.
fn python_dataclass_fields(source: &str, class_name: &str) -> Vec<String> {
    let needle = format!("class {class_name}:");
    let Some(at) = source.find(&needle) else {
        return Vec::new();
    };
    let mut fields = Vec::new();
    let mut in_docstring = false;
    for line in source[at + needle.len()..].lines() {
        if !line.is_empty() && !line.starts_with(' ') {
            break;
        }
        let trimmed = line.trim_start();
        let triple = "\"\"\"";
        if in_docstring {
            in_docstring = !trimmed.ends_with(triple);
            continue;
        }
        if trimmed.starts_with(triple) {
            in_docstring = !(trimmed.len() > triple.len() && trimmed.ends_with(triple));
            continue;
        }
        let Some(rest) = line.strip_prefix("    ") else {
            continue;
        };
        if rest.starts_with(' ') {
            continue;
        }
        let name = rest.split(':').next().unwrap_or_default().trim();
        if !name.is_empty()
            && name != "pass"
            && name
                .chars()
                .all(|character| character.is_alphanumeric() || character == '_')
        {
            fields.push(name.to_string());
        }
    }
    fields
}

#[pa_test_scratch::pa_test]
#[test]
fn core_layer_signatures_match_the_python_surface() {
    for (token, relative, function) in DOCUMENTED_FUNCTION_SURFACE {
        let source = read_workspace_file(relative);
        let runtime = python_function_parameters(&source, function)
            .unwrap_or_else(|| panic!("{relative} defines no function {function} for {token}"));
        assert_eq!(
            documented_parameters(token),
            runtime,
            "the core layer's {token} signature no longer matches {relative}; \
             a new parameter or return-level field must be documented there"
        );
    }
}

#[pa_test_scratch::pa_test]
#[test]
fn core_layer_documents_every_runtime_field() {
    for (class, relative) in DOCUMENTED_DATACLASSES {
        let source = read_workspace_file(relative);
        let fields = python_dataclass_fields(&source, class);
        assert!(!fields.is_empty(), "{relative} has no dataclass {class}");
        let documented = documented_dataclass_fields(class);
        assert!(
            !documented.is_empty(),
            "the core layer lists no field line for {class}; every documented dataclass \
             needs a `- `Class`:` line the guard can read"
        );
        for field in fields {
            assert!(
                documented.contains(&field),
                "the core layer documents no {class}.{field}; keep the handle, roster, \
                 and result field lists whole when the runtime gains a field"
            );
        }
    }
}

/// The field names the core layer lists on one `- Class: ...` line, in
/// order. Segments are semicolon-separated and each starts with a backticked
/// field name, optionally followed by its type; a prose gloss after that is
/// not a field.
fn documented_dataclass_fields(class: &str) -> Vec<String> {
    let prefix = format!("- `{class}`:");
    let Some(line) = CORE_LAYER.lines().find(|line| line.starts_with(&prefix)) else {
        return Vec::new();
    };
    line[prefix.len()..]
        .split(';')
        .filter_map(|segment| {
            let start = segment.find('`')? + 1;
            let end = segment[start..].find('`')? + start;
            Some(
                segment[start..end]
                    .split(':')
                    .next()
                    .unwrap_or_default()
                    .trim()
                    .to_string(),
            )
        })
        .filter(|name| !name.is_empty())
        .collect()
}

/// The reverse of the missing-field guard: a documented field that the
/// runtime dataclass no longer has is stale prompt text, and fails here.
#[pa_test_scratch::pa_test]
#[test]
fn core_layer_documents_no_stale_runtime_fields() {
    for (class, relative) in DOCUMENTED_DATACLASSES {
        let documented = documented_dataclass_fields(class);
        assert!(
            !documented.is_empty(),
            "the core layer lists no field line for {class}; a guard that skips the \
             class would hide a stale field list"
        );
        let source = read_workspace_file(relative);
        let fields = python_dataclass_fields(&source, class);
        for field in &documented {
            assert!(
                fields.contains(field),
                "the core layer documents {class}.{field}, but {relative} has no such \
                 field; a stale field list must shrink with the runtime class"
            );
        }
    }
}

/// The `fn` body that starts at `signature`, through its closing brace.
fn rust_function_body<'a>(source: &'a str, signature: &str) -> &'a str {
    let at = source
        .find(signature)
        .unwrap_or_else(|| panic!("{signature} is not in the source"));
    let rest = &source[at..];
    let end = rest.find("\n}\n").map_or(rest.len(), |end| end + 3);
    &rest[..end]
}

/// The history surface the core layer documents must be the host's own keys.
#[pa_test_scratch::pa_test]
#[test]
fn core_layer_documents_every_history_selector_and_result_key() {
    let region_source = read_workspace_file("crates/pa-core/src/session/region.rs");
    let selector_block = rust_function_body(&region_source, "const SELECTOR_KEYS");
    let selector_block = &selector_block[..selector_block.find(']').expect("a closed key list")];
    for key in all_string_literals(selector_block) {
        assert!(
            CORE_LAYER.contains(&format!("\"{key}\":")),
            "the host accepts the history selector {key:?} but the core layer never shows it"
        );
    }
    assert!(
        CORE_LAYER.contains("\"entry\":"),
        "the record read takes the selector \"entry\" but the core layer never shows it"
    );
    let record_source = read_workspace_file("crates/pa-core/src/session/record.rs");
    for (source, signature) in [
        (region_source.as_str(), "pub fn status("),
        (region_source.as_str(), "fn read_region("),
        (record_source.as_str(), "pub(crate) fn search("),
        (record_source.as_str(), "pub(crate) fn read_entry("),
    ] {
        for key in all_string_literals(rust_function_body(source, signature)) {
            let is_identifier = !key.is_empty()
                && key != "ok"
                && key
                    .chars()
                    .all(|character| character.is_ascii_lowercase() || character == '_');
            if !is_identifier {
                continue;
            }
            assert!(
                CORE_LAYER.contains(&format!("`{key}`")),
                "a history result carries the key {key:?} but the core layer never names it"
            );
        }
    }
}

#[pa_test_scratch::pa_test]
#[test]
fn core_layer_matches_the_compaction_threshold_default() {
    let percent = DEFAULT_THRESHOLD_PERCENT;
    assert!(
        CORE_LAYER.contains(&format!("default {percent}%")),
        "the core layer's compaction threshold no longer matches DEFAULT_THRESHOLD_PERCENT"
    );
}

#[pa_test_scratch::pa_test]
#[test]
fn a_session_without_the_python_repl_names_its_native_tools() {
    let options = BuildSystemPromptOptions {
        cwd: "/w".to_string(),
        selected_tools: Some(vec!["bash", "edit"]),
        skills: sorted_bundled_skills(),
        ..Default::default()
    };
    let prompt = system_prompt_breakdown(&options).assembled;
    assert!(
        prompt.contains("The model-facing tools in this session are `bash`, `edit`."),
        "a session without python_repl must name the tools it does have"
    );
    assert!(
        !prompt.contains("Weave harness has one tool"),
        "the static layer must not claim a single tool the tail replaces"
    );
    assert!(
        !prompt.contains("Pre-installed Python packages:"),
        "a session with no kernel must not be told to install packages into one"
    );

    let default = system_prompt_breakdown(&BuildSystemPromptOptions {
        cwd: "/w".to_string(),
        ..Default::default()
    })
    .assembled;
    assert!(default.contains("Pre-installed Python packages:"));
    assert!(!default.contains("The model-facing tools in this session are"));

    let child = system_prompt_breakdown(&BuildSystemPromptOptions {
        cwd: "/w".to_string(),
        rlm_depth: Some(1),
        ..Default::default()
    })
    .assembled;
    assert!(
        child.contains("You are a child agent; the agent that spawned you is your parent."),
        "a child without a recorded parent name must still read a true sentence"
    );
    assert!(!child.contains("spawned by your parent agent"));
}
