//! The `_craft/*` extension: craft-harness capabilities multiplexed on the
//! existing ACP v1 connection (see `docs/desktop-app-plan.md`).
//!
//! Requests travel client→harness, notifications harness→client. Non-craft
//! agents never implement them, so clients probe `_craft/capabilities`
//! before showing any extended surface. Method names and payloads here are
//! the wire contract; the client side mirrors them in `src/acp.rs`.

use agent_client_protocol::{
    Client as AcpClient, Error, ErrorCode, JsonRpcNotification, JsonRpcRequest, JsonRpcResponse,
    v1::{ConnectionTo, Responder},
};
use serde::{Deserialize, Serialize};

/// Wire version of the `_craft/*` extension, exchanged by `_craft/capabilities`.
pub const CRAFT_EXTENSION_VERSION: u32 = 1;

/// Surfaces this harness implements today. Each phase adds its surface when
/// its stub handler becomes real; clients show extended views per surface.
pub const CRAFT_SURFACES: &[&str] = &[];

// ---------------------------------------------------------------- handshake

/// The client advertises the extension version it speaks and the surfaces it
/// can render; the harness answers with its own version and the surfaces it
/// implements.
#[derive(Debug, Clone, Serialize, Deserialize, JsonRpcRequest)]
#[serde(rename_all = "camelCase")]
#[request(method = "_craft/capabilities", response = CraftCapabilitiesResponse)]
pub struct CraftCapabilitiesRequest {
    pub version: u32,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub surfaces: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonRpcResponse)]
#[serde(rename_all = "camelCase")]
pub struct CraftCapabilitiesResponse {
    pub version: u32,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub surfaces: Vec<String>,
}

impl CraftCapabilitiesResponse {
    pub fn new(version: u32, surfaces: &[&str]) -> Self {
        Self {
            version,
            surfaces: surfaces.iter().map(|surface| surface.to_string()).collect(),
        }
    }
}

// -------------------------------------------------------------------- tasks

/// One live subtask of the `task` tool, as listed by `_craft/tasks/list`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CraftTask {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<String>,
    pub prompt: String,
    pub status: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tools: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonRpcRequest)]
#[request(method = "_craft/tasks/list", response = CraftTasksListResponse)]
pub struct CraftTasksListRequest {}

#[derive(Debug, Clone, Serialize, Deserialize, JsonRpcResponse)]
pub struct CraftTasksListResponse {
    pub tasks: Vec<CraftTask>,
}

/// Subtask progress streamed during a turn. `event` is one of `spawned`,
/// `tool_started`, `tool_finished`, or `completed`.
///
/// The sending path lands with live subtask viewing (plan phase 1).
#[allow(dead_code)]
#[derive(Debug, Clone, Serialize, Deserialize, JsonRpcNotification)]
#[notification(method = "_craft/tasks/update")]
#[serde(rename_all = "camelCase")]
pub struct CraftTasksUpdate {
    pub task_id: String,
    pub event: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_name: Option<String>,
}

// -------------------------------------------------------------------- slash

/// One command of the `_craft/slash/list` table: builtin or custom
/// (`.craft/commands`), with its aliases and argument placeholders.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CraftSlashCommand {
    pub name: String,
    pub description: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub aliases: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub arguments: Vec<String>,
    pub custom: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonRpcRequest)]
#[request(method = "_craft/slash/list", response = CraftSlashListResponse)]
pub struct CraftSlashListRequest {}

#[derive(Debug, Clone, Serialize, Deserialize, JsonRpcResponse)]
pub struct CraftSlashListResponse {
    pub commands: Vec<CraftSlashCommand>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonRpcRequest)]
#[serde(rename_all = "camelCase")]
#[request(method = "_craft/slash/run", response = CraftSlashRunResponse)]
pub struct CraftSlashRunRequest {
    pub name: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub arguments: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonRpcResponse)]
pub struct CraftSlashRunResponse {
    pub output: String,
}

// ------------------------------------------------------------------- review

/// One review finding, mirroring the argosy review toolset's `report_finding`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CraftFinding {
    pub title: String,
    pub body: String,
    /// `P0`–`P3`, highest first.
    pub priority: String,
    pub confidence: f64,
    pub path: String,
    pub line_start: u32,
    pub line_end: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub suggestion: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonRpcRequest)]
#[serde(rename_all = "camelCase")]
#[request(method = "_craft/review/start", response = CraftReviewStartResponse)]
pub struct CraftReviewStartRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub paths: Vec<String>,
    #[serde(default)]
    pub background: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonRpcResponse)]
#[serde(rename_all = "camelCase")]
pub struct CraftReviewStartResponse {
    pub review_id: String,
}

/// Findings as they are reported, streamed per review.
///
/// The sending path lands with the review tab (plan phase 4).
#[allow(dead_code)]
#[derive(Debug, Clone, Serialize, Deserialize, JsonRpcNotification)]
#[notification(method = "_craft/review/findings")]
#[serde(rename_all = "camelCase")]
pub struct CraftReviewFindings {
    pub review_id: String,
    pub finding: CraftFinding,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonRpcRequest)]
#[serde(rename_all = "camelCase")]
#[request(method = "_craft/review/comment", response = CraftReviewCommentResponse)]
pub struct CraftReviewCommentRequest {
    pub review_id: String,
    /// `None` comments on the review scope rather than one finding.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finding_id: Option<String>,
    pub body: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonRpcResponse)]
pub struct CraftReviewCommentResponse {}

/// Replay contract: `_craft/review/subscribe` answers with the findings
/// reported so far; later updates stream as `_craft/review/findings`
/// notifications on the same connection, and a reconnect re-subscribes.
#[derive(Debug, Clone, Serialize, Deserialize, JsonRpcRequest)]
#[serde(rename_all = "camelCase")]
#[request(method = "_craft/review/subscribe", response = CraftReviewSubscribeResponse)]
pub struct CraftReviewSubscribeRequest {
    pub review_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonRpcResponse)]
pub struct CraftReviewSubscribeResponse {
    pub findings: Vec<CraftFinding>,
}

// ----------------------------------------------------------------- handlers

/// Answer with the harness's extension version and implemented surfaces.
pub async fn capabilities(
    _request: CraftCapabilitiesRequest,
    responder: Responder<CraftCapabilitiesResponse>,
    _connection: ConnectionTo<AcpClient>,
) -> std::result::Result<(), Error> {
    responder.respond(CraftCapabilitiesResponse::new(
        CRAFT_EXTENSION_VERSION,
        CRAFT_SURFACES,
    ))
}

fn unimplemented_error(method: &str) -> Error {
    Error::new(
        ErrorCode::METHOD_NOT_FOUND,
        format!("{method} is not implemented yet"),
    )
}

pub async fn tasks_list(
    _request: CraftTasksListRequest,
    responder: Responder<CraftTasksListResponse>,
    _connection: ConnectionTo<AcpClient>,
) -> std::result::Result<(), Error> {
    responder.respond_with_error(unimplemented_error("_craft/tasks/list"))
}

pub async fn slash_list(
    _request: CraftSlashListRequest,
    responder: Responder<CraftSlashListResponse>,
    _connection: ConnectionTo<AcpClient>,
) -> std::result::Result<(), Error> {
    responder.respond_with_error(unimplemented_error("_craft/slash/list"))
}

pub async fn slash_run(
    _request: CraftSlashRunRequest,
    responder: Responder<CraftSlashRunResponse>,
    _connection: ConnectionTo<AcpClient>,
) -> std::result::Result<(), Error> {
    responder.respond_with_error(unimplemented_error("_craft/slash/run"))
}

pub async fn review_start(
    _request: CraftReviewStartRequest,
    responder: Responder<CraftReviewStartResponse>,
    _connection: ConnectionTo<AcpClient>,
) -> std::result::Result<(), Error> {
    responder.respond_with_error(unimplemented_error("_craft/review/start"))
}

pub async fn review_comment(
    _request: CraftReviewCommentRequest,
    responder: Responder<CraftReviewCommentResponse>,
    _connection: ConnectionTo<AcpClient>,
) -> std::result::Result<(), Error> {
    responder.respond_with_error(unimplemented_error("_craft/review/comment"))
}

pub async fn review_subscribe(
    _request: CraftReviewSubscribeRequest,
    responder: Responder<CraftReviewSubscribeResponse>,
    _connection: ConnectionTo<AcpClient>,
) -> std::result::Result<(), Error> {
    responder.respond_with_error(unimplemented_error("_craft/review/subscribe"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent_client_protocol::{Agent, Channel, Client, on_receive_request};

    /// The full craft handler set, as `serve` registers it.
    fn test_agent(agent_channel: Channel) -> impl std::future::Future<Output = Result<(), Error>> {
        Agent
            .v1()
            .name("test-craft-agent")
            .on_receive_request(capabilities, on_receive_request!())
            .on_receive_request(tasks_list, on_receive_request!())
            .on_receive_request(slash_list, on_receive_request!())
            .on_receive_request(slash_run, on_receive_request!())
            .on_receive_request(review_start, on_receive_request!())
            .on_receive_request(review_comment, on_receive_request!())
            .on_receive_request(review_subscribe, on_receive_request!())
            .connect_to(agent_channel)
    }

    #[tokio::test]
    async fn capabilities_negotiate_over_the_wire() {
        let (agent_channel, client_channel) = Channel::duplex();
        let agent = tokio::spawn(test_agent(agent_channel));
        let outcome = Client
            .v1()
            .connect_with(client_channel, async |connection| {
                let capabilities = connection
                    .send_request(CraftCapabilitiesRequest {
                        version: CRAFT_EXTENSION_VERSION,
                        surfaces: vec!["tasks".to_string()],
                    })
                    .block_task()
                    .await?;
                assert_eq!(capabilities.version, CRAFT_EXTENSION_VERSION);
                assert!(
                    capabilities.surfaces.is_empty(),
                    "phase 0 implements no surfaces yet"
                );

                // Every stubbed surface reports unimplemented instead of
                // vanishing into a generic protocol error.
                let error = connection
                    .send_request(CraftTasksListRequest {})
                    .block_task()
                    .await
                    .expect_err("stubbed surfaces answer unimplemented");
                assert_eq!(error.code, ErrorCode::METHOD_NOT_FOUND);
                assert!(
                    error.message.contains("_craft/tasks/list"),
                    "unexpected message: {}",
                    error.message
                );
                Ok::<(), Error>(())
            })
            .await;
        assert!(outcome.is_ok(), "{outcome:?}");
        agent.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn agents_without_the_extension_answer_method_not_found() {
        let (agent_channel, client_channel) = Channel::duplex();
        let agent = tokio::spawn(Agent.v1().name("generic-agent").connect_to(agent_channel));
        let outcome = Client
            .v1()
            .connect_with(client_channel, async |connection| {
                let error = connection
                    .send_request(CraftCapabilitiesRequest {
                        version: CRAFT_EXTENSION_VERSION,
                        surfaces: vec![],
                    })
                    .block_task()
                    .await
                    .expect_err("generic agents do not implement _craft/capabilities");
                assert_eq!(error.code, ErrorCode::METHOD_NOT_FOUND);
                assert!(
                    !error.message.contains("not implemented"),
                    "absence must not look like a stub: {}",
                    error.message
                );
                Ok::<(), Error>(())
            })
            .await;
        assert!(outcome.is_ok(), "{outcome:?}");
        agent.await.unwrap().unwrap();
    }
}
