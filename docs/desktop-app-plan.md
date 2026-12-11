# CraftCode: craft-harness integration plan

**Status: phase 0 (extension skeleton) landed; the rest is planning.** Scope is the gpui desktop app (`CraftCode`, root crate),
which today is a generic ACP client (`src/acp.rs`, `src/config.rs`) and is being
specialized toward the craft harness, both locally and over SSH. The app keeps working
with any ACP client; the craft-specific capabilities land behind an opt-in extension
that degrades to absence (hidden views, read-only panels) for non-craft agents.

## Decisions (locked with the user)

1. **Transport**: craft-specific capabilities ride as `_craft/*` notifications/requests
   multiplexed on the existing ACP connection (stdio or SSH). No second server, no extra
   ports, no protocol version bump. Non-craft agents simply never see the extension.
2. **Generic ACP support**: kept. New surfaces appear only when the extension is
   detected (initialize capabilities or a `_craft/capabilities` handshake).
3. **Review trigger**: app-driven. The app starts and drives the review; the harness runs
   it in the background and streams findings (and user comments) back to the app.
4. **Review depth**: reuse the argosy review toolset (`start_review` / `review_diff` /
   `report_finding` / `review_findings`) in-process via the extension. The desktop Review
   tab renders the live findings set and adds user comments on top.

## Grounding (what exists today)

- Generic ACP client: `src/acp.rs` (connect/reconnect, permission/elicitation passthrough,
  `compose_prompt` with anchored comments as delimited text), SSH transport in
  `src/config.rs` (`TransportConfig::Ssh`, reconnect in `run_with_reconnect`).
- Workspace UI: `src/screens/workspace/*`; right-side panels (Comments + Changes) are a
  `ReviewTab` side panel (`src/app/mod.rs:46`, `overlays.rs`), plus `top_bar.rs`.
- Comments: `src/app/comments.rs`; persisted on the session; sent as prompt context
  (never anchored to history/diffs directly).
- Craft harness (agent/): native slash commands (`agent/src/tui/app/commands.rs`,
  dispatch via `run_slash`), task chats for subagents (`agent/src/tui/app/task_chats.rs`,
  `agent/src/subagent.rs`), and the argosy review toolset (`agent/src/tools/review.rs`,
  `agent/src/knowledge.rs` — `start_review`, `review_findings`, `report_finding` route
  to `argosy::codetools::review`).
- Argosy review tools are registered in-process in the harness; a desktop client cannot
  reach them over plain ACP today.

## Extension shape (`_craft/*`)

Protocol: JSON-RPC on the existing ACP connection, methods named `_craft/<surface>`.
Notifications from harness → app; requests from app → harness. Non-craft agents never
implement them, and the app probes capability via `initialize` + a `_craft/capabilities`
request before showing any extended surface.

Proposed messages:

| Direction | Method | Purpose |
|---|---|---|
| client→server | `_craft/capabilities` | Advertise extension version + supported surfaces |
| client→server | `_craft/tasks/list` | Current live subtasks (id, parent, prompt summary, status, tools) |
| harness→client | `_craft/tasks/update` | Tool start/finish for a subtask (live view) |
| client→server | `_craft/slash/list` | Command table (builtin + custom/namespaced + aliases + args) |
| client→server | `_craft/slash/run` | Run a command by slash name, args, and target session |
| client→server | `_craft/review/start` | Start a review (base/commit/paths/background) |
| harness→client | `_craft/review/findings` | Findings streamed as they are reported |
| client→server | `_craft/review/comment` | App-user comment on a finding or in the review scope |
| client→server | `_craft/review/subscribe` | Replay + live stream for a review id |

Transport detail: reuse the existing `Client::v1()` connect loop
(`src/acp.rs:run_connection`) — register handlers for the `_craft/` notifications and
add one `.on_receive_request` for the app→harness methods. The harness side adds the
symmetric handlers in `agent/src/acp/mod.rs` and routes to the existing subagent task
table, slash-command dispatcher, and argosy review tools.

## Phases

### Phase 0 — Extension skeleton (transport + handshake)

- [x] Define `_craft/` message types in `src/acp.rs` (client side) and in the harness
      (`agent/src/acp/extension.rs`), with a version constant. The harness holds the full
      contract; the client copy grows per phase alongside the first consumer.
- [x] App: send `_craft/capabilities` on connect; cache the result (`App.craft_extension`,
      re-probed on every reconnect); a `craft v<n>` top-bar badge and every extended view
      stay hidden when absent.
- [x] Harness: advertise capabilities; stub implementations returning "unimplemented".
- [x] Tests: extension negotiation on the wire, graceful absence for non-craft agents.
- Exit: connecting to `craft acp` (local + SSH) reports extension support; generic
  ACP agents still initialize cleanly.

### Phase 1 — Live subtask viewing

- [ ] Harness: extend the task-tool spawn path (`agent/src/subagent.rs`) to forward
      `task/spawn` / `task/tool_start` / `task/tool_finish` / `task/complete` events;
      the reviewer subagent (`tools/review.rs`) flows through the same path.
- [ ] App: `TasksView` (top-level or right-panel toggle) — live parent→child task graph
      with streaming tool-call progress; expand a subtask to open its chat (reuse
      messages rendering).
- [ ] SSH: same path over SSH (no special casing — extension rides the existing transport).
- Exit: spawning a `task` from the chat shows the child subtask live in the app; closing
  the parent does not block the child's progress view.

### Phase 2 — Slash-command parity

- [ ] Harness: expose the command table (builtins from `agent/src/tui/app/commands.rs`,
      custom `.craft/commands`, aliases) via `_craft/slash/list`.
- [ ] Harness: expose dispatch via `_craft/slash/run`. Reuse the TUI's `run_slash`
      dispatch semantics headlessly (either refactor the TUI dispatcher to be
      headless-callable or re-implement its side effects — this is the riskiest
      item; see Risks).
- [ ] App: command palette in the composer (completion copied from the CLI: builtins +
      custom + aliases), Enter invokes through the extension, never as a raw prompt.
- [ ] Exit: user can run every CLI slash command from the app with the same semantics.

### Phase 3 — Comments on chat history and code changes

- [ ] App data model: anchored comments —
  - history-anchored (message id + optional text fragment),
  - code-anchored (file + line/hunk + side),
  persisted on the session (next to `comments` in `src/persistence.rs`).
- [ ] UI: comment affordance on messages (add/edit/reply) and on diff lines in the
      Changes/Review tabs; drafts persisted like today.
- [ ] Harness delivery: comments ship as structured `_craft/comment` payloads alongside
      `_craft/slash/run`, not only as prompt-context blocks (keep `compose_prompt` as
      the fallback for generic agents).
- Exit: user can comment on any message and any diff line; comments persist across
  reloads and survive session switching; generic ACP clients still receive comments as
  prompt context.

### Phase 4 — Review tab (whole-app view) + argosy findings integration

- [ ] App: move Review out of the side panel into a full-window `Review` view
      (new `Screen` variant). Side-panel mode stays as a toggle.
- [ ] App → harness: `_craft/review/start` with scope (base/commit/paths), driven by
      the user (Host: "Start review" button + auto-start on session activate, opt-in).
- [ ] Harness: on review start, run the existing `start_review` path (deterministic
      pre-pass + reviewer subagent), stream findings through `_craft/review/findings`
      (each `report_finding` surfaces as an update, same dedup semantics).
- [ ] App: live findings list rendered in the Review tab (severity, file:line,
      confidence, citation, inline comment thread per finding).
- [ ] User comments on top: `_craft/review/comment` adds a comment to the findings
      list as a first-class thread; a finding thread can be resolved/hidden by the user.
- [ ] Exit: start a review from the app; harness posts findings live over SSH; the user
      comments/threads on any finding; findings and comments persist per review and
      across reconnects.

## Sequencing

Phase 0 → Phase 4 (Phases 1–3 are independent once 0 lands) → Phase 2 in parallel with
Phase 1 (both extend the harness's command/task dispatch). Comments (Phase 3) can land
as client-side-only first and gain harness delivery later with the extension.

A reasonable first milestone is **Phase 0 + 4** (Review tab): it exercises the whole
extension pipeline and is the highest-value/most-visible piece. Then Phase 1 (tasks),
Phase 2 (slash), Phase 3 (comments).

## Risks and open questions

1. **Slash dispatch refactor**: `run_slash` is TUI-dispatch-shaped. The cleanest path is
   a shared headless dispatcher used by both TUI and ACP; the risk is churn in the TUI.
   Fallback: re-implement the handful of agent-side effects (compact, clear, theme,
   sessions, MCP listing) as extension-only commands with documented semantics.
2. **Subtask fidelity**: the harness's `task_chats` view is a UI for subagent chats.
   Reusing it for a second client means extracting the stream model — the safest first
   slice is a read-only live progress view (ids, prompts, tool calls), with desktop
   chats only if it proves cheap.
3. **Review over SSH**: review needs the diff — the harness runs everything inside its
   session/process, so the app never needs local path access beyond the workspace;
   findings streamed back reference remote paths (same model as today's WorkspaceFile).
4. **Findings persistence**: argosy keeps `review_id` state; the app must decide whether
   findings persist client-side only or also as harness-side argosy concepts. Recommend
   harness-side (single source of truth), app mirrors via `_craft/review/findings`.
5. **Reconnect semantics**: SSH reconnect (`run_with_reconnect`) already resets the
   connection; the app must re-send `_craft/capabilities` and re-subscribe to the active
   review/task stream on reconnect. Phase 0 must pin down the replay contract.

## What is out of scope (for this plan)

- Changing the ACP v1 spec itself (the `_craft/*` layer rides alongside it).
- Non-craft agents gaining Tasks/Review/Slash UI (by design they won't).
- Mobile/tablet layouts, new themes, or desktop-only UI re-branding.
