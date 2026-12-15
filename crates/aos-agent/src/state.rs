//! État cognitif d'un agent (§4.2) — sérialisable (snapshot/restore).

use crate::capability_policy::TaskCapabilityState;
use crate::canvas_scene::{canvas_op_succeeded, canvas_tool_completes_plan_node};
use aos_proto::{AgentGoal, AgentStepRecord, CanvasGetResponse, TaskNode, TaskNodeStatus};
use serde::{Deserialize, Serialize};

/// Successful canvas draw ops on one plan node before force-advance (safety cap).
pub const CANVAS_DRAW_TASK_OP_CAP: u32 = 3;

/// État cognitif complet d'un agent.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CognitiveState {
    pub agent_id: String,
    /// Fenêtre de contexte courante (rôle/contenu).
    pub working_memory: Vec<(String, String)>,
    /// Sous-buts empilés (titres de tâches).
    pub plan_stack: Vec<String>,
    /// Graphe de tâches structuré.
    #[serde(default)]
    pub task_graph: Vec<TaskNode>,
    /// Snapshot des capacités détenues (URIs).
    pub cap_set_snapshot: Vec<String>,
    #[serde(default)]
    pub goal: Option<AgentGoal>,
    #[serde(default)]
    pub step: u32,
    #[serde(default)]
    pub reflections: Vec<String>,
    #[serde(default)]
    pub artifacts: Vec<String>,
    #[serde(default)]
    pub parent_id: Option<String>,
    #[serde(default)]
    pub children: Vec<String>,
    #[serde(default)]
    pub tokens_used: u64,
    /// Journal des tours (transparence F-UI-04).
    #[serde(default)]
    pub trace: Vec<AgentStepRecord>,
    /// Résultat de `task.assess` : `"simple"` | `"complex"`.
    #[serde(default)]
    pub complexity: Option<String>,
    /// Si vrai, `plan.update` est obligatoire tant que `task_graph` est vide.
    #[serde(default)]
    pub needs_plan: bool,
    /// Recall mémoire déjà fait après le premier `plan.update` (tâches complexes).
    #[serde(default)]
    pub plan_memory_recalled: bool,
    /// Id du plan Deep Thinking courant (store externe).
    #[serde(default)]
    pub deep_plan_id: Option<String>,
    /// Mode Deep Thinking actif (gate `plan.create` au lieu de `plan.update`).
    #[serde(default)]
    pub deep_thinking: bool,
    /// Successful canvas draw ops on the current pending plan node (for cap-based advance).
    #[serde(default)]
    pub canvas_draw_ops_on_current_task: u32,
    /// L'agent a lu le canvas vivant pendant ce run.
    /// Toute mutation est rejetée tant que cette étape n'est pas faite.
    #[serde(default)]
    pub canvas_prepared: bool,
    /// Version de schéma (migration future).
    pub version: u32,
    /// Capability / web-access guard for this task (issue #480).
    #[serde(default)]
    pub task_capability: TaskCapabilityState,
    #[serde(default)]
    workspace_verification: crate::workspace_operations::WorkspaceVerification,
}

impl CognitiveState {
    pub fn new(agent_id: impl Into<String>, caps: Vec<String>) -> Self {
        Self {
            agent_id: agent_id.into(),
            working_memory: Vec::new(),
            plan_stack: Vec::new(),
            task_graph: Vec::new(),
            cap_set_snapshot: caps,
            goal: None,
            step: 0,
            reflections: Vec::new(),
            artifacts: Vec::new(),
            parent_id: None,
            children: Vec::new(),
            tokens_used: 0,
            trace: Vec::new(),
            complexity: None,
            needs_plan: false,
            plan_memory_recalled: false,
            deep_plan_id: None,
            deep_thinking: false,
            canvas_draw_ops_on_current_task: 0,
            canvas_prepared: false,
            version: 2,
            task_capability: TaskCapabilityState::default(),
            workspace_verification: Default::default(),
        }
    }

    pub fn record_workspace_operation(
        &mut self,
        action: &str,
        args: &serde_json::Value,
        outcome: &str,
    ) {
        self.workspace_verification.observe(action, args, outcome);
    }

    pub fn pending_workspace_verification(&self) -> Option<(&str, &str)> {
        self.workspace_verification.pending()
    }

    /// Vrai si un plan est encore requis avant toute autre action.
    pub fn plan_gate_active(&self) -> bool {
        if self.deep_thinking {
            return false;
        }
        self.needs_plan && self.task_graph.is_empty()
    }

    /// Gate Deep Thinking : `plan.create` obligatoire tant qu'aucun plan n'existe.
    pub fn deep_plan_gate_active(&self) -> bool {
        self.deep_thinking && self.needs_plan && self.deep_plan_id.is_none()
    }

    /// Actions autorisées sous le gate : le plan (ou la lecture Canvas initiale)
    /// et `goal.fail` uniquement. `canvas.get` reste toujours autorisé : la
    /// lecture du support est le prérequis universel du protocole Canvas, y
    /// compris lorsqu'un plan doit encore être créé.
    pub fn blocks_action(&self, action: &str) -> bool {
        if self.deep_plan_gate_active() {
            return action != "plan.create"
                && action != "canvas.get"
                && action != "goal.fail"
                && action != "user.ask";
        }
        self.plan_gate_active()
            && action != "plan.update"
            && action != "canvas.get"
            && action != "goal.fail"
            && action != "user.ask"
    }

    pub fn push_user(&mut self, content: &str) {
        self.working_memory
            .push(("user".to_string(), content.to_string()));
    }

    /// Clé `mem.shared` utilisée pour signaler le résultat d'un sous-agent à son parent.
    pub fn child_shared_mem_key(parent_id: &str, child_id: &str) -> String {
        format!("agent:{parent_id}/child:{child_id}")
    }

    /// Injecte la fin d'un sous-agent dans le contexte parent. Idempotent par `child_id`.
    pub fn inject_child_done_memory(&mut self, child_id: &str, result: &str, ok: bool) -> bool {
        let marker = format!("[child-done] {child_id}");
        if self
            .working_memory
            .iter()
            .any(|(_, message)| message.contains(&marker))
        {
            return false;
        }
        let clipped: String = result.chars().take(2000).collect();
        let status = if ok { "terminé" } else { "échoué" };
        self.push_user(&format!(
            "{marker} a {status} : {clipped}\n\
             Intègre ce résultat. agent.await n'est plus nécessaire pour cet id."
        ));
        true
    }

    pub fn push_assistant(&mut self, content: &str) {
        self.working_memory
            .push(("assistant".to_string(), content.to_string()));
    }

    pub fn push_tool(&mut self, tool: &str, outcome: &str) {
        let clipped = clip_working_memory_outcome(outcome);
        self.working_memory
            .push(("tool".to_string(), format!("[{tool}] {clipped}")));
    }

    /// Canvas tool outcomes must use the `user` role so vision PNG attaches to the
    /// latest stroke (mtmd binds images to the last user turn, not `tool`).
    pub fn push_canvas_tool(&mut self, tool: &str, outcome: &str) {
        let clipped = clip_working_memory_outcome(outcome);
        self.working_memory
            .push(("user".to_string(), format!("[{tool}] {clipped}")));
    }

    pub fn set_plan(&mut self, nodes: Vec<TaskNode>) {
        self.plan_stack = nodes.iter().map(|n| n.title.clone()).collect();
        self.task_graph = nodes;
        self.canvas_draw_ops_on_current_task = 0;
    }

    /// Fixed composition budget for a canvas author. Letting a text model invent
    /// a four-node plan resulted in one silhouette and a handful of details:
    /// recognisable, but invariably too crude. The runtime owns the execution
    /// budget while the model still chooses the subject, coordinates and palette.
    pub fn canonical_canvas_composition_plan() -> Vec<TaskNode> {
        [
            "Analyse (canvas.get)",
            "Silhouette globale (masse principale + partie supérieure, 2 formes)",
            "Volumes secondaires (appendices, supports ou parties saillantes, 3 formes)",
            "Détails distinctifs (visage, ouvertures ou motifs, 3 formes)",
            "Finitions (contours, ombres ou accents, 2 formes)",
            "Export final (canvas.export)",
        ]
        .iter()
        .enumerate()
        .map(|(index, title)| TaskNode {
            id: (index + 1).to_string(),
            title: (*title).to_string(),
            status: TaskNodeStatus::Pending,
            notes: String::new(),
        })
        .collect()
    }

    /// Fixed sequential plan for Illustration surface (no sub-agent fan-out).
    pub fn canonical_illust_image_plan() -> Vec<TaskNode> {
        ["Brief image (illust.set_brief)",
         "Construction et génération (illust.generate_image)",
         "Suivre les passes (illust.get jusqu'à needs_review)",
         "Inspection visuelle réelle, corrections si nécessaires, export (illust.export)"]
        .iter().enumerate().map(|(i, title)| TaskNode {
            id: (i + 1).to_string(), title: (*title).into(),
            status: TaskNodeStatus::Pending, notes: String::new(),
        }).collect()
    }

    pub fn advance_illust_image_plan(&mut self, tool: &str, outcome: &str) -> bool {
        let Some(start) = outcome.find('{') else { return false; };
        let Some(Ok(value)) = serde_json::Deserializer::from_str(&outcome[start..])
            .into_iter::<serde_json::Value>().next() else { return false; };
        let doc = value.get("doc").unwrap_or(&value);
        let Some(node) = self.task_graph.iter().find(|n| matches!(n.status, TaskNodeStatus::Pending | TaskNodeStatus::Running)) else { return false; };
        let ready = if node.title.starts_with("Brief image") {
            tool == "illust.set_brief" && doc.get("brief").is_some()
        } else if node.title.starts_with("Construction et génération") {
            tool == "illust.generate_image" && doc.pointer("/image_run/id").and_then(|v| v.as_str()).is_some()
        } else if node.title.starts_with("Suivre les passes") {
            tool == "illust.get" && doc.pointer("/image_run/status").and_then(|v| v.as_str()) == Some("needs_review")
                && doc.get("last_png").and_then(|v| v.as_str()).is_some()
        } else if node.title.starts_with("Inspection visuelle réelle") {
            // Export is a technical milestone, not proof of artistic quality.
            tool == "illust.export" && value.get("path").and_then(|v| v.as_str()).is_some()
        } else { false };
        ready && self.complete_current_plan_node()
    }

    pub fn canonical_illust_composition_plan() -> Vec<TaskNode> {
        [
            "Brief (illust.set_brief sujet+look)",
            "Compose (illust.compose / puppet)",
            "Review (illust.render_sheet + illust.review)",
            "Export (illust.export)",
        ]
        .iter()
        .enumerate()
        .map(|(index, title)| TaskNode {
            id: (index + 1).to_string(),
            title: (*title).to_string(),
            status: TaskNodeStatus::Pending,
            notes: String::new(),
        })
        .collect()
    }

    /// Mark the first Pending/Running plan node Done.
    pub fn complete_current_plan_node(&mut self) -> bool {
        let Some(idx) = self.task_graph.iter().position(|n| {
            n.status == TaskNodeStatus::Running || n.status == TaskNodeStatus::Pending
        }) else {
            return false;
        };
        self.task_graph[idx].status = TaskNodeStatus::Done;
        self.canvas_draw_ops_on_current_task = 0;
        true
    }

    /// Advance a canvas plan only when its current stage has its required work.
    pub fn maybe_advance_plan_after_canvas_draw(&mut self, tool: &str, outcome: &str) -> bool {
        let succeeded = canvas_op_succeeded(outcome)
            || (tool == "canvas.get"
                && serde_json::from_str::<CanvasGetResponse>(outcome.trim()).is_ok())
            || (tool == "canvas.export" && outcome.contains("\"path\""));
        if !succeeded {
            return false;
        }
        if tool == "canvas.get" {
            self.canvas_prepared = true;
        }
        if self.current_task_is_canvas_preparation() {
            // Analysis is a real stage, but it is complete as soon as the
            // canvas has been read. Previously it could never advance, so all
            // subsequent shapes were incorrectly made under "Analyse".
            return tool == "canvas.get" && self.complete_current_plan_node();
        }
        if self.current_task_is_canvas_export() {
            return tool == "canvas.export" && self.complete_current_plan_node();
        }
        if tool == "canvas.compose" && !outcome.contains("scene_check=warning:") {
            // A structured scene is already a complete composition. Consume
            // all drawing stages and leave only the explicit export stage.
            let mut advanced = false;
            while self
                .current_task_title()
                .is_some_and(|title| !title.to_ascii_lowercase().contains("export"))
            {
                if !self.complete_current_plan_node() {
                    break;
                }
                advanced = true;
            }
            return advanced;
        }
        if tool == "canvas.compose" {
            // Keep the composition stage open when the canvas runtime found a
            // disconnected structural element. The next turn can use the
            // reported seq/bbox with canvas.move/delete/restyle before export.
            return false;
        }
        if !canvas_tool_completes_plan_node(tool) {
            return false;
        }
        self.canvas_draw_ops_on_current_task =
            self.canvas_draw_ops_on_current_task.saturating_add(1);
        if self.canvas_draw_ops_on_current_task
            >= self
                .current_canvas_task_required_draw_ops()
                .min(CANVAS_DRAW_TASK_OP_CAP)
        {
            return self.complete_current_plan_node();
        }
        false
    }

    pub fn current_task_title(&self) -> Option<String> {
        self.task_graph
            .iter()
            .find(|n| n.status == TaskNodeStatus::Running)
            .or_else(|| {
                self.task_graph
                    .iter()
                    .find(|n| n.status == TaskNodeStatus::Pending)
            })
            .map(|n| n.title.clone())
    }

    fn current_task_is_canvas_preparation(&self) -> bool {
        let Some(title) = self.current_task_title() else {
            return false;
        };
        let title = title.to_ascii_lowercase();
        [
            "analyse",
            "analysis",
            "palette",
            "style",
            "prépar",
            "prepar",
            "planification",
        ]
        .iter()
        .any(|word| title.contains(word))
    }

    /// A plan's analysis stage is a hard runtime boundary, not merely prompt
    /// advice. The model must read the canvas before it can write any shape.
    pub fn canvas_preparation_action_block_reason(&self, tool: &str) -> Option<&'static str> {
        if self.current_task_is_canvas_preparation()
            && tool.starts_with("canvas.")
            && tool != "canvas.get"
        {
            Some(
                "étape Analyse active : canvas.get est obligatoire avant toute forme, style ou export. \
                 Aucun tracé ne sera appliqué tant que le canvas n'a pas été lu.",
            )
        } else {
            None
        }
    }

    /// Universal canvas protocol gate. The first canvas operation in an agent
    /// run must be a successful `canvas.get`, regardless of the plan wording.
    /// This keeps tool ordering in the runtime instead of relying on prompt
    /// compliance alone.
    pub fn canvas_read_gate_reason(&self, tool: &str) -> Option<&'static str> {
        if tool.starts_with("canvas.") && tool != "canvas.get" && !self.canvas_prepared {
            Some(
                "protocole canvas : canvas.get est obligatoire avant toute autre opération canvas. \
                 Lis son digest et sa capture, puis exécute une seule opération à la fois.",
            )
        } else {
            self.canvas_preparation_action_block_reason(tool)
        }
    }

    fn current_task_is_canvas_export(&self) -> bool {
        let Some(title) = self.current_task_title() else {
            return false;
        };
        let title = title.to_ascii_lowercase();
        title.contains("export") || title.contains("finaliser")
    }

    fn current_canvas_task_required_draw_ops(&self) -> u32 {
        let Some(title) = self.current_task_title() else {
            return 1;
        };
        let title = title.to_ascii_lowercase();
        // The global silhouette is deliberately a two-op stage (main mass +
        // upper part). Check it before the generic `masse`/`structure` words,
        // which are used for the later three-op volume stage.
        if title.contains("silhouette globale")
            || ["composition", "ancrage"]
                .iter()
                .any(|word| title.contains(word))
        {
            2
        } else if [
            "détail",
            "detail",
            "roue",
            "vitre",
            "aileron",
            "volume",
            "masse",
            "structure",
        ]
        .iter()
        .any(|word| title.contains(word))
        {
            3
        } else if ["ombre", "shadow", "finition", "finish"]
            .iter()
            .any(|word| title.contains(word))
        {
            2
        } else {
            1
        }
    }

    pub fn canvas_plan_is_complete(&self) -> bool {
        !self.task_graph.is_empty()
            && self
                .task_graph
                .iter()
                .all(|node| node.status == TaskNodeStatus::Done)
    }

    /// Sérialise en JSON (snapshot disque, `var/agents/<id>/state.json`).
    pub fn to_json(&self) -> Result<String, serde_json::Error> {
        serde_json::to_string_pretty(self)
    }

    pub fn from_json(s: &str) -> Result<Self, serde_json::Error> {
        let mut state: Self = serde_json::from_str(s)?;
        if state.workspace_verification.is_empty() {
            for record in &state.trace {
                state.workspace_verification.observe(
                    &record.action,
                    &record.args,
                    &record.tool_result,
                );
            }
        }
        Ok(state)
    }
}

fn clip_working_memory_outcome(outcome: &str) -> String {
    if outcome.chars().count() > 1200 {
        format!("{}…", outcome.chars().take(1200).collect::<String>())
    } else {
        outcome.to_string()
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn illustration_image_plan_follows_real_generation_not_poll_count() {
        let mut state = super::CognitiveState::new("image-test", vec![]);
        state.set_plan(super::CognitiveState::canonical_illust_image_plan());
        assert!(!state.task_graph.iter().any(|n| n.title.contains("puppet") || n.title.contains("compose")));
        assert!(!state.advance_illust_image_plan("illust.get", "{}"));
        assert!(state.advance_illust_image_plan("illust.set_brief", r#"{"brief":{}}"#));
        assert!(!state.advance_illust_image_plan("illust.set_brief", r#"{"brief":{}}"#));
        assert!(!state.advance_illust_image_plan("illust.generate_image", "ERREUR: unavailable"));
        assert!(state.advance_illust_image_plan("illust.generate_image", r#"{"image_run":{"id":"r","status":"running"}}"#));
        assert!(!state.advance_illust_image_plan("illust.get", r#"{"doc":{"image_run":{"status":"running"},"last_png":"skeleton.png"}}"#));
        assert!(!state.advance_illust_image_plan("illust.get", r#"{"doc":{"image_run":{"status":"failed"},"last_png":"skeleton.png"}}"#));
        assert!(state.advance_illust_image_plan("illust.get", r#"{"doc":{"image_run":{"status":"needs_review"},"last_png":"final.png"}}"#));
    }
    use super::*;

    #[test]
    fn inject_child_done_memory_is_idempotent() {
        let mut st = CognitiveState::new("parent", vec![]);
        assert!(st.inject_child_done_memory("agent-2", "ok résumé", true));
        assert!(st.working_memory[0].1.contains("[child-done] agent-2"));
        assert!(st.working_memory[0].1.contains("ok résumé"));
        assert!(!st.inject_child_done_memory("agent-2", "autre", true));
        assert_eq!(st.working_memory.len(), 1);
        assert!(st.inject_child_done_memory("agent-3", "fail", false));
        assert!(st.working_memory[1].1.contains("échoué"));
    }

    #[test]
    fn child_shared_mem_key_is_scoped_to_parent_and_child() {
        assert_eq!(
            CognitiveState::child_shared_mem_key("agent-1", "agent-2"),
            "agent:agent-1/child:agent-2"
        );
    }

    #[test]
    fn push_canvas_tool_uses_user_role() {
        let mut st = CognitiveState::new("agent-1", vec![]);
        st.push_canvas_tool("canvas.stroke", "ok seq=1");
        assert_eq!(st.working_memory.len(), 1);
        assert_eq!(st.working_memory[0].0, "user");
        assert!(st.working_memory[0].1.contains("canvas.stroke"));
    }

    #[test]
    fn snapshot_roundtrip() {
        let mut st = CognitiveState::new("agent-1", vec!["cap://fs/read/x".into()]);
        st.push_user("résume note.md");
        st.push_assistant("voici le résumé…");
        st.plan_stack.push("terminer la synthèse".into());
        st.step = 3;
        st.trace.push(aos_proto::AgentStepRecord {
            step: 1,
            action: "notes.list".into(),
            generated_tokens: 12,
            ..Default::default()
        });
        let json = st.to_json().unwrap();
        let back = CognitiveState::from_json(&json).unwrap();
        assert_eq!(back.agent_id, "agent-1");
        assert_eq!(back.working_memory.len(), 2);
        assert_eq!(back.cap_set_snapshot.len(), 1);
        assert_eq!(back.step, 3);
        assert_eq!(back.trace.len(), 1);
        assert_eq!(back.trace[0].action, "notes.list");
        assert!(!back.needs_plan);
        assert!(back.complexity.is_none());
    }

    #[test]
    fn plan_gate_active_when_needed_and_empty() {
        let mut st = CognitiveState::new("a", vec![]);
        st.needs_plan = true;
        assert!(st.plan_gate_active());
        assert!(st.blocks_action("web.search"));
        assert!(st.blocks_action("noop"));
        assert!(!st.blocks_action("canvas.get"));
        assert!(!st.blocks_action("plan.update"));
        assert!(!st.blocks_action("goal.fail"));
        assert!(!st.blocks_action("user.ask"));
        st.set_plan(vec![TaskNode {
            id: "1".into(),
            title: "étape".into(),
            status: TaskNodeStatus::Pending,
            notes: String::new(),
        }]);
        assert!(!st.plan_gate_active());
        assert!(!st.blocks_action("web.search"));
    }

    #[test]
    fn deep_plan_gate_requires_plan_create() {
        let mut st = CognitiveState::new("a", vec![]);
        st.deep_thinking = true;
        st.needs_plan = true;
        assert!(st.deep_plan_gate_active());
        assert!(!st.plan_gate_active());
        assert!(st.blocks_action("web.search"));
        assert!(st.blocks_action("plan.update"));
        assert!(!st.blocks_action("canvas.get"));
        assert!(!st.blocks_action("plan.create"));
        assert!(!st.blocks_action("goal.fail"));
        st.deep_plan_id = Some("dplan-1".into());
        assert!(!st.deep_plan_gate_active());
        assert!(!st.blocks_action("web.search"));
    }

    #[test]
    fn complexity_fields_default_on_old_json() {
        let json = r#"{"agent_id":"x","working_memory":[],"plan_stack":[],"cap_set_snapshot":[],"version":2}"#;
        let st = CognitiveState::from_json(json).unwrap();
        assert!(st.complexity.is_none());
        assert!(!st.needs_plan);
        assert!(!st.plan_memory_recalled);
        assert_eq!(st.canvas_draw_ops_on_current_task, 0);
    }

    fn hill_mill_plan() -> Vec<TaskNode> {
        vec![
            TaskNode {
                id: "1".into(),
                title: "Dessiner la colline (sol)".into(),
                status: TaskNodeStatus::Pending,
                notes: String::new(),
            },
            TaskNode {
                id: "2".into(),
                title: "Dessiner le corps du moulin".into(),
                status: TaskNodeStatus::Pending,
                notes: String::new(),
            },
            TaskNode {
                id: "3".into(),
                title: "Dessiner le toit du moulin".into(),
                status: TaskNodeStatus::Pending,
                notes: String::new(),
            },
        ]
    }

    #[test]
    fn canvas_spline_advances_to_next_pending_task() {
        let mut st = CognitiveState::new("agent-98", vec![]);
        st.set_plan(hill_mill_plan());
        assert_eq!(
            st.current_task_title().as_deref(),
            Some("Dessiner la colline (sol)")
        );
        assert!(st.maybe_advance_plan_after_canvas_draw(
            "canvas.spline",
            "ok seq=1 spline bbox=(0.1,0.5)-(0.9,0.8)"
        ));
        assert_eq!(st.task_graph[0].status, TaskNodeStatus::Done);
        assert_eq!(
            st.current_task_title().as_deref(),
            Some("Dessiner le corps du moulin")
        );
    }

    #[test]
    fn canvas_stroke_advances_pending_task() {
        let mut st = CognitiveState::new("agent-98", vec![]);
        st.set_plan(hill_mill_plan());
        assert!(st.maybe_advance_plan_after_canvas_draw("canvas.stroke", "ok seq=2"));
        assert_eq!(st.task_graph[0].status, TaskNodeStatus::Done);
        assert_eq!(
            st.current_task_title().as_deref(),
            Some("Dessiner le corps du moulin")
        );
    }

    #[test]
    fn canvas_set_style_does_not_advance_plan() {
        let mut st = CognitiveState::new("agent-98", vec![]);
        st.set_plan(hill_mill_plan());
        assert!(!st.maybe_advance_plan_after_canvas_draw("canvas.set_style", "ok pen=#8B4513"));
        assert_eq!(st.task_graph[0].status, TaskNodeStatus::Pending);
        assert_eq!(
            st.current_task_title().as_deref(),
            Some("Dessiner la colline (sol)")
        );
        assert_eq!(st.canvas_draw_ops_on_current_task, 0);
    }

    #[test]
    fn canvas_draw_does_not_skip_an_analysis_task() {
        let mut st = CognitiveState::new("agent-98", vec![]);
        st.set_plan(vec![
            TaskNode {
                id: "1".into(),
                title: "Analyse de la composition".into(),
                status: TaskNodeStatus::Pending,
                notes: String::new(),
            },
            TaskNode {
                id: "2".into(),
                title: "Dessiner la silhouette".into(),
                status: TaskNodeStatus::Pending,
                notes: String::new(),
            },
        ]);
        assert!(!st.maybe_advance_plan_after_canvas_draw(
            "canvas.path",
            "ok seq=1 path bbox=(0.1,0.1)-(0.8,0.8)"
        ));
        assert_eq!(st.task_graph[0].status, TaskNodeStatus::Pending);
        assert_eq!(st.canvas_draw_ops_on_current_task, 0);
    }

    #[test]
    fn canvas_get_completes_an_analysis_task_before_drawing() {
        let mut st = CognitiveState::new("agent-98", vec![]);
        st.set_plan(vec![
            TaskNode {
                id: "1".into(),
                title: "Analyse de la composition".into(),
                status: TaskNodeStatus::Pending,
                notes: String::new(),
            },
            TaskNode {
                id: "2".into(),
                title: "Dessiner la silhouette".into(),
                status: TaskNodeStatus::Pending,
                notes: String::new(),
            },
        ]);
        assert!(st.maybe_advance_plan_after_canvas_draw("canvas.get", "ok canvas"));
        assert_eq!(
            st.current_task_title().as_deref(),
            Some("Dessiner la silhouette")
        );
    }

    #[test]
    fn structured_canvas_get_completes_an_analysis_task_before_drawing() {
        let mut st = CognitiveState::new("agent-121", vec![]);
        st.set_plan(vec![
            TaskNode {
                id: "1".into(),
                title: "Analyse (canvas.get)".into(),
                status: TaskNodeStatus::Pending,
                notes: String::new(),
            },
            TaskNode {
                id: "2".into(),
                title: "Dessiner la voiture".into(),
                status: TaskNodeStatus::Pending,
                notes: String::new(),
            },
        ]);
        let outcome = r##"{"active_layer_id":"lyr-1","canvas_aspect":"square","canvas_open":true,"canvas_seeing":false,"layers":[],"next_seq":1,"ops":[],"pen":{"color":"#000000","dash":[],"opacity":1.0,"width":2.0},"session_id":"sess-agent-121"}"##;

        assert!(st.maybe_advance_plan_after_canvas_draw("canvas.get", outcome));
        assert_eq!(
            st.current_task_title().as_deref(),
            Some("Dessiner la voiture")
        );
        assert!(st
            .canvas_preparation_action_block_reason("canvas.path")
            .is_none());
    }

    #[test]
    fn invalid_canvas_get_json_does_not_complete_analysis() {
        let mut st = CognitiveState::new("agent-121", vec![]);
        st.set_plan(vec![TaskNode {
            id: "1".into(),
            title: "Analyse (canvas.get)".into(),
            status: TaskNodeStatus::Pending,
            notes: String::new(),
        }]);

        assert!(!st
            .maybe_advance_plan_after_canvas_draw("canvas.get", r#"{"error":"session missing"}"#));
        assert!(st
            .canvas_preparation_action_block_reason("canvas.path")
            .is_some());
    }

    #[test]
    fn analysis_hard_blocks_drawing_until_canvas_get() {
        let mut st = CognitiveState::new("agent-98", vec![]);
        st.set_plan(vec![TaskNode {
            id: "1".into(),
            title: "Analyse (canvas.get)".into(),
            status: TaskNodeStatus::Pending,
            notes: String::new(),
        }]);
        assert!(st
            .canvas_preparation_action_block_reason("canvas.path")
            .is_some());
        assert!(st
            .canvas_preparation_action_block_reason("canvas.get")
            .is_none());
    }

    #[test]
    fn canvas_read_gate_is_universal_and_opens_after_successful_get() {
        let mut st = CognitiveState::new("agent-222", vec![]);
        assert!(st.canvas_read_gate_reason("canvas.path").is_some());
        assert!(st.canvas_read_gate_reason("canvas.set_style").is_some());
        assert!(st.canvas_read_gate_reason("canvas.export").is_some());
        assert!(st.canvas_read_gate_reason("canvas.get").is_none());
        assert!(st.canvas_read_gate_reason("goal.complete").is_none());

        assert!(!st.maybe_advance_plan_after_canvas_draw("canvas.get", "ok canvas"));
        assert!(st.canvas_prepared);
        assert!(st.canvas_read_gate_reason("canvas.path").is_none());
        assert!(st.canvas_read_gate_reason("canvas.export").is_none());
    }

    #[test]
    fn failed_canvas_get_does_not_open_read_gate() {
        let mut st = CognitiveState::new("agent-223", vec![]);
        assert!(!st
            .maybe_advance_plan_after_canvas_draw("canvas.get", r#"{"error":"session missing"}"#));
        assert!(st.canvas_read_gate_reason("canvas.path").is_some());
    }

    #[test]
    fn canvas_export_completes_an_export_stage() {
        let mut st = CognitiveState::new("agent-98", vec![]);
        st.set_plan(vec![TaskNode {
            id: "1".into(),
            title: "Export (canvas.export)".into(),
            status: TaskNodeStatus::Pending,
            notes: String::new(),
        }]);
        assert!(st
            .maybe_advance_plan_after_canvas_draw("canvas.export", "ok path=/downloads/final.png"));
        assert!(st.canvas_plan_is_complete());
    }

    #[test]
    fn structured_compose_consumes_composition_stages_but_leaves_export() {
        let mut st = CognitiveState::new("agent-scene", vec![]);
        st.set_plan(CognitiveState::canonical_canvas_composition_plan());
        assert!(st.maybe_advance_plan_after_canvas_draw("canvas.get", "ok canvas"));
        assert!(st.maybe_advance_plan_after_canvas_draw(
            "canvas.compose",
            "ok scene profile=diagram applied_count=3"
        ));
        assert_eq!(
            st.current_task_title().as_deref(),
            Some("Export final (canvas.export)")
        );
        assert!(!st.canvas_plan_is_complete());
    }

    #[test]
    fn canvas_detail_stage_needs_three_distinct_draws() {
        let mut st = CognitiveState::new("agent-98", vec![]);
        st.set_plan(vec![TaskNode {
            id: "1".into(),
            title: "Ajout des détails (roues, vitres)".into(),
            status: TaskNodeStatus::Pending,
            notes: String::new(),
        }]);
        assert!(!st.maybe_advance_plan_after_canvas_draw("canvas.ellipse", "ok seq=1"));
        assert!(!st.maybe_advance_plan_after_canvas_draw("canvas.path", "ok seq=2"));
        assert!(st.maybe_advance_plan_after_canvas_draw("canvas.path", "ok seq=3"));
        assert!(st.canvas_plan_is_complete());
    }

    #[test]
    fn canonical_canvas_plan_reserves_ten_distinct_visual_operations() {
        let mut st = CognitiveState::new("agent-98", vec![]);
        st.set_plan(CognitiveState::canonical_canvas_composition_plan());
        assert_eq!(st.task_graph.len(), 6);
        assert_eq!(
            st.current_task_title().as_deref(),
            Some("Analyse (canvas.get)")
        );
        assert!(st.maybe_advance_plan_after_canvas_draw("canvas.get", "ok seq=0"));
        assert_eq!(st.current_canvas_task_required_draw_ops(), 2);
        st.complete_current_plan_node();
        assert_eq!(st.current_canvas_task_required_draw_ops(), 3);
    }

    #[test]
    fn canvas_path_advances_to_next_pending_task() {
        let mut st = CognitiveState::new("agent-98", vec![]);
        st.set_plan(hill_mill_plan());
        assert!(st.maybe_advance_plan_after_canvas_draw(
            "canvas.path",
            "ok seq=1 path bbox=(0.1,0.5)-(0.9,0.8)"
        ));
        assert_eq!(st.task_graph[0].status, TaskNodeStatus::Done);
        assert_eq!(
            st.current_task_title().as_deref(),
            Some("Dessiner le corps du moulin")
        );
    }

    #[test]
    fn failed_canvas_draw_does_not_advance_plan() {
        let mut st = CognitiveState::new("agent-98", vec![]);
        st.set_plan(hill_mill_plan());
        assert!(!st.maybe_advance_plan_after_canvas_draw("canvas.spline", "ERREUR outil: session"));
        assert_eq!(st.task_graph[0].status, TaskNodeStatus::Pending);
    }

    #[test]
    fn canvas_draw_cap_force_advances_if_still_pending() {
        let mut st = CognitiveState::new("agent-98", vec![]);
        st.set_plan(hill_mill_plan());
        st.canvas_draw_ops_on_current_task = CANVAS_DRAW_TASK_OP_CAP - 1;
        assert!(st.maybe_advance_plan_after_canvas_draw("canvas.rect", "ok seq=3"));
        assert_eq!(st.task_graph[0].status, TaskNodeStatus::Done);
        assert_eq!(
            st.current_task_title().as_deref(),
            Some("Dessiner le corps du moulin")
        );
    }
}
