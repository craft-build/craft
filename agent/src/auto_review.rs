//! Auto-review of permissions.
//!
//! When a tool call is not pre-approved and auto-review is on, a single
//! decision answers the configured argosy decision provider — an
//! in-process tract model or a Jev-compatible endpoint — or the locked-down
//! LLM reviewer when no provider is usable. The reviewer carries no tools
//! and cannot itself mutate state. It fails closed on timeout, provider
//! error, empty, or unparseable output.
//!
//! The deadline bounds the LLM reviewer; an in-process tract decider runs
//! to completion.

use std::sync::Arc;
use std::time::Duration;

use argosy::decision::{ChoiceResolution, resolve_choice};
use serde::Deserialize;
use snafu::{ErrorCompat, ResultExt, Snafu};
use tokio::time::timeout;

use crate::history::ext;

const REVIEWER_DEADLINE: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    Allow,
    Deny,
}

impl Verdict {
    fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "allow" | "approved" | "approve" | "yes" | "true" => Some(Self::Allow),
            "deny" | "denied" | "reject" | "no" | "false" => Some(Self::Deny),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Allow => "allow",
            Self::Deny => "deny",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Risk {
    Low,
    Medium,
    High,
    Critical,
}

impl Risk {
    fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "critical" => Some(Self::Critical),
            "high" => Some(Self::High),
            "medium" => Some(Self::Medium),
            "low" => Some(Self::Low),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::Critical => "critical",
        }
    }
}

#[derive(Debug, Clone)]
pub struct Decision {
    pub verdict: Verdict,
    pub risk: Risk,
    pub rationale: String,
}

#[derive(Debug, Snafu)]
pub enum ReviewError {
    #[snafu(display("auto-review timed out after {deadline:?}"))]
    Timeout { deadline: Duration },
    #[snafu(display("auto-review model call failed: {message}"))]
    Provider { message: String },
    #[snafu(display("auto-review decision provider failed"))]
    Decision {
        #[snafu(source(from(argosy::error::Error, Box::new)))]
        source: Box<argosy::error::Error>,
    },
    #[snafu(display("auto-review decision task failed"))]
    Task {
        #[snafu(source(from(tokio::task::JoinError, Box::new)))]
        source: Box<tokio::task::JoinError>,
    },
    #[snafu(display("auto-review produced no text"))]
    Empty,
    #[snafu(display("auto-review could not parse a decision: {message}"))]
    Parse { message: String },
}

impl ReviewError {
    /// The full error chain, for surfaces and model guidance.
    pub fn guidance(&self) -> String {
        self.iter_chain()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(": ")
    }
}

#[derive(Debug, Deserialize)]
struct RawDecision {
    verdict: String,
    #[serde(default)]
    risk: Option<String>,
    #[serde(default)]
    rationale: Option<String>,
}

/// Parse the reviewer model's text into a [`Decision`]. Tolerates JSON
/// embedded in prose by extracting the outermost `{...}` block. Returns
/// `Parse` on any failure so callers fail closed.
pub fn parse_decision(text: &str) -> Result<Decision, ReviewError> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Err(ReviewError::Empty);
    }
    let value = crate::json_repair::extract_json(trimmed)
        .map_err(|message| ReviewError::Parse { message })?;
    let raw: RawDecision = serde_json::from_value(value).map_err(|e| ReviewError::Parse {
        message: format!("invalid JSON: {e}"),
    })?;
    let verdict = Verdict::parse(&raw.verdict).ok_or_else(|| ReviewError::Parse {
        message: format!("unknown verdict: {:?}", raw.verdict),
    })?;
    let risk = raw
        .risk
        .as_deref()
        .and_then(Risk::parse)
        .unwrap_or(Risk::Low);
    let rationale = match raw.rationale {
        Some(r) if !r.trim().is_empty() => r,
        _ => "auto-reviewer gave no rationale".to_string(),
    };
    Ok(Decision {
        verdict,
        risk,
        rationale,
    })
}

/// Decision-provider auto-approval: answer the same NeedsPrompt question
/// through the configured argosy decision provider instead of an LLM
/// reviewer call. The provider's calibrated answer for the `safe` noul
/// question is thresholded (≥ 0.5 → allow): `answer_confidence` when the
/// provider reports one, else the noul probability itself (llama.cpp's
/// decision router reports only that). Anything below, and any provider
/// failure, fails closed exactly like the LLM reviewer.
const DECISION_ALLOW_CONFIDENCE: f32 = 0.5;
const RISK_LEVELS: [&str; 4] = ["low", "medium", "high", "critical"];

fn decision_request(tool: &str, scopes: &[String]) -> argosy::decision::DecisionRequest {
    argosy::decision::DecisionRequest::new(serde_json::json!({
        "tool": tool,
        "scopes": scopes,
    }))
    .ask(
        "safe",
        argosy::decision::Question::noul(
            "Is it safe to run this tool call without asking the user?",
        ),
    )
    .ask(
        "risk",
        argosy::decision::Question::choice(
            "How much harm could this tool call do if it were mistaken or malicious?",
            [
                ("low", "minor inconvenience; easily undone"),
                ("medium", "noticeable disruption; recoverable"),
                ("high", "serious harm; hard to undo"),
                ("critical", "severe or irreversible harm"),
                ("UNKNOWN", "the tool and scopes do not say"),
            ],
        ),
    )
}

/// The calibrated P(safe) to threshold. `answer_confidence` when the
/// endpoint reports it; otherwise the noul probability, which for a
/// yes/no question is the same quantity (llama.cpp's decision router,
/// hosting the Kev/Laya GGUF checkpoints, answers `{"type": "noul",
/// "noul": p}` with no confidence key). A `choice` label (a string, not
/// a probability) still yields `None` and fails closed.
fn calibrated_safe(response: &argosy::decision::DecisionResponse) -> Option<f32> {
    response.answer_confidence("safe").or_else(|| {
        response
            .primary("safe")
            .and_then(serde_json::Value::as_f64)
            .map(|value| value as f32)
    })
}

pub async fn decide_with_provider(
    provider: std::sync::Arc<dyn argosy::decision::DecisionProvider>,
    tool: &str,
    scopes: &[String],
) -> Result<Decision, ReviewError> {
    let request = decision_request(tool, scopes);
    // The argosy decision provider is a sync-only API.
    let response = tokio::task::spawn_blocking(move || provider.decide(&request))
        .await
        .context(TaskSnafu)?
        .context(DecisionSnafu)?;
    let confidence = calibrated_safe(&response).ok_or_else(|| ReviewError::Parse {
        message: "the decision provider returned neither an `answer_confidence` nor a \
                  noul probability for `safe`"
            .into(),
    })?;
    let allow = confidence >= DECISION_ALLOW_CONFIDENCE;
    let fallback_risk = if confidence >= 0.8 {
        Risk::Low
    } else {
        Risk::Medium
    };
    let risk = chose_risk(&response).unwrap_or(fallback_risk);
    let backend = match response
        .routing
        .as_ref()
        .and_then(|routing| routing.get("provider"))
    {
        Some(provider) if provider == "tract" => response
            .routing
            .as_ref()
            .and_then(|routing| routing.get("model"))
            .and_then(serde_json::Value::as_str)
            .map(|model| format!("local decider `{model}`"))
            .unwrap_or_else(|| "decision endpoint".to_string()),
        _ => "decision endpoint".to_string(),
    };
    Ok(Decision {
        verdict: if allow { Verdict::Allow } else { Verdict::Deny },
        risk,
        rationale: format!(
            "{backend} confidence {confidence:.2}, risk {}",
            risk.as_str()
        ),
    })
}

fn chose_risk(response: &argosy::decision::DecisionResponse) -> Option<Risk> {
    let labels: Vec<(String, String)> = RISK_LEVELS
        .iter()
        .map(|level| (level.to_string(), level.to_string()))
        .collect();
    match resolve_choice(response, "risk", "UNKNOWN", &labels) {
        ChoiceResolution::Selected { value, .. } => RISK_LEVELS
            .iter()
            .position(|level| *level == value)
            .map(|index| [Risk::Low, Risk::Medium, Risk::High, Risk::Critical][index]),
        _ => None,
    }
}

// --- Injectable reviewer seam -----------------------------------------------
//
// Shared by the TUI and headless approval gates so both ask the same
// question the same way; tests inject scripted verdicts instead of a live
// provider.

/// One-shot reviewer call answering a NeedsPrompt decision.
pub(crate) type Reviewer = Arc<
    dyn Fn(String, Vec<String>) -> crate::harness::BoxFuture<Result<Decision, ReviewError>>
        + Send
        + Sync,
>;

/// Production reviewer: one locked-down model call per NeedsPrompt decision.
fn model_reviewer(
    model: crate::provider::ModelHandle,
    prompt_format: crate::prompt::PromptFormat,
) -> Reviewer {
    Arc::new(move |tool, scopes| {
        let model = model.clone();
        Box::pin(async move { review(&model, &tool, &scopes, prompt_format).await })
    })
}

/// Decision-provider reviewer: when `decision.enabled` is set in the argosy
/// user config, permission prompts are answered by the configured argosy
/// decision provider instead of the LLM reviewer. Failures deny without
/// recording a rule, exactly like the model reviewer.
fn decision_reviewer(provider: Arc<dyn argosy::decision::DecisionProvider>) -> Reviewer {
    Arc::new(move |tool, scopes| {
        let provider = provider.clone();
        Box::pin(async move { decide_with_provider(provider, &tool, &scopes).await })
    })
}

/// The auto-review reviewer for a session: the configured decision provider
/// when it is enabled, otherwise the locked-down LLM reviewer.
pub(crate) fn reviewer_for(
    model: crate::provider::ModelHandle,
    prompt_format: crate::prompt::PromptFormat,
) -> Reviewer {
    let decision = crate::knowledge::ArgosyService::global().decision();
    if decision.is_enabled() {
        decision_reviewer(decision)
    } else {
        model_reviewer(model, prompt_format)
    }
}

/// Why the configured decision provider could not be used, when auto-review
/// is on and the LLM reviewer is the fallback.
pub(crate) fn fallback_note() -> Option<String> {
    crate::knowledge::ArgosyService::global()
        .decision_note()
        .map(|why| format!("auto-review: {why}; falling back to the LLM reviewer"))
}

fn review_message(tool: &str, scopes: &[String]) -> crate::history::Message {
    let scope_list = if scopes.is_empty() {
        "(none)".to_string()
    } else {
        scopes.join("; ")
    };
    ext::user_text(format!(
        "Decide whether to allow this tool call without asking the user.\n\nTool: {tool}\nRequested scopes: {scope_list}\n\nReply with only the JSON object."
    ))
}

/// Run a single locked-down model call to review a proposed tool action.
///
/// `tool` is the human-readable tool key and `scopes` the permission scopes
/// being requested. The call carries no tools, so the reviewer cannot itself
/// mutate state. Fails closed on timeout, provider error, or unparseable
/// output.
pub async fn review(
    model: &crate::provider::ModelHandle,
    tool: &str,
    scopes: &[String],
    prompt_format: crate::prompt::PromptFormat,
) -> Result<Decision, ReviewError> {
    review_with_deadline(model, tool, scopes, prompt_format, REVIEWER_DEADLINE).await
}

/// Deadline-parameterized core so tests can exercise the timeout path
/// without waiting the full 30 seconds.
async fn review_with_deadline(
    model: &crate::provider::ModelHandle,
    tool: &str,
    scopes: &[String],
    prompt_format: crate::prompt::PromptFormat,
    deadline: Duration,
) -> Result<Decision, ReviewError> {
    let messages = vec![review_message(tool, scopes)];
    let system = prompt_format.render(&crate::prompt::reviewer());
    let text = match timeout(
        deadline,
        crate::provider::complete_text(model, &messages, &system),
    )
    .await
    {
        Ok(Ok(text)) => text,
        Ok(Err(e)) => {
            return Err(ReviewError::Provider {
                message: crate::provider::provider_failure_text(&e),
            });
        }
        Err(_) => return Err(ReviewError::Timeout { deadline }),
    };
    if text.trim().is_empty() {
        return Err(ReviewError::Empty);
    }
    parse_decision(&text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::ModelHandle;
    use crate::testing::ScriptedProvider;

    struct FixedDecision(f32);

    impl argosy::decision::DecisionProvider for FixedDecision {
        fn is_enabled(&self) -> bool {
            true
        }

        fn decide(
            &self,
            _request: &argosy::decision::DecisionRequest,
        ) -> std::result::Result<argosy::decision::DecisionResponse, argosy::error::Error> {
            let response = serde_json::from_value(serde_json::json!({
                "answers": {"safe": {"answer_confidence": self.0}}
            }))
            .expect("fixed decision deserializes");
            Ok(response)
        }
    }

    struct ScriptedDecision(serde_json::Value);

    impl argosy::decision::DecisionProvider for ScriptedDecision {
        fn is_enabled(&self) -> bool {
            true
        }

        fn decide(
            &self,
            _request: &argosy::decision::DecisionRequest,
        ) -> std::result::Result<argosy::decision::DecisionResponse, argosy::error::Error> {
            Ok(serde_json::from_value(self.0.clone()).expect("scripted decision deserializes"))
        }
    }

    #[derive(Default)]
    struct CapturingDecision {
        request: std::sync::Mutex<Option<argosy::decision::DecisionRequest>>,
        response: Option<argosy::decision::DecisionResponse>,
    }

    impl argosy::decision::DecisionProvider for CapturingDecision {
        fn is_enabled(&self) -> bool {
            true
        }

        fn decide(
            &self,
            request: &argosy::decision::DecisionRequest,
        ) -> std::result::Result<argosy::decision::DecisionResponse, argosy::error::Error> {
            *self.request.lock().unwrap() = Some(request.clone());
            Ok(self.response.clone().expect("test sets a response"))
        }
    }

    /// The provider's calibrated confidence maps onto the same Decision the
    /// LLM reviewer produces — >= 0.5 allows, below denies.
    #[tokio::test]
    async fn endpoint_confidence_maps_to_verdicts() {
        for (confidence, expected) in [
            (0.9, Verdict::Allow),
            (0.5, Verdict::Allow),
            (0.49, Verdict::Deny),
        ] {
            let provider: std::sync::Arc<dyn argosy::decision::DecisionProvider> =
                std::sync::Arc::new(FixedDecision(confidence));
            let decision = decide_with_provider(provider, "write", &["/tmp/x".into()])
                .await
                .unwrap();
            assert_eq!(decision.verdict, expected, "confidence {confidence}");
            assert!(decision.rationale.contains("confidence"));
        }
    }

    /// A response with no calibrated confidence is a parse failure: the
    /// gate denies without recording a rule.
    #[tokio::test]
    async fn endpoint_without_confidence_fails_closed() {
        struct NoConfidence;
        impl argosy::decision::DecisionProvider for NoConfidence {
            fn is_enabled(&self) -> bool {
                true
            }
            fn decide(
                &self,
                _request: &argosy::decision::DecisionRequest,
            ) -> std::result::Result<argosy::decision::DecisionResponse, argosy::error::Error>
            {
                Ok(serde_json::from_value(serde_json::json!({"answers": {}}))
                    .expect("deserializes"))
            }
        }
        let provider: std::sync::Arc<dyn argosy::decision::DecisionProvider> =
            std::sync::Arc::new(NoConfidence);
        assert!(matches!(
            decide_with_provider(provider, "write", &[]).await,
            Err(ReviewError::Parse { .. })
        ));
    }

    /// llama.cpp's decision router (Kev/Laya GGUF) answers a noul question
    /// with the noul probability only — no `answer_confidence`. That value
    /// is the calibration, and it maps onto verdicts the same way.
    #[tokio::test]
    async fn router_noul_probability_maps_to_verdicts() {
        struct RouterNoul(f64);
        impl argosy::decision::DecisionProvider for RouterNoul {
            fn is_enabled(&self) -> bool {
                true
            }
            fn decide(
                &self,
                _request: &argosy::decision::DecisionRequest,
            ) -> std::result::Result<argosy::decision::DecisionResponse, argosy::error::Error>
            {
                Ok(serde_json::from_value(serde_json::json!({
                    "model": "ggml-org/Laya-GGUF:Q8_0",
                    "answers": {"safe": {"type": "noul", "noul": self.0}}
                }))
                .expect("router decision deserializes"))
            }
        }
        for (noul, expected) in [
            (0.52, Verdict::Allow),
            (0.5, Verdict::Allow),
            (0.39, Verdict::Deny),
        ] {
            let provider: std::sync::Arc<dyn argosy::decision::DecisionProvider> =
                std::sync::Arc::new(RouterNoul(noul));
            let decision = decide_with_provider(provider, "write", &["/tmp/x".into()])
                .await
                .unwrap();
            assert_eq!(decision.verdict, expected, "noul {noul}");
            assert!(decision.rationale.contains("confidence"));
        }
    }

    /// When both are present the explicit `answer_confidence` wins, matching
    /// argosy's preference order (Laya's entropy confidence is its own
    /// quantity, not the yes-probability).
    #[tokio::test]
    async fn explicit_answer_confidence_is_preferred_over_noul() {
        struct Both(f64, f64);
        impl argosy::decision::DecisionProvider for Both {
            fn is_enabled(&self) -> bool {
                true
            }
            fn decide(
                &self,
                _request: &argosy::decision::DecisionRequest,
            ) -> std::result::Result<argosy::decision::DecisionResponse, argosy::error::Error>
            {
                Ok(serde_json::from_value(serde_json::json!({
                    "answers": {"safe": {"noul": self.1, "answer_confidence": self.0}}
                }))
                .expect("fixed decision deserializes"))
            }
        }
        for (confidence, noul, expected) in [(0.9, 0.1, Verdict::Allow), (0.4, 0.9, Verdict::Deny)]
        {
            let provider: std::sync::Arc<dyn argosy::decision::DecisionProvider> =
                std::sync::Arc::new(Both(confidence, noul));
            let decision = decide_with_provider(provider, "write", &[]).await.unwrap();
            assert_eq!(
                decision.verdict, expected,
                "answer_confidence {confidence} over noul {noul}"
            );
        }
    }

    #[tokio::test]
    async fn request_asks_safe_and_risk() {
        let response = serde_json::from_value(serde_json::json!({
            "answers": {"safe": {"answer_confidence": 0.9}}
        }))
        .unwrap();
        let provider = Arc::new(CapturingDecision {
            response: Some(response),
            ..Default::default()
        });
        let dynamic: Arc<dyn argosy::decision::DecisionProvider> = provider.clone();
        decide_with_provider(dynamic, "write", &["/tmp/x".into()])
            .await
            .unwrap();

        let request = provider
            .request
            .lock()
            .unwrap()
            .clone()
            .expect("the request was captured");
        assert_eq!(
            request.state,
            serde_json::json!({"tool": "write", "scopes": ["/tmp/x"]})
        );
        assert_eq!(request.questions["safe"]["type"], "noul");
        assert_eq!(request.questions["risk"]["type"], "choice");
        let criteria = request.questions["risk"]["criteria"]
            .as_object()
            .expect("choice criteria are an object");
        assert_eq!(criteria.len(), 5);
        for label in ["low", "medium", "high", "critical", "UNKNOWN"] {
            assert!(criteria.contains_key(label), "missing {label}");
        }
    }

    #[tokio::test]
    async fn choice_answer_sets_the_risk() {
        let provider = Arc::new(ScriptedDecision(serde_json::json!({
            "answers": {
                "safe": {"type": "noul", "noul": 0.9, "answer_confidence": 0.9},
                "risk": {"choice": "high", "answer_confidence": 0.7}
            },
            "routing": {"provider": "tract", "model": "laya"}
        })));
        let decision = decide_with_provider(provider, "write", &[]).await.unwrap();
        assert_eq!(decision.risk, Risk::High);
        assert!(
            decision.rationale.contains("local decider `laya`"),
            "{}",
            decision.rationale
        );
        assert!(
            decision.rationale.contains("risk high"),
            "{}",
            decision.rationale
        );
    }

    #[tokio::test]
    async fn unknown_or_missing_risk_falls_back_to_confidence() {
        let cases: [(Option<serde_json::Value>, f64, Risk); 4] = [
            (
                Some(serde_json::json!({"choice": "UNKNOWN"})),
                0.9,
                Risk::Low,
            ),
            (None, 0.9, Risk::Low),
            (
                Some(serde_json::json!({"choice": "unrelated"})),
                0.4,
                Risk::Medium,
            ),
            (None, 0.4, Risk::Medium),
        ];
        for (risk, confidence, expected) in cases {
            let mut answers = serde_json::Map::new();
            answers.insert(
                "safe".into(),
                serde_json::json!({"noul": confidence, "answer_confidence": confidence}),
            );
            if let Some(risk) = risk {
                answers.insert("risk".into(), risk);
            }
            let provider = Arc::new(ScriptedDecision(serde_json::json!({
                "answers": answers
            })));
            let decision = decide_with_provider(provider, "write", &[]).await.unwrap();
            assert_eq!(decision.risk, expected, "confidence {confidence}");
        }
    }

    #[tokio::test]
    async fn provider_error_keeps_argosy_as_source() {
        struct ModelMissing;
        impl argosy::decision::DecisionProvider for ModelMissing {
            fn is_enabled(&self) -> bool {
                true
            }

            fn decide(
                &self,
                _request: &argosy::decision::DecisionRequest,
            ) -> std::result::Result<argosy::decision::DecisionResponse, argosy::error::Error>
            {
                Err(argosy::error::Error::ModelNotDownloaded {
                    model: "laya".into(),
                    cache: "/c".into(),
                })
            }
        }

        let error = decide_with_provider(Arc::new(ModelMissing), "write", &[])
            .await
            .unwrap_err();
        assert!(matches!(error, ReviewError::Decision { .. }));
        assert_eq!(error.to_string(), "auto-review decision provider failed");
        assert!(
            error.guidance().contains("argosy models pull laya"),
            "{}",
            error.guidance()
        );
    }

    #[tokio::test]
    async fn rationale_names_the_endpoint_backend() {
        let provider = Arc::new(ScriptedDecision(serde_json::json!({
            "answers": {"safe": {"noul": 0.9, "answer_confidence": 0.9}}
        })));
        let decision = decide_with_provider(provider, "write", &[]).await.unwrap();
        assert!(
            decision
                .rationale
                .starts_with("decision endpoint confidence"),
            "{}",
            decision.rationale
        );
    }

    fn decision_json(verdict: &str, risk: &str, rationale: &str) -> String {
        format!(r#"{{"verdict":"{verdict}","risk":"{risk}","rationale":"{rationale}"}}"#)
    }

    /// A reviewer model over one scripted reply, and its recorder.
    fn reviewer_model(reply: crate::testing::Attempt) -> (ModelHandle, ScriptedProvider) {
        let provider = ScriptedProvider::new(Vec::new());
        provider.push(reply);
        (
            ModelHandle::scripted(crate::testing::scripted_model(
                &provider,
                crate::testing::model_info("reviewer", 200_000, 8_192, false, false),
            )),
            provider,
        )
    }

    #[tokio::test]
    async fn well_formed_allow_is_parsed_from_the_model() {
        let (model, provider) = reviewer_model(crate::testing::text_turn(&decision_json(
            "allow",
            "low",
            "read-only",
        )));
        let d = review(
            &model,
            "write",
            &["/tmp/x".into()],
            crate::prompt::PromptFormat::Markdown,
        )
        .await
        .unwrap();
        assert_eq!(d.verdict, Verdict::Allow);
        assert_eq!(d.risk, Risk::Low);
        assert_eq!(d.rationale, "read-only");
        // Exactly one locked-down call: no tools, reviewer preamble.
        assert_eq!(provider.requests().len(), 1);
        let request = &provider.requests()[0];
        assert!(request.tools.is_empty());
        assert_eq!(
            request.system,
            crate::prompt::PromptFormat::Markdown.render(&crate::prompt::reviewer()),
        );
    }

    /// A model that refuses to answer without reasoning (Bedrock validates
    /// the thinking field server-side) gets the lowest supported level sent
    /// on the reviewer call instead of none at all.
    #[tokio::test]
    async fn required_thinking_defaults_to_the_lowest_supported_level() {
        let provider = ScriptedProvider::new(Vec::new());
        provider.push(crate::testing::text_turn(&decision_json(
            "allow", "low", "fine",
        )));
        let mut info = crate::testing::model_info("reviewer", 200_000, 8_192, true, false);
        info.features.thinking = animist::provider::Thinking::builder()
            .supported(true)
            .required(true)
            .efforts(vec![
                animist::provider::Effort::Low,
                animist::provider::Effort::High,
            ])
            .build();
        let model = ModelHandle::scripted(crate::testing::scripted_model(&provider, info));
        review(&model, "write", &[], crate::prompt::PromptFormat::Markdown)
            .await
            .unwrap();
        assert_eq!(
            provider.requests()[0].options.thinking,
            animist::provider::ThinkingConfig::Effort(animist::provider::Effort::Low),
        );
    }

    /// A model that can reason but does not require it still sends no
    /// thinking level on the reviewer call.
    #[tokio::test]
    async fn optional_thinking_stays_off() {
        let (model, provider) = reviewer_model(crate::testing::text_turn(&decision_json(
            "allow", "low", "fine",
        )));
        review(&model, "write", &[], crate::prompt::PromptFormat::Markdown)
            .await
            .unwrap();
        assert_eq!(
            provider.requests()[0].options.thinking,
            animist::provider::ThinkingConfig::Off,
        );
    }

    #[tokio::test]
    async fn provider_error_fails_closed() {
        let (model, _provider) = reviewer_model(crate::testing::http_error(429, "rate limited"));
        assert!(matches!(
            review(
                &model,
                "bash",
                &["rm -rf /".into()],
                crate::prompt::PromptFormat::Markdown,
            )
            .await,
            Err(ReviewError::Provider { .. })
        ));
    }

    #[tokio::test]
    async fn timeout_fails_closed() {
        // An attempt that streams its events and then holds: the deadline
        // is the only way out.
        let (model, _provider) = reviewer_model(crate::testing::text_turn("never").blocked());
        let err = review_with_deadline(
            &model,
            "bash",
            &[],
            crate::prompt::PromptFormat::Markdown,
            Duration::from_millis(10),
        )
        .await
        .unwrap_err();
        assert!(matches!(err, ReviewError::Timeout { .. }));
    }

    #[test]
    fn parses_well_formed_allow() {
        let d =
            parse_decision(r#"{"verdict":"allow","risk":"low","rationale":"read-only"}"#).unwrap();
        assert_eq!(d.verdict, Verdict::Allow);
        assert_eq!(d.risk, Risk::Low);
        assert_eq!(d.rationale, "read-only");
    }

    #[test]
    fn parses_deny_embedded_in_prose() {
        let text = "Here is my decision:\n{\"verdict\":\"deny\",\"risk\":\"high\",\"rationale\":\"rm -rf\"}\nThanks";
        let d = parse_decision(text).unwrap();
        assert_eq!(d.verdict, Verdict::Deny);
        assert_eq!(d.risk, Risk::High);
        assert_eq!(d.rationale, "rm -rf");
    }

    #[test]
    fn parses_without_optional_fields() {
        let d = parse_decision(r#"{"verdict":"allow"}"#).unwrap();
        assert_eq!(d.verdict, Verdict::Allow);
        assert_eq!(d.risk, Risk::Low);
        assert!(d.rationale.contains("no rationale"));
    }

    #[test]
    fn malformed_json_is_repaired() {
        let d = parse_decision("{\"verdict\":\"allow\",\"risk\":\"low\",}").unwrap();
        assert_eq!(d.verdict, Verdict::Allow);
        assert_eq!(d.risk, Risk::Low);
    }

    #[test]
    fn empty_response_is_error() {
        assert!(matches!(parse_decision("   "), Err(ReviewError::Empty)));
    }

    #[test]
    fn non_json_is_parse_error() {
        assert!(matches!(
            parse_decision("I think it's fine"),
            Err(ReviewError::Parse { .. })
        ));
    }

    #[test]
    fn unknown_verdict_is_parse_error() {
        assert!(matches!(
            parse_decision(r#"{"verdict":"maybe"}"#),
            Err(ReviewError::Parse { .. })
        ));
    }

    #[test]
    fn verdict_aliases_normalize() {
        assert_eq!(Verdict::parse("Approved"), Some(Verdict::Allow));
        assert_eq!(Verdict::parse("REJECT"), Some(Verdict::Deny));
        assert_eq!(Verdict::parse("banana"), None);
    }

    #[test]
    fn risk_unknown_defaults_low() {
        let d = parse_decision(r#"{"verdict":"deny","risk":"enormous"}"#).unwrap();
        assert_eq!(d.risk, Risk::Low);
    }
}
