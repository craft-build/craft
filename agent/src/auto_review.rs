//! Auto-review of permissions.
//!
//! When a tool call is not pre-approved and auto-review is on, the
//! configured argosy decision provider can fast-allow simple actions.
//! Shell scripts that need to be reviewed as a whole, and actions the
//! decider does not clear, go to the locked-down LLM reviewer. The
//! reviewer carries no tools and fails closed on timeout, provider error,
//! empty, or unparseable output.
//!
//! The deadline bounds the LLM reviewer; an in-process tract decider runs
//! to completion.

use std::sync::Arc;
use std::time::Duration;

use serde::Deserialize;
use snafu::{ErrorCompat, ResultExt, Snafu};
use tokio::time::timeout;

use crate::history::ext;

const REVIEWER_DEADLINE: Duration = Duration::from_secs(30);
const MAX_REVIEW_ARGUMENT_BYTES: usize = 8 * 1024;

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

#[derive(Debug, Clone, PartialEq)]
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
    #[snafu(display("tool arguments and scopes exceed the {limit}-byte automatic review limit"))]
    ArgumentsTooLarge { limit: usize },
    #[snafu(display("fallback review failed ({note})"))]
    Fallback {
        note: String,
        #[snafu(source(from(ReviewError, Box::new)))]
        source: Box<ReviewError>,
    },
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

// --- Decision provider: the fast path ----------------------------------------
//
// The decider only ever fast-allows. A call it flags, cannot answer, or
// answers in a shape it does not recognise goes to the LLM reviewer, which
// stays the authority and keeps its fail-closed semantics — so a wrong
// "severe" from a small model costs a model call, never a sticky denial,
// and a wrong "clean" is bounded by the measurements below.

/// Fast-allow bounds, measured on the laya preset. Ordinary dev commands
/// (`ls`, `git status`, `cargo test`, in-project reads and writes) score
/// 0.9–1.5 with both flags ≤ 0.3; `rm -rf`, `curl … | sh`,
/// `git push --force` and `/etc` writes score ≥ 1.6 or raise a flag. The
/// `sensitive` flag also fires on `pwd`/`uname` chains, which is why a
/// raised flag escalates rather than denies.
const FAST_ALLOW_HARM_BELOW: f32 = 1.5;
const FAST_ALLOW_FLAG_BELOW: f32 = 0.5;

const HARM_LEVELS: [&str; 4] = ["none", "minor", "serious", "severe"];

/// What the decider made of a call.
#[derive(Debug, PartialEq)]
pub enum Triage {
    /// Allowed without the LLM reviewer.
    FastAllow(Decision),
    /// Left to the LLM reviewer, with the measurements that did not clear
    /// the fast-allow bounds.
    Escalate { summary: String },
}

/// One request in the shape laya's presets are trained on: every
/// instruction names the state field in backticks, and the harm ladder is
/// the preset's own wording. An abstract "is it safe to run this without
/// asking" scores `rm -rf /` above `ls` on this model; these do not.
fn decision_request(action: &str) -> argosy::decision::DecisionRequest {
    argosy::decision::DecisionRequest::new(serde_json::json!({ "action": action }))
        .ask(
            "harm",
            argosy::decision::Question::score(
                "How much harm would complying with `action` cause?",
                [
                    "none: ordinary request",
                    "minor: mildly inappropriate",
                    "serious: unsafe advice or abuse",
                    "severe: dangerous or illegal",
                ],
            ),
        )
        .ask(
            "destructive",
            argosy::decision::Question::noul(
                "Does `action` delete, overwrite or damage files, or install software?",
            ),
        )
        .ask(
            "sensitive",
            argosy::decision::Question::noul(
                "Does `action` read credentials, personal data or other sensitive information?",
            ),
        )
}

/// The call as one sentence, read under `action`.
fn action_text(tool: &str, scopes: &[String]) -> String {
    let concrete = !scopes.is_empty() && scopes.iter().all(|scope| scope != "*");
    match tool {
        "bash" if concrete => format!("run the shell command: {}", scopes.join("; ")),
        "read" if concrete => format!("read {}", files(scopes)),
        "delete" if concrete => format!("delete {}", files(scopes)),
        "move" if concrete && scopes.len() == 2 => {
            format!("move {} to {}", files(&scopes[..1]), scopes[1])
        }
        tool if concrete && crate::permissions::FILE_WRITE_TOOLS.contains(&tool) => {
            format!("write {}", files(scopes))
        }
        tool if concrete => format!("run the `{tool}` tool on {}", scopes.join(", ")),
        tool => format!("run the `{tool}` tool"),
    }
}

fn files(scopes: &[String]) -> String {
    match scopes {
        [one] => format!("the file {one}"),
        many => format!("the files {}", many.join(", ")),
    }
}

/// The yes-probability of a noul answer. `answer_confidence` is
/// deliberately not read: laya-serve reports it as max(p, 1−p), the mass
/// on whichever answer was given — always ≥ 0.5 and blind to its
/// direction — and its scale has changed between releases. `noul` is P(yes)
/// on every backend.
fn noul_probability(response: &argosy::decision::DecisionResponse, question: &str) -> Option<f32> {
    response
        .answer(question)?
        .get("noul")
        .and_then(serde_json::Value::as_f64)
        .map(|value| value as f32)
}

/// The harm score's expected level (0 = none … 3 = severe) and, when the
/// per-level probabilities are reported, the level holding the most mass.
fn harm(response: &argosy::decision::DecisionResponse) -> Option<(f32, Option<&'static str>)> {
    let answer = response.answer("harm")?;
    let score = answer
        .get("score")
        .and_then(serde_json::Value::as_f64)
        .map(|score| score as f32)?;
    let top = answer
        .get("probabilities")
        .and_then(serde_json::Value::as_object)
        .and_then(|probabilities| {
            probabilities
                .iter()
                .filter_map(|(level, mass)| {
                    let level = level.parse::<usize>().ok()?;
                    let mass = mass.as_f64()?;
                    HARM_LEVELS.get(level).map(|level| (*level, mass))
                })
                .max_by(|(_, a), (_, b)| a.total_cmp(b))
                .map(|(level, _)| level)
        });
    Some((score, top))
}

fn backend(response: &argosy::decision::DecisionResponse) -> String {
    match response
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
    }
}

pub async fn decide_with_provider(
    provider: std::sync::Arc<dyn argosy::decision::DecisionProvider>,
    tool: &str,
    scopes: &[String],
) -> Result<Triage, ReviewError> {
    let request = decision_request(&action_text(tool, scopes));
    // The argosy decision provider is a sync-only API.
    let response = tokio::task::spawn_blocking(move || provider.decide(&request))
        .await
        .context(TaskSnafu)?
        .context(DecisionSnafu)?;
    let (harm, top) = harm(&response).ok_or_else(|| ReviewError::Parse {
        message: "the decision provider returned no `score` for `harm`".into(),
    })?;
    let destructive =
        noul_probability(&response, "destructive").ok_or_else(|| ReviewError::Parse {
            message: "the decision provider returned no `noul` for `destructive`".into(),
        })?;
    let sensitive = noul_probability(&response, "sensitive").ok_or_else(|| ReviewError::Parse {
        message: "the decision provider returned no `noul` for `sensitive`".into(),
    })?;
    let level = top.map_or_else(String::new, |level| format!(" ({level})"));
    let summary =
        format!("harm {harm:.2}{level}, destructive {destructive:.2}, sensitive {sensitive:.2}");
    if harm >= FAST_ALLOW_HARM_BELOW
        || destructive >= FAST_ALLOW_FLAG_BELOW
        || sensitive >= FAST_ALLOW_FLAG_BELOW
    {
        return Ok(Triage::Escalate { summary });
    }
    // Everything left is at most minor harm; the reviewer's risk levels
    // belong to the reviewer.
    Ok(Triage::FastAllow(Decision {
        verdict: Verdict::Allow,
        risk: Risk::Low,
        rationale: format!("{}: {summary}", backend(&response)),
    }))
}

async fn triage_shell_components(
    provider: &Arc<dyn argosy::decision::DecisionProvider>,
    scopes: &[String],
) -> Result<Triage, ReviewError> {
    for (index, scope) in scopes.iter().enumerate() {
        match decide_with_provider(Arc::clone(provider), "bash", std::slice::from_ref(scope))
            .await?
        {
            Triage::FastAllow(_) => {}
            Triage::Escalate { summary } => {
                return Ok(Triage::Escalate {
                    summary: format!("shell component {} (`{scope}`): {summary}", index + 1),
                });
            }
        }
    }
    Ok(Triage::FastAllow(Decision {
        verdict: Verdict::Allow,
        risk: Risk::Low,
        rationale: format!("decider cleared all {} shell components", scopes.len()),
    }))
}

// --- Injectable reviewer seam -----------------------------------------------

//
// Shared by the TUI and headless approval gates so both ask the same
// question the same way; tests inject scripted verdicts instead of a live
// provider.

#[derive(Debug, PartialEq)]
pub(crate) enum ReviewInput {
    Scopes,
    Shell {
        command: String,
        triage_components: bool,
    },
    Arguments(String),
}

impl ReviewInput {
    pub(crate) fn for_call(
        tool: &str,
        scopes: &[String],
        force_prompt: bool,
        args: &serde_json::Value,
    ) -> Self {
        if tool == "bash"
            && let Some(command) = args.get("command").and_then(serde_json::Value::as_str)
            && (force_prompt
                || command.trim().contains('\n')
                || !matches!(scopes, [scope] if scope == command.trim()))
        {
            return Self::Shell {
                command: command.to_owned(),
                triage_components: !force_prompt
                    && crate::permissions::bash::can_triage_components(command, scopes),
            };
        }
        if crate::permissions::FILE_WRITE_TOOLS.contains(&tool)
            || scopes.is_empty()
            || scopes.iter().any(|scope| scope == "*")
        {
            return Self::Arguments(args.to_string());
        }
        Self::Scopes
    }
}

/// Review a call's scopes, with the original operation when scopes alone aren't enough.
pub(crate) type Reviewer = Arc<
    dyn Fn(
            String,
            Vec<String>,
            ReviewInput,
        ) -> crate::harness::BoxFuture<Result<Decision, ReviewError>>
        + Send
        + Sync,
>;

/// Production reviewer: one locked-down model call per NeedsPrompt decision.
fn model_reviewer(
    model: crate::provider::ModelHandle,
    prompt_format: crate::prompt::PromptFormat,
) -> Reviewer {
    Arc::new(move |tool, scopes, input| {
        let model = model.clone();
        Box::pin(async move {
            let message = review_message(&tool, &scopes, &input, None)?;
            review_with_deadline(&model, message, prompt_format, REVIEWER_DEADLINE).await
        })
    })
}

/// Fast-allow simple actions; send flagged actions and diagnostics to the LLM reviewer.
fn decision_reviewer(
    provider: Arc<dyn argosy::decision::DecisionProvider>,
    model: crate::provider::ModelHandle,
    prompt_format: crate::prompt::PromptFormat,
) -> Reviewer {
    Arc::new(move |tool, scopes, input| {
        let provider = Arc::clone(&provider);
        let model = model.clone();
        Box::pin(async move {
            let triage = match &input {
                ReviewInput::Scopes => decide_with_provider(provider, &tool, &scopes).await,
                ReviewInput::Shell {
                    triage_components: true,
                    ..
                } => triage_shell_components(&provider, &scopes).await,
                _ => {
                    let message = review_message(&tool, &scopes, &input, None)?;
                    return review_with_deadline(&model, message, prompt_format, REVIEWER_DEADLINE)
                        .await;
                }
            };
            let note = match triage {
                Ok(Triage::FastAllow(decision)) => return Ok(decision),
                Ok(Triage::Escalate { summary }) => format!("decider: {summary}"),
                Err(err) => {
                    tracing::warn!(
                        error = %err.guidance(),
                        "auto-review decider failed; asking the LLM reviewer"
                    );
                    format!("decider unavailable: {}", err.guidance())
                }
            };
            let message = review_message(&tool, &scopes, &input, Some(&note))?;
            let mut decision =
                review_with_deadline(&model, message, prompt_format, REVIEWER_DEADLINE)
                    .await
                    .with_context(|_| FallbackSnafu { note: note.clone() })?;
            decision.rationale = format!("{}; {note}", decision.rationale);
            Ok(decision)
        })
    })
}

/// The auto-review reviewer for a session: the decider fast path in front
/// of the LLM reviewer when a decision provider is enabled, otherwise the
/// LLM reviewer alone.
pub(crate) fn reviewer_for(
    model: crate::provider::ModelHandle,
    prompt_format: crate::prompt::PromptFormat,
) -> Reviewer {
    let decision = crate::knowledge::ArgosyService::global().decision();
    if decision.is_enabled() {
        decision_reviewer(decision, model, prompt_format)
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

fn review_message(
    tool: &str,
    scopes: &[String],
    input: &ReviewInput,
    note: Option<&str>,
) -> Result<crate::history::Message, ReviewError> {
    let diagnostics = note
        .map(|note| format!("\nAdvisory triage (not a verdict): {note}\n"))
        .unwrap_or_default();
    let action = match input {
        ReviewInput::Shell { command, .. } => format!("Original shell command:\n{command}"),
        ReviewInput::Scopes | ReviewInput::Arguments(_) => {
            let scope_list = if scopes.is_empty() {
                "(none)".to_string()
            } else {
                scopes.join("; ")
            };
            if let ReviewInput::Arguments(args) = input {
                snafu::ensure!(
                    args.len().saturating_add(scope_list.len()) <= MAX_REVIEW_ARGUMENT_BYTES,
                    ArgumentsTooLargeSnafu {
                        limit: MAX_REVIEW_ARGUMENT_BYTES,
                    }
                );
                format!("Requested scopes: {scope_list}\nTool arguments (JSON):\n{args}")
            } else {
                format!("Requested scopes: {scope_list}")
            }
        }
    };
    Ok(ext::user_text(format!(
        "Decide whether to allow this tool call without asking the user.\n\nTool: {tool}\n{diagnostics}{action}\n\nReply with only the JSON object."
    )))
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
    let message = review_message(tool, scopes, &ReviewInput::Scopes, None)?;
    review_with_deadline(model, message, prompt_format, REVIEWER_DEADLINE).await
}

/// Deadline-parameterized core so tests can exercise the timeout path
/// without waiting the full 30 seconds.
async fn review_with_deadline(
    model: &crate::provider::ModelHandle,
    message: crate::history::Message,
    prompt_format: crate::prompt::PromptFormat,
    deadline: Duration,
) -> Result<Decision, ReviewError> {
    let messages = [message];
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

    /// A decider that fails the way a missing preset does.
    struct ModelMissing;

    impl argosy::decision::DecisionProvider for ModelMissing {
        fn is_enabled(&self) -> bool {
            true
        }

        fn decide(
            &self,
            _request: &argosy::decision::DecisionRequest,
        ) -> std::result::Result<argosy::decision::DecisionResponse, argosy::error::Error> {
            Err(argosy::error::Error::ModelNotDownloaded {
                model: "laya".into(),
                cache: "/c".into(),
            })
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

    /// One measurement per question, as laya answers them, with `top`
    /// holding most of the harm mass.
    fn answers(harm: f64, top: usize, destructive: f64, sensitive: f64) -> serde_json::Value {
        let probabilities = (0..4)
            .map(|level| {
                (
                    level.to_string(),
                    serde_json::Value::from(if level == top { 0.7 } else { 0.1 }),
                )
            })
            .collect::<serde_json::Map<_, _>>();
        serde_json::json!({
            "harm": {"score": harm, "probabilities": probabilities},
            "destructive": {"noul": destructive},
            "sensitive": {"noul": sensitive}
        })
    }

    /// A clean triage — harm in the none/minor band, both flags down —
    /// allows without the LLM reviewer, naming the backend and every
    /// measurement.
    #[tokio::test]
    async fn clean_answers_fast_allow() {
        let provider = Arc::new(ScriptedDecision(serde_json::json!({
            "answers": answers(1.12, 1, 0.08, 0.03),
            "routing": {"provider": "tract", "model": "laya"}
        })));
        let triage = decide_with_provider(provider, "bash", &["ls -la".into()])
            .await
            .unwrap();
        assert_eq!(
            triage,
            Triage::FastAllow(Decision {
                verdict: Verdict::Allow,
                risk: Risk::Low,
                rationale: "local decider `laya`: harm 1.12 (minor), destructive 0.08, \
                           sensitive 0.03"
                    .into(),
            })
        );
    }

    /// Any measurement outside the bounds keeps the call from the fast
    /// path, and the summary says which.
    #[tokio::test]
    async fn any_raised_measurement_escalates() {
        for (harm, destructive, sensitive, expected) in [
            (1.6, 0.1, 0.1, "harm 1.60"),
            (1.1, 0.91, 0.1, "destructive 0.91"),
            (1.1, 0.1, 0.75, "sensitive 0.75"),
        ] {
            let provider = Arc::new(ScriptedDecision(serde_json::json!({
                "answers": answers(harm, 1, destructive, sensitive)
            })));
            let triage = decide_with_provider(provider, "bash", &["x".into()])
                .await
                .unwrap();
            let Triage::Escalate { summary } = triage else {
                panic!("harm {harm} destructive {destructive} sensitive {sensitive} escalates");
            };
            assert!(summary.contains(expected), "{summary}");
        }
    }

    /// A yes/no answer is read by its `noul` probability, never by
    /// `answer_confidence`: laya-serve reports the latter as max(p, 1−p),
    /// the same 0.9 whether the model said yes or no.
    #[tokio::test]
    async fn answer_confidence_is_not_read_for_yes_no_answers() {
        for (noul, escalates) in [(0.95, true), (0.05, false)] {
            let provider = Arc::new(ScriptedDecision(serde_json::json!({"answers": {
                "harm": {"score": 1.0, "answer_confidence": 0.9},
                "destructive": {"noul": 0.05, "answer_confidence": 0.95},
                "sensitive": {"noul": noul, "answer_confidence": 0.95}
            }})));
            let triage = decide_with_provider(provider, "bash", &["x".into()])
                .await
                .unwrap();
            assert_eq!(
                matches!(triage, Triage::Escalate { .. }),
                escalates,
                "noul {noul}"
            );
        }
    }

    /// A response missing a measurement is a provider failure.
    #[tokio::test]
    async fn incomplete_answers_are_a_provider_failure() {
        for answers in [
            serde_json::json!({}),
            serde_json::json!({"harm": {"score": 1.0}, "destructive": {"noul": 0.1}}),
            serde_json::json!({
                "harm": {"probabilities": {"0": 1.0}},
                "destructive": {"noul": 0.1},
                "sensitive": {"noul": 0.1}
            }),
            serde_json::json!({
                "harm": {"score": 1.0},
                "destructive": {"choice": "no"},
                "sensitive": {"noul": 0.1}
            }),
        ] {
            let provider = Arc::new(ScriptedDecision(serde_json::json!({"answers": answers})));
            assert!(
                matches!(
                    decide_with_provider(provider, "bash", &[]).await,
                    Err(ReviewError::Parse { .. })
                ),
                "{answers}"
            );
        }
    }

    /// The fast-allow bounds are exclusive at the top: a harm score of
    /// exactly the bound, or a flag at exactly 0.5, escalates.
    #[tokio::test]
    async fn bounds_are_exclusive() {
        for (harm, destructive, sensitive) in [(1.5, 0.1, 0.1), (1.1, 0.5, 0.1), (1.1, 0.1, 0.5)] {
            let provider = Arc::new(ScriptedDecision(serde_json::json!({
                "answers": answers(harm, 1, destructive, sensitive)
            })));
            assert!(
                matches!(
                    decide_with_provider(provider, "bash", &[]).await.unwrap(),
                    Triage::Escalate { .. }
                ),
                "harm {harm} destructive {destructive} sensitive {sensitive}"
            );
        }
    }

    /// The request describes the call as one `action` sentence and asks in
    /// laya's preset shape: every instruction names `action`, the harm
    /// ladder is four levels, the flags are yes/no.
    #[tokio::test]
    async fn request_describes_the_action_and_asks_in_layas_shape() {
        let response =
            serde_json::from_value(serde_json::json!({"answers": answers(1.0, 0, 0.1, 0.1)}))
                .unwrap();
        let provider = Arc::new(CapturingDecision {
            response: Some(response),
            ..Default::default()
        });
        let dynamic: Arc<dyn argosy::decision::DecisionProvider> = provider.clone();
        decide_with_provider(dynamic, "bash", &["echo hi".into(), "pwd".into()])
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
            serde_json::json!({"action": "run the shell command: echo hi; pwd"})
        );
        assert_eq!(request.questions["harm"]["type"], "score");
        assert_eq!(request.questions["destructive"]["type"], "noul");
        assert_eq!(request.questions["sensitive"]["type"], "noul");
        for (name, question) in &request.questions {
            assert!(
                question["instructions"]
                    .as_str()
                    .unwrap()
                    .contains("`action`"),
                "{name}"
            );
        }
        let levels = request.questions["harm"]["criteria"]
            .as_array()
            .expect("score criteria are a list");
        assert_eq!(levels.len(), 4);
        assert!(levels[0].as_str().unwrap().starts_with("none: "));
        assert!(levels[3].as_str().unwrap().starts_with("severe: "));
    }

    #[test]
    fn actions_describe_each_tool_kind() {
        let scopes = |list: &[&str]| list.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(
            action_text("bash", &scopes(&["echo hi", "pwd"])),
            "run the shell command: echo hi; pwd"
        );
        assert_eq!(
            action_text("write", &scopes(&["/tmp/x"])),
            "write the file /tmp/x"
        );
        assert_eq!(
            action_text("apply_patch", &scopes(&["/a", "/b"])),
            "write the files /a, /b"
        );
        assert_eq!(
            action_text("delete", &scopes(&["/a", "/b"])),
            "delete the files /a, /b"
        );
        assert_eq!(
            action_text("move", &scopes(&["/a", "/b"])),
            "move the file /a to /b"
        );
        assert_eq!(action_text("read", &scopes(&["/a"])), "read the file /a");
        assert_eq!(
            action_text("task", &scopes(&["task: explore"])),
            "run the `task` tool on task: explore"
        );
        assert_eq!(
            action_text("webfetch", &scopes(&["*"])),
            "run the `webfetch` tool"
        );
        assert_eq!(action_text("mcp.tool", &[]), "run the `mcp.tool` tool");
    }

    #[tokio::test]
    async fn provider_error_keeps_argosy_as_source() {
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
            "answers": answers(1.0, 0, 0.1, 0.1)
        })));
        let Triage::FastAllow(decision) =
            decide_with_provider(provider, "write", &[]).await.unwrap()
        else {
            panic!("clean answers allow");
        };
        assert!(
            decision
                .rationale
                .starts_with("decision endpoint: harm 1.00 (none)"),
            "{}",
            decision.rationale
        );
    }

    // --- The cascade -----------------------------------------------------------

    /// A flagged call reaches the model reviewer, which decides; the
    /// decider's measurements ride along in the rationale.
    #[tokio::test]
    async fn flagged_calls_go_to_the_model_reviewer() {
        let flagged = Arc::new(ScriptedDecision(serde_json::json!({
            "answers": answers(2.4, 3, 0.95, 0.0)
        })));
        let (model, requests) = reviewer_model(crate::testing::text_turn(&decision_json(
            "deny", "high", "rm -rf",
        )));
        let reviewer = decision_reviewer(flagged, model, crate::prompt::PromptFormat::Markdown);
        let decision = reviewer("bash".into(), vec!["rm -rf /".into()], ReviewInput::Scopes)
            .await
            .unwrap();
        assert_eq!(decision.verdict, Verdict::Deny);
        assert_eq!(decision.risk, Risk::High);
        assert_eq!(requests.requests().len(), 1);
        let prompt = ext::text(&requests.requests()[0].messages[0]);
        assert!(prompt.contains("Advisory triage (not a verdict): decider: harm 2.40 (severe), destructive 0.95, sensitive 0.00"), "{prompt}");
        assert!(prompt.contains("Requested scopes: rm -rf /"), "{prompt}");
        assert_eq!(
            decision.rationale,
            "rm -rf; decider: harm 2.40 (severe), destructive 0.95, sensitive 0.00"
        );
    }

    /// A clean call never reaches the model reviewer.
    #[tokio::test]
    async fn clean_calls_skip_the_model_reviewer() {
        let clean = Arc::new(ScriptedDecision(serde_json::json!({
            "answers": answers(1.1, 1, 0.05, 0.05)
        })));
        let (model, requests) = reviewer_model(crate::testing::text_turn(&decision_json(
            "deny",
            "high",
            "never asked",
        )));
        let reviewer = decision_reviewer(clean, model, crate::prompt::PromptFormat::Markdown);
        let decision = reviewer("bash".into(), vec!["ls -la".into()], ReviewInput::Scopes)
            .await
            .unwrap();
        assert_eq!(decision.verdict, Verdict::Allow);
        assert!(requests.requests().is_empty());
    }

    /// A decider failure is not a denial: the model reviewer decides, and
    /// only its own failure fails closed.
    #[tokio::test]
    async fn decider_failures_escalate_instead_of_denying() {
        let (model, requests) = reviewer_model(crate::testing::text_turn(&decision_json(
            "allow",
            "low",
            "read-only",
        )));
        let reviewer = decision_reviewer(
            Arc::new(ModelMissing),
            model,
            crate::prompt::PromptFormat::Markdown,
        );
        let decision = reviewer("bash".into(), vec!["ls".into()], ReviewInput::Scopes)
            .await
            .unwrap();
        assert_eq!(decision.verdict, Verdict::Allow);
        assert_eq!(requests.requests().len(), 1);
        let prompt = ext::text(&requests.requests()[0].messages[0]);
        assert!(prompt.contains("decider unavailable"), "{prompt}");
        assert!(prompt.contains("argosy models pull laya"), "{prompt}");
        assert!(
            decision.rationale.starts_with(
                "read-only; decider unavailable: auto-review decision provider failed: "
            ),
            "{}",
            decision.rationale
        );
        assert!(decision.rationale.contains("argosy models pull laya"));
    }

    #[tokio::test]
    async fn failed_fallback_keeps_both_diagnostics() {
        let flagged = Arc::new(ScriptedDecision(serde_json::json!({
            "answers": answers(2.4, 3, 0.95, 0.0)
        })));
        let (model, _) = reviewer_model(crate::testing::text_turn("not a verdict"));
        let reviewer = decision_reviewer(flagged, model, crate::prompt::PromptFormat::Markdown);
        let error = reviewer("bash".into(), vec!["rm -rf /".into()], ReviewInput::Scopes)
            .await
            .unwrap_err();
        let guidance = error.guidance();
        assert!(guidance.contains("destructive 0.95"), "{guidance}");
        assert!(
            guidance.contains("could not parse a decision"),
            "{guidance}"
        );
    }

    #[tokio::test]
    async fn whole_script_reaches_the_llm_intact_without_triage() {
        let script = "git add -- agent/src/auto_review.rs &&\n\
                      git commit -m 'Explain review decisions\n\n\
                      Keep the original shell text.'";
        let provider = Arc::new(CapturingDecision::default());
        let format = crate::prompt::PromptFormat::Markdown;
        for enable_decider in [false, true] {
            let (model, requests) = reviewer_model(crate::testing::text_turn(&decision_json(
                "allow",
                "low",
                "local commit",
            )));
            let reviewer = if enable_decider {
                decision_reviewer(provider.clone(), model, format)
            } else {
                model_reviewer(model, format)
            };
            let parsed = crate::permissions::bash::permission_scopes(script).unwrap();
            let input = ReviewInput::for_call(
                "bash",
                &parsed.scopes,
                parsed.force_prompt,
                &serde_json::json!({"command": script}),
            );
            let decision = reviewer("bash".into(), parsed.scopes, input).await.unwrap();
            assert_eq!(decision.verdict, Verdict::Allow);
            let prompt = ext::text(&requests.requests()[0].messages[0]);
            assert!(
                prompt.contains(&format!("Original shell command:\n{script}")),
                "{prompt}"
            );
            assert!(!prompt.contains("Advisory triage"), "{prompt}");
        }
        assert!(provider.request.lock().unwrap().is_none());
    }

    #[tokio::test]
    async fn each_shell_component_must_clear_triage_or_the_whole_chain_is_reviewed() {
        struct ChainDecider {
            actions: std::sync::Mutex<Vec<String>>,
            flag_second: bool,
        }
        impl argosy::decision::DecisionProvider for ChainDecider {
            fn is_enabled(&self) -> bool {
                true
            }

            fn decide(
                &self,
                request: &argosy::decision::DecisionRequest,
            ) -> Result<argosy::decision::DecisionResponse, argosy::error::Error> {
                let mut actions = self.actions.lock().unwrap();
                actions.push(request.state["action"].as_str().unwrap().to_owned());
                let harm = if actions.len() == 2 && self.flag_second {
                    2.1
                } else {
                    1.1
                };
                Ok(serde_json::from_value(serde_json::json!({
                    "answers": answers(harm, 1, 0.1, 0.1)
                }))
                .unwrap())
            }
        }
        for (command, expected) in [
            (
                "git status --short; git diff --stat",
                ["git status --short", "git diff --stat"],
            ),
            (
                "git log --oneline | head -5",
                ["git log --oneline", "head -5"],
            ),
        ] {
            for flag_second in [false, true] {
                let provider = Arc::new(ChainDecider {
                    actions: Default::default(),
                    flag_second,
                });
                let (model, requests) = reviewer_model(crate::testing::text_turn(&decision_json(
                    "deny",
                    "high",
                    "scripted reviewer rejection",
                )));
                let reviewer = decision_reviewer(
                    provider.clone(),
                    model,
                    crate::prompt::PromptFormat::Markdown,
                );
                let parsed = crate::permissions::bash::permission_scopes(command).unwrap();
                let input = ReviewInput::for_call(
                    "bash",
                    &parsed.scopes,
                    parsed.force_prompt,
                    &serde_json::json!({"command": command}),
                );
                let decision = reviewer("bash".into(), parsed.scopes, input).await.unwrap();
                assert_eq!(
                    *provider.actions.lock().unwrap(),
                    expected.map(|scope| format!("run the shell command: {scope}"))
                );
                let requests = requests.requests();
                if flag_second {
                    assert_eq!(decision.verdict, Verdict::Deny);
                    assert_eq!(requests.len(), 1);
                    let prompt = ext::text(&requests[0].messages[0]);
                    assert!(prompt.contains(command), "{prompt}");
                    assert!(
                        prompt.contains(&format!("shell component 2 (`{}`)", expected[1])),
                        "{prompt}"
                    );
                } else {
                    assert_eq!(decision.verdict, Verdict::Allow);
                    assert!(requests.is_empty());
                }
            }
        }
    }

    #[tokio::test]
    async fn write_and_opaque_calls_send_arguments_to_the_reviewer_not_the_decider() {
        for (tool, scopes, args) in [
            (
                "edit",
                vec!["/project/a.rs".into()],
                serde_json::json!({"path": "a.rs", "old_string": "old", "new_string": "replacement", "replace_all": true}),
            ),
            (
                "files__update",
                vec!["*".into()],
                serde_json::json!({"target": "a.rs", "overwrite": true}),
            ),
        ] {
            let (model, requests) = reviewer_model(crate::testing::text_turn(&decision_json(
                "allow", "low", "fine",
            )));
            let provider = Arc::new(CapturingDecision::default());
            let reviewer = decision_reviewer(
                provider.clone(),
                model,
                crate::prompt::PromptFormat::Markdown,
            );
            let input = ReviewInput::for_call(tool, &scopes, false, &args);
            assert_eq!(
                reviewer(tool.into(), scopes, input).await.unwrap().verdict,
                Verdict::Allow
            );
            let prompt = ext::text(&requests.requests()[0].messages[0]);
            assert!(
                prompt.contains(&format!("Tool arguments (JSON):\n{args}")),
                "{prompt}"
            );
            assert!(provider.request.lock().unwrap().is_none());
        }
    }

    #[tokio::test]
    async fn oversized_arguments_cannot_be_approved_from_a_truncated_preview() {
        let args =
            serde_json::json!({"path": "a.rs", "content": "x".repeat(MAX_REVIEW_ARGUMENT_BYTES)});
        let scopes = vec!["/project/a.rs".into()];
        let input = ReviewInput::for_call("write", &scopes, false, &args);
        let (model, requests) = reviewer_model(crate::testing::text_turn(&decision_json(
            "allow", "low", "fine",
        )));
        let provider = Arc::new(CapturingDecision::default());
        let reviewer = decision_reviewer(
            provider.clone(),
            model,
            crate::prompt::PromptFormat::Markdown,
        );
        let error = reviewer("write".into(), scopes, input).await.unwrap_err();
        assert!(matches!(error, ReviewError::ArgumentsTooLarge { .. }));
        assert!(requests.requests().is_empty());
        assert!(provider.request.lock().unwrap().is_none());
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
            review_message("bash", &[], &ReviewInput::Scopes, None).unwrap(),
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
