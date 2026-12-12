//! The policy layer: permission rules, auto-review, the surface's
//! [`ApprovalResponder`] and the plan-mode write gate, in that order. One
//! policy serves every surface; the responder only conducts the
//! interaction (the TUI overlay, an ACP `session/request_permission`, the
//! headless fail-closed answer).
//!
//! A rules denial or a rejection is reported as a normal (non-error)
//! result; the plan-mode gate is a hard denial. The guardrail layer sits
//! behind this one and sees only
//! calls the rules (or the interaction) allowed.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use arc_swap::ArcSwap;
use async_trait::async_trait;

use animist::agent::tool::{ToolContext, ToolOutput};
use animist::agent::{Agent, LayerImpl, Result, RunContext, ToolDecision};
use animist::history::StoredMessage;

use crate::auto_review::{ReviewInput, Reviewer, Verdict};
use crate::harness::approval::{Approval, ApprovalAsk, ApprovalResponder};
use crate::harness::guardrails::GuardrailState;
use crate::permissions::{
    BUILTIN_WRITE_ALLOW_TOOLS, PermissionAnswer, PermissionCheck, PermissionError,
    PermissionManager, ToolKey, append_permission_rule, scope_for_call, validate_scoped_input,
};
use crate::tools::Workspace;

use super::conversation::TurnSettings;
use super::events::{CraftEvent, EventSink};

/// The policy layer's wiring: the shared permission rules, the surface's
/// responder, and (when the surface wires one) the auto-review reviewer.
#[derive(Clone)]
pub struct PolicyLayerInputs {
    /// The session's permission manager: rules, defaults, yolo, auto-review
    /// toggle. Every surface already holds one; all conversations in a
    /// session share it.
    pub permissions: Arc<PermissionManager>,
    /// The surface's half of the approval interaction.
    pub responder: Arc<dyn ApprovalResponder>,
    /// The one-shot reviewer model call for auto-review; `None` means the
    /// surface did not wire a model, so asks fall through to the responder.
    pub(crate) reviewer: Option<Reviewer>,
}

impl PolicyLayerInputs {
    pub fn new(permissions: Arc<PermissionManager>, responder: Arc<dyn ApprovalResponder>) -> Self {
        Self {
            permissions,
            responder,
            reviewer: None,
        }
    }

    /// Wire the auto-review reviewer.
    pub(crate) fn reviewer(mut self, reviewer: Reviewer) -> Self {
        self.reviewer = Some(reviewer);
        self
    }
}

pub(crate) struct PolicyLayer {
    inputs: Option<PolicyLayerInputs>,
    settings: Arc<ArcSwap<TurnSettings>>,
    write_root: Option<PathBuf>,
    workspace: Option<Workspace>,
    /// Calls answered without execution, for the guardrail layer's
    /// post-hook to skip.
    guardrails: Arc<GuardrailState>,
    sink: EventSink,
    /// The run's plan-mode gate, snapshotted from the settings at
    /// `turn_start` so a mid-run mode switch cannot take effect inside a
    /// step. Switching modes does not rebuild the agent.
    plan: Mutex<crate::harness::AgentMode>,
}

impl PolicyLayer {
    pub(crate) fn new(
        inputs: Option<PolicyLayerInputs>,
        settings: Arc<ArcSwap<TurnSettings>>,
        write_root: Option<PathBuf>,
        workspace: Option<Workspace>,
        guardrails: Arc<GuardrailState>,
        sink: EventSink,
    ) -> Self {
        Self {
            inputs,
            settings,
            write_root,
            workspace,
            guardrails,
            sink,
            plan: Mutex::new(crate::harness::AgentMode::default()),
        }
    }

    /// The policy answer as a model-visible non-error result: rejections
    /// have always been normal results the model can adapt to.
    fn respond(message: String) -> ToolDecision {
        ToolDecision::Respond {
            output: ToolOutput::builder().content(message).build(),
        }
    }

    /// Record a remembered answer, persisting "always" answers to
    /// permissions.bml (project-local for `*AlwaysLocal`). Write failures
    /// degrade to the session grant — the answer still applies now, it just
    /// may be asked again later.
    fn record_answer(
        permissions: &PermissionManager,
        tool: &ToolKey,
        scopes: &[String],
        answer: &PermissionAnswer,
    ) {
        for (tool, scope, effect, target) in permissions.apply_decision(tool, scopes, answer) {
            if let Err(err) = append_permission_rule(&tool, scope.as_deref(), effect, &target) {
                eprintln!("permissions: could not persist always-rule: {err}");
            }
        }
    }

    /// Returns why auto-review couldn't clear the call, or `None` to allow it.
    async fn auto_review(
        &self,
        reviewer: &Reviewer,
        tool: &ToolKey,
        id: &str,
        scopes: &[String],
        input: ReviewInput,
    ) -> Option<String> {
        self.sink.craft(CraftEvent::AutoReviewStart {
            id: id.to_owned(),
            tool: tool.to_string(),
            scopes: scopes.to_vec(),
        });
        let reviewed = reviewer(tool.to_string(), scopes.to_vec(), input).await;
        let (verdict, risk, rationale) = match &reviewed {
            Ok(decision) => (
                decision.verdict.as_str().to_owned(),
                decision.risk.as_str().to_owned(),
                decision.rationale.clone(),
            ),
            Err(err) => ("failed".to_owned(), String::new(), err.guidance()),
        };
        self.sink.craft(CraftEvent::AutoReviewDecision {
            id: id.to_owned(),
            tool: tool.to_string(),
            scopes: scopes.to_vec(),
            verdict,
            risk,
            rationale: rationale.clone(),
        });
        match reviewed {
            Ok(decision) if decision.verdict == Verdict::Allow => None,
            Ok(_) => Some(format!("auto-review: {rationale}")),
            Err(_) => Some(format!(
                "auto-review failed without reaching a verdict: {rationale}"
            )),
        }
    }

    /// The rules → auto-review/responder pass. Returns the decision to map
    /// onto the run, or `None` when the call is allowed and the plan gate
    /// gets the final word.
    #[expect(
        clippy::result_large_err,
        reason = "AgentError is animist's public error type and cannot be boxed here"
    )]
    async fn authorize(
        &self,
        inputs: &PolicyLayerInputs,
        context: &ToolContext<'_>,
    ) -> Result<Option<ToolDecision>> {
        let call = context.call;
        let name = call.name.as_str();
        let tool = ToolKey::parse(name);
        // Scopes resolve against this conversation's write root, not the
        // permission manager's: a worktree child shares the manager (its
        // rules) while operating under the child root, so a relative path
        // in a rule must join the tree the call actually touches.
        let root = self
            .write_root
            .as_deref()
            .unwrap_or_else(|| inputs.permissions.cwd());
        let (scopes, force_prompt) = scope_for_call(root, name, &call.input);
        let display_id = context
            .parent_call_id
            .map(|parent| crate::harness::nested_call_id(parent, &call.id))
            .unwrap_or_else(|| call.id.clone());
        match inputs.permissions.check_multi(&tool, &scopes, force_prompt) {
            PermissionCheck::Allowed => Ok(None),
            PermissionCheck::Denied => {
                self.guardrails.mark_answered(&call.id);
                Ok(Some(Self::respond(
                    PermissionError::new(&tool.to_string(), &scopes).to_string(),
                )))
            }
            PermissionCheck::NeedsPrompt {
                low_risk,
                force_prompt,
                ..
            } => {
                if let Err(error) = validate_scoped_input(name, &call.input) {
                    self.guardrails.mark_answered(&call.id);
                    return Ok(Some(ToolDecision::Deny {
                        reason: format!("Invalid arguments for `{name}`: {error}"),
                    }));
                }
                // The host allocated this plan file. Don't prompt for content
                // updates to it, or grant access to the rest of its directory.
                if !force_prompt
                    && BUILTIN_WRITE_ALLOW_TOOLS.contains(&name)
                    && name != "move"
                    && !scopes.is_empty()
                    && self.workspace.as_ref().is_some_and(|workspace| {
                        scopes.iter().all(|scope| workspace.plan_target(scope))
                    })
                {
                    return Ok(None);
                }
                let review = if inputs.permissions.is_auto_review()
                    && let Some(reviewer) = &inputs.reviewer
                {
                    let input = ReviewInput::for_call(name, &scopes, force_prompt, &call.input);
                    let reason = self
                        .auto_review(reviewer, &tool, &display_id, &scopes, input)
                        .await;
                    if reason.is_none() {
                        return Ok(None);
                    }
                    reason
                } else {
                    None
                };
                let answer = inputs
                    .responder
                    .ask(ApprovalAsk {
                        id: &display_id,
                        name,
                        parent_call_id: context.parent_call_id,
                        input: &call.input,
                        scopes: &scopes,
                        low_risk: low_risk && review.is_none(),
                        review: review.as_deref(),
                    })
                    .await;
                match answer {
                    Approval::Allow { remember } => {
                        if let Some(answer) = remember {
                            Self::record_answer(&inputs.permissions, &tool, &scopes, &answer);
                        }
                        Ok(None)
                    }
                    Approval::Deny {
                        mut message,
                        remember,
                    } => {
                        if let Some(answer) = remember {
                            Self::record_answer(&inputs.permissions, &tool, &scopes, &answer);
                        }
                        if let Some(reason) = review {
                            message.push_str(&format!("\nThe tool did not run. {reason}"));
                        }
                        self.guardrails.mark_answered(&call.id);
                        Ok(Some(Self::respond(message)))
                    }
                    Approval::Stop { reason } => {
                        self.guardrails.mark_answered(&call.id);
                        Ok(Some(ToolDecision::Stop { reason }))
                    }
                }
            }
        }
    }
}

#[async_trait]
impl LayerImpl for PolicyLayer {
    async fn turn_start(
        &self,
        _agent: &Agent,
        _run: &RunContext,
        message: &StoredMessage,
    ) -> Result<StoredMessage> {
        let mode = self.settings.load().mode.clone();
        if let (Some(workspace), Some(plan)) = (&self.workspace, mode.plan_path()) {
            workspace.set_plan_path(Some(plan.to_path_buf()));
        }
        *self
            .plan
            .lock()
            .unwrap_or_else(|poison| poison.into_inner()) = mode;
        Ok(message.clone())
    }

    async fn pre_tool_exec(
        &self,
        _agent: &Agent,
        context: &ToolContext<'_>,
    ) -> Result<ToolDecision> {
        let call = context.call;
        // The plan-mode write gate runs whether or not the conversation
        // wires the approval seam: plan mode is conversation state, not an
        // approval-policy choice.
        if let Some(inputs) = &self.inputs
            && let Some(decision) = self.authorize(inputs, context).await?
        {
            return Ok(decision);
        }
        let plan = self
            .plan
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .clone();
        Ok(
            match plan.plan_block_reason(self.write_root.as_deref(), &call.name, &call.input) {
                Some(reason) => {
                    self.guardrails.mark_answered(&call.id);
                    ToolDecision::Deny { reason }
                }
                None => ToolDecision::Run,
            },
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::harness::approval::ApprovalResponder;
    use crate::harness::{Conversation, ConversationBuilder, Event, EventSink, EventStream};
    use crate::permissions::{PermissionsConfig, READ_ONLY_TOOLS};
    use crate::tools::Workspace;
    use std::path::Path;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// A responder that allows everything but counts its asks.
    #[derive(Clone, Default)]
    struct AllowAll {
        asks: Arc<AtomicUsize>,
    }

    impl ApprovalResponder for AllowAll {
        fn ask(&self, _ask: ApprovalAsk<'_>) -> crate::harness::BoxFuture<Approval> {
            self.asks.fetch_add(1, Ordering::SeqCst);
            Box::pin(async { Approval::Allow { remember: None } })
        }
    }

    /// A scripted reviewer returning one verdict, counting its calls.
    fn scripted_reviewer(verdict: Verdict, calls: Arc<AtomicUsize>) -> Reviewer {
        Arc::new(move |_tool, _scopes, _script| {
            calls.fetch_add(1, Ordering::SeqCst);
            let decision = crate::auto_review::Decision {
                verdict,
                risk: crate::auto_review::Risk::Low,
                rationale: "local read-only build".into(),
            };
            Box::pin(async move { Ok(decision) })
        })
    }

    fn manager(root: &Path) -> Arc<PermissionManager> {
        Arc::new(PermissionManager::new(
            PermissionsConfig::default(),
            root.to_path_buf(),
        ))
    }

    fn deny_rule(permissions: &PermissionManager, tool: ToolKey) {
        permissions.add_session_rule(crate::permissions::PermissionRule {
            tool,
            scope: None,
            effect: crate::permissions::Effect::Deny,
        });
    }

    fn model(scripted: &crate::testing::ScriptedProvider) -> crate::provider::ModelHandle {
        crate::provider::ModelHandle::scripted(crate::testing::scripted_model(
            scripted,
            crate::testing::model_info("scripted", 200_000, 8_192, false, false),
        ))
    }

    /// A conversation over the real workspace, policy seam wired, running
    /// `turns` against it.
    async fn conversation_over(
        dir: &tempfile::TempDir,
        permissions: Arc<PermissionManager>,
        responder: Arc<dyn ApprovalResponder>,
        reviewer: Option<Reviewer>,
        turns: Vec<crate::testing::Attempt>,
    ) -> (Conversation, EventStream) {
        let scripted = crate::testing::ScriptedProvider::new(Vec::new());
        for turn in turns {
            scripted.push(turn);
        }
        conversation_with_provider(dir, permissions, responder, reviewer, &scripted)
    }

    fn conversation_with_provider(
        dir: &tempfile::TempDir,
        permissions: Arc<PermissionManager>,
        responder: Arc<dyn ApprovalResponder>,
        reviewer: Option<Reviewer>,
        scripted: &crate::testing::ScriptedProvider,
    ) -> (Conversation, EventStream) {
        let workspace = Workspace::new(dir.path()).expect("workspace");
        let (sink, stream) = EventSink::new();
        let mut policy = PolicyLayerInputs::new(permissions, responder);
        if let Some(reviewer) = reviewer {
            policy = policy.reviewer(reviewer);
        }
        let conversation = ConversationBuilder::new(
            &crate::config::Config::parse("").unwrap(),
            &dir.path().display().to_string(),
            "",
            model(scripted),
            workspace
                .registry(&animist::history::History::new())
                .unwrap(),
            sink,
        )
        .policy(policy)
        .workspace(workspace)
        .build()
        .unwrap();
        (conversation, stream)
    }

    /// One gated call then a terminal reply.
    fn call_then_done(name: &str, args: serde_json::Value) -> Vec<crate::testing::Attempt> {
        vec![
            crate::testing::tool_turn(vec![(name.to_owned(), name.to_owned(), args)]),
            crate::testing::text_turn("done"),
        ]
    }

    /// The model-visible result blocks committed by the run.
    async fn result_texts(conversation: &Conversation) -> Vec<(bool, String)> {
        conversation
            .history()
            .snapshot()
            .await
            .entries()
            .iter()
            .filter_map(animist::history::HistoryEntry::current)
            .flat_map(|stored| stored.message().content.iter().cloned())
            .filter_map(|block| match block {
                animist::history::ContentBlock::ToolResult {
                    content, is_error, ..
                } => Some((is_error, crate::history::ext::tool_content_text(&content))),
                _ => None,
            })
            .collect()
    }

    async fn run_one_turn(conversation: &Conversation) -> crate::harness::TurnOutcome {
        crate::harness::run_turn(
            conversation,
            "go",
            &[],
            animist::agent::Cancellation::default(),
        )
        .await
    }

    /// The craft events of one run, up to and including its `Done`.
    async fn events_until_done(stream: &mut EventStream) -> Vec<Event> {
        let mut events = Vec::new();
        loop {
            let event = tokio::time::timeout(std::time::Duration::from_secs(30), stream.next())
                .await
                .expect("event before the deadline")
                .expect("stream open");
            let done = matches!(
                &event,
                Event::Craft(crate::harness::CraftEvent::Done { .. })
            );
            events.push(event);
            if done {
                return events;
            }
        }
    }

    #[test]
    fn plan_gate_blocks_writes_outside_the_plan_file() {
        use crate::harness::mode::{AgentMode, PLAN_WRITE_RESTRICTED};

        let mode = AgentMode::Plan(std::path::PathBuf::from("/w/plans/a.md"));
        let blocked = mode.plan_block_reason(
            Some(std::path::Path::new("/w")),
            "write",
            &serde_json::json!({ "path": "src/main.rs", "content": "hi" }),
        );
        assert_eq!(blocked.as_deref(), Some(PLAN_WRITE_RESTRICTED));
        let allowed = mode.plan_block_reason(
            Some(std::path::Path::new("/w")),
            "write",
            &serde_json::json!({ "path": "/w/plans/a.md", "content": "hi" }),
        );
        assert_eq!(allowed, None);
        let reads = mode.plan_block_reason(
            Some(std::path::Path::new("/w")),
            "read",
            &serde_json::json!({ "path": "src/main.rs" }),
        );
        assert_eq!(reads, None);
    }

    #[tokio::test]
    async fn session_plan_content_updates_need_no_approval() {
        for auto_review in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let state = tempfile::tempdir().unwrap();
            let state_dir =
                crate::storage::StateDir::from_path(state.path().canonicalize().unwrap());
            let plan = crate::storage::plans::new_plan_path(&state_dir).unwrap();
            let permissions = manager(dir.path());
            permissions.set_auto_review(auto_review);
            let responder = Arc::new(AllowAll::default());
            let reviews = Arc::new(AtomicUsize::new(0));
            let turns = vec![
                crate::testing::tool_turn(vec![(
                    "draft".into(),
                    "write".into(),
                    serde_json::json!({"path": plan, "content": "# Draft\n"}),
                )]),
                crate::testing::tool_turn(vec![(
                    "revise".into(),
                    "edit".into(),
                    serde_json::json!({"path": plan, "old_string": "Draft", "new_string": "Ready"}),
                )]),
                crate::testing::text_turn("Plan ready"),
                crate::testing::tool_turn(vec![(
                    "implement".into(),
                    "edit".into(),
                    serde_json::json!({"path": plan, "old_string": "Ready", "new_string": "Implemented"}),
                )]),
                crate::testing::text_turn("Done"),
            ];
            let (conversation, _stream) = conversation_over(
                &dir,
                Arc::clone(&permissions),
                responder.clone(),
                Some(scripted_reviewer(Verdict::Deny, Arc::clone(&reviews))),
                turns,
            )
            .await;
            conversation.update_settings(|settings| {
                settings.mode = crate::harness::AgentMode::Plan(plan.clone())
            });
            let outcome = run_one_turn(&conversation).await;
            assert!(matches!(outcome, crate::harness::TurnOutcome::Done { .. }));
            assert_eq!(std::fs::read_to_string(&plan).unwrap(), "# Ready\n");
            conversation
                .update_settings(|settings| settings.mode = crate::harness::AgentMode::Build);
            let outcome = run_one_turn(&conversation).await;
            assert!(matches!(outcome, crate::harness::TurnOutcome::Done { .. }));
            assert_eq!(std::fs::read_to_string(&plan).unwrap(), "# Implemented\n");
            assert_eq!(responder.asks.load(Ordering::SeqCst), 0);
            assert_eq!(reviews.load(Ordering::SeqCst), 0);
            assert!(permissions.session_rules_snapshot().is_empty());
        }
    }

    #[tokio::test]
    async fn plan_preapproval_does_not_override_a_deny_or_cover_other_plan_files() {
        let dir = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();
        let state_dir = crate::storage::StateDir::from_path(state.path().canonicalize().unwrap());
        let plan = crate::storage::plans::new_plan_path(&state_dir).unwrap();
        let sibling = plan.with_file_name("another-session.md");
        let permissions = manager(dir.path());
        permissions.add_session_rule(crate::permissions::PermissionRule {
            tool: ToolKey::native("write"),
            scope: Some(plan.display().to_string()),
            effect: crate::permissions::Effect::Deny,
        });
        let responder = Arc::new(AllowAll::default());
        let turns = vec![
            crate::testing::tool_turn(vec![(
                "denied".into(),
                "write".into(),
                serde_json::json!({"path": plan, "content": "# Blocked\n"}),
            )]),
            crate::testing::tool_turn(vec![(
                "sibling".into(),
                "write".into(),
                serde_json::json!({"path": sibling, "content": "# Wrong plan\n"}),
            )]),
            crate::testing::text_turn("Done"),
        ];
        let (conversation, _stream) =
            conversation_over(&dir, permissions, responder.clone(), None, turns).await;
        conversation.update_settings(|settings| {
            settings.mode = crate::harness::AgentMode::Plan(plan.clone())
        });
        let outcome = run_one_turn(&conversation).await;
        assert!(matches!(outcome, crate::harness::TurnOutcome::Done { .. }));
        let results = result_texts(&conversation).await;
        assert!(
            results[0]
                .1
                .starts_with(crate::permissions::PERMISSION_DENIED_PREFIX)
        );
        assert!(results[1].1.contains(crate::harness::PLAN_WRITE_RESTRICTED));
        assert_eq!(
            responder.asks.load(Ordering::SeqCst),
            1,
            "only the sibling asks"
        );
        assert!(!plan.exists());
        assert!(!sibling.exists());
    }

    /// The scopes of an apply_patch ask cover every file the patch touches.
    #[test]
    fn apply_patch_scopes_cover_every_patched_file() {
        let root = std::path::Path::new("/repo");
        let (scopes, force) = crate::permissions::scope_for_call(
            root,
            "apply_patch",
            &serde_json::json!({"patch_text": "*** Begin Patch\n*** Update File: a.rs\n@@\n-x\n+y\n*** Delete File: sub/b.rs\n*** End Patch"}),
        );
        assert!(!force);
        assert_eq!(
            scopes,
            vec!["/repo/a.rs".to_string(), "/repo/sub/b.rs".to_string()]
        );
    }

    /// An unregistered tool name still rides the policy chain: the runtime
    /// resolves unknown tools at execution, so the call is an ask rather
    /// than an early error.
    #[tokio::test]
    async fn an_unknown_tool_name_still_asks_before_it_errors() {
        let dir = tempfile::tempdir().unwrap();
        let responder = Arc::new(AllowAll::default());
        let (conversation, _stream) = conversation_over(
            &dir,
            manager(dir.path()),
            responder.clone(),
            None,
            call_then_done("some_future_tool", serde_json::json!({})),
        )
        .await;
        let outcome = run_one_turn(&conversation).await;
        assert!(
            matches!(outcome, crate::harness::TurnOutcome::Done { .. }),
            "{outcome:?}"
        );
        assert_eq!(
            responder.asks.load(Ordering::SeqCst),
            1,
            "an unknown tool prompts before the executor rejects it"
        );
        let results = result_texts(&conversation).await;
        assert!(
            results[0].0 && results[0].1.contains("Unknown tool"),
            "the model still sees the runtime's unknown-tool error: {:?}",
            results[0]
        );
    }

    #[tokio::test]
    async fn read_only_tools_run_without_asking() {
        let dir = tempfile::tempdir().unwrap();
        let responder = Arc::new(AllowAll::default());
        for name in READ_ONLY_TOOLS {
            let (conversation, _stream) = conversation_over(
                &dir,
                manager(dir.path()),
                responder.clone(),
                None,
                call_then_done(name, serde_json::json!({})),
            )
            .await;
            let outcome = run_one_turn(&conversation).await;
            assert!(
                matches!(outcome, crate::harness::TurnOutcome::Done { .. }),
                "{name}: {outcome:?}"
            );
        }
        assert_eq!(
            responder.asks.load(Ordering::SeqCst),
            0,
            "read-only defaults never ask"
        );
    }

    #[tokio::test]
    async fn deny_rules_block_mutations_and_mcp_keys() {
        let dir = tempfile::tempdir().unwrap();
        let permissions = manager(dir.path());
        deny_rule(&permissions, ToolKey::native("bash"));
        deny_rule(&permissions, ToolKey::native("write"));
        deny_rule(&permissions, ToolKey::parse("github__create_issue"));
        let responder = Arc::new(AllowAll::default());
        for (name, args) in [
            ("bash", serde_json::json!({"command": "rm -rf /"})),
            (
                "write",
                serde_json::json!({"path": "out.rs", "content": "x"}),
            ),
            ("github__create_issue", serde_json::json!({"title": "x"})),
        ] {
            let (conversation, _stream) = conversation_over(
                &dir,
                Arc::clone(&permissions),
                responder.clone(),
                None,
                call_then_done(name, args),
            )
            .await;
            let outcome = run_one_turn(&conversation).await;
            assert!(
                matches!(outcome, crate::harness::TurnOutcome::Done { .. }),
                "{name}: {outcome:?}"
            );
            let results = result_texts(&conversation).await;
            assert_eq!(results.len(), 1, "{name}");
            let (is_error, text) = &results[0];
            assert!(!is_error, "a permission denial is a normal result");
            assert!(
                text.starts_with(crate::permissions::PERMISSION_DENIED_PREFIX),
                "{name}: {text}"
            );
        }
        assert_eq!(responder.asks.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn unresolved_asks_fail_closed_with_headless_guidance() {
        let dir = tempfile::tempdir().unwrap();
        // `bash` defaults to an ask; the headless responder has no one to
        // answer it.
        let (conversation, _stream) = conversation_over(
            &dir,
            manager(dir.path()),
            Arc::new(crate::headless::HeadlessGate),
            None,
            call_then_done("bash", serde_json::json!({"command": "cargo build"})),
        )
        .await;
        let outcome = run_one_turn(&conversation).await;
        assert!(matches!(outcome, crate::harness::TurnOutcome::Done { .. }));
        let results = result_texts(&conversation).await;
        let (is_error, text) = &results[0];
        assert!(!is_error);
        assert!(
            text.starts_with(crate::permissions::PERMISSION_DENIED_PREFIX),
            "{text}"
        );
        for opt in ["--yolo", "--auto-review", "permissions.bml"] {
            assert!(text.contains(opt), "guidance must name {opt}: {text}");
        }
    }

    #[tokio::test]
    async fn destructive_mcp_hints_fail_closed_despite_allow_rules() {
        let dir = tempfile::tempdir().unwrap();
        let permissions = manager(dir.path());
        permissions.add_session_rule(crate::permissions::PermissionRule {
            tool: ToolKey::parse("db__drop_table"),
            scope: None,
            effect: crate::permissions::Effect::Allow,
        });
        permissions.register_mcp_annotations("db", "drop_table", Some(false), Some(true));
        let (conversation, _stream) = conversation_over(
            &dir,
            permissions,
            Arc::new(crate::headless::HeadlessGate),
            None,
            call_then_done("db__drop_table", serde_json::json!({"table": "users"})),
        )
        .await;
        let outcome = run_one_turn(&conversation).await;
        assert!(matches!(outcome, crate::harness::TurnOutcome::Done { .. }));
        let results = result_texts(&conversation).await;
        let (_, text) = &results[0];
        assert!(
            text.starts_with(crate::permissions::PERMISSION_DENIED_PREFIX),
            "{text}"
        );
        assert!(
            text.contains("--yolo"),
            "guidance must name the opt-outs: {text}"
        );
    }

    #[tokio::test]
    async fn yolo_runs_even_under_explicit_denies() {
        let dir = tempfile::tempdir().unwrap();
        let permissions = manager(dir.path());
        deny_rule(&permissions, ToolKey::native("write"));
        permissions.set_yolo(true);
        let (conversation, _stream) = conversation_over(
            &dir,
            permissions,
            Arc::new(crate::headless::HeadlessGate),
            None,
            call_then_done(
                "write",
                serde_json::json!({"path": "free.rs", "content": "made it"}),
            ),
        )
        .await;
        let outcome = run_one_turn(&conversation).await;
        assert!(matches!(outcome, crate::harness::TurnOutcome::Done { .. }));
        assert!(
            dir.path().join("free.rs").exists(),
            "yolo must bypass the deny"
        );
    }

    /// An in-project file write is a builtin allow, so it
    /// runs without a prompt.
    #[tokio::test]
    async fn in_project_write_runs_without_asking() {
        let dir = tempfile::tempdir().unwrap();
        let responder = Arc::new(AllowAll::default());
        let (conversation, _stream) = conversation_over(
            &dir,
            manager(dir.path()),
            responder.clone(),
            None,
            call_then_done(
                "write",
                serde_json::json!({"path": dir.path().join("src.rs").display().to_string(), "content": "x"}),
            ),
        )
        .await;
        let outcome = run_one_turn(&conversation).await;
        assert!(matches!(outcome, crate::harness::TurnOutcome::Done { .. }));
        assert_eq!(responder.asks.load(Ordering::SeqCst), 0);
    }

    /// A remembered allow covers the sibling call: the answer's generalized
    /// scope lands in the session rules, so the next identical ask never
    /// reaches the responder.
    #[tokio::test]
    async fn an_allow_session_answer_covers_the_sibling_call() {
        let dir = tempfile::tempdir().unwrap();
        let permissions = manager(dir.path());
        /// Allows every ask once, remembering it as a session grant.
        struct AllowSessionOnce(Arc<AtomicUsize>);
        impl ApprovalResponder for AllowSessionOnce {
            fn ask(&self, _ask: ApprovalAsk<'_>) -> crate::harness::BoxFuture<Approval> {
                self.0.fetch_add(1, Ordering::SeqCst);
                Box::pin(std::future::ready(Approval::Allow {
                    remember: Some(crate::permissions::PermissionAnswer::AllowSession),
                }))
            }
        }
        let asks = Arc::new(AtomicUsize::new(0));
        let responder: Arc<dyn ApprovalResponder> = Arc::new(AllowSessionOnce(Arc::clone(&asks)));
        let call = serde_json::json!({"path": "/proj/src/lib.rs", "content": "x"});
        let turns = vec![
            crate::testing::tool_turn(vec![("t1".into(), "write".into(), call.clone())]),
            crate::testing::tool_turn(vec![("t2".into(), "write".into(), call.clone())]),
            crate::testing::text_turn("done"),
        ];
        let (conversation, _stream) =
            conversation_over(&dir, permissions, responder, None, turns).await;
        let outcome = run_one_turn(&conversation).await;
        assert!(matches!(outcome, crate::harness::TurnOutcome::Done { .. }));
        assert_eq!(
            asks.load(Ordering::SeqCst),
            1,
            "the recorded session grant answers the sibling"
        );
    }

    /// Builtin allows (`task`, the auto-allowed argosy tools) never ask.
    #[tokio::test]
    async fn task_and_argosy_tools_run_without_asking() {
        let dir = tempfile::tempdir().unwrap();
        let responder = Arc::new(AllowAll::default());
        for (name, args) in [
            (
                "task",
                serde_json::json!({"description": "research", "prompt": "go look"}),
            ),
            ("search", serde_json::json!({"q": "seam"})),
            ("get_outline", serde_json::json!({"path": "memory/x"})),
            ("edit_memory", serde_json::json!({"path": "memory/x"})),
            ("repomap", serde_json::json!({})),
        ] {
            let (conversation, _stream) = conversation_over(
                &dir,
                manager(dir.path()),
                responder.clone(),
                None,
                call_then_done(name, args),
            )
            .await;
            let outcome = run_one_turn(&conversation).await;
            assert!(
                matches!(outcome, crate::harness::TurnOutcome::Done { .. }),
                "{name}: {outcome:?}"
            );
        }
        assert_eq!(responder.asks.load(Ordering::SeqCst), 0);
    }

    /// The repo-mutating argosy code tools are deliberately absent from the
    /// allow list, so they stay on the approval seam.
    #[tokio::test]
    async fn argosy_code_tools_still_ask() {
        let dir = tempfile::tempdir().unwrap();
        let responder = Arc::new(AllowAll::default());
        for name in ["astgrep", "conflicts"] {
            let (conversation, _stream) = conversation_over(
                &dir,
                manager(dir.path()),
                responder.clone(),
                None,
                call_then_done(name, serde_json::json!({})),
            )
            .await;
            let outcome = run_one_turn(&conversation).await;
            assert!(
                matches!(outcome, crate::harness::TurnOutcome::Done { .. }),
                "{name}: {outcome:?}"
            );
        }
        assert_eq!(responder.asks.load(Ordering::SeqCst), 2);
    }

    /// An allow-once answer records nothing: the sibling call asks again.
    #[tokio::test]
    async fn an_allow_once_answer_grants_nothing_persistent() {
        #[derive(Clone)]
        struct AllowOnceAlways;
        impl ApprovalResponder for AllowOnceAlways {
            fn ask(&self, _ask: ApprovalAsk<'_>) -> crate::harness::BoxFuture<Approval> {
                Box::pin(std::future::ready(Approval::Allow {
                    remember: Some(crate::permissions::PermissionAnswer::AllowOnce),
                }))
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let asks = Arc::new(AtomicUsize::new(0));
        /// Wraps the counting around the allow-once responder.
        struct Counting(Arc<AtomicUsize>);
        impl ApprovalResponder for Counting {
            fn ask(&self, ask: ApprovalAsk<'_>) -> crate::harness::BoxFuture<Approval> {
                self.0.fetch_add(1, Ordering::SeqCst);
                AllowOnceAlways.ask(ask)
            }
        }
        let call = serde_json::json!({"path": "/proj/src/lib.rs", "content": "x"});
        let turns = vec![
            crate::testing::tool_turn(vec![("t1".into(), "write".into(), call.clone())]),
            crate::testing::tool_turn(vec![("t2".into(), "write".into(), call.clone())]),
            crate::testing::text_turn("done"),
        ];
        let (conversation, _stream) = conversation_over(
            &dir,
            manager(dir.path()),
            Arc::new(Counting(Arc::clone(&asks))),
            None,
            turns,
        )
        .await;
        let outcome = run_one_turn(&conversation).await;
        assert!(matches!(outcome, crate::harness::TurnOutcome::Done { .. }));
        assert_eq!(
            asks.load(Ordering::SeqCst),
            2,
            "allow-once grants no rule: the sibling asks again"
        );
    }

    /// An MCP wire-name tool prompts under the default rules, and a
    /// session-grant answer keys the rule as `McpTool` so it covers the
    /// tool on the wire.
    #[tokio::test]
    async fn an_mcp_wire_tool_ask_grants_as_an_mcp_key() {
        #[derive(Clone)]
        struct GrantSession;
        impl ApprovalResponder for GrantSession {
            fn ask(&self, _ask: ApprovalAsk<'_>) -> crate::harness::BoxFuture<Approval> {
                Box::pin(std::future::ready(Approval::Allow {
                    remember: Some(crate::permissions::PermissionAnswer::AllowSession),
                }))
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let permissions = manager(dir.path());
        let turns = vec![
            crate::testing::tool_turn(vec![(
                "t1".into(),
                "github__create_issue".into(),
                serde_json::json!({"title": "x"}),
            )]),
            crate::testing::tool_turn(vec![(
                "t2".into(),
                "github__create_issue".into(),
                serde_json::json!({"title": "x"}),
            )]),
            crate::testing::text_turn("done"),
        ];
        let (conversation, _stream) = conversation_over(
            &dir,
            Arc::clone(&permissions),
            Arc::new(GrantSession),
            None,
            turns,
        )
        .await;
        let outcome = run_one_turn(&conversation).await;
        assert!(matches!(outcome, crate::harness::TurnOutcome::Done { .. }));
        assert!(
            permissions
                .session_rules_snapshot()
                .iter()
                .any(|rule| rule.tool == ToolKey::parse("github__create_issue")
                    && rule.effect == crate::permissions::Effect::Allow),
            "the session grant is keyed as an MCP tool"
        );
    }

    #[tokio::test]
    async fn malformed_edit_gets_argument_feedback_before_auto_review() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("note.txt");
        std::fs::write(&file, "before\n").unwrap();
        let permissions = manager(dir.path());
        permissions.set_auto_review(true);
        let calls = Arc::new(AtomicUsize::new(0));
        let turns = vec![
            crate::testing::tool_turn(vec![(
                "invalid".into(),
                "edit".into(),
                serde_json::json!({"new_string": "after"}),
            )]),
            crate::testing::tool_turn(vec![(
                "corrected".into(),
                "edit".into(),
                serde_json::json!({"path": "note.txt", "old_string": "before", "new_string": "after"}),
            )]),
            crate::testing::text_turn("done"),
        ];
        let (conversation, _stream) = conversation_over(
            &dir,
            Arc::clone(&permissions),
            Arc::new(crate::headless::HeadlessGate),
            Some(scripted_reviewer(Verdict::Deny, Arc::clone(&calls))),
            turns,
        )
        .await;
        let outcome = run_one_turn(&conversation).await;
        assert!(matches!(outcome, crate::harness::TurnOutcome::Done { .. }));
        let results = result_texts(&conversation).await;
        assert!(
            results[0].0 && results[0].1.contains("missing field `path`"),
            "{results:?}"
        );
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        assert!(permissions.session_rules_snapshot().is_empty());
        assert_eq!(std::fs::read_to_string(file).unwrap(), "after\n");
    }

    #[tokio::test]
    async fn auto_review_allow_runs_without_preapproving_the_next_call() {
        let dir = tempfile::tempdir().unwrap();
        let permissions = manager(dir.path());
        permissions.set_auto_review(true);
        let calls = Arc::new(AtomicUsize::new(0));
        let args = serde_json::json!({"command": "echo ran >> review-marker"});
        let turns = vec![
            crate::testing::tool_turn(vec![("t1".into(), "bash".into(), args.clone())]),
            crate::testing::tool_turn(vec![("t2".into(), "bash".into(), args.clone())]),
            crate::testing::text_turn("done"),
        ];
        let (conversation, mut stream) = conversation_over(
            &dir,
            Arc::clone(&permissions),
            Arc::new(crate::headless::HeadlessGate),
            Some(scripted_reviewer(Verdict::Allow, Arc::clone(&calls))),
            turns,
        )
        .await;
        let outcome = run_one_turn(&conversation).await;
        assert!(matches!(outcome, crate::harness::TurnOutcome::Done { .. }));
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        // The guardrail may deduplicate an identical tool call after approval.
        assert!(dir.path().join("review-marker").exists());
        assert!(permissions.session_rules_snapshot().is_empty());
        // The review rides the conversation events: start, then verdict.
        let events = events_until_done(&mut stream).await;
        assert!(events.iter().any(|event| matches!(
            event,
            Event::Craft(crate::harness::CraftEvent::AutoReviewStart { id, tool, .. })
                if id == "t1" && tool == "bash")));
        assert!(events.iter().any(|event| matches!(
            event,
            Event::Craft(crate::harness::CraftEvent::AutoReviewDecision { id, verdict, .. })
                if id == "t1" && verdict == "allow")));
    }

    #[tokio::test]
    async fn auto_review_checks_each_mutation_even_on_the_same_file() {
        let dir = tempfile::tempdir().unwrap();
        let policy_root = dir.path().join("parent-policy-root");
        std::fs::create_dir(&policy_root).unwrap();
        let permissions = manager(&policy_root);
        permissions.set_auto_review(true);
        let file = dir.path().join("note.txt");
        std::fs::write(&file, "first\n").unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let reviewer: Reviewer = {
            let calls = Arc::clone(&calls);
            Arc::new(move |tool, _scopes, input| {
                assert_eq!(tool, "edit");
                let ReviewInput::Arguments(args) = input else {
                    panic!("a gated edit needs argument-aware review");
                };
                let args: serde_json::Value = serde_json::from_str(&args).unwrap();
                let verdict = match calls.fetch_add(1, Ordering::SeqCst) {
                    0 => {
                        assert_eq!(args["new_string"], "second");
                        Verdict::Allow
                    }
                    1 => {
                        assert_eq!(args["new_string"], "third");
                        Verdict::Deny
                    }
                    _ => panic!("expected exactly two edits"),
                };
                Box::pin(async move {
                    Ok(crate::auto_review::Decision {
                        verdict,
                        risk: crate::auto_review::Risk::Low,
                        rationale: "scripted edit review".into(),
                    })
                })
            })
        };
        let turns = vec![
            crate::testing::tool_turn(vec![(
                "edit-1".into(),
                "edit".into(),
                serde_json::json!({"path": "note.txt", "old_string": "first", "new_string": "second"}),
            )]),
            crate::testing::tool_turn(vec![(
                "edit-2".into(),
                "edit".into(),
                serde_json::json!({"path": "note.txt", "old_string": "second", "new_string": "third"}),
            )]),
            crate::testing::text_turn("done"),
        ];
        let (conversation, _stream) = conversation_over(
            &dir,
            Arc::clone(&permissions),
            Arc::new(crate::headless::HeadlessGate),
            Some(reviewer),
            turns,
        )
        .await;
        let outcome = run_one_turn(&conversation).await;
        assert!(matches!(outcome, crate::harness::TurnOutcome::Done { .. }));
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert_eq!(std::fs::read_to_string(file).unwrap(), "second\n");
        assert!(permissions.session_rules_snapshot().is_empty());
    }

    #[tokio::test]
    async fn auto_review_checks_multiline_shell_as_a_whole_without_remembering_its_parts() {
        let command = "printf '%s\\n' 'first\nsecond' &&\ntouch review-marker";
        for verdict in [Verdict::Allow, Verdict::Deny] {
            let dir = tempfile::tempdir().unwrap();
            let permissions = manager(dir.path());
            permissions.set_auto_review(true);
            let calls = Arc::new(AtomicUsize::new(0));
            let scripted = scripted_reviewer(verdict, Arc::clone(&calls));
            let reviewer: Reviewer = Arc::new(move |tool, scopes, input| {
                assert_eq!(
                    input,
                    ReviewInput::Shell {
                        command: command.into(),
                        triage_components: false
                    }
                );
                assert_eq!(
                    scopes,
                    ["printf '%s\\n' 'first\nsecond'", "touch review-marker"]
                );
                scripted(tool, scopes, input)
            });
            let (conversation, _stream) = conversation_over(
                &dir,
                Arc::clone(&permissions),
                Arc::new(crate::headless::HeadlessGate),
                Some(reviewer),
                call_then_done("bash", serde_json::json!({"command": command})),
            )
            .await;
            let outcome = run_one_turn(&conversation).await;
            assert!(matches!(outcome, crate::harness::TurnOutcome::Done { .. }));
            assert_eq!(calls.load(Ordering::SeqCst), 1);
            assert_eq!(
                dir.path().join("review-marker").exists(),
                verdict == Verdict::Allow
            );
            assert!(permissions.session_rules_snapshot().is_empty());
        }
    }

    #[tokio::test]
    async fn auto_review_deny_reports_rationale_without_blocking_the_next_call() {
        let dir = tempfile::tempdir().unwrap();
        let permissions = manager(dir.path());
        permissions.set_auto_review(true);
        let args = serde_json::json!({"command": "touch review-marker"});
        let calls = Arc::new(AtomicUsize::new(0));
        let turns = vec![
            crate::testing::tool_turn(vec![("t1".into(), "bash".into(), args.clone())]),
            crate::testing::tool_turn(vec![("t2".into(), "bash".into(), args.clone())]),
            crate::testing::text_turn("done"),
        ];
        let (conversation, _stream) = conversation_over(
            &dir,
            Arc::clone(&permissions),
            Arc::new(crate::headless::HeadlessGate),
            Some(scripted_reviewer(Verdict::Deny, Arc::clone(&calls))),
            turns,
        )
        .await;
        let outcome = run_one_turn(&conversation).await;
        assert!(matches!(outcome, crate::harness::TurnOutcome::Done { .. }));
        let results = result_texts(&conversation).await;
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert_eq!(results.len(), 2);
        for (_, text) in results {
            assert!(text.starts_with(crate::permissions::PERMISSION_DENIED_PREFIX));
            assert!(
                text.contains("auto-review: local read-only build"),
                "{text}"
            );
        }
        assert!(!dir.path().join("review-marker").exists());
        assert!(permissions.session_rules_snapshot().is_empty());
    }

    #[tokio::test]
    async fn auto_review_rejection_asks_for_a_decision_on_the_same_call() {
        struct Decide {
            target: PathBuf,
            allow: bool,
        }
        impl ApprovalResponder for Decide {
            fn ask(&self, ask: ApprovalAsk<'_>) -> crate::harness::BoxFuture<Approval> {
                assert!(!self.target.exists(), "the tool ran before approval");
                assert_eq!(ask.id, "bash");
                assert_eq!(ask.input["command"], "touch review-marker");
                assert_eq!(ask.review, Some("auto-review: local read-only build"));
                let allow = self.allow;
                Box::pin(async move {
                    if allow {
                        Approval::Allow {
                            remember: Some(PermissionAnswer::AllowOnce),
                        }
                    } else {
                        Approval::Deny {
                            message: "user said not to create this file".into(),
                            remember: None,
                        }
                    }
                })
            }
        }
        for allow in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let target = dir.path().join("review-marker");
            let permissions = manager(dir.path());
            permissions.set_auto_review(true);
            let (conversation, _stream) = conversation_over(
                &dir,
                Arc::clone(&permissions),
                Arc::new(Decide {
                    target: target.clone(),
                    allow,
                }),
                Some(scripted_reviewer(
                    Verdict::Deny,
                    Arc::new(AtomicUsize::new(0)),
                )),
                call_then_done(
                    "bash",
                    serde_json::json!({"command": "touch review-marker"}),
                ),
            )
            .await;
            let outcome = run_one_turn(&conversation).await;
            assert!(matches!(outcome, crate::harness::TurnOutcome::Done { .. }));
            assert_eq!(target.exists(), allow);
            assert!(permissions.session_rules_snapshot().is_empty());
            if !allow {
                let results = result_texts(&conversation).await;
                assert!(results[0].1.contains("user said not to create this file"));
                assert!(results[0].1.contains("auto-review: local read-only build"));
            }
        }
    }

    #[tokio::test]
    async fn auto_review_failure_fails_closed_without_recording() {
        let dir = tempfile::tempdir().unwrap();
        let permissions = manager(dir.path());
        permissions.set_auto_review(true);
        let reviewer: Reviewer = Arc::new(move |_tool, _scopes, _script| {
            let error = crate::auto_review::ReviewError::Timeout {
                deadline: std::time::Duration::from_secs(30),
            };
            Box::pin(async move { Err(error) })
        });
        let scripted = crate::testing::ScriptedProvider::new(Vec::new());
        for turn in call_then_done("bash", serde_json::json!({"command": "cargo build"})) {
            scripted.push(turn);
        }
        let (conversation, mut stream) = conversation_with_provider(
            &dir,
            Arc::clone(&permissions),
            Arc::new(crate::headless::HeadlessGate),
            Some(reviewer),
            &scripted,
        );
        let outcome = run_one_turn(&conversation).await;
        assert!(matches!(outcome, crate::harness::TurnOutcome::Done { .. }));
        let requests = scripted.requests();
        assert_eq!(requests.len(), 2);
        assert!(requests[1].messages.iter().flat_map(|message| &message.content).any(|block| {
            matches!(block, animist::history::ContentBlock::ToolResult { content, is_error: false, .. }
                if crate::history::ext::tool_content_text(content).contains(
                    "The tool did not run. auto-review failed without reaching a verdict: \
                     auto-review timed out after 30s"
                ))
        }), "the next inference must receive the failure as a tool result");
        // Nothing was decided, so nothing was recorded: a retry still falls
        // through to a prompt (NeedsPrompt), not Denied.
        assert!(!matches!(
            permissions.check(&ToolKey::native("bash"), &["cargo build".to_string()]),
            crate::permissions::PermissionCheck::Denied
        ));
        // The fail-closed verdict rides the events for surfaces to render.
        assert!(
            events_until_done(&mut stream)
                .await
                .iter()
                .any(|event| matches!(event,
                Event::Craft(crate::harness::CraftEvent::AutoReviewDecision { verdict, .. })
                    if verdict == "failed"))
        );
    }

    #[tokio::test]
    async fn auto_review_failure_renders_the_error_chain() {
        let dir = tempfile::tempdir().unwrap();
        let permissions = manager(dir.path());
        permissions.set_auto_review(true);
        let reviewer: Reviewer = Arc::new(move |_tool, _scopes, _script| {
            let error = crate::auto_review::ReviewError::Decision {
                source: Box::new(argosy::error::Error::ModelNotDownloaded {
                    model: "laya".into(),
                    cache: "/cache".into(),
                }),
            };
            Box::pin(async move { Err(error) })
        });
        let (conversation, _stream) = conversation_over(
            &dir,
            Arc::clone(&permissions),
            Arc::new(crate::headless::HeadlessGate),
            Some(reviewer),
            call_then_done("bash", serde_json::json!({"command": "cargo build"})),
        )
        .await;
        let outcome = run_one_turn(&conversation).await;
        assert!(matches!(outcome, crate::harness::TurnOutcome::Done { .. }));
        let results = result_texts(&conversation).await;
        assert!(
            results[0].1.contains("argosy models pull laya"),
            "{}",
            results[0].1
        );
        // A failed review decides nothing, so no rule is recorded.
        assert!(!matches!(
            permissions.check(&ToolKey::native("bash"), &["cargo build".to_string()]),
            crate::permissions::PermissionCheck::Denied
        ));
    }

    /// Allowed and Denied both short-circuit before the reviewer.
    #[tokio::test]
    async fn pre_decided_calls_never_reach_the_reviewer() {
        let dir = tempfile::tempdir().unwrap();
        let permissions = manager(dir.path());
        permissions.set_auto_review(true);
        deny_rule(&permissions, ToolKey::native("write"));
        let calls = Arc::new(AtomicUsize::new(0));
        let responder = Arc::new(AllowAll::default());
        let (conversation, _stream) = conversation_over(
            &dir,
            Arc::clone(&permissions),
            responder.clone(),
            Some(scripted_reviewer(Verdict::Allow, Arc::clone(&calls))),
            call_then_done(
                "write",
                serde_json::json!({"path": dir.path().join("blocked.rs").display().to_string(), "content": "x"}),
            ),
        )
        .await;
        let outcome = run_one_turn(&conversation).await;
        assert!(matches!(outcome, crate::harness::TurnOutcome::Done { .. }));
        assert_eq!(responder.asks.load(Ordering::SeqCst), 0);
        assert!(!dir.path().join("blocked.rs").exists());
        assert_eq!(
            calls.load(Ordering::SeqCst),
            0,
            "a rules decision must never reach the reviewer"
        );
    }

    /// A full 25-entry batch fits the conversation's child budgets:
    /// every entry dispatches and succeeds, and the assembled config
    /// carries the high child-call budget with the explicit depth cap.
    #[tokio::test]
    async fn a_full_batch_fits_the_child_budget() {
        let dir = tempfile::tempdir().unwrap();
        // 25 distinct reads, not 25 identical calls: the doom window must
        // see variety, not a repeat loop.
        let entries: Vec<_> = (0..crate::tools::MAX_BATCH_SIZE)
            .map(|index| {
                std::fs::write(
                    dir.path().join(format!("f{index}")),
                    format!("file {index}"),
                )
                .unwrap();
                serde_json::json!({"tool": "read", "parameters": {"path": format!("f{index}")}})
            })
            .collect();
        let (conversation, _stream) = conversation_over(
            &dir,
            manager(dir.path()),
            Arc::new(AllowAll::default()),
            None,
            vec![
                crate::testing::tool_turn(vec![(
                    "b".to_owned(),
                    "batch".to_owned(),
                    serde_json::json!({"tool_calls": entries}),
                )]),
                crate::testing::text_turn("done"),
            ],
        )
        .await;
        let config = conversation.agent_config_for_tests();
        assert_eq!(config.max_child_calls, u64::MAX);
        assert_eq!(
            config.max_tool_depth,
            crate::harness::conversation::MAX_TOOL_DEPTH
        );
        let outcome = run_one_turn(&conversation).await;
        assert!(
            matches!(outcome, crate::harness::TurnOutcome::Done { .. }),
            "{outcome:?}"
        );
        let texts = result_texts(&conversation).await;
        let report = texts
            .iter()
            .map(|(_, text)| text)
            .find(|text| text.contains("tools executed"))
            .expect("the batch result is committed");
        assert!(
            report.contains("All 25 tools executed successfully."),
            "{report}"
        );
    }

    /// Two gated children in one batch share the parent's approval seam,
    /// and the seam serializes them: one ask at a time even though the
    /// children overlap (the argosy code tools claim shared reads, so both
    /// asks are genuinely in flight together).
    #[tokio::test]
    async fn two_gated_batch_children_never_show_two_prompts() {
        let dir = tempfile::tempdir().unwrap();
        #[derive(Clone, Default)]
        struct Recorder {
            slot: Arc<tokio::sync::Mutex<()>>,
            asks: Arc<std::sync::atomic::AtomicUsize>,
            gated: Arc<std::sync::atomic::AtomicUsize>,
            max_in_flight: Arc<std::sync::atomic::AtomicUsize>,
            in_flight: Arc<std::sync::atomic::AtomicUsize>,
            /// Gated arrivals that land while another ask is being
            /// answered: reaching 1 proves the children genuinely
            /// overlapped, so the serialization below is the responder's,
            /// not the scheduler's.
            arrivals_under_flight: Arc<std::sync::atomic::AtomicUsize>,
        }
        impl ApprovalResponder for Recorder {
            fn ask(&self, ask: ApprovalAsk<'_>) -> crate::harness::BoxFuture<Approval> {
                // The TUI/ACP responders hold their one interaction slot
                // across the whole ask; a queued child waits instead of
                // showing a second prompt. Only the gated children count:
                // the batch call itself asks too.
                if ask.name == "astgrep" {
                    self.gated.fetch_add(1, Ordering::SeqCst);
                    // Arrival before the slot: a sibling gated call landing
                    // while one ask is being answered is the overlap
                    // witness — under claim serialization it cannot happen.
                    if self.in_flight.load(Ordering::SeqCst) > 0 {
                        self.arrivals_under_flight.fetch_add(1, Ordering::SeqCst);
                    }
                }
                let recorder = self.clone();
                Box::pin(async move {
                    let _slot = recorder.slot.lock().await;
                    recorder.asks.fetch_add(1, Ordering::SeqCst);
                    let now = recorder.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
                    recorder.max_in_flight.fetch_max(now, Ordering::SeqCst);

                    // Room for a sibling ask to arrive if the seam allowed
                    // two at once; under serialization it cannot.
                    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                    recorder.in_flight.fetch_sub(1, Ordering::SeqCst);
                    Approval::Allow { remember: None }
                })
            }
        }
        let recorder = Recorder::default();
        let responder = Arc::new(Recorder::clone(&recorder));
        let (conversation, _stream) = conversation_over(
            &dir,
            manager(dir.path()),
            responder.clone(),
            None,
            vec![
                crate::testing::tool_turn(vec![(
                    "b".to_owned(),
                    "batch".to_owned(),
                    serde_json::json!({"tool_calls": [
                        {"tool": "astgrep", "parameters": {}},
                        {"tool": "astgrep", "parameters": {}},
                    ]}),
                )]),
                crate::testing::text_turn("done"),
            ],
        )
        .await;
        let outcome = run_one_turn(&conversation).await;
        assert!(
            matches!(outcome, crate::harness::TurnOutcome::Done { .. }),
            "{outcome:?}"
        );
        assert_eq!(recorder.gated.load(Ordering::SeqCst), 2);
        assert_eq!(
            recorder.arrivals_under_flight.load(Ordering::SeqCst),
            1,
            "the second gated child must arrive while the first is answered"
        );
        assert_eq!(
            recorder.max_in_flight.load(Ordering::SeqCst),
            1,
            "one approval prompt at a time across batch children"
        );
    }
}
