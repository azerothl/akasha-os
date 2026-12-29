//! `aos-agent-worker` — boucle agentic Observe / Think / Act / Reflect / Checkpoint.
//!
//! Usage : `aos-agent-worker --agent-id <id> --bus <addr> --spec-path <path>
//!          [--restore]`

use aos_agent::actions::{
    parse_actions_with_tools, parse_embedded_action_question, strip_reasoning, strip_tool_markup,
    AgentAction, THREAD_FAIL_COULD_NOT_CONTINUE,
};
use aos_agent::assess::{
    is_brief_definition, parse_assess_response, AssessResult, BRIEF_DEFINITION_INSTRUCTION,
};
use aos_agent::canvas_scene::{
    agent_has_canvas_tools, begin_canvas_vision, canvas_action_near_duplicate_reason,
    canvas_critic_approved, canvas_critic_system_prompt, canvas_draw_tool_applies_trait,
    canvas_goal_prefers_scene, canvas_op_succeeded, canvas_reflect_user_content,
    canvas_repeat_stroke_verdict, canvas_scene_prompt_block, canvas_text_only_critic_system_prompt,
    canvas_tool_mutates_scene, canvas_visual_fingerprint, canvas_visual_progress,
    canvas_visual_progress_note, end_canvas_vision, fetch_canvas_aspect,
    fetch_canvas_global_validation, fetch_canvas_scene_digest, global_canvas_validation_due,
    merge_canvas_vision_refs, refresh_canvas_scene_after_op, resolve_resident_vision_model,
    session_model_has_vision, should_run_canvas_critic, strip_vision_image_paths,
    CanvasRepeatVerdict,
};
use aos_agent::context_budget::{
    choose_agent_max_tokens, clamp_spawn_brief, compact_after_prompt_overflow,
    enforce_prompt_budget, estimate_messages_tokens, is_infer_stall_error,
    is_prompt_too_long_error, is_technical_vision_infer_error, memory_text_for_unparsed_turn,
    prompt_budget, sanitize_assistant_for_memory, soft_pressure_threshold, LoopGuard, LoopVerdict,
    DEFAULT_N_CTX_HINT, MAX_INFER_STALL_RETRIES, MAX_OVERFLOW_INFER_RETRIES,
};
use aos_agent::device_tools::{capture_png_path_from_tool_result, invoke_device_tool};
use aos_agent::mcp::{open_mcp_tools_guarded, McpSession};
use aos_agent::module_discovery::{
    active_module_names, discover_module_tools, merge_skill_tools_for_modules,
    missing_module_hints, module_fallback_allowed, tool_in_catalog, tool_unavailable_message,
};
use aos_agent::persist;
use aos_agent::prompt::{compile_system_prompt, optimize_prompt_request, PromptCompileInput};
use aos_agent::skills::{
    load_skills, match_skill_by_action, merge_skill_tools, skill_misuse_hint, SkillDoc,
};
use aos_agent::tool_exec::format_module_invoke_result;
use aos_agent::tools::{
    agent_has_illust_tools, canonicalize_illust_alias, canonicalize_tool_name,
    canvas_draw_strategy_hint, canvas_tool_denied_by_allowlist, canvas_tools_from_module_list,
    caps_for_tools, caps_subset, chat_template_tool_definitions, classify_action,
    illust_draw_strategy_hint, normalize_tool_args, resolve_tool_backend, resolve_usb_io_cap_tool,
    restrict_canvas_tools, select_illust_turn_action, select_tools, select_tools_mode,
    strip_canvas_blocked_runtime_tools, strip_illust_blocked_runtime_tools, ToolBackend, ToolDesc,
};
use aos_agent::{intents, CognitiveState, ControlCmd, ControlResp, ReportPayload};
use aos_proto::local_price::{price_reply, price_reply_with_discount, PriceReply};
use aos_ipc::{BusClient, BusService, ConnectRetry};
use aos_proto::{
    AgentCreateRequest, AgentCreateResponse, AgentGoal, AgentInfo, AgentOutputEvent, AgentSource,
    AgentSpec, AgentState, AgentStepRecord, CancelRequest, ChatAttachment, ChatMessage,
    ChatSessionAppendRequest, ChatSessionGetResponse, ChatSessionIdRequest, DeepPlan,
    DeepPlanStepPatch, DocumentRef, FilesGenerateRequest, FsListRequest, FsReadRequest,
    FsReadResponse, FsWriteRequest, InferParams, InferRequest, MemContextRequest,
    MemContextResponse, MemEpisodicQueryRequest, MemEpisodicWriteRequest, MemHit,
    MemRememberResponse, MemSharedReadRequest, MemSharedWriteRequest, ModelInfo, ModuleInfo,
    ModuleInvokeRequest, ModuleInvokeResponse, NetFetchRequest, PlanAppendLogRequest,
    PlanCreateRequest, PlanDelegateStepRequest, PlanGetRequest, PlanReplaceTreeRequest,
    PlanResponse, PlanStep, PlanStepStatus, PlanUpdateStepRequest, TaskNode, TaskNodeStatus,
    TokenEvent, WebBrowseRequest, WebBrowseResponse, WebSearchRequest,
    WebSearchResponse,
};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::{mpsc, Mutex};

/// Poll budget for `agent.await` (non–Deep Thinking).
const AGENT_AWAIT_DEFAULT_SECS: u64 = 90;
/// Deep Thinking children often need several minutes per delegated step.
const AGENT_AWAIT_DEEP_SECS: u64 = 300;

fn agent_await_still_running_message(child_id: &str, waited_secs: u64) -> String {
    format!(
        "agent.await: {child_id} toujours en cours après {waited_secs}s — \
         l'enfant travaille encore (pas bloqué). Réessaie agent.await. \
         Ne recrée pas son travail (notes/scaffold) en parallèle."
    )
}

enum WorkerCmd {
    Resume,
    Steer(String),
    ActDecision {
        act_id: String,
        approved: bool,
    },
    ChildFinished {
        child_id: String,
        result: String,
        ok: bool,
    },
}

/// Attente max d'une réponse `user.ask` (bornée aussi par le timeout du goal).
const USER_ASK_TIMEOUT: Duration = Duration::from_secs(10 * 60);
/// Silence max sur le flux d'inférence (horloge remise à zéro à chaque token).
const INFER_STALL_IDLE: Duration = Duration::from_secs(180);

enum AskWait {
    Answer(String),
    Timeout { waited_secs: u64 },
    Killed,
}

struct Shared {
    state: Mutex<CognitiveState>,
    paused: AtomicBool,
    prompt_policy_dirty: AtomicBool,
    current_inference: Mutex<Option<u64>>,
    cmd_tx: mpsc::Sender<WorkerCmd>,
    /// Résultats poussés par agentd quand un sous-agent atteint un état terminal.
    child_results: Mutex<HashMap<String, (String, bool)>>,
    /// Sous-agents déjà intégrés (évite un double inject après `agent.await`).
    consumed_child_results: Mutex<HashSet<String>>,
    /// Politique S6 phase 2 (live via `ControlCmd::SetPolicy`, défaut = spec).
    policy: Mutex<aos_proto::AgentPolicy>,
}

fn parse_args() -> (String, String, PathBuf, bool) {
    let mut agent_id = None;
    let mut bus = None;
    let mut spec_path = None;
    let mut restore = false;
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--agent-id" => agent_id = args.next(),
            "--bus" => bus = args.next(),
            "--spec-path" => spec_path = args.next().map(PathBuf::from),
            "--restore" => restore = true,
            // Compat legacy CLI
            "--directive" | "--caps" | "--model" => {
                let _ = args.next();
            }
            _ => {}
        }
    }
    (
        agent_id.expect("--agent-id requis"),
        bus.expect("--bus requis"),
        spec_path.expect("--spec-path requis"),
        restore,
    )
}

async fn report(bus: &BusClient, agent_id: &str, event: AgentOutputEvent) {
    let _ = bus
        .call::<ReportPayload, bool>(
            intents::REPORT,
            &ReportPayload {
                agent_id: agent_id.to_string(),
                event,
            },
            vec![],
        )
        .await;
}

fn load_mcp_secrets(agent_id: &str) -> HashMap<String, String> {
    let path = PathBuf::from("var/agents")
        .join(agent_id)
        .join("mcp_secrets.json");
    let map = std::fs::read_to_string(&path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default();
    let _ = std::fs::remove_file(&path);
    map
}

/// When the spec has no model_id, inherit the bound chat session's model so
/// model.infer does not fall back to installed default_chat.
async fn inherit_session_model(bus: &BusClient, spec: &mut AgentSpec) {
    if spec
        .model_id
        .as_ref()
        .map(|s| !s.trim().is_empty())
        .unwrap_or(false)
    {
        return;
    }
    let Some(sid) = spec
        .session_id
        .as_ref()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
    else {
        return;
    };
    let Ok(resp) = bus
        .call::<ChatSessionIdRequest, ChatSessionGetResponse>(
            "chat.session.get",
            &ChatSessionIdRequest {
                session_id: sid.to_string(),
            },
            vec![],
        )
        .await
    else {
        return;
    };
    if let Some(mid) = resp.meta.model_id.filter(|s| !s.trim().is_empty()) {
        spec.model_id = Some(mid);
        let _ = persist::write_spec(spec);
    }
}

/// Webcam describe needs an mmproj. Bind a resident vision model when the
/// chat session default is text-only or unspecified (`model_id: null`).
async fn inherit_device_vision_model(bus: &BusClient, spec: &mut AgentSpec) {
    if !spec.tools.iter().any(|t| t == "device.camera.capture") {
        return;
    }
    let Ok(models) = bus
        .call::<(), Vec<ModelInfo>>("model.list", &(), vec![])
        .await
    else {
        return;
    };
    let Some(vid) =
        aos_agent::canvas_scene::resident_vision_model_id(spec.model_id.as_deref(), &models)
    else {
        return;
    };
    if spec.model_id.as_deref() != Some(vid.as_str()) {
        spec.model_id = Some(vid);
        let _ = persist::write_spec(spec);
    }
}

/// True for ActorDenied / PermissionDenied — not JSON fields like `os_permission`.
fn outcome_looks_like_missing_cap(outcome: &str) -> bool {
    aos_agent::capability_policy::outcome_looks_like_missing_cap(outcome)
}

fn missing_cap_hint(canonical: &str) -> String {
    if canonical.starts_with("module.install") {
        "module.install".to_string()
    } else if canonical.starts_with("module.compile") {
        "module.compile".to_string()
    } else if canonical.starts_with("web.") || canonical.starts_with("net.") {
        "net.connect:*".to_string()
    } else if canonical.starts_with("media.") {
        "media.generate".to_string()
    } else if canonical.starts_with("device.camera") {
        "device.camera.capture".to_string()
    } else if canonical.starts_with("device.mic") {
        "device.mic.capture".to_string()
    } else if canonical.starts_with("device.usb") {
        "device.usb.io".to_string()
    } else if canonical.starts_with("fs.") {
        "fs.write:**".to_string()
    } else if canonical.contains('.') {
        let mod_name = canonical.split('.').next().unwrap_or("?");
        format!("tool.invoke:{mod_name}")
    } else {
        "tool.invoke:*".to_string()
    }
}

fn append_usb_busy_hint(outcome: &mut String, action: &str) {
    if !canonicalize_tool_name(action).starts_with("device.usb") {
        return;
    }
    let lower = outcome.to_ascii_lowercase();
    if lower.contains("périphérique occupé")
        || lower.contains("peripherique occupe")
        || lower.contains("device busy")
    {
        outcome.push_str(
            "\n[hint] périphérique occupé — fermez l'autre appli qui utilise le port, puis réessayez.",
        );
    }
}

fn agent_has_device_capture_tools(tools: &[String]) -> bool {
    tools.iter().any(|t| t.starts_with("device."))
}

#[tokio::main]
async fn main() {
    let (agent_id, bus_addr, spec_path, restore) = parse_args();
    let mut spec: AgentSpec =
        serde_json::from_str(&std::fs::read_to_string(&spec_path).expect("lecture spec.json"))
            .expect("parse spec.json");
    spec.agent_id = agent_id.clone();

    let bus = match BusClient::connect_with_retry(
        &bus_addr,
        format!("agent:{agent_id}"),
        ConnectRetry::daemon_boot(),
    )
    .await
    {
        Ok(b) => b,
        Err(e) => {
            eprintln!("[aos-agent-worker] bus unavailable at {bus_addr}: {e}");
            std::process::exit(1);
        }
    };

    if spec.execution_backend.is_external_harness() {
        aos_agent::harness_backend::ensure_harness_caps(&mut spec);
        let _ = persist::write_spec(&spec);
        aos_agent::harness_backend::run(bus, bus_addr, spec, restore).await;
        return;
    }

    let (cmd_tx, mut cmd_rx) = mpsc::channel::<WorkerCmd>(16);

    let mut state = if restore {
        persist::read_state(&agent_id)
            .unwrap_or_else(|| CognitiveState::new(agent_id.clone(), spec.caps.clone()))
    } else {
        CognitiveState::new(agent_id.clone(), spec.caps.clone())
    };
    state.goal = Some(spec.goal.clone());
    state.parent_id = spec.parent_id.clone();
    state.cap_set_snapshot = spec.caps.clone();
    let deep = spec.cognitive_mode.is_deep_thinking();
    state.deep_thinking = deep;
    if deep {
        state.needs_plan = true;
    }

    let shared = Arc::new(Shared {
        state: Mutex::new(state),
        paused: AtomicBool::new(false),
        prompt_policy_dirty: AtomicBool::new(false),
        current_inference: Mutex::new(None),
        cmd_tx: cmd_tx.clone(),
        child_results: Mutex::new(HashMap::new()),
        consumed_child_results: Mutex::new(HashSet::new()),
        policy: Mutex::new(spec.policy.clone().unwrap_or_default()),
    });

    let restore_clarification = restore
        && shared
            .state
            .lock()
            .await
            .trace
            .last()
            .is_some_and(|step| step.action == "local.clarify");
    if !restore || restore_clarification {
        if let Some(reply) = local_price_reply(&spec) {
            if !matches!(reply, PriceReply::Computed(_)) {
                register_worker_control(&bus_addr, &bus, &agent_id, &shared);
            }
            run_local_price(&bus, &spec, &shared, &mut cmd_rx, reply).await;
            return;
        }
    }

    inherit_session_model(&bus, &mut spec).await;
    inherit_device_vision_model(&bus, &mut spec).await;

    let mut definition_only =
        !restore && plain_native_goal(&spec) && is_brief_definition(&spec.goal.statement);

    // Skills + tools + MCP + modules installés (catalogue dynamique)
    let mut skill_docs = load_skills(&spec.skills);
    let (mut tool_ids, canvas_exported) = if definition_only {
        (Vec::new(), Vec::new())
    } else {
        resolve_installed_tool_ids(&bus, &mut spec, &skill_docs).await
    };
    let _ = persist::write_spec(&spec);
    let mcp_secrets = load_mcp_secrets(&agent_id);
    let (mut mcp_sessions, mcp_tools) =
        open_mcp_tools_guarded(&spec.mcp_servers, &mcp_secrets, &bus).await;
    let mut module_tools = if definition_only {
        Vec::new()
    } else {
        discover_module_tools(&bus).await
    };
    module_tools.extend(mcp_tools.clone());
    let mut tools = select_tools_mode(&tool_ids, &module_tools, deep);
    strip_canvas_blocked_runtime_tools(&mut tools, &spec.tools);
    strip_illust_blocked_runtime_tools(&mut tools, &spec.tools);
    derive_tool_caps(&mut spec, &tools);

    if definition_only {
        retain_definition_tools(&mut tools);
    }

    // Optional prompt optimize
    if spec.optimize_prompt && spec.system_prompt.is_none() {
        if let Ok(opt) = optimize_prompt_now(&bus, &spec).await {
            spec.system_prompt = Some(opt);
            let _ = persist::write_spec(&spec);
        }
    }

    if definition_only {
        install_definition_prompt(&shared).await;
    } else {
        install_system_prompt(&bus, &shared, &spec, &skill_docs, &tools).await;
    }

    // Index documents
    index_documents(&bus, &agent_id, &spec.caps, &spec.documents).await;
    register_worker_control(&bus_addr, &bus, &agent_id, &shared);

    report(
        &bus,
        &agent_id,
        AgentOutputEvent::StateChanged {
            state: AgentState::Running,
        },
    )
    .await;

    let started = Instant::now();
    let max_steps = spec.goal.max_steps;
    let timeout = Duration::from_secs(spec.goal.timeout_secs);
    let data_refs: Vec<String> = spec.documents.iter().map(|d| d.path.clone()).collect();

    // Seed + task.assess + mémoire (ordre : assess → plan si besoin → mémoire ciblée)
    let is_child = spec.parent_id.is_some();
    let fresh_start = !restore || shared.state.lock().await.step == 0;
    if fresh_start {
        if is_child {
            {
                let mut st = shared.state.lock().await;
                st.complexity = Some("simple".into());
                st.needs_plan = false;
                st.push_user(&format!(
                    "Brief sous-agent : {}\nCritères : {:?}\n\
                     Consulte la mémoire ([mem.bootstrap]) pour accélérer, puis agis. \
                     Pas de plan.update (tu es un sous-agent).",
                    spec.goal.statement, spec.goal.success_criteria
                ));
            }
            bootstrap_memory_recall(
                &bus,
                &shared,
                &agent_id,
                &spec.goal.statement,
                "brief sous-agent",
            )
            .await;
        } else {
            let assess = require_canvas_plan(
                run_task_assess(&bus, &shared, &spec, &spec.goal.statement, "démarrage").await,
                &spec,
            );
            apply_assess_to_runtime(
                &bus,
                &shared,
                &mut spec,
                &mut skill_docs,
                &mut tools,
                &module_tools,
                &assess,
            )
            .await;
            {
                let mut st = shared.state.lock().await;
                if definition_only {
                    st.push_user(&spec.goal.statement);
                } else if assess.is_complex() {
                    let canvas_draw = agent_has_canvas_tools(&spec.tools);
                    let illust_draw = agent_has_illust_tools(&spec.tools);
                    let msg = if canvas_draw {
                        format!(
                            "Goal à accomplir : {}\nCritères : {:?}\n\
                             Classification : complex — {}. \
                             Dessin canvas : un seul auteur (toi). Pas de agent.spawn — \
                             {} \
                             media.image.generate interdit.",
                            spec.goal.statement,
                            spec.goal.success_criteria,
                            assess.reason,
                            canvas_draw_strategy_hint(&canvas_exported)
                        )
                    } else if illust_draw {
                        format!(
                            "Goal à accomplir : {}\nCritères : {:?}\n\
                             Classification : complex — {}. \
                             Illustration : un seul auteur (toi). Pas de agent.spawn — \
                             {} \
                             media.image.generate interdit.",
                            spec.goal.statement,
                            spec.goal.success_criteria,
                            assess.reason,
                            illust_draw_strategy_hint()
                        )
                    } else if st.deep_thinking || spec.cognitive_mode.is_deep_thinking() {
                        format!(
                            "Goal à accomplir : {}\nCritères : {:?}\n\
                             Classification : complex — {}. \
                             Première action obligatoire : plan.create avec un arbre hiérarchique. \
                             Si le goal est une évaluation / conseil : analyser et répondre \
                             (goal.complete) — ne pas module.scaffold sauf demande explicite de construire. \
                             Délègue les nœuds lourds via plan.delegate_step ; après spawn, \
                             réessaie agent.await tant que l'enfant tourne (ne duplique pas son travail). \
                             memory.recall sur le nœud / brief courant (pas sur le goal entier).",
                            spec.goal.statement, spec.goal.success_criteria, assess.reason
                        )
                    } else {
                        format!(
                            "Goal à accomplir : {}\nCritères : {:?}\n\
                             Classification : complex — {}. \
                             Tant qu'aucun plan n'est enregistré, appelle plan.update avec des nœuds atomiques. \
                             Une fois le plan accepté, exécute la première étape avec son outil. \
                             Si des nœuds sont indépendants (pas de dépendance de données), \
                             délègue-les en parallèle via agent.spawn (briefs COURTS auto-suffisants, \
                             tools/docs minimaux — pas de dump parent) puis agent.await ; \
                             n'exécute en solo que les nœuds séquentiels ou légers. \
                             memory.recall sur le nœud / brief courant (pas sur le goal entier).",
                            spec.goal.statement, spec.goal.success_criteria, assess.reason
                        )
                    };
                    st.push_user(&msg);
                } else {
                    st.push_user(&format!(
                        "Goal à accomplir : {}\nCritères : {:?}\n\
                         Classification : simple — {}. \
                         La mémoire vient d'être consultée ([mem.bootstrap]) : réutilise-la ; \
                         affiner avec memory.recall si besoin avant une recherche externe, puis agis.",
                        spec.goal.statement, spec.goal.success_criteria, assess.reason
                    ));
                }
            }
            if !definition_only && !assess.is_complex() {
                bootstrap_memory_recall(
                    &bus,
                    &shared,
                    &agent_id,
                    &spec.goal.statement,
                    "démarrage",
                )
                .await;
            }
        }
    }

    if fresh_start {
        let mut st = shared.state.lock().await;
        if aos_agent::capability_policy::goal_needs_interactive_auth(&spec.goal.statement)
            && !st.task_capability.interactive_auth_notice_posted
        {
            st.task_capability.interactive_auth_flagged = true;
            st.task_capability.interactive_auth_notice_posted = true;
            st.push_user(&format!(
                "[runtime] {}",
                aos_agent::capability_policy::interactive_auth_runtime_message()
            ));
        }
    }

    let mut pending_steer: Option<String> = None;
    let mut terminal: Option<AgentState> = None;
    let mut loop_guard = LoopGuard::default();
    let restored_noops = {
        let st = shared.state.lock().await;
        st.trace
            .iter()
            .rev()
            .take_while(|record| record.action == "noop")
            .count() as u32
    };
    loop_guard.restore_noop_streak(restored_noops);
    if let Some(reason) = loop_guard.exhausted_abort_reason() {
        {
            let mut st = shared.state.lock().await;
            st.artifacts.push(reason.clone());
            st.push_user(&format!("[runtime] {reason}"));
        }
        report(
            &bus,
            &agent_id,
            AgentOutputEvent::Error {
                message: reason.clone(),
            },
        )
        .await;
        report(
            &bus,
            &agent_id,
            AgentOutputEvent::Log {
                line: reason.clone(),
            },
        )
        .await;
        terminal = Some(AgentState::Failed);
    }
    let mut last_canvas_scene_png: Option<String> = None;
    let mut pending_illustration_refs: Vec<String> = Vec::new();
    let mut pending_illustration_run: Option<String> = None;
    let mut illustration_wait_marker = String::new();
    let mut last_device_capture_png: Option<String> = None;
    let mut device_describe_hinted = false;
    let mut device_no_vision_hinted = false;
    let mut last_canvas_visual = None;
    let mut final_canvas_visual_review_pending = false;
    let mut canvas_final_correction_attempts = 0u8;
    let mut n_ctx_hint = DEFAULT_N_CTX_HINT;
    let mut skill_consider_done = false;
    let mut steer_count = 0u32;
    let mut recent_steers: Vec<String> = Vec::new();
    let session_key = spec
        .session_id
        .clone()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| format!("agent:{agent_id}"));

    while terminal.is_none() {
        // Pause / steer handling between steps
        while shared.paused.load(Ordering::SeqCst) {
            match cmd_rx.recv().await {
                Some(WorkerCmd::Resume) => {
                    shared.paused.store(false, Ordering::SeqCst);
                    report(
                        &bus,
                        &agent_id,
                        AgentOutputEvent::StateChanged {
                            state: AgentState::Running,
                        },
                    )
                    .await;
                }
                Some(WorkerCmd::Steer(d)) => {
                    pending_steer = Some(d);
                    shared.paused.store(false, Ordering::SeqCst);
                }
                Some(WorkerCmd::ActDecision { .. }) => {}
                Some(WorkerCmd::ChildFinished {
                    child_id,
                    result,
                    ok,
                }) => {
                    record_child_finished(&shared, child_id, result, ok).await;
                }
                None => {
                    terminal = Some(AgentState::Killed);
                    break;
                }
            }
        }
        if terminal.is_some() {
            break;
        }

        if let Some(d) = pending_steer.take() {
            if std::mem::take(&mut definition_only) {
                tool_ids = resolve_installed_tool_ids(&bus, &mut spec, &skill_docs)
                    .await
                    .0;
                module_tools = discover_module_tools(&bus).await;
                module_tools.extend(mcp_tools.clone());
                tools = select_tools_mode(&tool_ids, &module_tools, deep);
                strip_canvas_blocked_runtime_tools(&mut tools, &spec.tools);
                strip_illust_blocked_runtime_tools(&mut tools, &spec.tools);
                derive_tool_caps(&mut spec, &tools);
                let _ = persist::write_spec(&spec);
                install_system_prompt(&bus, &shared, &spec, &skill_docs, &tools).await;
            }
            shared.state.lock().await.push_user(&format!("[steer] {d}"));
            steer_count = steer_count.saturating_add(1);
            recent_steers.push(d.clone());
            if recent_steers.len() > 8 {
                recent_steers.remove(0);
            }
            report(
                &bus,
                &agent_id,
                AgentOutputEvent::Log {
                    line: format!("steer : {d}"),
                },
            )
            .await;
            if steer_count >= 2 {
                let tokens = {
                    let st = shared.state.lock().await;
                    estimate_messages_tokens(&st.working_memory) as u64
                };
                maybe_agent_skill_consider(
                    &bus,
                    &session_key,
                    "steer",
                    &recent_steers,
                    tokens,
                    &mut skill_consider_done,
                )
                .await;
                install_system_prompt(&bus, &shared, &spec, &skill_docs, &tools).await;
            }
            if is_child {
                bootstrap_memory_recall(&bus, &shared, &agent_id, &d, "steer").await;
            } else {
                let assess = require_canvas_plan(
                    run_task_assess(&bus, &shared, &spec, &d, "steer").await,
                    &spec,
                );
                apply_assess_to_runtime(
                    &bus,
                    &shared,
                    &mut spec,
                    &mut skill_docs,
                    &mut tools,
                    &module_tools,
                    &assess,
                )
                .await;
                maybe_enable_document_delivery(
                    &bus,
                    &shared,
                    &mut spec,
                    &mut skill_docs,
                    &mut tools,
                    &module_tools,
                    &d,
                )
                .await;
                if assess.is_complex() {
                    let needs_new_plan = shared.state.lock().await.task_graph.is_empty();
                    if needs_new_plan {
                        shared.state.lock().await.push_user(
                            "[steer] Tâche devenue complexe — appelle plan.update avant d'agir.",
                        );
                    } else {
                        let q = shared
                            .state
                            .lock()
                            .await
                            .current_task_title()
                            .unwrap_or_else(|| d.clone());
                        bootstrap_memory_recall(&bus, &shared, &agent_id, &q, "steer").await;
                    }
                } else {
                    bootstrap_memory_recall(&bus, &shared, &agent_id, &d, "steer").await;
                }
            }
        }

        // Non-blocking drain of steer / child-done while running
        while let Ok(cmd) = cmd_rx.try_recv() {
            match cmd {
                WorkerCmd::Steer(d) if definition_only => {
                    pending_steer = Some(d);
                    break;
                }
                WorkerCmd::Steer(d) => {
                    shared.state.lock().await.push_user(&format!("[steer] {d}"));
                    maybe_enable_document_delivery(
                        &bus,
                        &shared,
                        &mut spec,
                        &mut skill_docs,
                        &mut tools,
                        &module_tools,
                        &d,
                    )
                    .await;
                }
                WorkerCmd::ChildFinished {
                    child_id,
                    result,
                    ok,
                } => {
                    record_child_finished(&shared, child_id, result, ok).await;
                }
                WorkerCmd::Resume | WorkerCmd::ActDecision { .. } => {}
            }
        }
        if pending_steer.is_some() {
            continue;
        }
        drain_child_finished_into_memory(&bus, &agent_id, &shared).await;

        // Rendering is asynchronous. Poll its state without another model turn,
        // keeping pause/steer and the goal deadline responsive between polls.
        if started.elapsed() < timeout {
            if let (Some(run_id), Some(sid)) = (pending_illustration_run.as_deref(), spec.session_id.as_deref()) {
                let status = tokio::time::timeout(Duration::from_secs(3),
                    bus.call::<_, aos_proto::IllustGetResponse>("illust.get",
                        &aos_proto::IllustGetRequest { session_id: sid.into() }, vec![])).await;
                match status {
                    Ok(Ok(response)) if aos_agent::device_tools::illustration_run_is_pending(&response.doc, run_id) => {
                        let marker = format!("Illustration : passe {:?} en cours", response.doc.image_run.as_ref().unwrap().phase);
                        if marker != illustration_wait_marker {
                            report(&bus, &agent_id, AgentOutputEvent::Log {line:marker.clone()}).await;
                            illustration_wait_marker = marker;
                        }
                        tokio::time::sleep(Duration::from_millis(500)).await;
                        continue;
                    }
                    Ok(Ok(response)) => {
                        let outcome = serde_json::to_string(&response).unwrap_or_default();
                        pending_illustration_refs = aos_agent::device_tools::illustration_image_refs(&outcome);
                        let mut st = shared.state.lock().await;
                        st.push_tool("illust.get", &outcome);
                        if st.advance_illust_image_plan("illust.get", &outcome) {
                            report(&bus, &agent_id, AgentOutputEvent::PlanUpdated {nodes:st.task_graph.clone()}).await;
                        }
                        pending_illustration_run = None;
                        illustration_wait_marker.clear();
                    }
                    _ => {
                        // A failed observation is not a failed render and must not
                        // cause regeneration or another GPU inference.
                        tokio::time::sleep(Duration::from_millis(500)).await;
                        continue;
                    }
                }
            }
        }

        let step = {
            let mut st = shared.state.lock().await;
            st.step += 1;
            st.step
        };

        if step > max_steps {
            let reason = format!("max_steps ({max_steps}) atteint");
            shared.state.lock().await.artifacts.push(reason.clone());
            report(
                &bus,
                &agent_id,
                AgentOutputEvent::Error {
                    message: reason.clone(),
                },
            )
            .await;
            report(&bus, &agent_id, AgentOutputEvent::Log { line: reason }).await;
            terminal = Some(AgentState::Failed);
            break;
        }
        if started.elapsed() > timeout {
            let reason = "timeout goal atteint".to_string();
            shared.state.lock().await.artifacts.push(reason.clone());
            report(
                &bus,
                &agent_id,
                AgentOutputEvent::Error {
                    message: reason.clone(),
                },
            )
            .await;
            report(&bus, &agent_id, AgentOutputEvent::Log { line: reason }).await;
            terminal = Some(AgentState::Failed);
            break;
        }
        if let Some(max_tok) = spec.budget.max_tokens {
            let used = shared.state.lock().await.tokens_used;
            if used >= max_tok {
                let reason = format!("budget tokens atteint ({used}/{max_tok})");
                shared.state.lock().await.artifacts.push(reason.clone());
                report(&bus, &agent_id, AgentOutputEvent::Error { message: reason }).await;
                terminal = Some(AgentState::Failed);
                break;
            }
        }

        // Observe: rappel mémoire périodique sur le nœud courant (sinon le goal)
        if step > 1 && step % 4 == 0 {
            let query = {
                let st = shared.state.lock().await;
                st.current_task_title()
                    .unwrap_or_else(|| spec.goal.statement.clone())
            };
            inject_mem_context(&bus, &shared, &agent_id, &query).await;
        }

        // Budget prompt avant infer (aligné n_ctx − max_gen)
        let gen_tokens = {
            let st = shared.state.lock().await;
            choose_agent_max_tokens(&st.working_memory, &spec.goal.statement)
        };
        let budget = prompt_budget(n_ctx_hint, gen_tokens);
        {
            let tokens = {
                let st = shared.state.lock().await;
                estimate_messages_tokens(&st.working_memory)
            };
            let thresh = soft_pressure_threshold(n_ctx_hint, gen_tokens);
            if tokens >= thresh {
                maybe_agent_skill_consider(
                    &bus,
                    &session_key,
                    "pressure",
                    &recent_steers,
                    tokens as u64,
                    &mut skill_consider_done,
                )
                .await;
            }
        }
        {
            let mut st = shared.state.lock().await;
            if let Some(sum) = enforce_prompt_budget(&mut st.working_memory, budget, 6) {
                let _ = bus
                    .call::<MemEpisodicWriteRequest, MemRememberResponse>(
                        "mem.episodic_write",
                        &MemEpisodicWriteRequest {
                            namespace: format!("agent:{agent_id}"),
                            text: sum,
                            metadata: serde_json::json!({"kind":"compaction"}),
                            pinned: false,
                            ..Default::default()
                        },
                        vec![],
                    )
                    .await;
            }
        }

        let current_task = shared.state.lock().await.current_task_title();
        report(
            &bus,
            &agent_id,
            AgentOutputEvent::Progress {
                step,
                max_steps,
                current_task: current_task.clone(),
            },
        )
        .await;

        let step_t0 = Instant::now();
        let infer_t0 = Instant::now();
        if !definition_only {
            // Refresh callable module tools after install/uninstall.
            module_tools = discover_module_tools(&bus).await;
            module_tools.extend(mcp_tools.clone());
            tools = select_tools_mode(
                &tool_ids,
                &module_tools,
                spec.cognitive_mode.is_deep_thinking(),
            );
            strip_canvas_blocked_runtime_tools(&mut tools, &spec.tools);
            strip_illust_blocked_runtime_tools(&mut tools, &spec.tools);
        }
        if shared.prompt_policy_dirty.swap(false, Ordering::SeqCst) {
            if definition_only {
                install_definition_prompt(&shared).await;
            } else {
                install_system_prompt(&bus, &shared, &spec, &skill_docs, &tools).await;
            }
        }
        // Think (+ retry PromptTooLong : trim + réduction max_tokens)
        let mut prompt_retries = 0u32;
        let mut stall_retries = 0u32;
        let mut gen_tokens = gen_tokens;
        let canvas_agent = agent_has_canvas_tools(&spec.tools);
        let mut step_refs = data_refs.clone();
        let canvas_sid = spec.session_id.clone();
        if let Some(ref png) = last_canvas_scene_png.take() {
            if session_model_has_vision(&bus, spec.model_id.as_deref()).await {
                step_refs = merge_canvas_vision_refs(&step_refs, png);
            }
        } else if canvas_agent {
            if let Some(sid) = canvas_sid.as_deref() {
                let aspect = fetch_canvas_aspect(&bus, sid).await;
                if let Some(png) =
                    begin_canvas_vision(&bus, sid, aspect, spec.model_id.as_deref()).await
                {
                    step_refs = merge_canvas_vision_refs(&step_refs, &png);
                }
            }
        }
        if !pending_illustration_refs.is_empty() {
            let attached = session_model_has_vision(&bus, spec.model_id.as_deref()).await;
            if let Some(feedback) = aos_agent::device_tools::illustration_vision_feedback(
                pending_illustration_refs.len(), attached,
            ) {
                shared.state.lock().await.push_user(feedback);
            }
            if attached {
                step_refs = merge_canvas_vision_refs(&step_refs, "");
                step_refs.append(&mut pending_illustration_refs);
            } else {
                pending_illustration_refs.clear();
            }
        }
        let mut infer_spec = spec.clone();
        if let Some(ref png) = last_device_capture_png {
            if let Some(vid) =
                resolve_resident_vision_model(&bus, infer_spec.model_id.as_deref()).await
            {
                infer_spec.model_id = Some(vid.clone());
                if spec.model_id.as_deref() != Some(vid.as_str()) {
                    spec.model_id = Some(vid);
                    let _ = persist::write_spec(&spec);
                }
                if !step_refs.iter().any(|p| p == png) {
                    step_refs.push(png.clone());
                }
                if !device_describe_hinted {
                    shared.state.lock().await.push_user(
                        "[runtime] PNG webcam jointe à ce tour. Décris uniquement le contenu visible de l'image. N'invente pas un bureau Windows. N'appelle pas describe_image. Ensuite {\"thought\":\"…\",\"action\":\"goal.complete\",\"args\":{\"summary\":\"…\"}}.",
                    );
                    device_describe_hinted = true;
                }
            } else if !device_no_vision_hinted {
                shared.state.lock().await.push_user(
                    "[runtime] Photo webcam enregistrée, mais aucun modèle vision (projecteur d'image) n'est chargé. Interdit d'inventer le contenu. Appelle goal.complete : capture OK ; charge Gemma 4 / LLaVA dans Modèles pour l'analyse.",
                );
                device_no_vision_hinted = true;
            }
        }
        let canvas_active = canvas_agent
            && step_refs.iter().any(|p| {
                let lower = p.to_ascii_lowercase();
                lower.ends_with(".png") || lower.ends_with(".jpg") || lower.ends_with(".jpeg")
            });
        let infer = loop {
            match infer_turn(
                &bus,
                &shared,
                &infer_spec,
                &tools,
                &step_refs,
                &mut cmd_rx,
                gen_tokens,
            )
            .await
            {
                InferOutcome::Text(t) => break Ok(t),
                InferOutcome::Aborted => break Err(InferControl::Continue),
                InferOutcome::Fatal(e)
                    if is_prompt_too_long_error(&e)
                        && prompt_retries < MAX_OVERFLOW_INFER_RETRIES =>
                {
                    prompt_retries += 1;
                    eprintln!(
                        "prompt overflow — compaction silencieuse max_tokens réduit \
                         (retry {prompt_retries}/{MAX_OVERFLOW_INFER_RETRIES} ; {e})"
                    );
                    {
                        let mut st = shared.state.lock().await;
                        if let Some(sum) = compact_after_prompt_overflow(
                            &mut st.working_memory,
                            &mut n_ctx_hint,
                            &mut gen_tokens,
                            &e,
                        ) {
                            let _ = bus
                                .call::<MemEpisodicWriteRequest, MemRememberResponse>(
                                    "mem.episodic_write",
                                    &MemEpisodicWriteRequest {
                                        namespace: format!("agent:{agent_id}"),
                                        text: sum,
                                        metadata: serde_json::json!({
                                            "kind": "compaction",
                                            "reason": "prompt_too_long"
                                        }),
                                        pinned: false,
                                        ..Default::default()
                                    },
                                    vec![],
                                )
                                .await;
                        }
                    }
                    let tokens = {
                        let st = shared.state.lock().await;
                        estimate_messages_tokens(&st.working_memory) as u64
                    };
                    maybe_agent_skill_consider(
                        &bus,
                        &session_key,
                        "overflow",
                        &recent_steers,
                        tokens,
                        &mut skill_consider_done,
                    )
                    .await;
                }
                InferOutcome::Fatal(e)
                    if is_infer_stall_error(&e) && stall_retries < MAX_INFER_STALL_RETRIES =>
                {
                    stall_retries += 1;
                    report(
                        &bus,
                        &agent_id,
                        AgentOutputEvent::Log {
                            line: format!(
                                "timeout inférence — nouvel essai ({stall_retries}/{MAX_INFER_STALL_RETRIES})"
                            ),
                        },
                    )
                    .await;
                    continue;
                }
                InferOutcome::Fatal(e) if is_technical_vision_infer_error(&e) => {
                    eprintln!("vision refs ignorées (pas de mmproj) : {e}");
                    step_refs = strip_vision_image_paths(&step_refs);
                    if canvas_active {
                        if let Some(sid) = canvas_sid.as_deref() {
                            end_canvas_vision(&bus, sid).await;
                        }
                    }
                    continue;
                }
                InferOutcome::Fatal(e) => {
                    if is_prompt_too_long_error(&e) {
                        eprintln!("prompt overflow après {prompt_retries} retries : {e}");
                        report(
                            &bus,
                            &agent_id,
                            AgentOutputEvent::Error {
                                message: THREAD_FAIL_COULD_NOT_CONTINUE.into(),
                            },
                        )
                        .await;
                    } else {
                        report(&bus, &agent_id, AgentOutputEvent::Error { message: e }).await;
                    }
                    terminal = Some(AgentState::Failed);
                    break Err(InferControl::Fail);
                }
                InferOutcome::Steer(d) => {
                    pending_steer = Some(d);
                    break Err(InferControl::Continue);
                }
            }
        };
        let infer = match infer {
            Ok(t) => t,
            Err(InferControl::Continue) => {
                if canvas_active {
                    if let Some(sid) = canvas_sid.as_deref() {
                        end_canvas_vision(&bus, sid).await;
                    }
                }
                continue;
            }
            Err(InferControl::Fail) => {
                if canvas_active {
                    if let Some(sid) = canvas_sid.as_deref() {
                        end_canvas_vision(&bus, sid).await;
                    }
                }
                break;
            }
        };
        if canvas_active {
            if let Some(sid) = canvas_sid.as_deref() {
                end_canvas_vision(&bus, sid).await;
            }
        }
        let infer_ms = infer_t0.elapsed().as_millis() as u64;
        let (reasoning, clean_text) = aos_agent::actions::split_reasoning(&infer.text);
        let full_text = if clean_text.is_empty() && !reasoning.is_empty() {
            String::new()
        } else {
            clean_text
        };

        let mut batch_actions = parse_actions_with_tools(&infer.text, &tools);
        for action in &mut batch_actions {
            action.action =
                aos_agent::capability_policy::resolve_display_action_name(&action.action);
        }
        let parsed_ok = !batch_actions.is_empty();
        if canvas_agent && batch_actions.len() > 1 {
            // Canvas feedback is only meaningful after the previous op has
            // been committed, exported, and re-read. Executing a whole tool
            // batch lets identical shapes bypass the trace-based duplicate
            // guard and makes vision critique stale for every op after the
            // first one.
            batch_actions.truncate(1);
            shared.state.lock().await.push_user(
                "[runtime] Canvas : une seule opération par tour. L'opération a été exécutée ; relis la capture et le digest avant la suivante.",
            );
        }
        let illust_agent = agent_has_illust_tools(&spec.tools);
        if illust_agent {
            for action in &mut batch_actions {
                action.action = canonicalize_illust_alias(&action.action);
            }
            if batch_actions.len() > 1 {
                let pick = select_illust_turn_action(&batch_actions);
                let chosen = batch_actions.swap_remove(pick);
                batch_actions.clear();
                batch_actions.push(chosen);
                shared.state.lock().await.push_user(
                    "[runtime] Illustration : une seule action JSON par tour. Les autres ont été ignorées — enchaîne après le résultat.",
                );
            }
        }
        if batch_actions.is_empty() {
            let prose = full_text.trim();
            let device_png_attached = last_device_capture_png
                .as_ref()
                .is_some_and(|png| step_refs.iter().any(|p| p == png));
            if device_png_attached && prose.chars().count() >= 24 {
                batch_actions.push(AgentAction {
                    thought: "description de la capture webcam".into(),
                    action: "goal.complete".into(),
                    args: serde_json::json!({ "summary": prose }),
                });
            } else if last_device_capture_png.is_some()
                && !device_png_attached
                && (device_no_vision_hinted || device_describe_hinted)
            {
                batch_actions.push(AgentAction {
                    thought: "capture sans analyse vision".into(),
                    action: "goal.complete".into(),
                    args: serde_json::json!({
                        "summary": "Capture webcam enregistrée. Analyse visuelle impossible : aucun modèle vision (projecteur d'image) n'est chargé. Charge Gemma 4 ou LLaVA dans Modèles, puis redemande ce que montre la photo."
                    }),
                });
            } else if definition_only && is_definition_sentence(prose) {
                let (action, args) = if prose.ends_with('?') {
                    ("user.ask", serde_json::json!({ "question": prose }))
                } else {
                    ("goal.complete", serde_json::json!({ "summary": prose }))
                };
                batch_actions.push(AgentAction {
                    thought: "réponse à la définition".into(),
                    action: action.into(),
                    args,
                });
            } else if (aos_proto::chat_user_wants_advisory(&spec.goal.statement)
                || spec.cognitive_mode.is_deep_thinking())
                && prose.chars().count() >= 80
            {
                // Advisory / Deep Thinking deliverables may finish as prose.
                // Treating that as noop used to loop on invalid-JSON until fail.
                batch_actions.push(AgentAction {
                    thought: if spec.cognitive_mode.is_deep_thinking() {
                        "réponse Deep Thinking complète".into()
                    } else {
                        "réponse advisory complète".into()
                    },
                    action: "goal.complete".into(),
                    args: serde_json::json!({ "summary": prose }),
                });
            } else {
                let diagnostic = if aos_proto::chat_user_wants_advisory(&spec.goal.statement)
                    || spec.cognitive_mode.is_deep_thinking()
                {
                    "aucune action JSON détectée : pour une évaluation/conseil ou un livrable Deep Thinking, émets une seule action JSON `goal.complete` avec `args.summary` (ou `user.ask` pour une question à l'humain) ; ne crée pas de note ni de module.".to_string()
                } else {
                    aos_agent::actions::unparsed_action_diagnostic_ex(
                        &infer.text,
                        infer.generated_tokens,
                        gen_tokens,
                        canvas_agent,
                    )
                };
                batch_actions.push(AgentAction {
                    thought: if reasoning.is_empty() {
                        String::new()
                    } else {
                        reasoning.chars().take(400).collect()
                    },
                    action: "noop".into(),
                    args: serde_json::json!({
                        "_runtime_diagnostic": diagnostic
                    }),
                });
            }
        }
        // A native call can have no surrounding prose. Retain the parsed
        // request, not the XML or a misleading "no action" diagnostic.
        // Leave the actual success/failure to the subsequent tool result.
        let memory_text = if parsed_ok {
            let prose = strip_tool_markup(&full_text);
            if prose.is_empty() {
                let call = &batch_actions[0];
                let request = serde_json::json!({"action":call.action,"args":call.args}).to_string();
                if batch_actions.len() == 1 && request.chars().count() <= 3500 {
                    request
                } else {
                    // Avoid a partial JSON object or a misleading partial batch.
                    "[Appels demandés, voir les résultats des outils.]".into()
                }
            } else {
                prose
            }
        } else {
            memory_text_for_unparsed_turn(
                &batch_actions[0].action,
                &batch_actions[0].args,
                &full_text,
            )
        };
        let memory_parsed_ok = parsed_ok || batch_actions[0].action == "goal.complete";
        shared
            .state
            .lock()
            .await
            .push_assistant(&sanitize_assistant_for_memory(
                &memory_text,
                memory_parsed_ok,
            ));

        let action_log = if batch_actions.len() == 1 {
            batch_actions[0].action.clone()
        } else {
            batch_actions
                .iter()
                .map(|a| a.action.as_str())
                .collect::<Vec<_>>()
                .join("+")
        };
        report(
            &bus,
            &agent_id,
            AgentOutputEvent::Log {
                line: format!(
                    "step {step} action={action_log} thought={}",
                    truncate(&batch_actions[0].thought, 80)
                ),
            },
        )
        .await;

        let tool_t0 = Instant::now();
        let mut action = batch_actions[0].clone();
        let mut act_result = ActResult::Continue(String::new());
        let mut tool_result = String::new();
        let mut step_fail_reason: Option<String> = None;
        let mut step_child_id: Option<String> = None;
        let mut step_sources: Vec<AgentSource> = Vec::new();
        let mut multi_continue = false;
        let mut canvas_scene_changed = false;

        'run_actions: for (action_idx, step_action) in batch_actions.iter().enumerate() {
            if terminal.is_some() {
                break;
            }
            action = step_action.clone();
            // Reject exact replays before issuing them. A post-write warning is
            // too late for a vector canvas because the duplicate is visible.
            let canonical_action = canonicalize_tool_name(&action.action);
            let canvas_stage_block = {
                let st = shared.state.lock().await;
                st.canvas_read_gate_reason(&canonical_action)
                    .map(str::to_string)
            };
            let canvas_scene_block = if canonical_action != "canvas.compose"
                && canvas_draw_tool_applies_trait(&canonical_action)
                && tools.iter().any(|tool| tool.name == "canvas.compose")
                && canvas_goal_prefers_scene(&spec.goal.statement)
            {
                let st = shared.state.lock().await;
                let has_existing_traits = st.trace.iter().any(|record| {
                    if record.action != "canvas.get" {
                        return false;
                    }
                    serde_json::from_str::<aos_proto::CanvasGetResponse>(&record.tool_result)
                        .map(|canvas| !canvas.ops.is_empty())
                        .unwrap_or(false)
                });
                let has_agent_traits = st.trace.iter().any(|record| {
                    canvas_draw_tool_applies_trait(record.action.trim())
                        && record.action.trim() != "canvas.compose"
                        && canvas_op_succeeded(&record.tool_result)
                });
                if !has_existing_traits && !has_agent_traits {
                    Some(
                        "illustration canvas : commence par canvas.compose avec args.scene (pas scene_spec), incluant subject_kind, view et layout {subject_kind,view,parts:[{element_id,role,parent_id,side}]}. Déclare chaque membre séparément, son parent, son côté proche/éloigné et répartis les attaches sur le corps (pour un quadrupède de profil, deux pattes aux épaules et deux aux hanches). N'envoie pas une scène de famille inconnue comme validée : elle restera à vérifier. Le validateur renvoie les éléments et contraintes en défaut ; corrige ces éléments avant export. Pour les formes, x,y est le coin haut-gauche et w,h la taille.",
                    )
                } else {
                    None
                }
            } else {
                None
            };
            let duplicate_canvas_op = {
                let st = shared.state.lock().await;
                canvas_action_near_duplicate_reason(&st.trace, &canonical_action, &action.args)
            };
            let illust_sheet_repeat = if canonical_action == "illust.render_sheet"
                && agent_has_illust_tools(&spec.tools)
            {
                let st = shared.state.lock().await;
                let already = st.trace.iter().rev().take(4).any(|rec| {
                    canonicalize_tool_name(&rec.action) == "illust.render_sheet"
                        && !rec.tool_result.starts_with("ERREUR")
                });
                if already {
                    Some(
                        "[runtime] Planche déjà rendue dans ce run. Interdit de re-appeler \
                         illust.render_sheet. Prochaine action EXACTE : \
                         {\"thought\":\"review\",\"action\":\"illust.review\",\"args\":{}}"
                            .to_string(),
                    )
                } else {
                    None
                }
            } else {
                None
            };
            let one = if let Some(reason) = canvas_stage_block {
                ActResult::Continue(reason)
            } else if let Some(reason) = canvas_scene_block {
                ActResult::Continue(reason.into())
            } else if let Some(reason) = duplicate_canvas_op {
                ActResult::Continue(reason)
            } else if let Some(reason) = illust_sheet_repeat {
                ActResult::Continue(reason)
            } else if should_gate_action(&spec, &action.action) {
                match gate_action(
                    &bus,
                    &shared,
                    &mut cmd_rx,
                    &spec,
                    &action,
                    &agent_id,
                    timeout,
                    started,
                )
                .await
                {
                    GateWait::Proceed => {
                        execute_action(
                            &bus,
                            &shared,
                            &mut spec,
                            &tools,
                            &skill_docs,
                            &mut mcp_sessions,
                            &action,
                        )
                        .await
                    }
                    GateWait::Denied => {
                        if aos_agent::capability_policy::is_web_tool(&action.action) {
                            {
                                let mut st = shared.state.lock().await;
                                aos_agent::capability_policy::mark_web_denied(
                                    &mut st.task_capability,
                                );
                            }
                            maybe_post_web_access_notice(&bus, &spec, &shared).await;
                        }
                        ActResult::Continue("action refusée par l'utilisateur".into())
                    }
                    GateWait::Killed => {
                        terminal = Some(AgentState::Killed);
                        ActResult::Continue("interrompu pendant l'attente d'autorisation".into())
                    }
                }
            } else {
                execute_action(
                    &bus,
                    &shared,
                    &mut spec,
                    &tools,
                    &skill_docs,
                    &mut mcp_sessions,
                    &action,
                )
                .await
            };

            match one {
                ActResult::Continue(outcome) => {
                    if aos_agent::workspace_operations::is_operation_tool(&canonical_action) {
                        shared.state.lock().await.record_workspace_operation(
                            &canonical_action,
                            &action.args,
                            &outcome,
                        );
                    }
                    let mut outcome = outcome;
                    if outcome_looks_like_missing_cap(&outcome) {
                        let canonical = canonicalize_tool_name(&action.action);
                        let hint = missing_cap_hint(&canonical);
                        {
                            let mut st = shared.state.lock().await;
                            outcome = aos_agent::capability_policy::follow_up_missing_cap(
                                &mut st.task_capability,
                                &canonical,
                                &outcome,
                                &hint,
                            );
                        }
                        maybe_post_web_access_notice(&bus, &spec, &shared).await;
                    }
                    append_usb_busy_hint(&mut outcome, &action.action);
                    if canvas_tool_mutates_scene(&action.action) && canvas_op_succeeded(&outcome) {
                        if let Some(sid) = spec.session_id.as_deref().filter(|s| !s.is_empty()) {
                            let scene = refresh_canvas_scene_after_op(&bus, sid, &outcome).await;
                            outcome = scene.text;
                            if let Some(png) = scene.png_path {
                                if let Some(current) = canvas_visual_fingerprint(&png) {
                                    if let Some(previous) = last_canvas_visual {
                                        let progress = canvas_visual_progress(previous, current);
                                        outcome.push_str(&format!(
                                            "\n\n{}",
                                            canvas_visual_progress_note(progress)
                                        ));
                                        if !progress.meaningful_change {
                                            shared.state.lock().await.push_user(
                                                "[runtime] Le vérificateur visuel ne voit presque aucun changement. Ne répète pas cette forme : choisis une pièce distincte ou modifie une séquence existante.",
                                            );
                                        }
                                    }
                                    last_canvas_visual = Some(current);
                                } else {
                                    outcome.push_str(
                                        "\n\n[canvas visual verifier] indisponible : PNG exporté inaccessible au worker.",
                                    );
                                }
                                last_canvas_scene_png = Some(png);
                                canvas_scene_changed = true;
                            }
                        }
                    }
                    {
                        let illust = canonicalize_tool_name(&action.action);
                        if matches!(illust.as_str(), "illust.generate_image" | "illust.refine_image" | "illust.get") {
                            pending_illustration_run = aos_agent::device_tools::illustration_running_run(&outcome);
                        }
                        if matches!(
                            illust.as_str(),
                            "illust.render_sheet" | "illust.export" | "illust.get" | "illust.review"
                        ) {
                            pending_illustration_refs = aos_agent::device_tools::illustration_image_refs(&outcome);
                        }
                        if (matches!(
                            illust.as_str(),
                            "illust.set_brief"
                                | "illust.compose"
                                | "illust.render_sheet"
                                | "illust.review"
                                | "illust.export"
                        ) || (spec.tools.iter().any(|t| t == "illust.generate_image")
                            && matches!(illust.as_str(), "illust.generate_image" | "illust.get"))) && !outcome.starts_with("ERREUR")
                        {
                            let mut st = shared.state.lock().await;
                            let image_pipeline = spec.tools.iter().any(|t| t == "illust.generate_image");
                            if if image_pipeline { st.advance_illust_image_plan(&illust, &outcome) } else { st.complete_current_plan_node() } {
                                let _ = report(
                                    &bus,
                                    &agent_id,
                                    AgentOutputEvent::PlanUpdated {
                                        nodes: st.task_graph.clone(),
                                    },
                                )
                                .await;
                            }
                            let nudge = match illust.as_str() {
                                "illust.set_brief" => Some(
                                    "[runtime] Pour le moteur image, appelle illust.generate_image avec construction décrivant pose, appuis, contacts, espèce et composition, sans détails de finition. Les passes seront publiées progressivement. Consulte ensuite illust.get; needs_review exige une inspection visuelle. Si le moteur est absent, signale l'erreur. Réserve illust.compose aux demandes vectorielles explicites.",
                                ),
                                "illust.compose" => Some(
                                    "[runtime] Aperçu de la passe publié. Si construction_phase n'est pas final, continue la construction avec illust.compose en conservant la pose et les passes précédentes. Vérifie les proportions, contacts et chevauchements avant les détails. Pour final, fournis parts avec les contours visibles et l'habillage complet, puis illust.render_sheet et illust.review. Un score structurel ne valide pas la qualité visuelle.",
                                ),
                                "illust.render_sheet" => Some(
                                    "[runtime] Planche OK. Interdit de re-appeler render_sheet. \
                                     Prochaine action EXACTE : \
                                     {\"thought\":\"review\",\"action\":\"illust.review\",\"args\":{}}",
                                ),
                                "illust.review" => Some(
                                    "[runtime] Si review a des errors (no_authored_contour/ellipse_only/not_stretched/center_coords), redessine la scène avec des paths complets et conserve les détails demandés. Sinon illust.export.",
                                ),
                                _ => None,
                            };
                            if let Some(msg) = nudge {
                                st.push_user(msg);
                            }
                        }
                    }
                    if canonicalize_tool_name(&action.action).starts_with("device.camera") {
                        if let Some(path) = capture_png_path_from_tool_result(&outcome) {
                            last_device_capture_png = Some(path);
                        }
                    }
                    let mut one_tool_result = outcome.clone();
                    if let Some(child) = extract_child_id(&action.action, &outcome, &action.args) {
                        step_child_id = Some(child);
                    }
                    let sources = collect_sources(&action.action, &action.args, &outcome);
                    if !sources.is_empty() {
                        step_sources.extend(sources);
                    }
                    if action.action == "web.search" && !step_sources.is_empty() {
                        one_tool_result = format!(
                            "{} résultat(s) : {}",
                            step_sources.len(),
                            step_sources
                                .iter()
                                .take(3)
                                .map(|s| s.title.as_str())
                                .collect::<Vec<_>>()
                                .join(" · ")
                        );
                    }
                    if !outcome.is_empty() {
                        let mut st = shared.state.lock().await;
                        if canvas_tool_mutates_scene(&action.action) {
                            st.push_canvas_tool(&action.action, &outcome);
                        } else {
                            st.push_tool(&action.action, &outcome);
                        }
                        maybe_report_plan_advance_after_canvas_draw(
                            &bus,
                            &agent_id,
                            &mut st,
                            &action.action,
                            &outcome,
                        )
                        .await;
                    }
                    if !tool_result.is_empty() && !one_tool_result.is_empty() {
                        tool_result.push('\n');
                    }
                    tool_result.push_str(&one_tool_result);
                    act_result = ActResult::Continue(tool_result.clone());
                    multi_continue = true;
                    if action_idx + 1 < batch_actions.len() && terminal.is_none() {
                        continue 'run_actions;
                    }
                }
                other => {
                    act_result = other;
                    break 'run_actions;
                }
            }
        }
        let tool_ms = tool_t0.elapsed().as_millis() as u64;

        match act_result {
            ActResult::AskUser { question, choices } => {
                let body = format_user_question(&question, &choices);
                report(
                    &bus,
                    &agent_id,
                    AgentOutputEvent::Log {
                        line: format!("user.ask : {body}"),
                    },
                )
                .await;
                post_user_question(&bus, &spec, &body).await;
                shared.paused.store(true, Ordering::SeqCst);
                report(
                    &bus,
                    &agent_id,
                    AgentOutputEvent::StateChanged {
                        state: AgentState::Blocked,
                    },
                )
                .await;
                let remaining = timeout.saturating_sub(started.elapsed());
                let ask_wait = USER_ASK_TIMEOUT.min(remaining.max(Duration::from_secs(15)));
                match wait_user_answer(&shared, &mut cmd_rx, ask_wait).await {
                    AskWait::Killed => {
                        terminal = Some(AgentState::Killed);
                        tool_result = "interrompu en attendant l'utilisateur".into();
                    }
                    AskWait::Timeout { waited_secs } => {
                        let mins = (waited_secs / 60).max(1);
                        report(
                            &bus,
                            &agent_id,
                            AgentOutputEvent::Log {
                                line: format!("user.ask.timeout : {mins} min"),
                            },
                        )
                        .await;
                        post_ask_timeout(&bus, &spec, mins).await;
                        report(
                            &bus,
                            &agent_id,
                            AgentOutputEvent::StateChanged {
                                state: AgentState::Running,
                            },
                        )
                        .await;
                        tool_result = format!(
                            "(aucune réponse après {mins} min — continue avec les infos disponibles ; ne repose pas la même question tout de suite)"
                        );
                        shared
                            .state
                            .lock()
                            .await
                            .push_tool("user.ask", &tool_result);
                    }
                    AskWait::Answer(answer) => {
                        report(
                            &bus,
                            &agent_id,
                            AgentOutputEvent::StateChanged {
                                state: AgentState::Running,
                            },
                        )
                        .await;
                        tool_result = if aos_agent::capability_policy::question_looks_like_capability_prompt(
                            &question,
                        ) {
                            format!(
                                "réponse utilisateur : {answer}. {}",
                                aos_agent::capability_policy::user_reply_not_os_grant_message()
                            )
                        } else {
                            format!("réponse utilisateur : {answer}")
                        };
                        shared
                            .state
                            .lock()
                            .await
                            .push_tool("user.ask", &tool_result);
                    }
                }
            }
            ActResult::Continue(outcome) if !multi_continue => {
                let mut outcome = outcome;
                if outcome_looks_like_missing_cap(&outcome) {
                    let canonical = canonicalize_tool_name(&action.action);
                    let hint = missing_cap_hint(&canonical);
                    {
                        let mut st = shared.state.lock().await;
                        outcome = aos_agent::capability_policy::follow_up_missing_cap(
                            &mut st.task_capability,
                            &canonical,
                            &outcome,
                            &hint,
                        );
                    }
                    maybe_post_web_access_notice(&bus, &spec, &shared).await;
                }
                append_usb_busy_hint(&mut outcome, &action.action);
                if canvas_tool_mutates_scene(&action.action) && canvas_op_succeeded(&outcome) {
                    if let Some(sid) = spec.session_id.as_deref().filter(|s| !s.is_empty()) {
                        let scene = refresh_canvas_scene_after_op(&bus, sid, &outcome).await;
                        outcome = scene.text;
                        if let Some(png) = scene.png_path {
                            if let Some(current) = canvas_visual_fingerprint(&png) {
                                if let Some(previous) = last_canvas_visual {
                                    let progress = canvas_visual_progress(previous, current);
                                    outcome.push_str(&format!(
                                        "\n\n{}",
                                        canvas_visual_progress_note(progress)
                                    ));
                                    if !progress.meaningful_change {
                                        shared.state.lock().await.push_user(
                                            "[runtime] Le vérificateur visuel ne voit presque aucun changement. Ne répète pas cette forme : choisis une pièce distincte ou modifie une séquence existante.",
                                        );
                                    }
                                }
                                last_canvas_visual = Some(current);
                            } else {
                                outcome.push_str(
                                    "\n\n[canvas visual verifier] indisponible : PNG exporté inaccessible au worker.",
                                );
                            }
                            last_canvas_scene_png = Some(png);
                            canvas_scene_changed = true;
                        }
                    }
                }
                if canonicalize_tool_name(&action.action).starts_with("device.camera") {
                    if let Some(path) = capture_png_path_from_tool_result(&outcome) {
                        last_device_capture_png = Some(path);
                    }
                }
                if matches!(canonicalize_tool_name(&action.action).as_str(),
                    "illust.render_sheet" | "illust.export" | "illust.get" | "illust.review" | "illust.resolve_image") {
                    pending_illustration_refs = aos_agent::device_tools::illustration_image_refs(&outcome);
                }
                if matches!(canonicalize_tool_name(&action.action).as_str(), "illust.generate_image" | "illust.refine_image" | "illust.get") {
                    pending_illustration_run = aos_agent::device_tools::illustration_running_run(&outcome);
                }
                if spec.tools.iter().any(|t| t == "illust.generate_image") {
                    let mut st = shared.state.lock().await;
                    if st.advance_illust_image_plan(&canonicalize_tool_name(&action.action), &outcome) {
                        report(&bus, &agent_id, AgentOutputEvent::PlanUpdated { nodes: st.task_graph.clone() }).await;
                    }
                }
                tool_result = outcome.clone();
                step_child_id = extract_child_id(&action.action, &outcome, &action.args);
                step_sources = collect_sources(&action.action, &action.args, &outcome);
                if action.action == "web.search" && !step_sources.is_empty() {
                    tool_result = format!(
                        "{} résultat(s) : {}",
                        step_sources.len(),
                        step_sources
                            .iter()
                            .take(3)
                            .map(|s| s.title.as_str())
                            .collect::<Vec<_>>()
                            .join(" · ")
                    );
                }
                if !outcome.is_empty() {
                    let mut st = shared.state.lock().await;
                    if canvas_tool_mutates_scene(&action.action) {
                        st.push_canvas_tool(&action.action, &outcome);
                    } else {
                        st.push_tool(&action.action, &outcome);
                    }
                    maybe_report_plan_advance_after_canvas_draw(
                        &bus,
                        &agent_id,
                        &mut st,
                        &action.action,
                        &outcome,
                    )
                    .await;
                }
            }
            ActResult::Continue(_) => {}
            ActResult::Complete(summary) => {
                let canvas_ready = if canvas_agent {
                    shared.state.lock().await.canvas_plan_is_complete()
                        && !final_canvas_visual_review_pending
                } else {
                    true
                };
                if !canvas_ready {
                    tool_result = "canvas : goal.complete refusé avant la fin du plan de composition et l'export final. Continue avec une seule pièce distincte, puis appelle canvas.export.".into();
                    shared.state.lock().await.push_user(&tool_result);
                } else {
                    tool_result = summary.clone();
                    // Verifier pass
                    let ok = verify_goal(&bus, &shared, &spec, &summary).await;
                    if ok {
                        shared.state.lock().await.artifacts.push(summary.clone());
                        report(
                            &bus,
                            &agent_id,
                            AgentOutputEvent::Log {
                                line: format!("goal.complete : {summary}"),
                            },
                        )
                        .await;
                        terminal = Some(AgentState::Done);
                    } else {
                        shared.state.lock().await.push_user(
                            "Le vérificateur estime que les critères ne sont pas remplis. Continue.",
                        );
                    }
                }
            }
            ActResult::Fail(reason) => {
                tool_result = reason.clone();
                step_fail_reason = Some(reason.clone());
                report(
                    &bus,
                    &agent_id,
                    AgentOutputEvent::Error {
                        message: reason.clone(),
                    },
                )
                .await;
                report(
                    &bus,
                    &agent_id,
                    AgentOutputEvent::Log {
                        line: format!("goal.fail : {reason}"),
                    },
                )
                .await;
                terminal = Some(AgentState::Failed);
            }
        }

        match loop_guard.observe(&action.action, &tool_result) {
            LoopVerdict::Ok => {}
            LoopVerdict::Warn(msg) => {
                report(&bus, &agent_id, AgentOutputEvent::Log { line: msg.clone() }).await;
                shared
                    .state
                    .lock()
                    .await
                    .push_user(&format!("[runtime] {msg}"));
            }
            LoopVerdict::Abort(reason) => {
                let visible_reason = if action.action == "noop" && !tool_result.trim().is_empty() {
                    format!("{reason}. Dernier diagnostic : {}", tool_result.trim())
                } else {
                    reason.clone()
                };
                shared
                    .state
                    .lock()
                    .await
                    .artifacts
                    .push(visible_reason.clone());
                report(
                    &bus,
                    &agent_id,
                    AgentOutputEvent::Error {
                        message: visible_reason.clone(),
                    },
                )
                .await;
                report(
                    &bus,
                    &agent_id,
                    AgentOutputEvent::Log {
                        line: visible_reason.clone(),
                    },
                )
                .await;
                shared
                    .state
                    .lock()
                    .await
                    .push_user(&format!("[runtime] {visible_reason}"));
                step_fail_reason = Some(visible_reason);
                terminal = Some(AgentState::Failed);
            }
        }

        // Independent whole-scene check every three canvas mutations. This is
        // deterministic and remains available when the selected model is text-only.
        let global_feedback = if terminal.is_none()
            && canvas_agent
            && global_canvas_validation_due(canvas_scene_changed, step)
        {
            if let Some(sid) = spec.session_id.as_deref().filter(|sid| !sid.is_empty()) {
                fetch_canvas_global_validation(&bus, sid, &spec.goal.statement, false)
                    .await
                    .filter(|report| !report.issues.is_empty())
                    .map(|report| report.prompt_block())
            } else {
                None
            }
        } else {
            None
        };
        if let Some(feedback) = &global_feedback {
            shared.state.lock().await.working_memory.push((
                "system".into(),
                format!("{feedback}\nCorrige les séquences signalées avant de poursuivre."),
            ));
            report(
                &bus,
                &agent_id,
                AgentOutputEvent::Reflection {
                    text: feedback.clone(),
                },
            )
            .await;
        }

        // Critic: after every canvas stroke (scene PNG). Skip the periodic
        // generic critic on device-capture agents — it prefixes canvas advice
        // and loops webcam goals after a successful snap.
        let skip_device_critic = !canvas_agent && agent_has_device_capture_tools(&spec.tools);
        let skip_advisory_critic = aos_proto::chat_user_wants_advisory(&spec.goal.statement);
        let model_reflection = if terminal.is_none()
            && pending_illustration_run.is_none()
            && !skip_device_critic
            && !skip_advisory_critic
            && should_run_canvas_critic(canvas_agent, canvas_scene_changed, step)
        {
            reflect(&bus, &shared, &spec).await
        } else {
            None
        };
        let reflection = match (global_feedback, model_reflection) {
            (Some(global), Some(model)) => Some(format!("{global}\n\n{model}")),
            (Some(global), None) => Some(global),
            (None, model) => model,
        };

        let skill_pairs: Vec<(String, Vec<String>)> = skill_docs
            .iter()
            .map(|s| (s.name.clone(), s.tools.clone()))
            .collect();
        let (tool_kind, mcp_server, skill) = classify_action(&action.action, &tools, &skill_pairs);
        let record = AgentStepRecord {
            step,
            thought: action.thought.clone(),
            response: full_text,
            action: action_log,
            args: action.args.clone(),
            tool_kind,
            mcp_server,
            skill,
            tool_result,
            reflection,
            duration_ms: step_t0.elapsed().as_millis() as u64,
            infer_ms,
            tool_ms,
            prompt_tokens: infer.prompt_tokens,
            generated_tokens: infer.generated_tokens,
            ttft_ms: infer.ttft_ms,
            tok_s: infer.tok_s,
            current_task: current_task.clone(),
            ts_ms: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_millis() as u64)
                .unwrap_or(0),
            fail_reason: step_fail_reason,
            child_id: step_child_id,
            sources: step_sources,
        };
        {
            let mut st = shared.state.lock().await;
            st.tokens_used += record.generated_tokens as u64;
            st.trace.push(record.clone());
            if let Some(verdict) = canvas_repeat_stroke_verdict(&st.trace, &action.action) {
                match verdict {
                    CanvasRepeatVerdict::Warn(msg) => {
                        st.push_user(&format!("[runtime] {msg}"));
                    }
                    CanvasRepeatVerdict::Abort(msg) => {
                        st.push_user(&format!("[runtime] {msg}"));
                        st.artifacts.push(msg.to_string());
                        drop(st);
                        report(
                            &bus,
                            &agent_id,
                            AgentOutputEvent::Log {
                                line: msg.to_string(),
                            },
                        )
                        .await;
                        terminal = Some(AgentState::Failed);
                    }
                }
            }
        }
        report(&bus, &agent_id, AgentOutputEvent::Step(record)).await;

        // A canvas plan is a bounded composition contract. Once its final
        // drawing stage is complete, stop before a text-only model starts
        // adding speculative layers over the finished composition.
        if terminal.is_none()
            && canvas_agent
            && (canvas_scene_changed || action.action == "canvas.export")
        {
            let plan_complete = shared.state.lock().await.canvas_plan_is_complete();
            if plan_complete {
                let final_validation =
                    if let Some(sid) = spec.session_id.as_deref().filter(|sid| !sid.is_empty()) {
                        fetch_canvas_global_validation(&bus, sid, &spec.goal.statement, true).await
                    } else {
                        None
                    };
                let structural_failure = final_validation
                    .as_ref()
                    .is_some_and(|report| report.requires_modification());
                if structural_failure {
                    let validation = final_validation.as_ref().expect("checked above");
                    if canvas_final_correction_attempts < 3 {
                        canvas_final_correction_attempts += 1;
                        let feedback = format!(
                            "{}\nLa scène n'est pas validée. Correction ciblée {}/3 : modifie les parties et attaches nommées dans ces défauts, puis relance la validation finale.",
                            validation.prompt_block(), canvas_final_correction_attempts
                        );
                        shared
                            .state
                            .lock()
                            .await
                            .working_memory
                            .push(("system".into(), feedback.clone()));
                        report(
                            &bus,
                            &agent_id,
                            AgentOutputEvent::Reflection { text: feedback },
                        )
                        .await;
                    } else {
                        let message = "aperçu canvas à vérifier : la scène conserve des défauts structurels après trois corrections";
                        shared.state.lock().await.artifacts.push(message.into());
                        report(&bus, &agent_id, AgentOutputEvent::Log { line: message.into() }).await;
                        terminal = Some(AgentState::Done);
                    }
                } else {
                    let needs_review = final_validation.as_ref().is_none_or(|validation| {
                        validation.status == aos_agent::canvas_scene::CanvasValidationStatus::NeedsReview
                    });
                    let has_visual_critic =
                        session_model_has_vision(&bus, spec.model_id.as_deref()).await;
                    let visual_review = if has_visual_critic {
                        reflect(&bus, &shared, &spec).await
                    } else {
                        None
                    };
                    let critic_rejected = has_visual_critic
                        && !visual_review.as_deref().is_some_and(canvas_critic_approved);
                    if critic_rejected && canvas_final_correction_attempts < 3 {
                        canvas_final_correction_attempts += 1;
                        final_canvas_visual_review_pending = true;
                        let critique = visual_review.unwrap_or_else(|| {
                            "Le critique visuel n'a pas fourni de verdict exploitable.".into()
                        });
                        let feedback = format!(
                            "{critique}\nCorrection visuelle ciblée {}/3 : corrige les éléments nommés par le critique et exporte à nouveau.",
                            canvas_final_correction_attempts
                        );
                        shared.state.lock().await.push_user(&feedback);
                        report(&bus, &agent_id, AgentOutputEvent::Reflection { text: feedback }).await;
                    } else {
                        final_canvas_visual_review_pending = false;
                        let unverified = needs_review || !has_visual_critic || critic_rejected;
                        let message = if unverified {
                            "aperçu canvas à vérifier : composition dessinée, validation visuelle ou structurelle incomplète"
                        } else {
                            "plan canvas terminé et validation structurelle et visuelle acceptée"
                        };
                        shared.state.lock().await.artifacts.push(message.into());
                        report(&bus, &agent_id, AgentOutputEvent::Log { line: message.into() }).await;
                        terminal = Some(AgentState::Done);
                    }
                }
            }
        }

        // Checkpoint
        {
            let st = shared.state.lock().await;
            let _ = persist::write_state(&st);
            let _ = persist::write_spec(&spec);
        }
        if terminal.is_some() {
            break;
        }
    }

    let final_state = terminal.unwrap_or(AgentState::Done);
    notify_parent_if_child(&bus, &spec, &shared, &final_state).await;
    report(
        &bus,
        &agent_id,
        AgentOutputEvent::StateChanged {
            state: final_state.clone(),
        },
    )
    .await;
    {
        let st = shared.state.lock().await;
        let _ = persist::write_state(&st);
    }
    // Exit process → agentd marks Done if not already
}

fn register_worker_control(
    bus_addr: &str,
    bus: &Arc<BusClient>,
    agent_id: &str,
    shared: &Arc<Shared>,
) {
    let mut svc = BusService::new(format!("agent-{agent_id}"));
    let control_intent = format!("agent.{agent_id}.control");
    let shared_c = shared.clone();
    let bus_c = bus.clone();
    svc.on(&control_intent, move |ctx| {
        let shared = shared_c.clone();
        let bus = bus_c.clone();
        async move {
            let cmd: ControlCmd = match ctx.payload() {
                Ok(c) => c,
                Err(_) => {
                    let _ = ctx
                        .respond(
                            aos_ipc::msg::Status::BadRequest,
                            &ControlResp::Error("payload invalide".into()),
                        )
                        .await;
                    return;
                }
            };
            let resp = match cmd {
                ControlCmd::Pause => {
                    shared.paused.store(true, Ordering::SeqCst);
                    if let Some(id) = shared.current_inference.lock().await.take() {
                        let _ = bus
                            .call::<CancelRequest, bool>(
                                "model.cancel",
                                &CancelRequest { inference_id: id },
                                vec![],
                            )
                            .await;
                    }
                    ControlResp::Ack
                }
                ControlCmd::Resume => {
                    shared.paused.store(false, Ordering::SeqCst);
                    let _ = shared.cmd_tx.send(WorkerCmd::Resume).await;
                    ControlResp::Ack
                }
                ControlCmd::Steer { directive } => {
                    let _ = shared.cmd_tx.send(WorkerCmd::Steer(directive)).await;
                    ControlResp::Ack
                }
                ControlCmd::ChildFinished {
                    child_id,
                    result,
                    ok,
                } => {
                    record_child_finished(&shared, child_id.clone(), result.clone(), ok).await;
                    let _ = shared
                        .cmd_tx
                        .send(WorkerCmd::ChildFinished {
                            child_id,
                            result,
                            ok,
                        })
                        .await;
                    ControlResp::Ack
                }
                ControlCmd::Snapshot => ControlResp::State(shared.state.lock().await.clone()),
                ControlCmd::GrantCap { cap } => {
                    let mut st = shared.state.lock().await;
                    if !st.cap_set_snapshot.contains(&cap) {
                        st.cap_set_snapshot.push(cap.clone());
                    }
                    ControlResp::Ack
                }
                ControlCmd::SetPolicy { policy } => {
                    *shared.policy.lock().await = policy;
                    shared.prompt_policy_dirty.store(true, Ordering::SeqCst);
                    ControlResp::Ack
                }
                ControlCmd::ActDecision { act_id, approved } => {
                    let _ = shared
                        .cmd_tx
                        .send(WorkerCmd::ActDecision { act_id, approved })
                        .await;
                    ControlResp::Ack
                }
            };
            let _ = ctx.respond(aos_ipc::msg::Status::Ok, &resp).await;
        }
    });
    let svc_bus = bus_addr.to_owned();
    tokio::spawn(async move {
        let _ = svc.serve(&svc_bus).await;
    });
}

fn plain_native_goal(spec: &AgentSpec) -> bool {
    !(spec.parent_id.is_some()
        || spec.cognitive_mode.is_deep_thinking()
        || spec.system_prompt.is_some()
        || spec.optimize_prompt
        || !spec.documents.is_empty()
        || !spec.goal.success_criteria.is_empty()
        || !spec.tools.is_empty()
        || !spec.mcp_servers.is_empty()
        || spec.skills.iter().any(|skill| skill != "planner")
        || spec.goal.max_steps == 0
        || spec.goal.timeout_secs == 0)
}

fn local_price_reply(spec: &AgentSpec) -> Option<PriceReply> {
    if plain_native_goal(spec) {
        price_reply(&spec.goal.statement)
    } else {
        None
    }
}

fn retain_definition_tools(tools: &mut Vec<ToolDesc>) {
    tools.retain(is_conversational_action);
}

fn is_conversational_action(tool: &ToolDesc) -> bool {
    matches!(
        tool.name.as_str(),
        "goal.complete" | "goal.fail" | "user.ask"
    )
}

fn is_definition_sentence(prose: &str) -> bool {
    prose.chars().count() >= 12
        && prose.ends_with(['.', '?'])
        && !prose[..prose.len() - 1].contains(['.', '!', '?', '{', '}', '`', '\n'])
}

async fn run_local_price(
    bus: &BusClient,
    spec: &AgentSpec,
    shared: &Shared,
    commands: &mut mpsc::Receiver<WorkerCmd>,
    reply: PriceReply,
) {
    let id = &spec.agent_id;
    report(
        bus,
        id,
        AgentOutputEvent::StateChanged {
            state: AgentState::Running,
        },
    )
    .await;

    let answer = match reply {
        PriceReply::Computed(answer) => answer,
        clarification => {
            let missing_discount = clarification == PriceReply::MissingDiscount;
            let question = if missing_discount {
                format!(
                    "{} Indiquez le taux avec le signe %.",
                    clarification.into_text()
                )
            } else {
                format!(
                    "{} Reformulez la demande avec toutes les valeurs.",
                    clarification.into_text()
                )
            };
            if !record_local_price(bus, id, shared, "local.clarify", &question).await {
                return;
            }
            let deadline = tokio::time::Instant::now()
                + USER_ASK_TIMEOUT.min(Duration::from_secs(spec.goal.timeout_secs));
            loop {
                let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
                if remaining.is_zero() {
                    fail_local_price(bus, id, "Le calcul attend encore des valeurs précises.")
                        .await;
                    return;
                }
                shared.paused.store(true, Ordering::SeqCst);
                report(
                    bus,
                    id,
                    AgentOutputEvent::Log {
                        line: format!("user.ask : {question}"),
                    },
                )
                .await;
                report(
                    bus,
                    id,
                    AgentOutputEvent::StateChanged {
                        state: AgentState::Blocked,
                    },
                )
                .await;
                post_user_question(bus, spec, &question).await;
                let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
                let response = match wait_user_answer(shared, commands, remaining).await {
                    AskWait::Answer(response) => response,
                    AskWait::Timeout { .. } => {
                        fail_local_price(bus, id, "Le calcul attend encore des valeurs précises.")
                            .await;
                        return;
                    }
                    AskWait::Killed => {
                        report(
                            bus,
                            id,
                            AgentOutputEvent::StateChanged {
                                state: AgentState::Killed,
                            },
                        )
                        .await;
                        return;
                    }
                };
                let parsed = if missing_discount {
                    price_reply_with_discount(&spec.goal.statement, &response)
                } else {
                    price_reply(&response)
                };
                report(
                    bus,
                    id,
                    AgentOutputEvent::StateChanged {
                        state: AgentState::Running,
                    },
                )
                .await;
                if let Some(PriceReply::Computed(answer)) = parsed {
                    break answer;
                }
            }
        }
    };
    if record_local_price(bus, id, shared, "local.calculate", &answer).await {
        report(
            bus,
            id,
            AgentOutputEvent::Log {
                line: format!("goal.complete : {answer}"),
            },
        )
        .await;
        report(
            bus,
            id,
            AgentOutputEvent::StateChanged {
                state: AgentState::Done,
            },
        )
        .await;
    }
}

async fn record_local_price(
    bus: &BusClient,
    id: &str,
    shared: &Shared,
    action: &str,
    text: &str,
) -> bool {
    let (record, persisted) = {
        let mut state = shared.state.lock().await;
        state.complexity = Some("simple".into());
        state.needs_plan = false;
        state.step += 1;
        if action == "local.calculate" {
            state.artifacts.push(text.into());
        }
        let record = AgentStepRecord {
            step: state.step,
            response: text.into(),
            action: action.into(),
            tool_kind: "runtime".into(),
            tool_result: text.into(),
            args: serde_json::json!({ "model_calls": 0 }),
            ts_ms: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_millis() as u64)
                .unwrap_or_default(),
            ..Default::default()
        };
        state.trace.push(record.clone());
        (record, persist::write_state(&state))
    };
    if let Err(err) = persisted {
        fail_local_price(bus, id, &err.to_string()).await;
        return false;
    }
    report(bus, id, AgentOutputEvent::Step(record)).await;
    true
}

async fn fail_local_price(bus: &BusClient, id: &str, message: &str) {
    report(
        bus,
        id,
        AgentOutputEvent::Error {
            message: message.into(),
        },
    )
    .await;
    report(
        bus,
        id,
        AgentOutputEvent::StateChanged {
            state: AgentState::Failed,
        },
    )
    .await;
}

enum InferOutcome {
    Text(InferTurn),
    Aborted,
    Fatal(String),
    Steer(String),
}

enum InferControl {
    Continue,
    Fail,
}

struct InferTurn {
    text: String,
    prompt_tokens: u32,
    generated_tokens: u32,
    ttft_ms: f64,
    tok_s: f64,
}

async fn infer_stall_fatal(
    bus: &BusClient,
    shared: &Shared,
    spec: &AgentSpec,
    token_buf: &mut String,
) -> InferOutcome {
    if !token_buf.is_empty() {
        report(
            bus,
            &spec.agent_id,
            AgentOutputEvent::Token {
                text: std::mem::take(token_buf),
            },
        )
        .await;
    }
    if let Some(id) = shared.current_inference.lock().await.take() {
        let _ = bus
            .call::<CancelRequest, bool>(
                "model.cancel",
                &CancelRequest { inference_id: id },
                vec![],
            )
            .await;
    }
    InferOutcome::Fatal(format!(
        "timeout inférence ({} s) — le modèle ou le bus ne répond plus",
        INFER_STALL_IDLE.as_secs()
    ))
}

async fn infer_turn(
    bus: &BusClient,
    shared: &Shared,
    spec: &AgentSpec,
    tools: &[ToolDesc],
    data_refs: &[String],
    cmd_rx: &mut mpsc::Receiver<WorkerCmd>,
    max_tokens: u32,
) -> InferOutcome {
    let messages: Vec<ChatMessage> = shared
        .state
        .lock()
        .await
        .working_memory
        .iter()
        .map(|(r, c)| ChatMessage {
            role: r.clone(),
            content: c.clone(),
        })
        .collect();
    let images: Vec<String> = data_refs
        .iter()
        .filter(|p| {
            let lower = p.to_ascii_lowercase();
            lower.ends_with(".png")
                || lower.ends_with(".jpg")
                || lower.ends_with(".jpeg")
                || lower.ends_with(".webp")
        })
        .take(4)
        .cloned()
        .collect();
    let is_provider = spec
        .model_id
        .as_deref()
        .is_some_and(|id| id.starts_with("provider:"));
    let native_tools = if is_provider {
        Vec::new()
    } else {
        let policy = shared.policy.lock().await;
        native_definitions_allowed_by_policy(tools, &policy)
    };
    let req = InferRequest {
        model_id: spec.model_id.clone(),
        messages,
        tools: native_tools,
        params: InferParams {
            temperature: 0.2,
            max_tokens,
            ..InferParams::default()
        },
        priority: 1,
        data_refs: data_refs.to_vec(),
        images,
        routing: None,
    };
    let mut rx = match bus
        .call_stream::<InferRequest, TokenEvent>("model.infer", &req, spec.caps.clone())
        .await
    {
        Ok(rx) => rx,
        Err(e) => return InferOutcome::Fatal(e.to_string()),
    };

    let mut full_text = String::new();
    let mut generated_fallback = 0u32;
    let mut done_stats: Option<(u32, u32, f64, f64)> = None;
    let mut token_buf = String::new();
    let mut last_token_flush = Instant::now();
    let mut last_stream_event = Instant::now();

    loop {
        let remaining = INFER_STALL_IDLE.saturating_sub(last_stream_event.elapsed());
        if remaining.is_zero() {
            return infer_stall_fatal(bus, shared, spec, &mut token_buf).await;
        }
        let ev = match tokio::time::timeout(remaining, rx.recv()).await {
            Ok(Some(ev)) => ev,
            Ok(None) => break,
            Err(_) => {
                return infer_stall_fatal(bus, shared, spec, &mut token_buf).await;
            }
        };
        match ev {
            Ok(TokenEvent::Started { inference_id }) => {
                last_stream_event = Instant::now();
                *shared.current_inference.lock().await = Some(inference_id);
            }
            Ok(TokenEvent::Delta { text }) => {
                last_stream_event = Instant::now();
                if shared.paused.load(Ordering::SeqCst) {
                    if !token_buf.is_empty() {
                        report(
                            bus,
                            &spec.agent_id,
                            AgentOutputEvent::Token {
                                text: std::mem::take(&mut token_buf),
                            },
                        )
                        .await;
                    }
                    *shared.current_inference.lock().await = None;
                    report(
                        bus,
                        &spec.agent_id,
                        AgentOutputEvent::StateChanged {
                            state: AgentState::Paused,
                        },
                    )
                    .await;
                    match cmd_rx.recv().await {
                        Some(WorkerCmd::Resume) => return InferOutcome::Aborted,
                    Some(WorkerCmd::Steer(d)) => {
                        shared.paused.store(false, Ordering::SeqCst);
                        return InferOutcome::Steer(d);
                    }
                        Some(WorkerCmd::ActDecision { .. }) => return InferOutcome::Aborted,
                        Some(WorkerCmd::ChildFinished {
                            child_id,
                            result,
                            ok,
                        }) => {
                            record_child_finished(shared, child_id, result, ok).await;
                            // Return to the token stream. Remaining ChildFinished
                            // stay queued; the next paused token or the step
                            // drain will pick them up. Do not wait here forever.
                        }
                        None => return InferOutcome::Fatal("control fermé".into()),
                    }
                }
                full_text.push_str(&text);
                generated_fallback += 1;
                token_buf.push_str(&text);
                if token_buf.len() >= 96 || last_token_flush.elapsed() >= Duration::from_millis(80)
                {
                    report(
                        bus,
                        &spec.agent_id,
                        AgentOutputEvent::Token {
                            text: std::mem::take(&mut token_buf),
                        },
                    )
                    .await;
                    last_token_flush = Instant::now();
                }
            }
            Ok(TokenEvent::Done {
                prompt_tokens,
                generated_tokens,
                ttft_ms,
                tok_s,
            }) => {
                last_stream_event = Instant::now();
                done_stats = Some((prompt_tokens, generated_tokens, ttft_ms, tok_s));
            }
            Ok(TokenEvent::Error { message }) => {
                if !token_buf.is_empty() {
                    report(
                        bus,
                        &spec.agent_id,
                        AgentOutputEvent::Token {
                            text: std::mem::take(&mut token_buf),
                        },
                    )
                    .await;
                }
                return InferOutcome::Fatal(message);
            }
            Err(e) => {
                if !token_buf.is_empty() {
                    report(
                        bus,
                        &spec.agent_id,
                        AgentOutputEvent::Token {
                            text: std::mem::take(&mut token_buf),
                        },
                    )
                    .await;
                }
                return InferOutcome::Fatal(e.to_string());
            }
            Ok(TokenEvent::Queued { position }) => {
                last_stream_event = Instant::now();
                report(
                    bus,
                    &spec.agent_id,
                    AgentOutputEvent::Log {
                        line: format!("en file (position {position})"),
                    },
                )
                .await;
            }
        }
    }
    if !token_buf.is_empty() {
        report(
            bus,
            &spec.agent_id,
            AgentOutputEvent::Token {
                text: std::mem::take(&mut token_buf),
            },
        )
        .await;
    }
    *shared.current_inference.lock().await = None;
    let (prompt_tokens, generated_tokens, ttft_ms, tok_s) =
        done_stats.unwrap_or((0, generated_fallback, 0.0, 0.0));
    InferOutcome::Text(InferTurn {
        text: full_text,
        prompt_tokens,
        generated_tokens,
        ttft_ms,
        tok_s,
    })
}

enum ActResult {
    Continue(String),
    Complete(String),
    Fail(String),
    /// Pause jusqu'à une réponse utilisateur (`user.ask`).
    AskUser {
        question: String,
        choices: Vec<String>,
    },
}

async fn execute_action(
    bus: &BusClient,
    shared: &Shared,
    spec: &mut AgentSpec,
    tools: &[ToolDesc],
    skills: &[SkillDoc],
    mcp_sessions: &mut HashMap<String, McpSession>,
    action: &AgentAction,
) -> ActResult {
    let mut action_name = aos_agent::capability_policy::resolve_display_action_name(&action.action);
    if agent_has_illust_tools(&spec.tools) {
        action_name = canonicalize_illust_alias(&action_name);
    }
    let canonical = canonicalize_tool_name(&action_name);
    let (resolved_name, resolved_args) =
        match resolve_usb_io_cap_tool(canonical.as_str(), &action.args) {
            Ok(pair) => pair,
            Err(msg) => return ActResult::Continue(msg),
        };
    let name = resolved_name.as_str();
    let args_owned = normalize_tool_args(name, &resolved_args);
    let args = &args_owned;
    if let Some(msg) = advisory_construction_refusal(&spec.goal.statement, name) {
        return ActResult::Continue(msg.into());
    }
    // Skill name used as tool (research, file.author, …) → correction claire
    if tools.iter().all(|t| t.name != name) {
        if let Some(skill) = match_skill_by_action(name, skills) {
            return ActResult::Continue(skill_misuse_hint(name, skill));
        }
    }

    // Runtime actions (notably agent.spawn and cap.request) must obey the same
    // explicit selection and live allowlist as native/module calls. A legacy
    // JSON response may name a tool that was never offered to the model.
    // noop is a parser diagnostic, not an executable tool.
    if name != "noop" {
        if let Some(denial) = aos_agent::policy::policy_deny(&*shared.policy.lock().await, name) {
            if aos_agent::capability_policy::is_web_tool(name) {
                let mut st = shared.state.lock().await;
                aos_agent::capability_policy::mark_web_unavailable(&mut st.task_capability);
            }
            return ActResult::Continue(denial);
        }
        if !tool_in_catalog(name, tools) {
            return ActResult::Continue(aos_agent::capability_policy::unknown_catalog_action_message(
                name,
            ));
        }
    }

    // Gate : plan obligatoire tant que task_graph / deep plan vide
    {
        let st = shared.state.lock().await;
        if st.blocks_action(name) {
            let msg = if st.deep_thinking {
                "plan requis: appelle plan.create avec un arbre d'étapes avant toute autre action \
                 (mode Deep Thinking). goal.fail reste autorisé. \
                 Exemple: {\"thought\":\"découper\",\"action\":\"plan.create\",\"args\":{\"steps\":[{\"id\":\"1\",\"label\":\"…\"}]}}"
            } else {
                "plan requis: appelle plan.update avec des nœuds atomiques avant toute autre action \
                 (task.assess = complex). goal.fail reste autorisé. \
                 Exemple: {\"thought\":\"découper\",\"action\":\"plan.update\",\"args\":{\"nodes\":[{\"id\":\"1\",\"title\":\"…\",\"status\":\"Pending\"}]}}"
            };
            return ActResult::Continue(msg.into());
        }
    }

    let agent_id = spec.agent_id.clone();
    let caps = {
        let st = shared.state.lock().await;
        if st.cap_set_snapshot.is_empty() {
            spec.caps.clone()
        } else {
            st.cap_set_snapshot.clone()
        }
    };
    // Keep spec.caps aligned for persistence
    for c in &caps {
        if !spec.caps.contains(c) {
            spec.caps.push(c.clone());
        }
    }
    let trace_id = format!(
        "trace-{}-{}",
        agent_id,
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis()
    );

    match name {
        "noop" => ActResult::Continue(
            args.get("_runtime_diagnostic")
                .and_then(|v| v.as_str())
                .map(str::to_string)
                .unwrap_or_else(|| {
                    "aucune action JSON détectée : réponds uniquement par {\"thought\":\"…\",\"action\":\"<outil>\",\"args\":{…}}.".into()
                }),
        ),
        "goal.complete" => {
            if spec.tools.iter().any(|t| t == "illust.generate_image") {
                let Some(sid) = spec.session_id.as_deref() else {
                    return ActResult::Continue("Illustration : session absente, résultat non vérifiable. Signale l'échec avec goal.fail.".into());
                };
                match bus.call::<_, aos_proto::IllustGetResponse>("illust.get", &aos_proto::IllustGetRequest {session_id:sid.into()}, vec![]).await {
                    Ok(response) => {
                        if let Some(reason) = aos_agent::device_tools::illustration_completion_error(&response.doc) {
                            return ActResult::Continue(reason);
                        }
                    }
                    Err(error) => return ActResult::Continue(format!("Illustration : impossible de vérifier le rendu ({error}). Ne pas annoncer de succès.")),
                }
            }
            let (prior, sources) = {
                let st = shared.state.lock().await;
                if let Some((root, task)) = st.pending_workspace_verification() {
                    return ActResult::Continue(format!(
                        concat!(
                            "La tâche {} sur /host/{} n'a pas réussi depuis la dernière modification. ",
                            "Si tu ne peux pas valider le projet, termine avec goal.fail et indique le blocage."
                        ),
                        task,
                        root
                    ));
                }
                let prior = st
                    .trace
                    .last()
                    .map(|s| s.tool_result.clone())
                    .unwrap_or_default();
                let sources = aos_agent::sources::aggregate_trace_sources(&st.trace);
                (prior, sources)
            };
            let summary =
                aos_agent::actions::resolve_goal_complete_summary(args, &action.thought, &prior);
            let summary = aos_agent::sources::finalize_summary_with_sources(&summary, &sources);
            ActResult::Complete(summary)
        }
        "goal.fail" => {
            let reason = args
                .get("reason")
                .and_then(|v| v.as_str())
                .unwrap_or("échec")
                .to_string();
            ActResult::Fail(reason)
        }
        "user.ask" => {
            let question = args
                .get("question")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            if let Some(embedded) = parse_embedded_action_question(&question) {
                return ActResult::Continue(format!(
                    "user.ask incorrect : exécute directement \
                     {{\"action\":\"{}\",\"args\":{}}} — pas de question à l'humain.",
                    embedded.action, embedded.args
                ));
            }
            if agent_has_canvas_tools(&spec.tools) {
                return ActResult::Continue(
                    "canvas : n'utilise pas user.ask — exécute l'outil directement \
                     (ex. {\"action\":\"canvas.set_style\",\"args\":{\"color\":\"#8D6E63\"}}). \
                     Couleur, style et coords ne demandent jamais l'humain."
                        .into(),
                );
            }
            if let Some(block) = {
                let st = shared.state.lock().await;
                aos_agent::capability_policy::block_capability_user_ask(&st.task_capability, &question)
            } {
                return ActResult::Continue(block);
            }
            if question.is_empty() {
                ActResult::Continue("user.ask : question vide".into())
            } else {
                let choices: Vec<String> = args
                    .get("choices")
                    .and_then(|v| v.as_array())
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|x| x.as_str().map(|s| s.trim().to_string()))
                            .filter(|s| !s.is_empty())
                            .collect()
                    })
                    .unwrap_or_default();
                {
                    let mut st = shared.state.lock().await;
                    aos_agent::capability_policy::note_capability_user_ask(
                        &mut st.task_capability,
                        &question,
                    );
                }
                ActResult::AskUser { question, choices }
            }
        }
        "plan.update" => {
            let requested_nodes = parse_plan_nodes(args);
            let (nodes, first_plan, need_mem) = {
                let mut st = shared.state.lock().await;
                let first_plan = st.task_graph.is_empty();
                // The author supplies geometry; the runtime supplies a stable
                // composition budget. Do this only for the first canvas plan so
                // an intentional later re-plan is still possible.
                let nodes = if agent_has_canvas_tools(&spec.tools) && first_plan {
                    CognitiveState::canonical_canvas_composition_plan()
                } else {
                    requested_nodes
                };
                st.set_plan(nodes.clone());
                let need = st.needs_plan && !st.plan_memory_recalled;
                if need {
                    st.plan_memory_recalled = true;
                }
                (nodes, first_plan, need)
            };
            report(
                bus,
                &agent_id,
                AgentOutputEvent::PlanUpdated {
                    nodes: nodes.clone(),
                },
            )
            .await;
            if need_mem {
                let query = nodes
                    .iter()
                    .find(|n| {
                        n.status == TaskNodeStatus::Pending || n.status == TaskNodeStatus::Running
                    })
                    .map(|n| n.title.clone())
                    .or_else(|| nodes.first().map(|n| n.title.clone()))
                    .unwrap_or_else(|| spec.goal.statement.clone());
                bootstrap_memory_recall(bus, shared, &agent_id, &query, "après plan.update").await;
            }
            let mut outcome = format!("plan mis à jour ({} nœuds)", nodes.len());
            if first_plan {
                if let Some(node) = nodes.iter().find(|node| {
                    matches!(
                        node.status,
                        TaskNodeStatus::Pending | TaskNodeStatus::Running
                    )
                }) {
                    outcome.push_str(&format!(
                        concat!(
                            ". Exécute maintenant cette étape avec l'outil approprié : {}. ",
                            "Mets à jour le plan seulement si une étape change ou avance."
                        ),
                        node.title
                    ));
                }
            }
            ActResult::Continue(outcome)
        }
        "plan.create" => handle_deep_plan_create(bus, shared, spec, args).await,
        "plan.update_step" => handle_deep_plan_update_step(bus, shared, spec, args).await,
        "plan.replace_tree" => handle_deep_plan_replace_tree(bus, shared, spec, args).await,
        "plan.delegate_step" => handle_deep_plan_delegate(bus, shared, spec, args).await,
        "plan.get" => handle_deep_plan_get(bus, shared, spec, args).await,
        "plan.append_log" => handle_deep_plan_append_log(bus, shared, spec, args).await,
        "docs.read" => {
            let path = args
                .get("path")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            if !spec.documents.iter().any(|d| d.path == path) {
                return ActResult::Continue(format!("document non attaché: {path}"));
            }
            let content = read_fs(bus, &path, &agent_id, &caps).await;
            ActResult::Continue(truncate(&content, 4000))
        }
        "memory.remember" => {
            let text = args
                .get("text")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let _ = bus
                .call::<MemEpisodicWriteRequest, MemRememberResponse>(
                    "mem.episodic_write",
                    &MemEpisodicWriteRequest {
                        namespace: format!("agent:{agent_id}"),
                        text: text.clone(),
                        metadata: serde_json::json!({}),
                        pinned: false,
                        auto_link: true,
                        ..Default::default()
                    },
                    vec![],
                )
                .await;
            ActResult::Continue(format!("mémorisé: {}", truncate(&text, 120)))
        }
        "memory.recall" => {
            let query = args
                .get("query")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let block = recall_memory_bundle(bus, &agent_id, &query, 5, &spec.caps).await;
            ActResult::Continue(block)
        }
        "agent.spawn" => {
            if agent_has_canvas_tools(&spec.tools) {
                let hint = if aos_agent::canvas_scene::agent_has_canvas_path(&spec.tools) {
                    "canvas.path/stroke/rect/ellipse/…"
                } else {
                    "canvas.stroke/spline/rect/ellipse/…"
                };
                return ActResult::Continue(format!(
                    "canvas : dessine toi-même avec {hint} — \
                     ne spawn pas des sous-agents pour le même dessin (un seul auteur, traits séquentiels)."
                ));
            }
            if agent_has_illust_tools(&spec.tools) {
                return ActResult::Continue(
                    "illustration : exécute toi-même illust.set_brief → compose → review → export — \
                     ne spawn pas de sous-agents (un seul holder du lock illust)."
                        .into(),
                );
            }
            // Profondeur max 2 : un sous-agent ne spawn pas.
            if spec.parent_id.is_some() {
                return ActResult::Continue(
                    "profondeur max: un sous-agent ne peut pas spawn".into(),
                );
            }
            let children_count = shared.state.lock().await.children.len() as u32;
            if children_count >= spec.goal.max_subagents {
                return ActResult::Continue("max_subagents atteint".into());
            }
            let brief = clamp_spawn_brief(args.get("brief").and_then(|v| v.as_str()).unwrap_or(""));
            if brief.is_empty() {
                return ActResult::Continue("brief sous-agent vide".into());
            }
            let child_skills: Vec<String> = args
                .get("skills")
                .and_then(|v| serde_json::from_value(v.clone()).ok())
                .unwrap_or_default();
            let child_tools: Vec<String> = args
                .get("tools")
                .and_then(|v| serde_json::from_value(v.clone()).ok())
                .unwrap_or_else(|| spec.tools.clone());
            // Docs explicites uniquement (pas d'héritage parent) — max 3 pour limiter le contexte enfant
            let child_docs: Vec<DocumentRef> = args
                .get("documents")
                .and_then(|v| serde_json::from_value(v.clone()).ok())
                .unwrap_or_default();
            let child_docs: Vec<DocumentRef> = child_docs.into_iter().take(3).collect();
            let mut child_caps = caps_for_tools(&select_tools(&child_tools, &[]), &[]);
            child_caps.retain(|c| caps_subset(&spec.caps, std::slice::from_ref(c)));
            if child_caps.is_empty() {
                child_caps = spec.caps.clone();
            }
            spawn_child(
                bus,
                shared,
                spec,
                &brief,
                &child_skills,
                &child_tools,
                &child_docs,
                &child_caps,
            )
            .await
        }
        "agent.await" => {
            let child_id = args
                .get("child_id")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            let my_children = shared.state.lock().await.children.clone();
            if let Some(msg) = await_child_reject_reason(&child_id, &my_children) {
                return ActResult::Continue(msg);
            }
            let key = CognitiveState::child_shared_mem_key(&agent_id, &child_id);
            if let Some(result) = take_awaited_child_result(shared, bus, &agent_id, &child_id).await
            {
                return ActResult::Continue(result);
            }
            let mut seen_in_list = false;
            // Poll shared mem / agent state. Deep Thinking children often need minutes;
            // a short await must not be read as « blocked ». Never Block: a missing or
            // crashed child must not freeze the parent for a human Resume.
            let await_secs = if shared.state.lock().await.deep_thinking
                || spec.cognitive_mode.is_deep_thinking()
            {
                AGENT_AWAIT_DEEP_SECS
            } else {
                AGENT_AWAIT_DEFAULT_SECS
            };
            let polls = (await_secs * 1000) / 500;
            for i in 0..polls {
                if let Some(result) =
                    take_awaited_child_result(shared, bus, &agent_id, &child_id).await
                {
                    return ActResult::Continue(result);
                }
                if let Ok(Some(val)) = bus
                    .call::<MemSharedReadRequest, Option<serde_json::Value>>(
                        "mem.shared_read",
                        &MemSharedReadRequest { name: key.clone() },
                        vec![],
                    )
                    .await
                {
                    return ActResult::Continue(
                        finish_agent_await(bus, shared, &agent_id, child_id, val.to_string()).await,
                    );
                }
                if let Ok(list) = bus
                    .call::<(), Vec<AgentInfo>>("agent.list", &(), vec![])
                    .await
                {
                    if let Some(info) = list.iter().find(|a| a.agent_id == child_id) {
                        seen_in_list = true;
                        if matches!(
                            info.state,
                            AgentState::Done | AgentState::Failed | AgentState::Killed
                        ) {
                            let result = if info.last_output.is_empty() {
                                format!("{} ({:?})", child_id, info.state)
                            } else {
                                info.last_output.clone()
                            };
                            return ActResult::Continue(
                                finish_agent_await(bus, shared, &agent_id, child_id, result).await,
                            );
                        }
                    } else if i >= 3 && !seen_in_list {
                        return ActResult::Continue(format!(
                            "agent.await: {child_id} introuvable dans agent.list \
                             (lancement probablement échoué) — spawn à nouveau ou continue sans lui"
                        ));
                    }
                }
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
            ActResult::Continue(agent_await_still_running_message(&child_id, await_secs))
        }
        "cap.request" => {
            let cap = args
                .get("cap")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            if cap.is_empty() {
                return ActResult::Continue("cap.request : cap vide".into());
            }
            {
                let st = shared.state.lock().await;
                if st.task_capability.interactive_auth_flagged {
                    return ActResult::Continue(
                        aos_agent::capability_policy::interactive_auth_block_message().into(),
                    );
                }
                if !aos_agent::capability_policy::cap_request_allowed(&st.task_capability, &cap) {
                    return ActResult::Continue(
                        "cap.request déjà émise pour cette autorisation ou accès web clos — \
                         n'enchaîne pas une nouvelle demande ; continue sans web ou termine."
                            .into(),
                    );
                }
            }
            {
                let mut st = shared.state.lock().await;
                aos_agent::capability_policy::record_cap_request(&mut st.task_capability, &cap);
            }
            let reason = args
                .get("reason")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let outcome = match bus
                .call::<aos_proto::CapRequestRequest, aos_proto::CapRequestOutcome>(
                    "cap.request",
                    &aos_proto::CapRequestRequest {
                        agent_id: agent_id.clone(),
                        cap: cap.clone(),
                        reason,
                    },
                    vec![],
                )
                .await
            {
                Ok(aos_proto::CapRequestOutcome::Granted) => {
                    format!("cap accordée: {cap} (hot-grant en cours)")
                }
                Ok(aos_proto::CapRequestOutcome::Denied { reason }) => {
                    format!("cap refusée: {cap} — {reason}")
                }
                Ok(aos_proto::CapRequestOutcome::ConfirmationRequired { confirmation_id }) => {
                    format!("confirmation requise: {confirmation_id}")
                }
                Err(e) => format!("cap.request err: {e}"),
            };
            {
                let lower = outcome.to_ascii_lowercase();
                let granted = lower.contains("accordée");
                let denied = lower.contains("refusée");
                let mut st = shared.state.lock().await;
                aos_agent::capability_policy::record_cap_outcome(
                    &mut st.task_capability,
                    &cap,
                    granted,
                    denied,
                );
            }
            maybe_post_web_access_notice(bus, spec, shared).await;
            ActResult::Continue(outcome)
        }
        other => {
            // Path A: akasha-model gate → OS permissions → existing invoke_* only.
            let policy_snapshot = shared.policy.lock().await.clone();
            let mut legacy_gate_warning: Option<String> = None;
            match aos_agent::tool_gate::decide_gated_tool_async(
                tools,
                other,
                args,
                &policy_snapshot,
                &caps,
                "aos-agent-worker::execute_action",
                false,
            )
            .await
            {
                aos_agent::tool_gate::GateDecision::Proceed { outcome } => {
                    report(
                        bus,
                        &agent_id,
                        AgentOutputEvent::Log {
                            line: outcome.log_line(),
                        },
                    )
                    .await;
                }
                aos_agent::tool_gate::GateDecision::Refuse { outcome, message } => {
                    report(
                        bus,
                        &agent_id,
                        AgentOutputEvent::Log {
                            line: outcome.log_line(),
                        },
                    )
                    .await;
                    return ActResult::Continue(message);
                }
                aos_agent::tool_gate::GateDecision::Legacy { warning } => {
                    report(
                        bus,
                        &agent_id,
                        AgentOutputEvent::Log {
                            line: warning.clone(),
                        },
                    )
                    .await;
                    legacy_gate_warning = Some(warning);
                }
            }
            // S6 phase 2 : politique par agent (fail-closed, refus explicite).
            // Kept after gate as defense-in-depth (and for legacy ungated path).
            {
                let policy = shared.policy.lock().await;
                if let Some(denial) = aos_agent::policy::policy_deny(&policy, other) {
                    return ActResult::Continue(denial);
                }
            }
            let backend = resolve_tool_backend(other, tools);
            if !tool_in_catalog(other, tools) {
                return ActResult::Continue(tool_unavailable_message(
                    other,
                    "absent du catalogue modules actif",
                ));
            }
            let outcome = match backend {
                Some(ToolBackend::Module) => {
                    invoke_module(
                        bus,
                        &agent_id,
                        &caps,
                        other,
                        args,
                        &trace_id,
                        spec.session_id.as_deref(),
                    )
                    .await
                }
                None if canvas_tool_denied_by_allowlist(other, tools) => {
                    format!(
                        "outil canvas non autorisé: {other}. Utilise uniquement les outils fournis ; \
                         pour remplir une silhouette, passe `fill:true` à canvas.path/rect/ellipse."
                    )
                }
                None if module_fallback_allowed(other, tools) => {
                    invoke_module(
                        bus,
                        &agent_id,
                        &caps,
                        other,
                        args,
                        &trace_id,
                        spec.session_id.as_deref(),
                    )
                    .await
                }
                Some(ToolBackend::Native) => {
                    invoke_native(
                        bus,
                        &agent_id,
                        &caps,
                        other,
                        args,
                        spec.session_id.as_deref(),
                    )
                    .await
                }
                Some(ToolBackend::Mcp { server }) => {
                    if let Some(session) = mcp_sessions.get_mut(&server) {
                        match session.call_tool_guarded(bus, other, args.clone()).await {
                            Ok(r) => r,
                            Err(e) => format!("mcp err: {e}"),
                        }
                    } else {
                        format!("session mcp {server} absente")
                    }
                }
                Some(ToolBackend::Runtime) => {
                    format!("action runtime inconnue: {other}")
                }
                None if other.starts_with("mcp.") => {
                    if let Some((server, _)) = parse_mcp_name(other) {
                        if let Some(session) = mcp_sessions.get_mut(&server) {
                            match session.call_tool_guarded(bus, other, args.clone()).await {
                                Ok(r) => r,
                                Err(e) => format!("mcp err: {e}"),
                            }
                        } else {
                            format!("mcp server {server} non ouvert")
                        }
                    } else {
                        "nom mcp invalide".into()
                    }
                }
                None => format!(
                    "outil inconnu: {other} — ce n'est pas un module WASM. \
                     TTS : media.audio.generate {{\"text\":\"...\"}} ; \
                     image : media.image.generate {{\"prompt\":\"...\"}}."
                ),
            };
            let outcome = if let Some(w) = legacy_gate_warning {
                format!("[{w}]\n{outcome}")
            } else {
                outcome
            };
            ActResult::Continue(outcome)
        }
    }
}

fn format_user_question(question: &str, choices: &[String]) -> String {
    if choices.is_empty() {
        question.to_string()
    } else {
        let opts: String = choices.iter().map(|c| format!("\n- {c}")).collect();
        format!("{question}\n\nChoix possibles :{opts}")
    }
}

fn ask_heading(spec: &AgentSpec) -> String {
    let title = spec.goal.statement.trim();
    let title: String = if title.is_empty() {
        spec.agent_id.clone()
    } else {
        title.chars().take(80).collect()
    };
    format!("**Question — {title}**")
}

async fn post_web_access_notice(
    bus: &BusClient,
    spec: &AgentSpec,
    kind: aos_agent::capability_policy::WebNoticeKind,
) {
    let Some(session_id) = spec.session_id.clone() else {
        return;
    };
    let content = aos_agent::capability_policy::web_notice_sentinel(kind).to_string();
    let _ = bus
        .call::<ChatSessionAppendRequest, aos_proto::ChatSessionMessage>(
            "chat.session.append",
            &ChatSessionAppendRequest {
                session_id,
                role: "assistant".into(),
                content,
                attachments: vec![ChatAttachment::AgentRef {
                    agent_id: spec.agent_id.clone(),
                    title: spec.goal.statement.clone(),
                    origin: "web-access".into(),
                }],
                speaker_id: None,
                speaker_name: None,
                thinking: None,
            },
            vec![],
        )
        .await;
}

async fn maybe_post_web_access_notice(bus: &BusClient, spec: &AgentSpec, shared: &Shared) {
    let kind = {
        let mut st = shared.state.lock().await;
        match aos_agent::capability_policy::next_web_notice_dispatch(&mut st.task_capability) {
            Some(aos_agent::capability_policy::WebNoticeDispatch::Post(k)) => Some(k),
            Some(aos_agent::capability_policy::WebNoticeDispatch::UpgradeToDenied) => {
                Some(aos_agent::capability_policy::WebNoticeKind::Denied)
            }
            None => None,
        }
    };
    if let Some(kind) = kind {
        post_web_access_notice(bus, spec, kind).await;
    }
}

async fn post_user_question(bus: &BusClient, spec: &AgentSpec, body: &str) {
    let Some(session_id) = spec.session_id.clone() else {
        return;
    };
    let content = format!("{}\n\n{body}", ask_heading(spec));
    let _ = bus
        .call::<ChatSessionAppendRequest, aos_proto::ChatSessionMessage>(
            "chat.session.append",
            &ChatSessionAppendRequest {
                session_id,
                role: "assistant".into(),
                content,
                attachments: vec![ChatAttachment::AgentRef {
                    agent_id: spec.agent_id.clone(),
                    title: spec.goal.statement.clone(),
                    origin: "ask".into(),
                }],
                speaker_id: None,
                speaker_name: None,
                thinking: None,
            },
            vec![],
        )
        .await;
}

async fn post_ask_timeout(bus: &BusClient, spec: &AgentSpec, mins: u64) {
    let Some(session_id) = spec.session_id.clone() else {
        return;
    };
    let content = format!("**Question expirée** ({mins} min) — l'agent continue sans réponse.");
    let _ = bus
        .call::<ChatSessionAppendRequest, aos_proto::ChatSessionMessage>(
            "chat.session.append",
            &ChatSessionAppendRequest {
                session_id,
                role: "assistant".into(),
                content,
                attachments: vec![ChatAttachment::AgentRef {
                    agent_id: spec.agent_id.clone(),
                    title: spec.goal.statement.clone(),
                    origin: "ask-timeout".into(),
                }],
                speaker_id: None,
                speaker_name: None,
                thinking: None,
            },
            vec![],
        )
        .await;
}

async fn wait_user_answer(
    shared: &Shared,
    cmd_rx: &mut mpsc::Receiver<WorkerCmd>,
    limit: Duration,
) -> AskWait {
    let deadline = tokio::time::Instant::now() + limit;
    let waited_secs = limit.as_secs();
    while shared.paused.load(Ordering::SeqCst) {
        match tokio::time::timeout_at(deadline, cmd_rx.recv()).await {
            Ok(Some(WorkerCmd::Steer(d))) => {
                shared.paused.store(false, Ordering::SeqCst);
                return AskWait::Answer(d.trim().to_string());
            }
            Ok(Some(WorkerCmd::Resume)) => {
                shared.paused.store(false, Ordering::SeqCst);
                return AskWait::Answer(
                    "(l'utilisateur a repris sans répondre — continue avec les infos disponibles)"
                        .into(),
                );
            }
            Ok(Some(WorkerCmd::ActDecision { .. })) => {}
            Ok(Some(WorkerCmd::ChildFinished {
                child_id,
                result,
                ok,
            })) => {
                record_child_finished(shared, child_id, result, ok).await;
            }
            Ok(None) => return AskWait::Killed,
            Err(_) => {
                shared.paused.store(false, Ordering::SeqCst);
                return AskWait::Timeout { waited_secs };
            }
        }
    }
    AskWait::Answer(String::new())
}

fn should_gate_action(spec: &AgentSpec, action: &str) -> bool {
    let canonical = canonicalize_tool_name(action);
    if spec.session_id.is_some() && canonical.starts_with("harness.") {
        return true;
    }
    spec.session_id.is_some()
        && aos_agent::agent_act::AgentGateMode::parse(&spec.gate_mode)
            == aos_agent::agent_act::AgentGateMode::Ask
        && aos_agent::agent_act::requires_act_gate(action)
}

enum GateWait {
    Proceed,
    Denied,
    Killed,
}

fn next_act_id(agent_id: &str) -> String {
    format!(
        "act-{}-{}",
        agent_id,
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis()
    )
}

async fn post_agent_act(bus: &BusClient, spec: &AgentSpec, act_id: &str, action: &AgentAction) {
    let Some(session_id) = spec.session_id.clone() else {
        return;
    };
    let _ = bus
        .call::<ChatSessionAppendRequest, aos_proto::ChatSessionMessage>(
            "chat.session.append",
            &ChatSessionAppendRequest {
                session_id,
                role: "assistant".into(),
                content: String::new(),
                attachments: vec![ChatAttachment::AgentAct {
                    agent_id: spec.agent_id.clone(),
                    act_id: act_id.to_string(),
                    phrase: String::new(),
                    action: action.action.clone(),
                    args: action.args.clone(),
                    state: "pending".into(),
                }],
                speaker_id: None,
                speaker_name: None,
                thinking: None,
            },
            vec![],
        )
        .await;
}

async fn post_act_resolved(
    bus: &BusClient,
    spec: &AgentSpec,
    act_id: &str,
    action: &AgentAction,
    approved: bool,
) {
    let Some(session_id) = spec.session_id.clone() else {
        return;
    };
    let state = if approved { "approved" } else { "denied" };
    let _ = bus
        .call::<ChatSessionAppendRequest, aos_proto::ChatSessionMessage>(
            "chat.session.append",
            &ChatSessionAppendRequest {
                session_id,
                role: "assistant".into(),
                content: String::new(),
                attachments: vec![ChatAttachment::AgentAct {
                    agent_id: spec.agent_id.clone(),
                    act_id: act_id.to_string(),
                    phrase: String::new(),
                    action: action.action.clone(),
                    args: action.args.clone(),
                    state: state.into(),
                }],
                speaker_id: None,
                speaker_name: None,
                thinking: None,
            },
            vec![],
        )
        .await;
}

async fn wait_act_decision(
    shared: &Shared,
    cmd_rx: &mut mpsc::Receiver<WorkerCmd>,
    act_id: &str,
    limit: Duration,
) -> GateWait {
    let deadline = tokio::time::Instant::now() + limit;
    loop {
        match tokio::time::timeout_at(deadline, cmd_rx.recv()).await {
            Ok(Some(WorkerCmd::ActDecision {
                act_id: id,
                approved,
            })) if id == act_id => {
                shared.paused.store(false, Ordering::SeqCst);
                return if approved {
                    GateWait::Proceed
                } else {
                    GateWait::Denied
                };
            }
            Ok(Some(WorkerCmd::ActDecision { .. })) => {}
            Ok(Some(WorkerCmd::Resume)) => {
                shared.paused.store(false, Ordering::SeqCst);
                return GateWait::Denied;
            }
            Ok(Some(WorkerCmd::Steer(_))) => {}
            Ok(Some(WorkerCmd::ChildFinished {
                child_id,
                result,
                ok,
            })) => {
                record_child_finished(shared, child_id, result, ok).await;
            }
            Ok(None) => return GateWait::Killed,
            Err(_) => {
                shared.paused.store(false, Ordering::SeqCst);
                return GateWait::Denied;
            }
        }
    }
}

#[allow(clippy::too_many_arguments)] // Gate state is explicit to keep authorization fail-closed.
async fn gate_action(
    bus: &BusClient,
    shared: &Shared,
    cmd_rx: &mut mpsc::Receiver<WorkerCmd>,
    spec: &AgentSpec,
    action: &AgentAction,
    agent_id: &str,
    timeout: Duration,
    started: Instant,
) -> GateWait {
    let act_id = next_act_id(agent_id);
    post_agent_act(bus, spec, &act_id, action).await;
    shared.paused.store(true, Ordering::SeqCst);
    report(
        bus,
        agent_id,
        AgentOutputEvent::StateChanged {
            state: AgentState::Blocked,
        },
    )
    .await;
    let remaining = timeout.saturating_sub(started.elapsed());
    let wait_limit = Duration::from_secs(300).min(remaining.max(Duration::from_secs(30)));
    let outcome = wait_act_decision(shared, cmd_rx, &act_id, wait_limit).await;
    post_act_resolved(
        bus,
        spec,
        &act_id,
        action,
        matches!(outcome, GateWait::Proceed),
    )
    .await;
    if matches!(outcome, GateWait::Proceed | GateWait::Denied) {
        report(
            bus,
            agent_id,
            AgentOutputEvent::StateChanged {
                state: AgentState::Running,
            },
        )
        .await;
    }
    outcome
}

/// Canvas delegates keep the user's subject as the child goal, not designer examples.
fn canvas_child_goal_statement(parent: &AgentSpec, brief: &str) -> String {
    let is_canvas_parent = parent.tools.iter().any(|t| t.starts_with("canvas."));
    if !is_canvas_parent {
        return brief.to_string();
    }
    let user_goal = parent.goal.statement.trim();
    if user_goal.is_empty() {
        brief.to_string()
    } else {
        user_goal.to_string()
    }
}

#[allow(clippy::too_many_arguments)] // Child inheritance inputs stay explicit at the spawn boundary.
async fn spawn_child(
    bus: &BusClient,
    shared: &Shared,
    parent: &AgentSpec,
    brief: &str,
    skills: &[String],
    tools: &[String],
    documents: &[DocumentRef],
    caps: &[String],
) -> ActResult {
    let brief = clamp_spawn_brief(brief);
    let child_goal_statement = canvas_child_goal_statement(parent, &brief);
    let req = AgentCreateRequest {
        directive: brief.clone(),
        kind: Default::default(),
        display_name: None,
        persona_id: None,
        source_roster_id: None,
        caps: caps.to_vec(),
        model_id: parent.model_id.clone(),
        // Héritée : la politique ne s'échappe pas via les sous-agents.
        policy: parent.policy.clone(),
        goal: Some(AgentGoal {
            statement: child_goal_statement,
            success_criteria: vec!["Résultat clair et concis (≤ ~800 caractères utiles)".into()],
            max_steps: (parent.goal.max_steps / 2).clamp(24, 64),
            max_subagents: 0,
            timeout_secs: parent.goal.timeout_secs.min(1800),
        }),
        system_prompt: Some(
            "Sous-agent : exécute UNIQUEMENT ce brief. Ne redis pas le contexte parent. \
             Réponds de façon concise ; pas de dump d'historique."
                .into(),
        ),
        skills: skills.to_vec(),
        tools: tools.to_vec(),
        mcp_servers: vec![],
        documents: documents.to_vec(),
        parent_id: Some(parent.agent_id.clone()),
        session_id: parent.session_id.clone(),
        budget: parent.budget.clone(),
        optimize_prompt: false,
        gate_mode: parent.gate_mode.clone(),
        origin: None,
        cognitive_mode: aos_proto::CognitiveMode::Normal,
        execution_backend: Default::default(),
        avatar: None,
        color: None,
    };
    match bus
        .call::<AgentCreateRequest, AgentCreateResponse>("agent.create", &req, vec![])
        .await
    {
        Ok(resp) => {
            shared
                .state
                .lock()
                .await
                .children
                .push(resp.agent_id.clone());
            report(
                bus,
                &parent.agent_id,
                AgentOutputEvent::ChildSpawned {
                    child_id: resp.agent_id.clone(),
                    brief: brief.clone(),
                },
            )
            .await;
            ActResult::Continue(format!("sous-agent créé: {}", resp.agent_id))
        }
        Err(e) => ActResult::Continue(format!("spawn err: {e}")),
    }
}

fn parse_mcp_name(name: &str) -> Option<(String, String)> {
    // mcp.<server>:<tool>
    let rest = name.strip_prefix("mcp.")?;
    let (server, tool) = rest.split_once(':')?;
    Some((server.to_string(), tool.to_string()))
}

async fn maybe_report_plan_advance_after_canvas_draw(
    bus: &BusClient,
    agent_id: &str,
    st: &mut aos_agent::CognitiveState,
    action: &str,
    outcome: &str,
) {
    if !st.maybe_advance_plan_after_canvas_draw(action, outcome) {
        return;
    }
    let nodes = st.task_graph.clone();
    report(bus, agent_id, AgentOutputEvent::PlanUpdated { nodes }).await;
}

fn parse_plan_nodes(args: &serde_json::Value) -> Vec<TaskNode> {
    if let Some(arr) = args.get("nodes").and_then(|n| n.as_array()) {
        return arr
            .iter()
            .enumerate()
            .map(|(i, n)| TaskNode {
                id: n
                    .get("id")
                    .and_then(|v| v.as_str())
                    .unwrap_or(&format!("{i}"))
                    .to_string(),
                title: n
                    .get("title")
                    .and_then(|v| v.as_str())
                    .unwrap_or("tâche")
                    .to_string(),
                status: match n
                    .get("status")
                    .and_then(|v| v.as_str())
                    .unwrap_or("Pending")
                {
                    "Running" => TaskNodeStatus::Running,
                    "Blocked" => TaskNodeStatus::Blocked,
                    "Done" => TaskNodeStatus::Done,
                    "Failed" => TaskNodeStatus::Failed,
                    _ => TaskNodeStatus::Pending,
                },
                notes: n
                    .get("notes")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string(),
            })
            .collect();
    }
    Vec::new()
}

fn parse_plan_step_status(raw: &str) -> PlanStepStatus {
    match raw.trim().to_ascii_lowercase().as_str() {
        "in_progress" | "inprogress" | "running" => PlanStepStatus::InProgress,
        "done" | "complete" | "completed" => PlanStepStatus::Done,
        "delegated" => PlanStepStatus::Delegated,
        "blocked" => PlanStepStatus::Blocked,
        _ => PlanStepStatus::Pending,
    }
}

fn parse_deep_steps(args: &serde_json::Value) -> Vec<PlanStep> {
    let Some(arr) = args.get("steps").and_then(|n| n.as_array()) else {
        return Vec::new();
    };
    arr.iter()
        .enumerate()
        .map(|(i, n)| parse_deep_step(n, &format!("{}", i + 1)))
        .collect()
}

fn parse_deep_step(n: &serde_json::Value, fallback_id: &str) -> PlanStep {
    let id = n
        .get("id")
        .and_then(|v| v.as_str())
        .unwrap_or(fallback_id)
        .to_string();
    let label = n
        .get("label")
        .or_else(|| n.get("title"))
        .and_then(|v| v.as_str())
        .unwrap_or("étape")
        .to_string();
    let children = n
        .get("children")
        .and_then(|c| c.as_array())
        .map(|arr| {
            arr.iter()
                .enumerate()
                .map(|(j, c)| parse_deep_step(c, &format!("{id}.{}", j + 1)))
                .collect()
        })
        .unwrap_or_default();
    PlanStep {
        id,
        label,
        description: n
            .get("description")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string()),
        status: n
            .get("status")
            .and_then(|v| v.as_str())
            .map(parse_plan_step_status)
            .unwrap_or_default(),
        agent_id: n
            .get("agent_id")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string()),
        children,
        logs: n
            .get("logs")
            .and_then(|v| v.as_array())
            .map(|a| {
                a.iter()
                    .filter_map(|x| x.as_str().map(|s| s.to_string()))
                    .collect()
            })
            .unwrap_or_default(),
    }
}

async fn report_deep_plan(bus: &BusClient, agent_id: &str, plan: aos_proto::DeepPlan, trace: &str) {
    report(
        bus,
        agent_id,
        AgentOutputEvent::DeepPlanUpdated { plan: plan.clone() },
    )
    .await;
    if !trace.trim().is_empty() {
        report(
            bus,
            agent_id,
            AgentOutputEvent::DeepTrace {
                message: trace.to_string(),
            },
        )
        .await;
    }
}

async fn resolve_plan_id(shared: &Shared, args: &serde_json::Value) -> Option<String> {
    if let Some(pid) = args
        .get("plan_id")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
    {
        return Some(pid.to_string());
    }
    let st = shared.state.lock().await;
    st.deep_plan_id.clone()
}

async fn handle_deep_plan_create(
    bus: &BusClient,
    shared: &Shared,
    spec: &AgentSpec,
    args: &serde_json::Value,
) -> ActResult {
    // `plan.create` is a bootstrap operation, not a way to replace the
    // current plan. Repeated model calls used to create dplan-…-1, -2, -3
    // and leave the critic looking at a different tree than the UI.
    if let Some(existing) = shared.state.lock().await.deep_plan_id.clone() {
        return ActResult::Continue(duplicate_deep_plan_message(&existing));
    }
    let steps = parse_deep_steps(args);
    let task = args
        .get("task")
        .and_then(|v| v.as_str())
        .unwrap_or(spec.goal.statement.as_str())
        .to_string();
    let title = args
        .get("title")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    let (steps, task, title) = enforce_advisory_plan(&spec.goal.statement, steps, task, title);
    let req = PlanCreateRequest {
        agent_id: spec.agent_id.clone(),
        task,
        title,
        steps,
    };
    match bus
        .call::<PlanCreateRequest, PlanResponse>("plan.create", &req, vec![])
        .await
    {
        Ok(resp) => {
            {
                let mut st = shared.state.lock().await;
                st.deep_plan_id = Some(resp.plan.id.clone());
                st.deep_thinking = true;
                if !st.plan_memory_recalled {
                    st.plan_memory_recalled = true;
                }
            }
            let trace = format!(
                "Deep Thinking : plan créé (v{}, {} étapes racines).",
                resp.plan.version,
                resp.plan.steps.len()
            );
            report_deep_plan(bus, &spec.agent_id, resp.plan.clone(), &trace).await;
            bootstrap_memory_recall(
                bus,
                shared,
                &spec.agent_id,
                &spec.goal.statement,
                "après plan.create",
            )
            .await;
            ActResult::Continue(format!(
                "plan créé id={} v{} ({} racines)",
                resp.plan.id,
                resp.plan.version,
                resp.plan.steps.len()
            ))
        }
        Err(e) => ActResult::Continue(format!("plan.create err: {e}")),
    }
}

fn duplicate_deep_plan_message(existing_id: &str) -> String {
    format!("plan déjà créé id={existing_id}; utilise plan.get ou plan.replace_tree")
}

fn advisory_construction_refusal(goal: &str, tool_name: &str) -> Option<&'static str> {
    if let Some(reason) = aos_agent::workspace_operations::advisory_refusal(goal, tool_name) {
        return Some(reason);
    }
    if !aos_proto::chat_user_wants_advisory(goal) {
        return None;
    }
    match tool_name {
        "module.scaffold" | "module.package" | "module.install" | "module.compile" => Some(
            "action refusée : le goal est une évaluation/conseil. Analyse et réponds ; ne construis pas le module sans demande explicite.",
        ),
        _ => None,
    }
}

fn enforce_advisory_plan(
    goal: &str,
    steps: Vec<PlanStep>,
    task: String,
    title: Option<String>,
) -> (Vec<PlanStep>, String, Option<String>) {
    if !aos_proto::chat_user_wants_advisory(goal) {
        return (steps, task, title);
    }
    // A local model may still emit a construction tree despite the prompt;
    // do not let that turn an evaluation into scaffold/compile/install work.
    (
        advisory_plan_steps(),
        format!("Évaluer et conseiller sur : {goal}"),
        Some("Évaluation et recommandations".into()),
    )
}

fn advisory_plan_steps() -> Vec<PlanStep> {
    [
        ("1", "Cartographier les capacités actuelles"),
        ("2", "Identifier les limitations pour les gros projets"),
        ("3", "Évaluer les besoins et les évolutions nécessaires"),
        ("4", "Formuler les recommandations et la réponse"),
    ]
    .into_iter()
    .map(|(id, label)| PlanStep {
        id: id.into(),
        label: label.into(),
        description: None,
        status: PlanStepStatus::Pending,
        agent_id: None,
        children: Vec::new(),
        logs: Vec::new(),
    })
    .collect()
}

async fn handle_deep_plan_update_step(
    bus: &BusClient,
    shared: &Shared,
    spec: &AgentSpec,
    args: &serde_json::Value,
) -> ActResult {
    let Some(plan_id) = resolve_plan_id(shared, args).await else {
        return ActResult::Continue(
            "plan.update_step : plan_id manquant (appelle plan.create d'abord)".into(),
        );
    };
    let step_id = args
        .get("step_id")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    if step_id.is_empty() {
        return ActResult::Continue("plan.update_step : step_id requis".into());
    }
    let patch = DeepPlanStepPatch {
        status: args
            .get("status")
            .and_then(|v| v.as_str())
            .map(parse_plan_step_status),
        label: args
            .get("label")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string()),
        description: args
            .get("description")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string()),
        logs: args
            .get("logs")
            .and_then(|v| v.as_array())
            .map(|a| {
                a.iter()
                    .filter_map(|x| x.as_str().map(|s| s.to_string()))
                    .collect()
            })
            .unwrap_or_default(),
        agent_id: None,
    };
    let req = PlanUpdateStepRequest {
        plan_id,
        step_id,
        patch,
    };
    match bus
        .call::<PlanUpdateStepRequest, PlanResponse>("plan.update_step", &req, vec![])
        .await
    {
        Ok(resp) => {
            let trace = format!("Deep Thinking : plan mis à jour (v{}).", resp.plan.version);
            report_deep_plan(bus, &spec.agent_id, resp.plan, &trace).await;
            ActResult::Continue(trace)
        }
        Err(e) => ActResult::Continue(format!("plan.update_step err: {e}")),
    }
}

async fn handle_deep_plan_replace_tree(
    bus: &BusClient,
    shared: &Shared,
    spec: &AgentSpec,
    args: &serde_json::Value,
) -> ActResult {
    let Some(plan_id) = resolve_plan_id(shared, args).await else {
        return ActResult::Continue("plan.replace_tree : plan_id manquant".into());
    };
    let steps = parse_deep_steps(args);
    if steps.is_empty() {
        return ActResult::Continue("plan.replace_tree : steps requis".into());
    }
    let title = args
        .get("title")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    let (steps, _, title) = enforce_advisory_plan(
        &spec.goal.statement,
        steps,
        spec.goal.statement.clone(),
        title,
    );
    let req = PlanReplaceTreeRequest {
        plan_id,
        steps,
        title,
        status: None,
    };
    match bus
        .call::<PlanReplaceTreeRequest, PlanResponse>("plan.replace_tree", &req, vec![])
        .await
    {
        Ok(resp) => {
            let trace = format!(
                "Deep Thinking : plan révisé (v{}, {} racines).",
                resp.plan.version,
                resp.plan.steps.len()
            );
            report_deep_plan(bus, &spec.agent_id, resp.plan, &trace).await;
            ActResult::Continue(trace)
        }
        Err(e) => ActResult::Continue(format!("plan.replace_tree err: {e}")),
    }
}

async fn handle_deep_plan_delegate(
    bus: &BusClient,
    shared: &Shared,
    spec: &mut AgentSpec,
    args: &serde_json::Value,
) -> ActResult {
    let Some(plan_id) = resolve_plan_id(shared, args).await else {
        return ActResult::Continue("plan.delegate_step : plan_id manquant".into());
    };
    let step_id = args
        .get("step_id")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let brief = args
        .get("brief")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    if step_id.is_empty() || brief.is_empty() {
        return ActResult::Continue("plan.delegate_step : step_id et brief requis".into());
    }
    let skills: Vec<String> = args
        .get("skills")
        .and_then(|v| v.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|x| x.as_str().map(|s| s.to_string()))
                .collect()
        })
        .unwrap_or_default();
    let tools: Vec<String> = args
        .get("tools")
        .and_then(|v| v.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|x| x.as_str().map(|s| s.to_string()))
                .collect()
        })
        .unwrap_or_default();
    let documents: Vec<DocumentRef> = args
        .get("documents")
        .cloned()
        .and_then(|v| serde_json::from_value(v).ok())
        .unwrap_or_default();
    let spawn = spawn_child(bus, shared, spec, &brief, &skills, &tools, &documents, &[]).await;
    let ActResult::Continue(msg) = &spawn else {
        return spawn;
    };
    let Some(child_id) = msg
        .strip_prefix("sous-agent créé: ")
        .map(|s| s.trim().to_string())
    else {
        return ActResult::Continue(format!("délégation : spawn a échoué ({msg})"));
    };
    let req = PlanDelegateStepRequest {
        plan_id,
        step_id: step_id.clone(),
        child_id: child_id.clone(),
        brief: Some(brief),
    };
    match bus
        .call::<PlanDelegateStepRequest, PlanResponse>("plan.delegate_step", &req, vec![])
        .await
    {
        Ok(resp) => {
            let trace = format!("Sous-agent lancé pour l'étape {step_id} ({child_id}).");
            report_deep_plan(bus, &spec.agent_id, resp.plan, &trace).await;
            ActResult::Continue(format!("{msg} ; étape {step_id} déléguée"))
        }
        Err(e) => ActResult::Continue(format!("{msg} ; plan.delegate_step err: {e}")),
    }
}

async fn handle_deep_plan_get(
    bus: &BusClient,
    shared: &Shared,
    spec: &AgentSpec,
    args: &serde_json::Value,
) -> ActResult {
    let plan_id = resolve_plan_id(shared, args).await;
    let req = PlanGetRequest {
        plan_id,
        agent_id: Some(spec.agent_id.clone()),
    };
    match bus
        .call::<PlanGetRequest, PlanResponse>("plan.get", &req, vec![])
        .await
    {
        Ok(resp) => {
            let summary = aos_agent::deep_thinking::light_plan_summary(&resp.plan);
            ActResult::Continue(truncate(&summary, 4000))
        }
        Err(e) => ActResult::Continue(format!("plan.get err: {e}")),
    }
}

async fn handle_deep_plan_append_log(
    bus: &BusClient,
    shared: &Shared,
    spec: &AgentSpec,
    args: &serde_json::Value,
) -> ActResult {
    let Some(plan_id) = resolve_plan_id(shared, args).await else {
        return ActResult::Continue("plan.append_log : plan_id manquant".into());
    };
    let step_id = args
        .get("step_id")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let line = args
        .get("line")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    if step_id.is_empty() || line.is_empty() {
        return ActResult::Continue("plan.append_log : step_id et line requis".into());
    }
    let req = PlanAppendLogRequest {
        plan_id,
        step_id,
        line,
    };
    match bus
        .call::<PlanAppendLogRequest, PlanResponse>("plan.append_log", &req, vec![])
        .await
    {
        Ok(resp) => {
            report(
                bus,
                &spec.agent_id,
                AgentOutputEvent::DeepPlanUpdated { plan: resp.plan },
            )
            .await;
            ActResult::Continue("log interne ajouté".into())
        }
        Err(e) => ActResult::Continue(format!("plan.append_log err: {e}")),
    }
}

async fn invoke_module(
    bus: &BusClient,
    agent_id: &str,
    caps: &[String],
    tool: &str,
    args: &serde_json::Value,
    trace_id: &str,
    session_id: Option<&str>,
) -> String {
    let module = if tool.starts_with("scene.") {
        "illustration-studio".to_string()
    } else {
        tool.split('.').next().unwrap_or("").to_string()
    };
    let mut args = args.clone();
    if module == "canvas" {
        // Fail closed: canvas.* requires a bound session_id; reject calls when none is available.
        let sid = match session_id.filter(|s| !s.is_empty()) {
            Some(s) => s,
            None => return "ERREUR outil: canvas.* requiert un session_id lié".to_string(),
        };
        // Always overwrite with the bound session — never trust model-supplied ids.
        let orig = args.clone();
        args = serde_json::json!({});
        if let Some(obj) = args.as_object_mut() {
            // Merge original args first so tool params are preserved.
            if let Some(orig_obj) = orig.as_object() {
                for (k, v) in orig_obj {
                    obj.insert(k.clone(), v.clone());
                }
            }
            // Then overwrite session_id and author_id unconditionally.
            obj.insert("session_id".into(), serde_json::json!(sid));
            obj.insert("author_id".into(), serde_json::json!(agent_id));
        }
    }
    let req = ModuleInvokeRequest {
        module,
        tool: tool.to_string(),
        args,
        actor: format!("agent:{agent_id}"),
        actor_caps: caps.to_vec(),
        trace_id: trace_id.to_string(),
    };
    match bus
        .call::<ModuleInvokeRequest, ModuleInvokeResponse>("module.invoke", &req, vec![])
        .await
    {
        Ok(resp) if resp.ok => format_module_invoke_result(&resp.result),
        Ok(resp) => format!("ERREUR outil: {}", resp.error.unwrap_or_default()),
        Err(e) => format!("ERREUR bus: {e}"),
    }
}

async fn invoke_native(
    bus: &BusClient,
    agent_id: &str,
    caps: &[String],
    tool: &str,
    args: &serde_json::Value,
    session_id: Option<&str>,
) -> String {
    if aos_agent::workspace_operations::is_operation_tool(tool) {
        return aos_agent::workspace_operations::invoke(bus, agent_id, caps, tool, args).await;
    }
    if aos_agent::workspace_context::is_context_tool(tool) {
        return aos_agent::workspace_context::invoke(bus, agent_id, caps, tool, args).await;
    }
    let actor = format!("agent:{agent_id}");
    match tool {
        "fs.read" => {
            let path = args.get("path").and_then(|v| v.as_str()).unwrap_or("");
            read_fs(bus, path, agent_id, caps).await
        }
        "fs.write" => {
            let path = args
                .get("path")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let content = args
                .get("content")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            match bus
                .call::<FsWriteRequest, serde_json::Value>(
                    "fs.write",
                    &FsWriteRequest {
                        path: path.clone(),
                        content,
                        tx_id: None,
                        actor,
                        caps: caps.to_vec(),
                        trace_id: String::new(),
                    },
                    vec![],
                )
                .await
            {
                Ok(_) => format!("écrit {path}"),
                Err(e) => format!("fs.write err: {e}"),
            }
        }
        "fs.list" => {
            let prefix = args
                .get("prefix")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            match bus
                .call::<FsListRequest, Vec<aos_proto::FsEntry>>(
                    "fs.list",
                    &FsListRequest {
                        prefix,
                        caps: caps.to_vec(),
                    },
                    vec![],
                )
                .await
            {
                Ok(entries) => serde_json::to_string(&entries).unwrap_or_default(),
                Err(e) => format!("fs.list err: {e}"),
            }
        }
        "mem.episodic_write" => {
            let text = args
                .get("text")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let ns = args
                .get("namespace")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string())
                .unwrap_or_else(|| format!("agent:{agent_id}"));
            match bus
                .call::<MemEpisodicWriteRequest, MemRememberResponse>(
                    "mem.episodic_write",
                    &MemEpisodicWriteRequest {
                        namespace: ns,
                        text,
                        metadata: serde_json::json!({}),
                        pinned: false,
                        auto_link: true,
                        ..Default::default()
                    },
                    vec![],
                )
                .await
            {
                Ok(r) => format!("episodic id={}", r.id),
                Err(e) => format!("err: {e}"),
            }
        }
        "mem.episodic_query" => {
            let query = args
                .get("query")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            match bus
                .call::<MemEpisodicQueryRequest, Vec<MemHit>>(
                    "mem.episodic_query",
                    &MemEpisodicQueryRequest {
                        query,
                        k: args.get("k").and_then(|v| v.as_u64()).unwrap_or(5) as usize,
                        namespace: Some(format!("agent:{agent_id}")),
                    },
                    vec![],
                )
                .await
            {
                Ok(hits) => serde_json::to_string(&hits).unwrap_or_default(),
                Err(e) => format!("err: {e}"),
            }
        }
        "mem.context" => {
            let query = args
                .get("query")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            match bus
                .call::<MemContextRequest, MemContextResponse>(
                    "mem.context",
                    &MemContextRequest {
                        session_id: None,
                        namespace: None,
                        query,
                        k: 5,
                        product_k: 4,
                        user_doc_k: 0,
                    },
                    caps.to_vec(),
                )
                .await
            {
                Ok(r) => r.prompt_block,
                Err(e) => format!("err: {e}"),
            }
        }
        service
            if matches!(
                service,
                "mem.semantic.list"
                    | "mem.semantic.consolidate"
                    | "mem.object.create"
                    | "mem.object.get"
                    | "mem.object.list"
                    | "mem.object.update"
                    | "mem.object.relate"
                    | "mem.graph.query"
                    | "mem.timeline"
                    | "mem.explain"
                    | "mem.revalidate"
                    | "mem.decision.get"
                    | "mem.narrative.generate"
                    | "mem.mind_palace.query"
                    | "mem.shadow.metrics"
                    | "mem.migration.status"
            ) =>
        {
            match bus
                .call::<serde_json::Value, serde_json::Value>(service, args,
                    if service.starts_with("mem.semantic.") { caps.to_vec() } else { vec![] })
                .await
            {
                Ok(value) => serde_json::to_string(&value).unwrap_or_default(),
                Err(e) => format!("err: {e}"),
            }
        }
        "web.search" => {
            let query = args
                .get("query")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            if aos_agent::sources::is_weak_search_query(&query) {
                return format!(
                    "web.search refusée : « {query} » n'est pas une requête thématique. \
                     Cherche le sujet de la tâche (ex. « agentic OS », « agentic operating system »), \
                     pas un mot de dictionnaire (définition, qu', ce, est…). \
                     Format: {{\"action\":\"web.search\",\"args\":{{\"query\":\"…\"}}}} \
                     (pas « parameters »)."
                );
            }
            let engine = args
                .get("engine")
                .and_then(|v| v.as_str())
                .unwrap_or("auto")
                .to_string();
            match bus
                .call::<WebSearchRequest, WebSearchResponse>(
                    "web.search",
                    &WebSearchRequest {
                        query: query.clone(),
                        max_results: args
                            .get("max_results")
                            .and_then(|v| v.as_u64())
                            .unwrap_or(5) as usize,
                        caps: caps.to_vec(),
                        actor,
                        engine,
                    },
                    vec![],
                )
                .await
            {
                Ok(r) if r.results.is_empty() => {
                    format!(
                        "web.search: 0 résultat pour « {query} ». \
                         Réessaie avec une requête plus simple, \
                         engine=\"searxng\" si une instance est configurée, \
                         ou web.browse sur une URL connue."
                    )
                }
                Ok(r) => aos_agent::sources::format_search_hits_for_agent(&r.results),
                Err(e) => format!(
                    "web.search err: {e}. Si le réseau est online, réessaie avec \
                     une autre requête ou web.browse sur une URL."
                ),
            }
        }
        "web.browse" => {
            let url = args
                .get("url")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let max_chars = args
                .get("max_chars")
                .and_then(|v| v.as_u64())
                .unwrap_or(12_000) as usize;
            match bus
                .call::<WebBrowseRequest, WebBrowseResponse>(
                    "web.browse",
                    &WebBrowseRequest {
                        url,
                        max_chars,
                        caps: caps.to_vec(),
                        actor,
                    },
                    vec![],
                )
                .await
            {
                Ok(r) => serde_json::to_string(&r).unwrap_or_default(),
                Err(e) => format!("web.browse err: {e}"),
            }
        }
        "net.fetch" => {
            let url = args
                .get("url")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            match bus
                .call::<NetFetchRequest, serde_json::Value>(
                    "net.fetch",
                    &NetFetchRequest {
                        url,
                        dest_path: None,
                        max_bytes: 5_000_000,
                        caps: caps.to_vec(),
                        actor,
                    },
                    vec![],
                )
                .await
            {
                Ok(v) => format!(
                    "{v}\n[hint] net.fetch enregistre un fichier ; pour lire le contenu d'une page HTML utilise web.browse."
                ),
                Err(e) => format!(
                    "net.fetch err: {e}. Pour extraire le texte d'une page, utilise web.browse."
                ),
            }
        }
        "files.generate" => {
            let path = args
                .get("path")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let format = args
                .get("format")
                .and_then(|v| v.as_str())
                .unwrap_or("md")
                .to_string();
            let content = args
                .get("content")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            match bus
                .call::<FilesGenerateRequest, serde_json::Value>(
                    "files.generate",
                    &FilesGenerateRequest {
                        format,
                        path,
                        content,
                        title: None,
                        caps: caps.to_vec(),
                        actor,
                        session_id: session_id.map(|s| s.to_string()),
                    },
                    vec![],
                )
                .await
            {
                Ok(v) => v.to_string(),
                Err(e) => format!("files.generate err: {e}"),
            }
        }
        "media.image.generate" => {
            let prompt = args
                .get("prompt")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let path = args
                .get("path")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());
            let model_id = args
                .get("model_id")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());
            let options = match args.get("options") {
                None => aos_proto::MediaImageOptions::default(),
                Some(v) => {
                    match serde_json::from_value::<aos_proto::MediaImageOptions>(v.clone()) {
                        Ok(o) => o,
                        Err(e) => {
                            return format!("media.image.generate err: options refused ({e})");
                        }
                    }
                }
            };
            match bus
                .call::<aos_proto::MediaImageGenerateRequest, aos_proto::MediaGenerateResponse>(
                    "media.image.generate",
                    &aos_proto::MediaImageGenerateRequest {
                        prompt,
                        path,
                        model_id,
                        options,
                        generation_prompt: None,
                        enrich_prompt: false,
                        enhance_prompt_chat: false,
                        use_edited_enriched: false,
                        composition_blocks: Vec::new(),
                        format_preset: None,
                        intent_preset: None,
                        quality_profile: None,
                        camera_preset: None,
                        actor: actor.clone(),
                        caps: caps.to_vec(),
                        trace_id: String::new(),
                        session_id: session_id.map(|s| s.to_string()),
                    },
                    vec![],
                )
                .await
            {
                Ok(r) => format!("image {} ({} octets, moteur {})", r.path, r.bytes, r.engine),
                Err(e) => format!("media.image.generate err: {e}"),
            }
        }
        "media.audio.generate" => {
            let text = args
                .get("text")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let path = args
                .get("path")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());
            let model_id = args
                .get("model_id")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());
            let options = match args.get("options") {
                None => aos_proto::MediaAudioOptions::default(),
                Some(v) => {
                    match serde_json::from_value::<aos_proto::MediaAudioOptions>(v.clone()) {
                        Ok(o) => o,
                        Err(e) => {
                            return format!("media.audio.generate err: options refused ({e})");
                        }
                    }
                }
            };
            match bus
                .call::<aos_proto::MediaAudioGenerateRequest, aos_proto::MediaGenerateResponse>(
                    "media.audio.generate",
                    &aos_proto::MediaAudioGenerateRequest {
                        text,
                        path,
                        model_id,
                        options,
                        actor: actor.clone(),
                        caps: caps.to_vec(),
                        trace_id: String::new(),
                        session_id: session_id.map(|s| s.to_string()),
                    },
                    vec![],
                )
                .await
            {
                Ok(r) => format!("audio {} ({} octets, moteur {})", r.path, r.bytes, r.engine),
                Err(e) => format!("media.audio.generate err: {e}"),
            }
        }
        "cap.request" => {
            let cap = args
                .get("cap")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let reason = args
                .get("reason")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            match bus
                .call::<aos_proto::CapRequestRequest, aos_proto::CapRequestOutcome>(
                    "cap.request",
                    &aos_proto::CapRequestRequest {
                        agent_id: agent_id.to_string(),
                        cap: cap.clone(),
                        reason,
                    },
                    vec![],
                )
                .await
            {
                Ok(aos_proto::CapRequestOutcome::Granted) => {
                    format!("cap accordée: {cap} (hot-grant en cours)")
                }
                Ok(aos_proto::CapRequestOutcome::Denied { reason }) => {
                    format!("cap refusée: {cap} — {reason}")
                }
                Ok(aos_proto::CapRequestOutcome::ConfirmationRequired { confirmation_id }) => {
                    format!("confirmation requise: {confirmation_id}")
                }
                Err(e) => format!("cap.request err: {e}"),
            }
        }
        "skill.create" => {
            let req = aos_proto::SkillCreateRequest {
                name: args
                    .get("name")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string(),
                description: args
                    .get("description")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string(),
                when_to_use: args
                    .get("when_to_use")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string(),
                tools: args
                    .get("tools")
                    .and_then(|v| serde_json::from_value(v.clone()).ok())
                    .unwrap_or_default(),
                required_caps: args
                    .get("required_caps")
                    .and_then(|v| serde_json::from_value(v.clone()).ok())
                    .unwrap_or_default(),
                body: args
                    .get("body")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string(),
                actor: actor.clone(),
                actor_caps: caps.to_vec(),
            };
            match bus
                .call::<aos_proto::SkillCreateRequest, aos_proto::SkillInfo>(
                    "skill.create",
                    &req,
                    vec![],
                )
                .await
            {
                Ok(info) => format!("skill créée: {}", info.name),
                Err(e) => format!("skill.create err: {e}"),
            }
        }
        "skill.activate" => {
            let name = args
                .get("name")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            match bus
                .call::<aos_proto::SkillNameRequest, aos_proto::SkillInfo>(
                    "skill.activate",
                    &aos_proto::SkillNameRequest {
                        name: name.clone(),
                        actor: actor.clone(),
                        actor_caps: caps.to_vec(),
                    },
                    vec![],
                )
                .await
            {
                Ok(info) => format!(
                    "skill activée: {}\n{}\ncaps: {:?}\ntools: {:?}",
                    info.name, info.body, info.required_caps, info.tools
                ),
                Err(e) => format!("skill.activate err: {e}"),
            }
        }
        "skill.list" => match bus
            .call::<(), Vec<aos_proto::SkillInfo>>("skill.list", &(), vec![])
            .await
        {
            Ok(list) => serde_json::to_string(
                &list
                    .iter()
                    .map(|s| serde_json::json!({"name": s.name, "description": s.description}))
                    .collect::<Vec<_>>(),
            )
            .unwrap_or_default(),
            Err(e) => format!("skill.list err: {e}"),
        },
        "module.scaffold" => {
            let req = aos_proto::ModuleScaffoldRequest {
                name: args
                    .get("name")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string(),
                kind: args
                    .get("kind")
                    .and_then(|v| v.as_str())
                    .unwrap_or("script")
                    .to_string(),
                description: args
                    .get("description")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string(),
                tools: args
                    .get("tools")
                    .and_then(|v| serde_json::from_value(v.clone()).ok())
                    .unwrap_or_default(),
                required_caps: args
                    .get("required_caps")
                    .and_then(|v| serde_json::from_value(v.clone()).ok())
                    .unwrap_or_default(),
                source: args
                    .get("source")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string(),
                ui: args
                    .get("ui")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string(),
                actor: actor.clone(),
                actor_caps: caps.to_vec(),
            };
            match bus
                .call::<aos_proto::ModuleScaffoldRequest, aos_proto::ModuleScaffoldResponse>(
                    "module.scaffold",
                    &req,
                    vec![],
                )
                .await
            {
                Ok(r) => format!("scaffold {}: {}", r.kind, r.path),
                Err(e) => format!("module.scaffold err: {e}"),
            }
        }
        "module.package" => {
            let name = args
                .get("name")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            match bus
                .call::<aos_proto::ModulePackageRequest, aos_proto::ModulePackageResponse>(
                    "module.package",
                    &aos_proto::ModulePackageRequest {
                        name,
                        actor: actor.clone(),
                        actor_caps: caps.to_vec(),
                    },
                    vec![],
                )
                .await
            {
                Ok(r) => format!("package: {} hash={}", r.package_dir, r.hash),
                Err(e) => format!("module.package err: {e}"),
            }
        }
        "module.compile" => {
            let name = args
                .get("name")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            match bus
                .call::<aos_proto::ModuleCompileRequest, aos_proto::ModuleCompileResponse>(
                    "module.compile",
                    &aos_proto::ModuleCompileRequest {
                        name,
                        actor: actor.clone(),
                        actor_caps: caps.to_vec(),
                    },
                    vec![],
                )
                .await
            {
                Ok(r) => format!("compilé: {} hash={}", r.package_dir, r.hash),
                Err(e) => format!("module.compile err: {e}"),
            }
        }
        "module.install" => {
            let source_dir = args
                .get("source_dir")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let approved_caps = args
                .get("approved_caps")
                .and_then(|v| serde_json::from_value(v.clone()).ok());
            match bus
                .call::<aos_proto::ModuleInstallRequest, aos_proto::ModuleInfo>(
                    "module.install",
                    &aos_proto::ModuleInstallRequest {
                        source_dir,
                        approved_caps,
                        actor: actor.clone(),
                        actor_caps: caps.to_vec(),
                    },
                    vec![],
                )
                .await
            {
                Ok(info) => format!(
                    "module installé: {} v{} tools={:?} — demandez cap.request tool.invoke:{}",
                    info.name, info.version, info.tools, info.name
                ),
                Err(e) => format!("module.install err: {e}"),
            }
        }
        "module.uninstall" => {
            let module = args
                .get("module")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            match bus
                .call::<aos_proto::ModuleUninstallRequest, Result<(), String>>(
                    "module.uninstall",
                    &aos_proto::ModuleUninstallRequest {
                        module: module.clone(),
                        actor: actor.clone(),
                        actor_caps: caps.to_vec(),
                    },
                    vec![],
                )
                .await
            {
                Ok(Ok(())) => format!("module désinstallé: {module}"),
                Ok(Err(e)) => format!("module.uninstall err: {e}"),
                Err(e) => format!("module.uninstall err: {e}"),
            }
        }
        "module.list" => match bus
            .call::<(), Vec<aos_proto::ModuleInfo>>("module.list", &(), vec![])
            .await
        {
            Ok(list) => serde_json::to_string(&list).unwrap_or_default(),
            Err(e) => format!("module.list err: {e}"),
        },
        "module.describe" => {
            let module = args
                .get("module")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            match bus
                .call::<aos_proto::ModuleIdRequest, serde_json::Value>(
                    "module.describe",
                    &aos_proto::ModuleIdRequest { module },
                    vec![],
                )
                .await
            {
                Ok(v) => v.to_string(),
                Err(e) => format!("module.describe err: {e}"),
            }
        }
        "device.enumerate"
        | "device.camera.capture"
        | "device.mic.capture"
        | "device.capture.stop"
        | "device.usb.enumerate"
        | "device.usb.open"
        | "device.usb.read"
        | "device.usb.write"
        | "device.usb.close" => invoke_device_tool(bus, agent_id, tool, args, session_id).await,
        "system.hardware" => match bus
            .call::<aos_proto::SystemHardwareRequest, aos_proto::SystemHardwareResponse>(
                "system.hardware",
                &aos_proto::SystemHardwareRequest {
                    refresh: Some(true),
                },
                vec![],
            )
            .await
        {
            Ok(resp) => resp.summary.to_string(),
            Err(e) => format!("system.hardware err: {e}"),
        },
        t if t.starts_with("illust.") => {
            invoke_illust_tool(bus, agent_id, tool, args, session_id).await
        }
        "harness.run" => aos_agent::harness::run(args, caps).await,
        other => format!("natif non implémenté: {other}"),
    }
}

async fn invoke_illust_tool(
    bus: &BusClient,
    agent_id: &str,
    tool: &str,
    args: &serde_json::Value,
    session_id: Option<&str>,
) -> String {
    let Some(sid) = session_id.filter(|s| !s.is_empty()) else {
        return "ERREUR outil: illust.* requiert un session_id lié".into();
    };
    let holder = agent_id.to_string();
    // Auto-acquire lock for mutating tools
    let mutating = matches!(
        tool,
        "illust.set_brief"
            | "illust.generate_image"
            | "illust.refine_image"
            | "illust.resolve_image"
            | "illust.compose"
            | "illust.render_sheet"
            | "illust.export"
            | "illust.animate"
    );
    if mutating {
        let _ = bus
            .call::<aos_proto::IllustLockAcquireRequest, aos_proto::IllustrationDoc>(
                "illust.lock.acquire",
                &aos_proto::IllustLockAcquireRequest {
                    session_id: sid.to_string(),
                    holder: holder.clone(),
                    reason: format!("auto:{tool}"),
                    ttl_ms: Some(180_000),
                },
                vec![],
            )
            .await;
    }
    let mut payload = args.clone();
    if let Some(obj) = payload.as_object_mut() {
        obj.insert("session_id".into(), serde_json::json!(sid));
        obj.insert("holder".into(), serde_json::json!(holder.clone()));
    }
    let result = match bus
        .call::<serde_json::Value, serde_json::Value>(tool, &payload, vec![])
        .await
    {
        Ok(v) => {
            let mut out = v.to_string();
            if matches!(
                tool,
                "illust.get" | "illust.review" | "illust.compose" | "illust.render_sheet"
            ) {
                if let Some(digest) = v.get("digest").and_then(|d| d.as_str()) {
                    out.push_str(&format!("\n[illust digest]\n{digest}"));
                }
            }
            if tool == "illust.render_sheet" {
                if let Some(path) = v.get("path").and_then(|p| p.as_str()) {
                    out.push_str(&format!(
                        "\n[illust sheet] PNG planche jointe au prochain tour vision si modèle VL: {path}"
                    ));
                }
            }
            out
        }
        Err(e) => format!("ERREUR illust: {e}"),
    };
    // Release after each mutating call so sibling/parent agents (and the next
    // step of the same agent) are not stuck behind a stale lock. Export also
    // releases for agent holders — double-release is harmless.
    if mutating && tool != "illust.export" {
        let _ = bus
            .call::<aos_proto::IllustLockReleaseRequest, aos_proto::IllustrationDoc>(
                "illust.lock.release",
                &aos_proto::IllustLockReleaseRequest {
                    session_id: sid.to_string(),
                    holder,
                },
                vec![],
            )
            .await;
    }
    result
}

async fn read_fs(bus: &BusClient, path: &str, agent_id: &str, caps: &[String]) -> String {
    match bus
        .call::<FsReadRequest, FsReadResponse>(
            "fs.read",
            &FsReadRequest {
                path: path.to_string(),
                actor: format!("agent:{agent_id}"),
                caps: caps.to_vec(),
            },
            vec![],
        )
        .await
    {
        Ok(r) => r.content,
        Err(e) => format!("fs.read err: {e}"),
    }
}

async fn index_documents(bus: &BusClient, agent_id: &str, caps: &[String], docs: &[DocumentRef]) {
    for d in docs {
        let content = read_fs(bus, &d.path, agent_id, caps).await;
        let excerpt = truncate(&content, 500);
        let _ = bus
            .call::<MemEpisodicWriteRequest, MemRememberResponse>(
                "mem.episodic_write",
                &MemEpisodicWriteRequest {
                    namespace: format!("agent:{agent_id}:docs"),
                    text: format!("{} ({}) : {excerpt}", d.label, d.path),
                    metadata: serde_json::json!({"path": d.path}),
                    pinned: true,
                    ..Default::default()
                },
                vec![],
            )
            .await;
    }
}

async fn maybe_enable_document_delivery(
    bus: &BusClient,
    shared: &Shared,
    spec: &mut AgentSpec,
    skill_docs: &mut Vec<SkillDoc>,
    tools: &mut Vec<ToolDesc>,
    module_tools: &[ToolDesc],
    text: &str,
) {
    if !aos_agent::research_detect::user_requested_document(text) {
        return;
    }
    shared.state.lock().await.push_user(
        "[hint] L'utilisateur demande un document fichier : utilise files.generate sous /downloads/ (md). \
         Le fichier sera indexé dans la Bibliothèque. notes.create = brouillon interne seulement, pas le livrable.",
    );
    let already = tools.iter().any(|t| t.name == "files.generate");
    aos_agent::research_detect::ensure_document_file_tools(&mut spec.skills, &mut spec.tools);
    if already {
        return;
    }
    *skill_docs = load_skills(&spec.skills);
    let tool_ids = merge_skill_tools(&spec.tools, skill_docs);
    *tools = select_tools_mode(
        &tool_ids,
        module_tools,
        spec.cognitive_mode.is_deep_thinking(),
    );
    strip_canvas_blocked_runtime_tools(tools, &spec.tools);
    strip_illust_blocked_runtime_tools(tools, &spec.tools);
    let derived = caps_for_tools(tools, &spec.mcp_servers);
    for c in derived {
        if !spec.caps.contains(&c) {
            spec.caps.push(c);
        }
    }
    install_system_prompt(bus, shared, spec, skill_docs, tools).await;
    let _ = persist::write_spec(spec);
    report(
        bus,
        &spec.agent_id,
        AgentOutputEvent::Log {
            line: "outil files.generate activé (demande de document)".into(),
        },
    )
    .await;
}

fn tools_allowed_by_policy(tools: &[ToolDesc], policy: &aos_proto::AgentPolicy) -> Vec<ToolDesc> {
    tools
        .iter()
        .filter(|tool| aos_agent::policy::policy_deny(policy, &tool.name).is_none())
        .cloned()
        .collect()
}

fn native_definitions_allowed_by_policy(
    tools: &[ToolDesc],
    policy: &aos_proto::AgentPolicy,
) -> Vec<serde_json::Value> {
    let allowed = tools_allowed_by_policy(tools, policy);
    if allowed.iter().all(is_conversational_action) {
        Vec::new()
    } else {
        chat_template_tool_definitions(&allowed)
    }
}

fn derive_tool_caps(spec: &mut AgentSpec, tools: &[ToolDesc]) {
    for cap in caps_for_tools(tools, &spec.mcp_servers) {
        if !spec.caps.contains(&cap) {
            spec.caps.push(cap);
        }
    }
}

async fn resolve_installed_tool_ids(
    bus: &BusClient,
    spec: &mut AgentSpec,
    skills: &[SkillDoc],
) -> (Vec<String>, Vec<String>) {
    let modules = bus
        .call::<(), Vec<ModuleInfo>>("module.list", &(), vec![])
        .await
        .unwrap_or_default();
    let canvas_tools = canvas_tools_from_module_list(&modules);
    restrict_canvas_tools(&mut spec.tools, &canvas_tools);
    let tool_ids = merge_skill_tools_for_modules(&spec.tools, skills, &active_module_names(&modules));
    (tool_ids, canvas_tools)
}

async fn install_definition_prompt(shared: &Shared) {
    set_system_prompt(shared, BRIEF_DEFINITION_INSTRUCTION.into()).await;
}

async fn install_system_prompt(
    bus: &BusClient,
    shared: &Shared,
    spec: &AgentSpec,
    skills: &[SkillDoc],
    tools: &[ToolDesc],
) {
    let module_list = bus
        .call::<(), Vec<ModuleInfo>>("module.list", &(), vec![])
        .await
        .unwrap_or_default();
    let installed_modules = active_module_names(&module_list);
    let instincts = fetch_active_instincts(bus).await;
    let policy = shared.policy.lock().await.clone();
    let tools = tools_allowed_by_policy(tools, &policy);
    let mut system = compile_system_prompt(&PromptCompileInput {
        spec,
        skills,
        tools: &tools,
        doc_index: &spec.documents,
        instincts: &instincts,
    });
    for hint in missing_module_hints(skills, &installed_modules) {
        system.push_str("\n\n");
        system.push_str(&hint);
    }
    let has_canvas = tools.iter().any(|t| t.name.starts_with("canvas."));
    if has_canvas {
        if let Some(sid) = spec.session_id.as_deref().filter(|s| !s.is_empty()) {
            if let Some(digest) = fetch_canvas_scene_digest(bus, sid).await {
                system.push_str("\n\n");
                system.push_str(&canvas_scene_prompt_block(&digest));
            }
        }
    }
    if tools.iter().any(|t| t.name.starts_with("illust.")) {
        system.push_str("\n\n");
        system.push_str(&illust_draw_strategy_hint());
    }
    set_system_prompt(shared, system).await;
}

async fn set_system_prompt(shared: &Shared, system: String) {
    let mut st = shared.state.lock().await;
    if st.working_memory.is_empty() || st.working_memory[0].0 != "system" {
        st.working_memory.insert(0, ("system".into(), system));
    } else {
        st.working_memory[0] = ("system".into(), system);
    }
}

async fn fetch_active_instincts(bus: &BusClient) -> Vec<aos_proto::InstinctInfo> {
    match bus
        .call::<aos_proto::InstinctActiveRequest, aos_proto::InstinctActiveResponse>(
            "instinct.active",
            &aos_proto::InstinctActiveRequest {
                max: Some(3),
                min_confidence: Some(0.7),
                session_id: None,
            },
            vec![],
        )
        .await
    {
        Ok(resp) => resp.instincts,
        Err(_) => Vec::new(),
    }
}

async fn maybe_agent_skill_consider(
    bus: &BusClient,
    session_key: &str,
    reason: &str,
    steer_texts: &[String],
    estimated_tokens: u64,
    already_done: &mut bool,
) {
    if *already_done || session_key.trim().is_empty() {
        return;
    }
    let req = aos_proto::SkillPassConsiderRequest {
        session_id: session_key.to_string(),
        tz_offset_minutes: None,
        reason: reason.to_string(),
        steer_texts: steer_texts.to_vec(),
        estimated_tokens: Some(estimated_tokens),
    };
    match bus
        .call::<aos_proto::SkillPassConsiderRequest, aos_proto::SkillPassConsiderResponse>(
            "skill.pass.consider",
            &req,
            vec![],
        )
        .await
    {
        Ok(_) => {
            *already_done = true;
        }
        Err(_) => {
            // Best-effort — platformd may be mid-boot.
        }
    }
}

/// Applique le résultat de `task.assess` : state, skill planner, recompile prompt.
async fn apply_assess_to_runtime(
    bus: &BusClient,
    shared: &Shared,
    spec: &mut AgentSpec,
    skill_docs: &mut Vec<SkillDoc>,
    tools: &mut Vec<ToolDesc>,
    module_tools: &[ToolDesc],
    assess: &AssessResult,
) {
    // Canvas doit pouvoir commencer par `canvas.get`, mais le reste du dessin
    // doit rester borné par le plan canonique. On amorce donc ce plan ici,
    // après la classification, au lieu de laisser le gate attendre un
    // `plan.update` que le protocole Canvas interdit de faire avant la lecture.
    let seeded_canvas_plan = {
        let mut st = shared.state.lock().await;
        st.complexity = Some(assess.complexity.clone());
        if st.deep_thinking {
            st.needs_plan = true;
        } else {
            st.needs_plan = assess.needs_plan;
        }
        if !st.needs_plan {
            // Steer vers simple : lever le gate même si un ancien plan existe
            // (needs_plan=false suffit via plan_gate_active).
        } else {
            // Nouveau besoin de plan : reset le flag mémoire-après-plan
            if st.task_graph.is_empty() && st.deep_plan_id.is_none() {
                st.plan_memory_recalled = false;
            }
        }
        if assess.is_complex()
            && agent_has_canvas_tools(&spec.tools)
            && !st.deep_thinking
            && st.task_graph.is_empty()
        {
            let nodes = CognitiveState::canonical_canvas_composition_plan();
            st.set_plan(nodes.clone());
            let need_mem = st.needs_plan && !st.plan_memory_recalled;
            if need_mem {
                st.plan_memory_recalled = true;
            }
            Some(("canvas", nodes, need_mem))
        } else if assess.is_complex()
            && agent_has_illust_tools(&spec.tools)
            && !st.deep_thinking
            && st.task_graph.is_empty()
        {
            let nodes = if spec.tools.iter().any(|t| t == "illust.generate_image") {
                CognitiveState::canonical_illust_image_plan()
            } else { CognitiveState::canonical_illust_composition_plan() };
            st.set_plan(nodes.clone());
            let need_mem = st.needs_plan && !st.plan_memory_recalled;
            if need_mem {
                st.plan_memory_recalled = true;
            }
            Some(("illust", nodes, need_mem))
        } else {
            None
        }
    };

    if let Some((kind, nodes, need_mem)) = seeded_canvas_plan {
        report(
            bus,
            &spec.agent_id,
            AgentOutputEvent::PlanUpdated {
                nodes: nodes.clone(),
            },
        )
        .await;
        if need_mem {
            let query = nodes
                .iter()
                .find(|n| {
                    n.status == TaskNodeStatus::Pending || n.status == TaskNodeStatus::Running
                })
                .map(|n| n.title.clone())
                .or_else(|| nodes.first().map(|n| n.title.clone()))
                .unwrap_or_else(|| spec.goal.statement.clone());
            let reason = if kind == "illust" {
                "après plan Illustration automatique"
            } else {
                "après plan Canvas automatique"
            };
            bootstrap_memory_recall(
                bus,
                shared,
                &spec.agent_id,
                &query,
                reason,
            )
            .await;
        }
    }

    if assess.is_complex()
        && !spec
            .skills
            .iter()
            .any(|s| s == "planner" || s == "deep-thinking")
    {
        if agent_has_canvas_tools(&spec.tools) || agent_has_illust_tools(&spec.tools) {
            install_system_prompt(bus, shared, spec, skill_docs, tools).await;
            return;
        }
        if spec.cognitive_mode.is_deep_thinking() {
            if !spec.skills.iter().any(|s| s == "deep-thinking") {
                spec.skills.push("deep-thinking".into());
            }
        } else {
            spec.skills.push("planner".into());
        }
        *skill_docs = load_skills(&spec.skills);
        let tool_ids = merge_skill_tools(&spec.tools, skill_docs);
        *tools = select_tools_mode(
            &tool_ids,
            module_tools,
            spec.cognitive_mode.is_deep_thinking(),
        );
        strip_canvas_blocked_runtime_tools(tools, &spec.tools);
        strip_illust_blocked_runtime_tools(tools, &spec.tools);
        let derived = caps_for_tools(tools, &spec.mcp_servers);
        for c in derived {
            if !spec.caps.contains(&c) {
                spec.caps.push(c);
            }
        }
        install_system_prompt(bus, shared, spec, skill_docs, tools).await;
        let _ = persist::write_spec(spec);
        report(
            bus,
            &spec.agent_id,
            AgentOutputEvent::Log {
                line: "skill planner activée (task.assess = complex)".into(),
            },
        )
        .await;
    } else if assess.is_complex() {
        // Planner déjà présent : recompile quand même pour coller au protocole à jour
        install_system_prompt(bus, shared, spec, skill_docs, tools).await;
    }
}

async fn run_task_assess(
    bus: &BusClient,
    shared: &Shared,
    spec: &AgentSpec,
    statement: &str,
    reason: &str,
) -> AssessResult {
    let t0 = Instant::now();
    let local = statement == spec.goal.statement
        && reason == "démarrage"
        && plain_native_goal(spec)
        && is_brief_definition(statement);
    let mut text = String::new();
    if !local {
        let req = InferRequest {
            model_id: spec.model_id.clone(),
            messages: vec![
                ChatMessage {
                    role: "system".into(),
                    content: "Tu classifies des tâches pour un agent OS. Réponds UNIQUEMENT par un JSON \
                         {\"complexity\":\"simple\"|\"complex\",\"reason\":\"…\",\"needs_plan\":bool}. \
                         complex/needs_plan=true si plusieurs étapes, livrables distincts, recherche+rédaction, \
                         délégation, critères multiples, OU si plusieurs sous-travaux indépendants \
                         peuvent avancer en parallèle (ex. chercher A et rédiger B, deux notes/fichiers distincts, \
                         plusieurs recherches sans dépendance). simple seulement si une seule chaîne séquentielle courte. \
                         Limite reason à 12 mots. Pas de balises <think>."
                        .into(),
                },
                ChatMessage {
                    role: "user".into(),
                    content: format!("Tâche ({reason}) : {statement}"),
                },
            ],
            tools: vec![],
            params: InferParams {
                max_tokens: 80,
                temperature: 0.0,
                ..InferParams::default()
            },
            priority: 2,
            data_refs: vec![],
            images: vec![],
            routing: None,
        };

        if let Ok(mut rx) = bus
            .call_stream::<InferRequest, TokenEvent>("model.infer", &req, vec![])
            .await
        {
            while let Some(ev) = rx.recv().await {
                if let Ok(TokenEvent::Delta { text: t }) = ev {
                    text.push_str(&t);
                }
            }
        }
    }
    let parsed_assess = if local {
        AssessResult::simple("définition courte sans étape externe")
    } else if text.trim().is_empty() {
        AssessResult::complex("task.assess: pas de réponse modèle — plan par défaut")
    } else {
        parse_assess_response(&text)
    };
    // Keep the trace truthful: Canvas is intentionally promoted to complex
    // even when the short text goal was classified as simple.
    let assess = require_canvas_plan(parsed_assess, spec);
    let tool_ms = t0.elapsed().as_millis() as u64;

    let record = AgentStepRecord {
        step: 0,
        thought: format!("Estimer la complexité ({reason})"),
        response: truncate(&text, 500),
        action: "task.assess".into(),
        args: serde_json::json!({
            "query": statement,
            "reason": reason,
            "complexity": assess.complexity,
            "needs_plan": assess.needs_plan,
            "model_calls": u32::from(!local),
        }),
        tool_kind: "runtime".into(),
        mcp_server: None,
        skill: None,
        tool_result: format!(
            "{} — {} (needs_plan={})",
            assess.complexity, assess.reason, assess.needs_plan
        ),
        reflection: None,
        duration_ms: tool_ms,
        infer_ms: if local { 0 } else { tool_ms },
        tool_ms: 0,
        prompt_tokens: 0,
        generated_tokens: 0,
        ttft_ms: 0.0,
        tok_s: 0.0,
        current_task: None,
        ts_ms: SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0),
        fail_reason: None,
        child_id: None,
        sources: vec![],
    };
    {
        let mut st = shared.state.lock().await;
        st.trace.push(record.clone());
    }
    report(bus, &spec.agent_id, AgentOutputEvent::Step(record)).await;
    report(
        bus,
        &spec.agent_id,
        AgentOutputEvent::Log {
            line: format!(
                "task.assess ({reason}): {} — {}",
                assess.complexity,
                truncate(&assess.reason, 80)
            ),
        },
    )
    .await;
    assess
}

/// Canvas drawing is spatially complex even when its text goal is short. A
/// bounded plan prevents a local chat model from treating every new stroke as
/// an unstructured continuation.
fn require_canvas_plan(assess: AssessResult, spec: &AgentSpec) -> AssessResult {
    if assess.is_complex() || !agent_has_canvas_tools(&spec.tools) {
        return assess;
    }
    AssessResult::complex(
        "dessin canvas : plan de composition requis pour séparer analyse, silhouette, détails et finitions",
    )
}

async fn recall_memory_bundle(bus: &BusClient, agent_id: &str, query: &str, k: usize, caps: &[String]) -> String {
    let mut parts: Vec<String> = Vec::new();

    for (label, ns) in [
        ("Mémoire agent", format!("agent:{agent_id}")),
        ("Documents indexés", format!("agent:{agent_id}:docs")),
    ] {
        match bus
            .call::<MemEpisodicQueryRequest, Vec<MemHit>>(
                "mem.episodic_query",
                &MemEpisodicQueryRequest {
                    query: query.to_string(),
                    k,
                    namespace: Some(ns),
                },
                vec![],
            )
            .await
        {
            Ok(hits) if !hits.is_empty() => {
                parts.push(format!("{label}:"));
                for h in hits {
                    if h.superseded {
                        continue;
                    }
                    let pin = if h.pinned { " ★" } else { "" };
                    let mut line = format!("- [{}] {}{}", h.id, truncate(&h.text, 400), pin);
                    let similar: Vec<_> = h
                        .relations
                        .iter()
                        .filter(|r| r.rel == aos_proto::MemRelationKind::Similar)
                        .map(|r| r.to.to_string())
                        .collect();
                    if !similar.is_empty() {
                        line.push_str(&format!(" ~similar:{}", similar.join(",")));
                    }
                    parts.push(line);
                }
            }
            Ok(_) => {}
            Err(e) => parts.push(format!("({label}: err {e})")),
        }
    }

    match bus
        .call::<MemContextRequest, MemContextResponse>(
            "mem.context",
            &MemContextRequest {
                session_id: None,
                namespace: None,
                query: query.to_string(),
                k,
                product_k: 4,
                user_doc_k: 0,
            },
            caps.to_vec(),
        )
        .await
    {
        Ok(r) if !r.prompt_block.trim().is_empty() => {
            parts.push(r.prompt_block.trim().to_string());
        }
        Ok(_) => {}
        Err(e) => parts.push(format!("(mémoire utilisateur: err {e})")),
    }

    if let Ok(profile) = bus.call::<_, aos_proto::semantic_memory::MemSemanticResponse>(
        "mem.semantic.list",
        &aos_proto::semantic_memory::MemSemanticRequest { namespace: format!("agent:{agent_id}"), model_id: None },
        caps.to_vec(),
    ).await {
        let block = aos_proto::semantic_memory::format_confirmed_context(&profile.concepts, query);
        if !block.is_empty() { parts.push(block); }
    }
    let joined = if parts.is_empty() {
        format!(
            "(aucune information mémorisée trouvée pour « {} »)",
            truncate(query, 120)
        )
    } else {
        parts.join("\n")
    };
    filter_canvas_noise_from_recall(&joined, query)
}

/// Drop stale canvas digests / critic lines when the recall query is unrelated.
/// Otherwise Deep Thinking agents invent canvas plans from old session compaction.
fn filter_canvas_noise_from_recall(block: &str, query: &str) -> String {
    let q = query.to_ascii_lowercase();
    if q.contains("canvas")
        || q.contains("dessin")
        || q.contains("dessine")
        || q.contains("draw")
        || q.contains("sketch")
    {
        return block.to_string();
    }
    let filtered: Vec<&str> = block
        .lines()
        .filter(|line| {
            let l = line.to_ascii_lowercase();
            !(l.contains("[canvas digest]")
                || l.contains("[canvas critic")
                || l.contains("canvas.path")
                || l.contains("canvas.stroke")
                || l.contains("\"action\":\"canvas.")
                || l.contains("\"action\": \"canvas."))
        })
        .collect();
    filtered.join("\n")
}

async fn inject_mem_context(bus: &BusClient, shared: &Shared, agent_id: &str, query: &str) {
    let caps = shared.state.lock().await.cap_set_snapshot.clone();
    let block = recall_memory_bundle(bus, agent_id, query, 3, &caps).await;
    if block.starts_with("(aucune information") {
        return;
    }
    shared
        .state
        .lock()
        .await
        .working_memory
        .push(("system".into(), format!("[mem.context]\n{block}")));
}

/// Consulte la mémoire dès le début (ou après un steer) et l'enregistre dans la timeline.
async fn bootstrap_memory_recall(
    bus: &BusClient,
    shared: &Shared,
    agent_id: &str,
    query: &str,
    reason: &str,
) {
    let t0 = Instant::now();
    let caps = shared.state.lock().await.cap_set_snapshot.clone();
    let block = recall_memory_bundle(bus, agent_id, query, 5, &caps).await;
    let tool_ms = t0.elapsed().as_millis() as u64;

    shared.state.lock().await.working_memory.push((
        "system".into(),
        format!(
            "[mem.bootstrap]\nConsultation mémoire ({reason}) pour : {}\n{block}\n\
             Consigne: réutilise ces informations avant web.search / net.fetch. \
             Affiner avec memory.recall si besoin.",
            truncate(query, 200)
        ),
    ));

    let record = AgentStepRecord {
        step: 0,
        thought: format!("Interroger la mémoire ({reason}) avant d'agir"),
        response: String::new(),
        action: "memory.recall".into(),
        args: serde_json::json!({ "query": query, "reason": reason }),
        tool_kind: "runtime".into(),
        mcp_server: None,
        skill: None,
        tool_result: truncate(&block, 2000),
        reflection: None,
        duration_ms: tool_ms,
        infer_ms: 0,
        tool_ms,
        prompt_tokens: 0,
        generated_tokens: 0,
        ttft_ms: 0.0,
        tok_s: 0.0,
        current_task: None,
        ts_ms: SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0),
        fail_reason: None,
        child_id: None,
        sources: vec![],
    };
    {
        let mut st = shared.state.lock().await;
        st.trace.push(record.clone());
    }
    report(bus, agent_id, AgentOutputEvent::Step(record)).await;
    report(
        bus,
        agent_id,
        AgentOutputEvent::Log {
            line: format!("mémoire consultée ({reason}): {}", truncate(query, 80)),
        },
    )
    .await;
}

async fn reflect(bus: &BusClient, shared: &Shared, spec: &AgentSpec) -> Option<String> {
    let (progress, canvas_sid, canvas_draw, illust_draw, deep) = {
        let st = shared.state.lock().await;
        let canvas_draw = agent_has_canvas_tools(&spec.tools);
        let illust_draw = agent_has_illust_tools(&spec.tools);
        let deep = st.deep_thinking || spec.cognitive_mode.is_deep_thinking();
        let progress = if canvas_draw {
            canvas_reflect_user_content(
                st.step,
                spec.goal.max_steps,
                &spec.goal.statement,
                &st.plan_stack,
                &st.trace,
                &spec.tools,
            )
        } else if illust_draw {
            format!(
                "step {}/{} goal={} plan={:?} — protocole illust.* uniquement \
                 (set_brief→compose parts=[]→review→export). Interdit : prompt diffusion, agent.spawn, texte à la place de l'image.",
                st.step, spec.goal.max_steps, spec.goal.statement, st.plan_stack
            )
        } else if deep {
            // Placeholder — remplacé après fetch du Deep Plan (plan_stack legacy est vide).
            format!(
                "step {}/{} goal={}",
                st.step, spec.goal.max_steps, spec.goal.statement
            )
        } else {
            format!(
                "step {}/{} goal={} tasks={:?}",
                st.step, spec.goal.max_steps, spec.goal.statement, st.plan_stack
            )
        };
        let canvas_sid = if canvas_draw {
            spec.session_id.clone()
        } else {
            None
        };
        (progress, canvas_sid, canvas_draw, illust_draw, deep)
    };
    let progress = if deep {
        let plan = fetch_deep_plan_for_critic(bus, shared, spec).await;
        aos_agent::deep_thinking::deep_thinking_critic_progress(
            shared.state.lock().await.step,
            spec.goal.max_steps,
            &spec.goal.statement,
            plan.as_ref(),
        )
    } else {
        progress
    };
    let mut images: Vec<String> = Vec::new();
    let mut data_refs: Vec<String> = Vec::new();
    let canvas_active = if let Some(sid) = canvas_sid.as_deref().filter(|s| !s.is_empty()) {
        let aspect = fetch_canvas_aspect(bus, sid).await;
        if let Some(png) = begin_canvas_vision(bus, sid, aspect, spec.model_id.as_deref()).await {
            data_refs = merge_canvas_vision_refs(&[], &png);
            images = data_refs.clone();
            true
        } else {
            false
        }
    } else {
        false
    };
    let critic_system = if canvas_draw {
        if canvas_active {
            canvas_critic_system_prompt()
        } else {
            canvas_text_only_critic_system_prompt()
        }
    } else if illust_draw {
        "Tu es un critique Illustration. En 2 phrases FR : \
         l'agent doit appeler illust.* (compose avec spec.parts=[], puis export). \
         Interdit de suggérer un prompt diffusion, une description texte, ou agent.spawn. \
         Cite l'action JSON exacte suivante si le brief est déjà posé."
    } else if deep {
        aos_agent::deep_thinking::deep_thinking_critic_system_prompt()
    } else {
        "Tu es un critique. En 2 phrases en français: est-ce que l'agent avance vers le goal ? Que faire ensuite ? \
         Réponds directement, sans balises <think> ni monologue Thinking Process."
    };

    let req = InferRequest {
        model_id: spec.model_id.clone(),
        messages: vec![
            ChatMessage {
                role: "system".into(),
                content: critic_system.into(),
            },
            ChatMessage {
                role: "user".into(),
                content: progress,
            },
        ],
        tools: vec![],
        params: InferParams {
            max_tokens: 220,
            temperature: 0.1,
            ..InferParams::default()
        },
        priority: 1,
        data_refs,
        images,
        routing: None,
    };
    let result = if let Ok(mut rx) = bus
        .call_stream::<InferRequest, TokenEvent>("model.infer", &req, vec![])
        .await
    {
        let mut text = String::new();
        while let Some(ev) = rx.recv().await {
            if let Ok(TokenEvent::Delta { text: t }) = ev {
                text.push_str(&t);
            }
        }
        let text = strip_reasoning(&text);
        if !text.is_empty() {
            shared.state.lock().await.reflections.push(text.clone());
            report(
                bus,
                &spec.agent_id,
                AgentOutputEvent::Reflection { text: text.clone() },
            )
            .await;
            shared.state.lock().await.working_memory.push((
                "system".into(),
                if canvas_draw {
                    format!("[canvas critic — consigne prioritaire au prochain tour]\n{text}")
                } else {
                    format!("[critic — consigne prioritaire au prochain tour]\n{text}")
                },
            ));
            Some(text)
        } else {
            None
        }
    } else {
        None
    };

    if canvas_active {
        if let Some(sid) = canvas_sid.as_deref() {
            end_canvas_vision(bus, sid).await;
        }
    }
    result
}

async fn verify_goal(bus: &BusClient, shared: &Shared, spec: &AgentSpec, summary: &str) -> bool {
    if spec.goal.success_criteria.is_empty() {
        return true;
    }
    let criteria = spec.goal.success_criteria.join("; ");
    let req = InferRequest {
        model_id: spec.model_id.clone(),
        messages: vec![
            ChatMessage {
                role: "system".into(),
                content: "Réponds uniquement YES ou NO. Les critères de succès sont-ils remplis ?"
                    .into(),
            },
            ChatMessage {
                role: "user".into(),
                content: format!(
                    "Goal: {}\nCritères: {criteria}\nRésumé agent: {summary}",
                    spec.goal.statement
                ),
            },
        ],
        tools: vec![],
        params: InferParams {
            max_tokens: 8,
            temperature: 0.0,
            ..InferParams::default()
        },
        priority: 2,
        data_refs: vec![],
        images: vec![],
        routing: None,
    };
    let mut text = String::new();
    let mut done = false;
    if let Ok(mut rx) = bus
        .call_stream::<InferRequest, TokenEvent>("model.infer", &req, vec![])
        .await
    {
        // Drain through the IPC end status: an error can follow the last token or Done.
        while let Some(ev) = rx.recv().await {
            match ev {
                Ok(TokenEvent::Started { .. } | TokenEvent::Queued { .. }) if !done => {}
                Ok(TokenEvent::Delta { text: t }) if !done => text.push_str(&t),
                Ok(TokenEvent::Done { .. }) if !done => done = true,
                _ => {
                    done = false;
                    break;
                }
            }
        }
    }
    let answer = text.trim();
    let ok = done && (answer.eq_ignore_ascii_case("YES") || answer.eq_ignore_ascii_case("OUI"));
    shared.state.lock().await.push_tool(
        "verify",
        &format!("verdict={} raw={}", ok, truncate(&text, 40)),
    );
    ok
}

async fn optimize_prompt_now(bus: &BusClient, spec: &AgentSpec) -> Result<String, String> {
    let prompt = optimize_prompt_request(
        &spec.goal.statement,
        &spec.skills,
        &spec.tools,
        spec.system_prompt.as_deref(),
    );
    let req = InferRequest {
        model_id: spec.model_id.clone(),
        messages: vec![ChatMessage {
            role: "user".into(),
            content: prompt,
        }],
        tools: vec![],
        params: InferParams {
            max_tokens: 512,
            temperature: 0.3,
            ..InferParams::default()
        },
        priority: 2,
        data_refs: vec![],
        images: vec![],
        routing: None,
    };
    let mut rx = bus
        .call_stream::<InferRequest, TokenEvent>("model.infer", &req, vec![])
        .await
        .map_err(|e| e.to_string())?;
    let mut text = String::new();
    while let Some(ev) = rx.recv().await {
        if let Ok(TokenEvent::Delta { text: t }) = ev {
            text.push_str(&t);
        }
    }
    if text.trim().is_empty() {
        Err("prompt vide".into())
    } else {
        Ok(text.trim().to_string())
    }
}

fn truncate(s: &str, n: usize) -> String {
    if s.chars().count() > n {
        format!("{}…", s.chars().take(n).collect::<String>())
    } else {
        s.to_string()
    }
}

async fn record_child_finished(shared: &Shared, child_id: String, result: String, ok: bool) {
    shared
        .child_results
        .lock()
        .await
        .insert(child_id, (result, ok));
}

async fn drain_child_finished_into_memory(bus: &BusClient, agent_id: &str, shared: &Shared) {
    let pending: Vec<(String, (String, bool))> = {
        let mut map = shared.child_results.lock().await;
        map.drain().collect()
    };
    for (child_id, (result, ok)) in pending {
        let first_observation = {
            let mut consumed = shared.consumed_child_results.lock().await;
            consume_child_result(&mut consumed, &child_id)
        };
        if !first_observation {
            continue;
        }
        let injected = {
            let mut st = shared.state.lock().await;
            st.inject_child_done_memory(&child_id, &result, ok)
        };
        if injected {
            report(
                bus,
                agent_id,
                AgentOutputEvent::Log {
                    line: format!("sous-agent {child_id} terminé"),
                },
            )
            .await;
        }
    }
}

fn child_terminal_result(st: &CognitiveState, state: &AgentState) -> String {
    if let Some(artifact) = st.artifacts.last().filter(|s| !s.trim().is_empty()) {
        return artifact.clone();
    }
    if let Some(rec) = st.trace.last().filter(|r| !r.tool_result.trim().is_empty()) {
        return rec.tool_result.clone();
    }
    format!("{state:?}")
}

async fn notify_parent_if_child(
    bus: &BusClient,
    spec: &AgentSpec,
    shared: &Shared,
    state: &AgentState,
) {
    let Some(parent) = spec.parent_id.as_ref() else {
        return;
    };
    let result = {
        let st = shared.state.lock().await;
        child_terminal_result(&st, state)
    };
    let ok = matches!(state, AgentState::Done);
    let key = CognitiveState::child_shared_mem_key(parent, &spec.agent_id);
    let _ = bus
        .call::<MemSharedWriteRequest, bool>(
            "mem.shared_write",
            &MemSharedWriteRequest {
                name: key,
                value: serde_json::json!({"result": result, "ok": ok}),
            },
            vec![],
        )
        .await;
}

async fn fetch_deep_plan_for_critic(
    bus: &BusClient,
    shared: &Shared,
    spec: &AgentSpec,
) -> Option<DeepPlan> {
    let plan_id = shared.state.lock().await.deep_plan_id.clone();
    let req = PlanGetRequest {
        plan_id,
        agent_id: Some(spec.agent_id.clone()),
    };
    bus.call::<PlanGetRequest, PlanResponse>("plan.get", &req, vec![])
        .await
        .ok()
        .map(|resp| resp.plan)
}

async fn take_awaited_child_result(
    shared: &Shared,
    bus: &BusClient,
    agent_id: &str,
    child_id: &str,
) -> Option<String> {
    let (result, ok) = shared.child_results.lock().await.remove(child_id)?;
    let payload = serde_json::json!({"result": result, "ok": ok}).to_string();
    Some(finish_agent_await(bus, shared, agent_id, child_id.to_string(), payload).await)
}

async fn finish_agent_await(
    bus: &BusClient,
    shared: &Shared,
    agent_id: &str,
    child_id: String,
    result: String,
) -> String {
    let first_observation = {
        let mut consumed = shared.consumed_child_results.lock().await;
        consume_child_result(&mut consumed, &child_id)
    };
    if first_observation {
        report(
            bus,
            agent_id,
            AgentOutputEvent::ChildDone {
                child_id,
                result: result.clone(),
            },
        )
        .await;
    }
    result
}

fn consume_child_result(consumed: &mut HashSet<String>, child_id: &str) -> bool {
    consumed.insert(child_id.to_string())
}

/// Refuse d'attendre un id vide ou un agent que ce parent n'a pas spawn.
fn await_child_reject_reason(child_id: &str, my_children: &[String]) -> Option<String> {
    if child_id.is_empty() {
        return Some("agent.await: child_id manquant — spawn d'abord un sous-agent".into());
    }
    if !my_children.iter().any(|c| c == child_id) {
        return Some(format!(
            "agent.await: {child_id} n'est pas un sous-agent que tu as créé. \
             Utilise l'id renvoyé par agent.spawn, ou spawn d'abord."
        ));
    }
    None
}

fn extract_child_id(action: &str, outcome: &str, args: &serde_json::Value) -> Option<String> {
    if action == "agent.spawn" {
        if let Some(rest) = outcome.strip_prefix("sous-agent créé: ") {
            return Some(rest.trim().to_string());
        }
    }
    if action == "agent.await" {
        return args
            .get("child_id")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string());
    }
    None
}

fn collect_sources(action: &str, args: &serde_json::Value, outcome: &str) -> Vec<AgentSource> {
    match action {
        "web.search" => {
            let hits = aos_agent::sources::parse_web_search_hits(outcome);
            if hits.is_empty() {
                return Vec::new();
            }
            hits.into_iter()
                .map(|h| AgentSource {
                    kind: "web".into(),
                    title: h.title,
                    locator: h.url,
                    snippet: h.snippet,
                })
                .collect()
        }
        "web.browse" => {
            let url = args
                .get("url")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            if let Ok(v) = serde_json::from_str::<WebBrowseResponse>(outcome) {
                return vec![AgentSource {
                    kind: "web".into(),
                    title: if v.title.is_empty() {
                        url.clone()
                    } else {
                        v.title
                    },
                    locator: if v.final_url.is_empty() {
                        v.url
                    } else {
                        v.final_url
                    },
                    snippet: truncate(&v.text, 200),
                }];
            }
            if !url.is_empty() {
                return vec![AgentSource {
                    kind: "web".into(),
                    title: url.clone(),
                    locator: url,
                    snippet: truncate(outcome, 200),
                }];
            }
            Vec::new()
        }
        "docs.read" | "fs.read" => {
            let path = args
                .get("path")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            if path.is_empty() {
                return Vec::new();
            }
            vec![AgentSource {
                kind: "document".into(),
                title: path.clone(),
                locator: path,
                snippet: truncate(outcome, 200),
            }]
        }
        "net.fetch" => {
            let url = args
                .get("url")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let path = serde_json::from_str::<serde_json::Value>(outcome)
                .ok()
                .and_then(|v| {
                    v.get("path")
                        .and_then(|p| p.as_str())
                        .map(|s| s.to_string())
                })
                .unwrap_or_default();
            if url.is_empty() && path.is_empty() {
                return Vec::new();
            }
            vec![AgentSource {
                kind: "fetch".into(),
                title: if path.is_empty() {
                    url.clone()
                } else {
                    path.clone()
                },
                locator: if url.is_empty() { path } else { url },
                snippet: truncate(outcome, 120),
            }]
        }
        _ => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::{
        agent_await_still_running_message, await_child_reject_reason, canvas_child_goal_statement,
        child_terminal_result, consume_child_result, require_canvas_plan, AGENT_AWAIT_DEEP_SECS,
    };
    use aos_agent::assess::AssessResult;
    use aos_agent::CognitiveState;
    use aos_proto::{AgentGoal, AgentSpec, AgentState, PlanStep};
    use std::collections::HashSet;

    #[test]
    fn await_still_running_message_is_not_blocked() {
        let msg = agent_await_still_running_message("agent-227", AGENT_AWAIT_DEEP_SECS);
        assert!(msg.contains("agent-227"));
        assert!(msg.contains(&AGENT_AWAIT_DEEP_SECS.to_string()));
        assert!(msg.contains("pas bloqué"));
        assert!(msg.contains("Réessaie agent.await"));
        assert!(msg.contains("notes/scaffold"));
    }

    #[test]
    fn advisory_plan_contains_analysis_only_steps() {
        let steps = super::advisory_plan_steps();
        assert_eq!(steps.len(), 4);
        assert!(steps.iter().all(|step| {
            let label = step.label.to_ascii_lowercase();
            !label.contains("scaffold")
                && !label.contains("compiler")
                && !label.contains("installer")
        }));
    }

    #[test]
    fn advisory_plan_overrides_construction_tree() {
        let construction = vec![PlanStep {
            id: "1".into(),
            label: "scaffold + compiler le module".into(),
            ..PlanStep::default()
        }];
        let (steps, task, title) = super::enforce_advisory_plan(
            "Si je veux créer un module, quelles limitations ?",
            construction,
            "construire le module".into(),
            Some("Build".into()),
        );
        assert_eq!(title.as_deref(), Some("Évaluation et recommandations"));
        assert!(task.starts_with("Évaluer et conseiller"));
        assert!(steps.iter().all(|step| {
            let label = step.label.to_ascii_lowercase();
            !label.contains("scaffold") && !label.contains("compiler")
        }));
    }

    #[test]
    fn advisory_plan_leaves_non_advisory_tree_intact() {
        let steps = vec![PlanStep {
            id: "1".into(),
            label: "scaffold le module".into(),
            ..PlanStep::default()
        }];
        let (out, task, title) = super::enforce_advisory_plan(
            "crée le module notes",
            steps.clone(),
            "construire".into(),
            Some("Build".into()),
        );
        assert_eq!(out, steps);
        assert_eq!(task, "construire");
        assert_eq!(title.as_deref(), Some("Build"));
    }

    #[test]
    fn advisory_construction_tools_are_refused() {
        let goal = "Si je veux créer un module, qu'est-ce qu'il faudrait ?";
        for tool in [
            "module.scaffold",
            "module.package",
            "module.install",
            "module.compile",
        ] {
            let msg = super::advisory_construction_refusal(goal, tool).expect(tool);
            assert!(msg.contains("évaluation/conseil"));
        }
        assert!(super::advisory_construction_refusal(goal, "notes.create").is_none());
        assert!(
            super::advisory_construction_refusal("crée le module", "module.scaffold").is_none()
        );
    }

    #[test]
    fn duplicate_plan_create_points_at_existing_id() {
        let msg = super::duplicate_deep_plan_message("dplan-abc");
        assert!(msg.contains("dplan-abc"));
        assert!(msg.contains("plan.get") || msg.contains("plan.replace_tree"));
    }

    #[test]
    fn recall_filters_stale_canvas_digest_for_non_canvas_query() {
        let block = "Mémoire cognitive:\n\
            - [compaction] 13 messages : assistant: {\"action\":\"canvas.path\"…}\n\
            - [canvas digest]\nne…\n\
            - L'utilisateur préfère le français.\n";
        let filtered = super::filter_canvas_noise_from_recall(block, "Continue la réponse");
        assert!(!filtered.contains("canvas.path"));
        assert!(!filtered.contains("[canvas digest]"));
        assert!(filtered.contains("français"));
        let kept = super::filter_canvas_noise_from_recall(block, "reprendre le dessin canvas");
        assert!(kept.contains("canvas.path"));
    }

    #[test]
    fn canvas_goal_requires_a_bounded_composition_plan() {
        let spec = AgentSpec {
            agent_id: "canvas-agent".into(),
            goal: AgentGoal::default(),
            tools: vec!["canvas.path".into()],
            kind: Default::default(),
            display_name: None,
            persona_id: None,
            source_roster_id: None,
            system_prompt: None,
            skills: vec![],
            mcp_servers: vec![],
            documents: vec![],
            caps: vec![],
            model_id: None,
            policy: None,
            parent_id: None,
            session_id: None,
            budget: Default::default(),
            optimize_prompt: false,
            gate_mode: "autonomous".into(),
            origin: None,
            cognitive_mode: aos_proto::CognitiveMode::Normal,
            execution_backend: Default::default(),
            avatar: None,
            color: None,
        };
        assert!(require_canvas_plan(AssessResult::simple("short goal"), &spec).is_complex());
        let non_canvas = AgentSpec {
            tools: vec![],
            ..spec
        };
        assert!(!require_canvas_plan(AssessResult::simple("short goal"), &non_canvas).is_complex());
    }

    #[test]
    fn await_rejects_empty_child_id() {
        assert!(await_child_reject_reason("", &["agent-2".into()]).is_some());
    }

    #[test]
    fn await_rejects_child_not_spawned_by_parent() {
        let msg = await_child_reject_reason("agent-9", &["agent-2".into()]).unwrap();
        assert!(msg.contains("agent-9"));
        assert!(msg.contains("pas un sous-agent"));
    }

    #[test]
    fn await_accepts_own_child() {
        assert!(await_child_reject_reason("agent-2", &["agent-2".into()]).is_none());
    }

    #[test]
    fn child_terminal_result_prefers_artifacts() {
        let mut st = CognitiveState::new("child", vec![]);
        st.artifacts.push("résumé du sous-agent".into());
        assert_eq!(
            child_terminal_result(&st, &AgentState::Done),
            "résumé du sous-agent"
        );
        let empty = CognitiveState::new("child", vec![]);
        assert_eq!(child_terminal_result(&empty, &AgentState::Failed), "Failed");
    }

    #[test]
    fn consume_child_result_reports_only_the_first_observation() {
        let mut consumed = HashSet::new();
        assert!(consume_child_result(&mut consumed, "agent-2"));
        assert!(!consume_child_result(&mut consumed, "agent-2"));
        assert!(consume_child_result(&mut consumed, "agent-3"));
    }

    #[test]
    fn canvas_child_inherits_parent_user_goal_not_house_example() {
        let parent = AgentSpec {
            agent_id: "parent".into(),
            goal: AgentGoal {
                statement: "dessine une canette Coca-Cola".into(),
                ..Default::default()
            },
            tools: vec!["canvas.stroke".into()],
            kind: Default::default(),
            display_name: None,
            persona_id: None,
            source_roster_id: None,
            system_prompt: None,
            skills: vec![],
            mcp_servers: vec![],
            documents: vec![],
            caps: vec![],
            model_id: None,
            policy: None,
            parent_id: None,
            session_id: None,
            budget: Default::default(),
            optimize_prompt: false,
            gate_mode: "ask".into(),
            origin: None,
            cognitive_mode: aos_proto::CognitiveMode::Normal,
            execution_backend: Default::default(),
            avatar: None,
            color: None,
        };
        let child_goal =
            canvas_child_goal_statement(&parent, "Une maison = toit + murs + porte + fenêtre");
        assert_eq!(child_goal, "dessine une canette Coca-Cola");
    }

    #[test]
    fn non_canvas_child_keeps_spawn_brief_as_goal() {
        let parent = AgentSpec {
            agent_id: "parent".into(),
            goal: AgentGoal {
                statement: "recherche sur le climat".into(),
                ..Default::default()
            },
            tools: vec!["web.search".into()],
            kind: Default::default(),
            display_name: None,
            persona_id: None,
            source_roster_id: None,
            system_prompt: None,
            skills: vec![],
            mcp_servers: vec![],
            documents: vec![],
            caps: vec![],
            model_id: None,
            policy: None,
            parent_id: None,
            session_id: None,
            budget: Default::default(),
            optimize_prompt: false,
            gate_mode: "ask".into(),
            origin: None,
            cognitive_mode: aos_proto::CognitiveMode::Normal,
            execution_backend: Default::default(),
            avatar: None,
            color: None,
        };
        let child_goal = canvas_child_goal_statement(&parent, "résumer les sources A et B");
        assert_eq!(child_goal, "résumer les sources A et B");
    }

    #[test]
    fn os_permission_json_is_not_a_missing_cap() {
        let json = r#"{"devices":[{"id":"windows:Camera:0","os_permission":"unknown"}]}"#;
        assert!(!super::outcome_looks_like_missing_cap(json));
        assert!(super::outcome_looks_like_missing_cap(
            "PermissionDenied: device.camera.capture"
        ));
        assert!(super::outcome_looks_like_missing_cap("capacité manquante"));
        assert!(!super::outcome_looks_like_missing_cap(
            "PNG webcam capturé. path=foo.png"
        ));
        assert!(!super::outcome_looks_like_missing_cap(
            "PermissionDenied: périphérique occupé"
        ));
    }

    #[test]
    fn usb_busy_hint_uses_human_fr_copy() {
        let mut outcome = "device.usb.open err: PermissionDenied: périphérique occupé".to_string();
        super::append_usb_busy_hint(&mut outcome, "device.usb.open");
        assert!(outcome.contains("fermez l'autre appli"));
        assert!(!outcome.contains("tool.invoke:device"));
    }

    #[test]
    fn missing_cap_hint_for_usb_uses_device_usb_io() {
        assert_eq!(super::missing_cap_hint("device.usb.open"), "device.usb.io");
    }

    #[test]
    fn brief_definitions_leave_compound_or_contextual_requests_on_the_normal_route() {
        assert!(super::is_brief_definition(
            "Définis un hexagone en une phrase."
        ));
        assert!(super::is_brief_definition(
            "Define a polygon in one sentence."
        ));
        assert!(super::is_definition_sentence(
            "Un hexagone est un polygone à six côtés."
        ));
        assert!(!super::is_definition_sentence(
            "Un hexagone est un polygone. Il a six côtés."
        ));
        assert!(super::is_definition_sentence(
            "De quel sens de ce terme parlez-vous ?"
        ));
        for request in [
            "Définis un hexagone puis crée une note en une phrase.",
            "Définis mon projet en une phrase.",
            "Définis moi en une phrase.",
            "Define this in one sentence.",
            "Définis https://example.org en une phrase.",
            "Définis un hexagone en une phrase. Puis utilise le web.",
            "Lis le fichier puis vérifie son contenu.",
        ] {
            assert!(!super::is_brief_definition(request), "{request}");
        }
    }

    #[test]
    fn native_schemas_follow_the_effective_tool_policy() {
        use super::*;

        let catalog = select_tools(&["web.search".into()], &[]);
        let tools: Vec<_> = catalog
            .into_iter()
            .filter(|tool| is_conversational_action(tool) || tool.name == "web.search")
            .collect();
        let online = aos_proto::AgentPolicy::default();
        assert!(native_definitions_allowed_by_policy(&tools, &online)
            .iter()
            .any(|tool| tool["function"]["name"] == "web.search"));

        let offline = aos_proto::AgentPolicy {
            net: aos_proto::AgentNetPolicy::Deny,
            ..Default::default()
        };
        assert!(native_definitions_allowed_by_policy(&tools, &offline).is_empty());
    }

    #[tokio::test]
    async fn runtime_actions_cannot_bypass_catalog_or_live_allowlist() {
        use super::*;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let broker = tokio::spawn(aos_ipc::broker::serve(listener));
        let bus = BusClient::connect(&addr, "agent:runtime-policy-fixture")
            .await
            .unwrap();
        let (cmd_tx, _rx) = mpsc::channel(1);
        let shared = Shared {
            state: Mutex::new(CognitiveState::new("runtime-policy-fixture", vec![])),
            paused: AtomicBool::new(false),
            prompt_policy_dirty: AtomicBool::new(false),
            current_inference: Mutex::new(None),
            cmd_tx,
            child_results: Mutex::new(HashMap::new()),
            consumed_child_results: Mutex::new(HashSet::new()),
            policy: Mutex::new(aos_proto::AgentPolicy::default()),
        };
        let mut spec: AgentSpec = serde_json::from_value(serde_json::json!({"agent_id":"runtime-policy-fixture", "goal":{"statement":"Corrige les fichiers du projet"}})).unwrap();
        let action = AgentAction {
            thought: String::new(),
            action: "agent.spawn".into(),
            args: serde_json::json!({"brief":"unauthorized child", "tools":["fs.apply_patch"]}),
        };
        let tools = select_tools(&["workspace.read".into()], &[]);
        let result = execute_action(
            &bus,
            &shared,
            &mut spec,
            &tools,
            &[],
            &mut HashMap::new(),
            &action,
        )
        .await;
        assert!(
            matches!(result, ActResult::Continue(ref message) if message.contains("absent du catalogue"))
        );
        let tools = select_tools(&["agent.spawn".into()], &[]);
        *shared.policy.lock().await = aos_proto::AgentPolicy {
            tool_allowlist: Some(vec!["workspace.read".into()]),
            ..Default::default()
        };
        let offered = tools_allowed_by_policy(&tools, &shared.policy.lock().await.clone());
        assert!(offered.is_empty());
        let search = select_tools(&["web.search".into()], &[]);
        let open = tools_allowed_by_policy(&search, &aos_proto::AgentPolicy::default());
        assert!(open.iter().any(|tool| tool.name == "web.search"));
        let offline = aos_proto::AgentPolicy {
            net: aos_proto::AgentNetPolicy::Deny,
            ..Default::default()
        };
        let offered = tools_allowed_by_policy(&search, &offline);
        assert!(!offered.iter().any(|tool| tool.name == "web.search"));
        assert!(offered.iter().any(|tool| tool.name == "goal.complete"));
        for name in ["agent.spawn", "cap.request", "plan.update"] {
            let action = AgentAction {
                action: name.into(),
                ..action.clone()
            };
            let result = execute_action(
                &bus,
                &shared,
                &mut spec,
                &tools,
                &[],
                &mut HashMap::new(),
                &action,
            )
            .await;
            assert!(
                matches!(result, ActResult::Continue(ref message) if message.contains("hors allowlist"))
            );
        }
        assert!(shared.state.lock().await.children.is_empty());
        broker.abort();
    }

    #[tokio::test]
    async fn semantic_recall_forwards_grants_and_excludes_unreviewed_profile_items() {
        use aos_ipc::{broker, msg::Status, BusService};
        use std::sync::{Arc, atomic::{AtomicUsize, Ordering}};
        let listener=tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr=listener.local_addr().unwrap().to_string();
        let broker=tokio::spawn(async move {broker::serve(listener).await.unwrap()});
        let caps=vec!["mem.query:user:default".to_string(),"mem.read:agent:fixture".to_string()];
        let checked=Arc::new(AtomicUsize::new(0));
        let mut svc=BusService::new("semantic-worker-fixture");
        svc.on("mem.episodic_query",|ctx|async move {ctx.respond(Status::Ok,&Vec::<aos_proto::MemHit>::new()).await.unwrap();});
        let (expected,count)=(caps.clone(),checked.clone());
        svc.on("mem.context",move |ctx| {
            let (expected,count)=(expected.clone(),count.clone());
            async move {
                assert_eq!(ctx.intent.caps,expected);
                count.fetch_add(1,Ordering::SeqCst);
                ctx.respond(Status::Ok,&serde_json::json!({"session_hits":[],"user_hits":[],"prompt_block":"legacy context"})).await.unwrap();
            }
        });
        let (expected,count)=(caps.clone(),checked.clone());
        svc.on("mem.semantic.list",move |ctx| {
            let (expected,count)=(expected.clone(),count.clone());
            async move {
                assert_eq!(ctx.intent.caps,expected);
                let req: aos_proto::semantic_memory::MemSemanticRequest=ctx.payload().unwrap();
                assert_eq!(req.namespace,"agent:fixture");
                count.fetch_add(1,Ordering::SeqCst);
                let evidence:Vec<_>=(11..13).map(|id|serde_json::json!({"memory_id":id,"excerpt":"Synthetic task succeeded after diagnostics.","source_refs":[],"fingerprint":format!("fixture-{id}"),"independence_key":format!("task-{id}")})).collect();
                let concept=serde_json::json!({"id":1,"namespace":"agent:fixture","key":"diagnostics_first","kind":"successful_workflow",
                    "summary":"confirmed diagnostics workflow","status":"accepted","confidence":0.5,"source_count":2,"disputed":false,"supporting":evidence,
                    "contradicting":[],"created_at":1,"updated_at":1,"revision":1,"history":[]});
                let mut candidate=concept.clone();candidate["id"]=serde_json::json!(2);candidate["summary"]=serde_json::json!("unreviewed inference");candidate["status"]=serde_json::json!("candidate");
                ctx.respond(Status::Ok,&serde_json::json!({"namespace":req.namespace,"enabled":true,"concepts":[concept,candidate],"pending_sources":0,"excluded_sources":0,"processed_sources":2,"updated_at":1})).await.unwrap();
            }
        });
        let service_addr=addr.clone();
        let service=tokio::spawn(async move {svc.serve(&service_addr).await.unwrap()});
        let bus=aos_ipc::BusClient::connect(&addr,"agent:fixture").await.unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(3),async {
            while !bus.lookup("mem.semantic.list").await.unwrap() {tokio::task::yield_now().await;}
        }).await.unwrap();
        let block=super::recall_memory_bundle(&bus,"fixture","compiler",3,&caps).await;
        assert!(block.contains("legacy context") && block.contains("confirmed diagnostics workflow"));
        assert!(!block.contains("unreviewed inference"));
        assert_eq!(checked.load(Ordering::SeqCst),2);
        service.abort();broker.abort();
    }
}
