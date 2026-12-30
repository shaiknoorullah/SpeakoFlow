# Claude Code relay in SpeakoFlow

The reference is softcery/claude-code-voice-relay (MIT), especially
`sessions.py`, `bridge.py`, `routes.py`, `terminal.py`, `prompts/system.md`,
`hooks/register.ts` and `tests/test_bridge.py`. The existing plugin is the client.
SpeakoFlow owns the server for as long as the setting is enabled.

This describes the relay as built. All Rust paths below are relative to
`src-tauri/src/` unless qualified. Line numbers in the news sections refer to
SpeakoFlow `0d8c8cb`, the upstream code the relay was added to.

| Code | Holds |
| --- | --- |
| `claude_relay/mod.rs` | Managed state, settings commands, the confirmation commands, events, lifecycle |
| `claude_relay/server.rs` | The loopback HTTP server the plugin talks to |
| `claude_relay/sessions.rs` | Linked sessions, their command queues, held launch tasks |
| `claude_relay/tools.rs` | The three tools, the confirmation gate, `terminal.rs` launching |
| `claude_relay/trust.rs` | What a turn has read that the user did not say |
| `claude_relay/confirm.rs` | The one pending confirmation and the spoken answers |
| `claude_relay/news.rs` | Claude Code news, context and narration claims |
| `assistant.rs`, `voice_conversation.rs` | Turn origins, taint tracking, spoken yes |
| `src/assistant/RelayConfirm.tsx` | The confirmation card and the list of calls |

No telemetry. With `claude_relay_enabled` false there is no listener, polling,
terminal, added tool or prompt change, no provenance is recorded and the model
request is the upstream one.

## Confirmation before work reaches Claude Code

`TurnOrigin` stops turns that news started. It does not cover a turn the user
started that also read other text. Those are tracked per turn.

**Taint.** A turn starts clean and can only become tainted (`trust::TurnTrust`).
It is tainted by selected text, attached images or files, meeting text, a
server-side web search (OpenRouter's setting, or a provider or model that
searches by itself, judged by name in `trust::searches_server_side`), a memory
block in the prompt, any relayed Claude Code note or answer added to the
question, a rolling summary that is not clean, and any history message sent
with the request that is not recorded as clean, carries an image, or contains a
selection or screenshot marker. Between tool rounds, `before_round` looks at
every tool name of the round before any of them runs, so a search and a send
written in the same round hold the send. Every tool other than the clock,
setting a reminder and the relay tools taints.

**Provenance.** While the relay is on, `ChatMessage.provenance` records `clean`,
`untrusted` or `claude_news` on each stored message and on the rolling summary.
A message with no record, such as one saved earlier, counts as untrusted, and
old conversations load unchanged. Spoken news is framed as data in every later
request, wherever it sits, including summaries and the input to a summary.
Memory distillation skips messages recorded as untrusted or news.

Claude Code answers are themselves untrusted, and a call requests each linked
session's history when it starts, so sends in such a call usually need
confirmation.

**The gate.** In a tainted turn `send_to_claude_code`, `stop_claude_code` with
`then` and `open_claude_session` with `task` queue nothing. They store the exact
text and target as a pending confirmation and return "needs confirmation". A
stop without `then` and an open without a task run at once. Bidirectional and
tag and control characters are removed from the stored text and runs of blank
lines are collapsed, so the card reads as what is sent. The text reaches the plugin as
`The operator says, through the voice link: ` followed by the text encoded as a
JSON string.

**Confirming.** At most one proposal waits (`confirm::Confirmations`). A new one
replaces it, and it expires after 120 seconds. It is dropped when the
conversation is replaced or cleared, the panel is hidden, the call ends, the
listener stops or the links are cleared. `claude_relay_confirm(id, task)` checks
the id and the exact text, then that the target is still the same link (a relink
gets a new queue) or, for an open, that the registry was not cleared and the
folder still resolves to itself. It queues the stored text under the same lock.

In a call, a spoken answer also works. It is matched in code on the user's own
transcript, never by the model: the whole utterance must be `yes`,
`yes send it`, `send it`, `yes confirm` or `confirm`, or for Cancel `no`,
`cancel`, `no cancel`, `dont send it` or `do not send it`. The utterance must
belong to a later turn of the call that made the proposal and must not overlap
the app's own voice or the second after it. Any other turn that runs first, a
typed message or a news narration included, leaves only the buttons, and so does
a task over 300 characters or 6 lines. The overlap is what which the webview reports in
`x-voice-over-playback`. A missing header counts as overlapping. The model has
no tool or argument that confirms anything.

**Showing it.** `claude-relay-confirm` carries the card (kind, target, exact
task, time left) or null. `assistant-relay-calls` lists the whole task and the
session of every relay call in a round, whether it ran or waits. Send is
disabled for a moment after the card changes, and until a task taller than the
card has been scrolled to its end. The card says when an open would continue the
folder's last conversation.

## Managed state and wire types

Signatures omit visibility, derives, private fields and function bodies. A method
without a return arrow returns `()`. `Shared` uses `std::sync`, times use
`std::time`, `Value` is serde_json, and `VoiceTicket` is the existing
`voice_conversation::VoiceTicket { session: u32, turn: u32 }`. The numeric call id
and the string Claude session id belong to different namespaces.

```rust
// mod.rs
enum ClaudeRelayState { Off, Listening, PortInUse, Error }
struct ClaudeRelaySession { name: String, running: bool, waiting: bool }
struct ClaudeRelayStatus {
    state: ClaudeRelayState, port: u16, detail: Option<String>,
    sessions: Vec<ClaudeRelaySession>,
}
type Shared = Arc<Mutex<RelayData>>;
struct RelayData {
    sessions: sessions::Sessions, news: news::News,
    confirm: confirm::Confirmations, progress_seconds: u32,
    /* private status fields */
}
impl RelayData {
    fn new(port: u16) -> Self
    fn listening(&self) -> bool
    fn status(&self) -> ClaudeRelayStatus
}
struct ClaudeRelay { shared: Shared, /* edit and lifecycle locks */ }
impl ClaudeRelay { fn new(port: u16) -> Self }
fn init(app: &AppHandle)
async fn shutdown(app: &AppHandle)
async fn apply_settings(app: &AppHandle)
fn emit_status(app: &AppHandle)
const STATUS_EVENT: &str = "claude-relay-status";
const CONFIRM_EVENT: &str = "claude-relay-confirm";
```

`lib.rs` manages one ClaudeRelay beside VoiceConversation. Call init after core
and panel setup. Serialize relay settings read/modify/write via the edits lock,
using `get_settings` and `write_settings` (`settings_store.json`). Release it before awaiting reconciliation.
Under the async lifecycle lock, reread settings. Keep a healthy same-port server,
otherwise stop and join the previous generation before starting another. Disabled
stops both tasks, closes queues and discards held commands and transient data.
A failed bind leaves no handle. Toggling off and on retries, without probing,
stopping or killing the owner. Surface `AddrInUse` as `PortInUse`, other failures
as `Error` with sanitized detail. Reconcile an unexpected server exit only if
its generation still owns the handle. The news owner wires the server owner's
`claude_relay::shutdown(app)` into `lib.rs::release_before_exit` with a bounded
wait. Prevent later applies once exit begins. Shutdown takes the live handle
and calls stop without changing the saved preference.

Emit a full status payload on every visible change, including link, unlink, prune,
tool send/stop, running/waiting changes and settings reconciliation. No ids,
folders, credentials or news text in the event. State strings are exactly the
PascalCase variants above, detail is nullable, sessions include all linked rows.
Subscribe before reading the initial snapshot and ignore a late initial read after
a newer event. Setters also emit `assistant-settings-changed` to refresh the panel.
An accepted setting can still produce a status error.

### Commands

```rust
// mod.rs
fn claude_relay_status(app: AppHandle) -> ClaudeRelayStatus
async fn set_claude_relay_enabled(app: AppHandle, enabled: bool) -> Result<(), String>
async fn set_claude_relay_port(app: AppHandle, port: u16) -> Result<(), String>
async fn set_claude_relay_projects_dir(app: AppHandle, projects_dir: Option<String>) -> Result<(), String>
async fn set_claude_relay_terminal(app: AppHandle, terminal: Option<String>) -> Result<(), String>
async fn set_claude_relay_progress_seconds(app: AppHandle, seconds: u32) -> Result<(), String>
fn claude_relay_pending_confirm(app: AppHandle) -> Option<ConfirmView>
async fn claude_relay_confirm(app: AppHandle, id: u32, task: String) -> Result<(), String>
fn claude_relay_cancel_confirm(app: AppHandle, id: u32)

// news.rs
#[serde(tag = "kind")]
enum NewsClaim { Claimed { ticket: VoiceTicket }, Stale { turn: u32 }, Busy, Empty }
fn claude_relay_claim_news(app: AppHandle, session: u32, expected_turn: u32) -> NewsClaim
async fn claude_relay_run_news(app: AppHandle, session: u32, turn: u32) -> Result<(), String>
```

Specta exposes camelCase methods and arguments, including `projectsDir` and
`expectedTurn`. Omit the injected app. Status and claim resolve directly, for
example `{"kind":"Claimed","ticket":{"session":7,"turn":4}}` or
`{"kind":"Empty"}`. Setters and run use `Result<null, string>` wrappers.
Handle both error results and rejected promises. Raw Tauri invoke rejects on Err.

| AppSettings field | Default | Validation before save |
| --- | --- | --- |
| `claude_relay_enabled` | false | boolean |
| `claude_relay_port` | 7860 | integer 1024–65535 inclusive, u16 enforces the upper bound |
| `claude_relay_projects_dir` | null | string or null |
| `claude_relay_terminal` | null | string or null |
| `claude_relay_progress_seconds` | 30 | integer 10–300 inclusive |

The Assistant settings card shows the switch, port and status, session names
and activity, projects directory, terminal and interval. Use the serde defaults
also for absent optional binding fields. Never display the bearer token.

## Sessions and polling

```rust
// sessions.rs
enum CommandKind { Task, Abort, Context } // serde lowercase
const TASK: CommandKind = CommandKind::Task;
const ABORT: CommandKind = CommandKind::Abort;
const CONTEXT: CommandKind = CommandKind::Context;
struct Command { kind: CommandKind, text: String }
struct Session {
    id: String, name: String, folder: Option<PathBuf>, running: bool,
    waiting: bool, stopping: bool, restarting: bool, queue: Arc<CommandQueue>,
}
impl Session {
    fn live(&self) -> bool
    fn stale(&self) -> bool
    fn send(&self, kind: CommandKind, text: &str)
    fn history_wanted(&self) -> bool
    fn want_history(&self)
}
impl CommandQueue {
    async fn next(self: &Arc<Self>, wait: Duration) -> Option<Delivery>
}
impl Delivery {
    fn command(&self) -> &Command
    fn commit(self)
}
impl Sessions { // Default
    fn get(&self, id: &str) -> Option<&Session>
    fn get_mut(&mut self, id: &str) -> Option<&mut Session>
    fn link(&mut self, id: &str, name: &str, cwd: &str) -> (&mut Session, bool)
    fn unlink(&mut self, id: &str) -> bool
    fn hold_for_launch(&mut self, folder: &Path, text: String) -> Arc<()>
    fn finish_launch(&mut self, folder: &Path, ticket: &Arc<()>, success: bool) -> bool
    fn generation(&self) -> u64
    fn clear(&mut self) -> Vec<String>
    fn release(&mut self, id: &str)
    fn prune(&mut self) -> Vec<String>
    fn all(&self) -> Vec<&Session>
    fn live(&self) -> Vec<&Session>
    fn folders(&self) -> Vec<PathBuf>
    fn find(&mut self, name: &str) -> Result<&mut Session, String>
    fn unique(&self, name: &str) -> String
}
fn key(name: &str) -> String
```

- Preserve link order for display, lookup and diagnostics. Relinking an id only
  refreshes its poll clock and returns false for new. For new ids collapse
  whitespace, truncate to 40 characters, default to `session`, append ` 2`, ` 3`
  etc. on exact name collisions. Resolve nonempty cwd. Match spoken names by
  lowercasing and keeping Unicode alphanumerics. Find only live sessions.
  Use the only live session for an empty name, otherwise give the reference
  no-session, ambiguous or unknown-name explanation with names in order.
- `LIVE`, `STALE`, `HOLD` are Durations of 5, 90, 300 seconds respectively.
  A poll in flight is live. Otherwise live means elapsed < LIVE, stale means
  elapsed > STALE. Use monotonic time. Start the clock at link, refresh on
  every poll exit, including timeout and cancellation. Prune returns removed
  ids. Close their queues and refresh linked notes and status.
- Hold one already quoted task per resolved folder. For a new link, request
  history first if a call is live, then release by id. Consume a matching hold
  once and only send and mark running if age < HOLD. Expire abandoned holds.
- `/next` clones `session.queue` inside Shared and drops Shared before awaiting.
  A queue-local mutex protects poll count, last poll, FIFO, reservation and
  `history_wanted`. Deduplicate context requests until their delivery commits.
  Register the Notify waiter before checking state, then sleep with no mutex.
  Use a drop guard for poll bookkeeping. Reserve only the FIFO head. Dropping
  the future or uncommitted Delivery releases it and wakes another poll.
  Serialize from `command()`, keep the lease in the response body and commit
  when handing the data frame to HTTP. Cancellation before that point loses
  nothing. The unchanged plugin has no acknowledgement after handoff, so
  delivery across a later transport failure cannot be guaranteed. On unlink
  wake waiters and reject old queue identities even if the same id relinks.

## HTTP server

```rust
// server.rs
trait Host: Send + Sync {
    fn call_live(&self) -> bool
    fn show_panel(&self)
    fn open_call(&self)
    fn show_settings(&self)
    fn status_changed(&self)
}
struct RouterState { shared: Shared, host: Arc<dyn Host> }
enum StartError { PortInUse, Other(String) }
async fn start(state: RouterState, port: u16, token_path: PathBuf) -> Result<ServerHandle, StartError>
impl ServerHandle {
    fn port(&self) -> u16
    async fn stop(self)
}
```

Use axum 0.8 with defaults disabled and only http1, json and tokio. It uses
the existing hyper 1 stack. Use subtle 2 for constant-time byte comparison
and getrandom 0.3 for OS randomness. Tauri's runtime and existing Tokio
rt/net/sync/macros/time features suffice for asynchronous I/O, timers and
shutdown. No new runtime or explicit rt-multi-thread feature is needed.

Bind IPv4 `127.0.0.1` only. Tests use a fake Host, temporary token path and port
zero, reading the actual port from the handle. Never contact 7860 or read the
real token in tests. The handle owns serving and periodic prune tasks. Signal
shutdown to all polls with a persistent signal such as Tokio watch, stop
accepting, finish outstanding polls promptly, then join both tasks. Graceful
HTTP shutdown alone would wait for each poll. Avoid holding Shared over
I/O, callbacks or event emission.

### Request processing in order

1. Apply LocalOnly even to health. Require exactly `Host: 127.0.0.1:<port>`
   or `Host: localhost:<port>`. Origin must be absent or exactly `http://`
   plus either allowed host. Otherwise 403 plain text
   `expected a request from this computer`. No permissive CORS.
2. Except health require `Authorization: Bearer <token>`. Compare the complete
   value with `subtle::ConstantTimeEq`. Reuse the trimmed nonempty token in
   `~/.config/voice-relay/token`. If missing, create its directory and create
   exclusively at mode 0600 on Unix with 16 random bytes encoded as lowercase
   hex. Never replace an existing token or log it, headers or body. Fail
   closed on an unreadable or empty file. Bad or missing auth gives 401
   `{"detail":"authorization: expected 'Bearer <the token file>'"}`.
3. For Claude endpoints except health require nonempty `x-claude-session`.
   Missing gives 400 `{"detail":"x-claude-session: expected a Claude Code session id"}`.
   For next, progress, context, typed, waiting and answer, check membership
   before validating fields. Unknown gives 409
   `{"detail":"x-claude-session: expected a linked session"}`. Recheck identity
   after asynchronous body reads. Unlink is idempotent. Desktop needs no id.
4. Enforce `BODY_LIMIT` of 262144 bytes, including streamed bodies, returning
   413 on overflow. Parse raw bytes as JSON where indicated, independent of
   content type. Empty body means `{}`. Ignore extra keys. Use 400 JSON
   `{"detail":"..."}` for malformed JSON (`body: expected JSON`), non-object
   (`body: expected a JSON object, got TYPE`) and missing or non-string fields
   (`FIELD: expected a string, got TYPE`). Use Python type names `NoneType`,
   `bool`, `int`, `float`, `list`, `dict`, `str` as applicable. Avoid axum's
   default 415/422. Link parses the object before reading the id.

### Route contract

In the table, `s` is a JSON string, including the empty string. 202 and 204
have empty bodies. **Accepted** means 204 for a live call, 202 otherwise,
regardless of when audio will play. Only the plugin's unknown-session case
uses 409. The shared errors above apply to each indicated route.

| Method and path | Body | Success and side effects |
| --- | --- | --- |
| GET /claude/health | none | 200 `{"service":"voice-relay","problems":[]}` |
| POST /claude/link | `{"name":s,"cwd":s}`, cwd optional, defaults to `""` | 200 `{"name":s}` with assigned name. For new links update context and release any held task. |
| POST /claude/unlink | ignored | 204 even if already absent. Remove id and refresh linked names. |
| GET /claude/next | none | Wait up to `POLL` (25 s). 200 `{"kind":"task","text":s}`, `{"kind":"abort","text":""}` or `{"kind":"context","text":""}`. 204 on timeout or graceful shutdown. |
| POST /claude/progress | `{"line":s}` | Always 204 for linked id. Set running, clear waiting, coalesce progress. |
| POST /claude/context | `{"history":s}` | Accepted. History note only. |
| POST /claude/typed | `{"text":s}` | Accepted. Set running and store a typed note only. |
| POST /claude/waiting | `{"action":s}` | Accepted. Set waiting, drop this session's pending progress and queue approval notice. |
| POST /claude/answer | `{"answer":s}` | Accepted. Clear waiting and stale progress. Apply stop handling below. |
| GET /desktop/state | none | 200 `{"voice":true,"muted":false,"sessions":[{"name":"shop","running":true,"waiting":false}],"problems":0,"config":""}`. Voice is call liveness, sessions match status. |
| POST /desktop/open | `{"page":"client"}` or `{"page":"settings"}` | 204. Other strings give 400 `{"detail":"page: expected client or settings"}`. |
| POST /desktop/quit | ignored | 204. Unlink all, wake polls, clear held tasks and any confirmation, publish empty list. Leave the app and call running. |

Capture `stopped = stopping && answer == STOPPED` and the old restarting flag.
Clear both flags and set running to `stopped && restarting`. Suppress only that
expected stop acknowledgement, which bridge.py always accepts with 204.
An unsolicited abort is a normal answer. The literal STOPPED text is
`(The operator stopped this turn before it finished.)`.

For client, if live use `assistant::show_assistant_panel` (2499, 2953).
Otherwise request `assistant::open_assistant_call(app, None)` (2766–2777).
Suppress repeated opens only when the session header is present and a client
open was issued less than `REOPEN` (60 s) ago. Atomically update the monotonic
timestamp on actual opens, including manual ones. Settings calls
`crate::show_main_window`. The app replaces the Python browser, idle shutdown
and tray. No desktop mute route is required. Quit removes current links, and it
holds: the plugins of the other sessions relink on their own after a refused
poll, so a link from such a session that directly follows its poll is refused
with 409. A link with no poll before it, which is what `/voice-relay` sends, is
accepted. The session that asked is never held, and a new server forgets.

## Tools and terminal

```rust
// tools.rs
const SEND: &str = "send_to_claude_code";
const STOP: &str = "stop_claude_code";
const OPEN: &str = "open_claude_session";
enum TurnOrigin { User, ClaudeNews, Replay }
fn is_relay_tool(name: &str) -> bool
fn tool_definitions() -> Vec<Value>
fn prompt_section() -> &'static str
fn quote(text: &str) -> String
async fn execute(app: &AppHandle, origin: TurnOrigin, tainted: bool, name: &str, arguments: &str) -> String
fn describe(shared: &Shared, name: &str, arguments: &str) -> RelayCall
fn choose(name: &str, roots: &[PathBuf]) -> Result<PathBuf, String>
fn trusted(folder: &Path) -> bool
fn open_claude(folder: &Path, resume: bool, terminal: Option<&str>) -> Result<(), String>
```

Only a fresh User turn may issue a command. Check origin and current setting
again at dispatch, even for unsolicited tool calls. Parse the JSON string
strictly enough to reject wrong types and absent required fields. Read back
commits, pushes, deletes and changes outside the repository word for word
and wait for confirmation before sending, including tasks in stop/open.
That read-back is a prompt rule. The check that holds in code is the
confirmation gate above. Never present a relay message as confirmation.

| Function | Parameters | Result |
| --- | --- | --- |
| `send_to_claude_code` | required string text, optional string session | Find live target. Set running, send TASK. Return `sent to {name}`, appending `, Claude Code starts it after the current turn` when already running. |
| `stop_claude_code` | optional strings session and then | Set stopping, send ABORT with empty text. For nonblank then set restarting and running, enqueue TASK after ABORT. Return `abort sent to {name}` plus `, and the new instructions after it` for replacement. |
| `open_claude_session` | required string folder, optional string task, optional boolean resume | Choose folder, launch, hold nonblank task for the new link. Return `opened a new terminal with {what} in {folder}. It links in a few seconds as {folder}.` |

Every TASK including then and held work uses exactly
`The operator says, through the voice link: ` followed by the text as a JSON
string. Preserve the operator's
language and limits. Errors use `not sent: {reason}` or `not opened: {reason}`.
For open, what is `Claude Code` or `Claude Code and its last conversation`.
Append bridge.py's trust warning if needed and ` The task goes to it once it links.`
when held. Coordinate registration and spawn so an immediate link cannot beat
the hold. Roll back a failed launch's hold. Do blocking filesystem and process
work off the async executor. Do not hold Shared across it.

Use expanded projects directory plus parents of linked folders as roots.
List immediate visible subdirectories only, resolve, deduplicate and sort by
lowercase basename. Compare `sessions::key` for exact match, then nonempty
substring. Require one match, otherwise return terminal.py's reason and at most
20 names. Read `projects[path].hasTrustDialogAccepted` for the real path and
ancestors in `$CLAUDE_CONFIG_DIR/.claude.json` or `~/.claude.json`. Missing or
invalid means untrusted. Warn about screen confirmation, never grant trust.

Split configured terminal argv with quoting support, without expansions or a
shell evaluating that setting. Otherwise use terminal.py's Linux candidates
and flags in order. Append five separate arguments `["sh", "-c", SCRIPT, "sh", folder]`.
Select one of two constant scripts.

```sh
cd "$1" && VOICE_RELAY_LINK=1 exec claude
cd "$1" && VOICE_RELAY_LINK=1 exec claude --continue
```

This survives gnome-terminal's separate process, which may discard inherited
working directory and environment. No interpolation, even for quoted paths.
Never pass task text to a shell. Where no compatible launcher exists, report
a launch error. Test with a recording fake executable and hostile folder names.

## News storage and delivery

```rust
// news.rs
enum NewsKind { Answer, Progress, Waiting }
struct NewsItem { session_id: String, name: String, kind: NewsKind, text: String }
enum ContextNote {
    History { session_id: String, name: String, text: String },
    Typed { session_id: String, name: String, text: String },
    Linked { names: Vec<String> },
}
enum Retry { Superseded, Failed }
impl News { // Default
    fn delivered(&self) -> bool
    fn push(&mut self, item: NewsItem) -> bool
    fn note(&mut self, note: ContextNote) -> bool
    fn relayed_context(&self, question: &str) -> String
    fn linked_labels(&self) -> Vec<String>
    fn drop_for_session(&mut self, session_id: &str)
    fn has_claim(&self) -> bool
    fn claim(&mut self, ticket: VoiceTicket, now: Instant, interval: Duration) -> bool
    fn begin(&mut self, ticket: VoiceTicket, now: Instant) -> Option<Vec<NewsItem>>
    fn complete(&mut self, ticket: VoiceTicket, now: Instant)
    fn requeue(&mut self, ticket: VoiceTicket, reason: Retry, now: Instant)
    fn expire(&mut self, now: Instant)
    fn on_call_started(&mut self, session: u32)
    fn on_call_ended(&mut self, session: u32)
}
fn frame(text: &str) -> String
```

- `push` and `note` return `delivered()`, meaning a call is live at acceptance.
  Store the latest answer per Claude id even if false. Keep an independent
  pending flag so reading or speaking an answer does not remove the copy
  available for a later question. No live call means discard transient progress
  and approval speech. History, typed prompts and the current linked list
  replace context only. They never cause a turn.
- Use bounded in-memory storage. `MAX_SESSIONS = 16` recently updated ids,
  one history, typed prompt, answer and outstanding approval per id,
  `MAX_TEXT_CHARS = 24_000` characters each, `MAX_LINES = 32` pending progress
  lines total of `MAX_LINE_CHARS = 400` each. Bound ids and labels on input,
  cap the linked list too. Truncate on character boundaries, keep newest
  history and indicate omissions. Evict oldest inactive entries first.
  Bound assembled context to 24,000 characters or less for small models,
  prioritizing the relevant latest answer. Never cut through a frame.
- Give waiting and answers priority. Coalesce progress across sessions in
  receipt order, label each line and suppress duplicates. Only progress-only
  batches wait for the configured interval since last completed narration.
  First progress is eligible after quiet. Waiting or answer invalidates older
  progress for that id, subsequent progress clears obsolete waiting. An answer
  also clears waiting. `drop_for_session` invalidates transient items for one
  id on stop, unlink or prune. Preserve a final answer for the next call.
- Tag entries internally with increasing revisions. A claim reserves a
  snapshot, keeping it separate from subsequent arrivals. Invalidate stale
  reserved lines on answer, even before begin. Begin filters superseded
  revisions, keeping other sessions. If none survive, release and return None.
  After generation starts, never splice an answer into a prompt or cancel an
  unrelated turn. Finish the snapshot, discard obsolete lines on retry and
  speak the new answer next. Complete and requeue affect only matching ticket
  and revisions. An old completion cannot erase a newer answer.
- `relayed_context()` returns framed notes and latest answers. Linked session
  names are not part of it; reduced to plain labels, they go in the relay tools
  section of the system prompt. `frame` JSON-quotes the
  complete data, escaping literal angle brackets to Unicode escapes inside
  `<relay-data>…</relay-data>`. Names, history and typed text are untrusted too.
  No content can close the delimiter. Assemble fixed instructions outside.
  Frame raw news once. Never let the model choose its origin from this text.

## Trace of a news turn

### 1. Attach to the real call

In `voice_conversation.rs`, hook `assistant_conversation_start` (534–634)
after successful ticket creation (582–603) and conversation reset (617),
before returning. Under the voice session lock verify the same call is live,
then lock Shared. Call `news.on_call_started(ticket.session)`, update Linked
and run `want_history()` on each linked session. On a new link during a call
the server performs the same history request for that session. Record the
call id even if enabling later, without queuing anything while disabled.
On enable during a call retain that id, ask new links for history as normal.
No greeting or unsolicited model invocation.

Use `end_session` (457–503), precisely where the expected id matches and
`s.ticket.take()?` succeeds (461–467). Call `news.on_call_ended(ticket.session)`
there, with the same lock order. Ignore old end events. Release unstarted
claims, clear transient data and preserve undelivered answers. A running
turn settles separately once it knows whether text was recorded. Keep its
reservation distinct until then. The existing cancel, TTS stop, ended event,
distillation and reset stay in place. Explicit end (639), app-side end (453)
and panel destruction (assistant.rs 2974) converge here.

### 2. Let the webview establish quiet

`AssistantPanel.tsx` 512–533 passes settings and local speech callbacks to
`useVoiceConversation`. Add relay enabled to that callback snapshot. Refresh
on `assistant-settings-changed` (1000) and listen for status. Run one timer
only for an enabled, open, initialized call. Start after listener readiness,
backend start, dictation query and VAD setup (`useVoiceConversation.ts`
483–527, 623–668, 799–807). The open flag goes true even for setup and
failure. Require the actual current Session object, nonzero id and ready VAD.

Check roughly every 500 ms for 1.5 seconds continuously quiet using
`performance.now()`. Reset quiet on *transitions*, including brief activity
between ticks. Require all of the following on the same session.

- No hearing, outstanding VAD start, pending barge-in or discarded segment.
  Set a new flag immediately at `onSpeechStart` (741). Clear on misfire
  (770), speech end (781, before early returns) and `forgetSpeech` (167).
  `hearing` starts later in `confirmSpeech` (346). Keep the existing lead-in.
- No composition, dictation hold or mic transition. `CallBar.tsx` 307–337
  uses `setComposing` for a nonempty draft and sends via `voice.sendText`.
  Update the ref synchronously on editing and reset on send/exit/unmount so
  the effect cannot lag a claim. Preserve the empty-box voice behavior.
- No playback, both `turnDone` and `synthesisDone`, no pending audio decode.
  Count both remote enqueue promises (1057) and browser blob conversion and
  enqueue (1186–1199), decrement in finally. `ConversationAudio.enqueue`
  reports playing only after decoding. An end event can arrive first.
- Zero user operations in flight. Use a per-session counter incremented
  synchronously before `interrupt` (325–341), `submit` (365–416), `sendText`
  (870–909) and `switchConversation` (925–979), decremented in finally even
  on early return. Count nested work and the entire outer promise, including
  speaker changes in flight. `interrupt` sets both done flags true immediately,
  and `sendText` waits for its result before setting turnDone false.
  `s.onset` can outlive a completed promise and is unsuitable as this counter.
- No other news check or run outstanding. Keep a separate single-flight flag
  so the post-claim quiet check can ignore only its own request. A monotonic
  activity revision catches a misfire or draft that started and ended while
  awaiting a claim. Reset after a long scheduling gap and require fresh quiet.
  Background throttling is discouraged by assistant.rs 2384–2385 and the
  Web Lock at hook 530–540, but neither guarantees timer cadence. Delay news
  when suspended. Never substitute a backend timer that speaks on its own.

**Correction to ticket tracking.** Add `expectedTurn` to Session, initialized
from the start result at 638. The hook presently stores only the id and
initializes `s.ticket` to null. Interrupt and switch clear that audio ticket
(329, 938). Keep expectedTurn through those clears, updating from accepted
interrupt results, submitted tickets, Stale and Claimed. Switch IPC returns
unit and may fail before advancing. Resynchronize via Stale instead of guessing
a turn number. Never install a Stale result as an audio ticket.

### 3. Compare, reserve and install

When eligible, capture the Session identity, activity revision, expectedTurn
and a fresh `turns.current.next()` generation. VoiceTurnGate exposes next and
accepts, with no generation getter. Call
`commands.claudeRelayClaimNews(s.id, s.expectedTurn)`. No backend push starts
a turn. A status change can prompt a quiet check only.

Implement the atomic part in `voice_conversation.rs` where the fields are
private (Session and VoiceConversation at 47–75). The news command delegates
to a new `pub(crate) fn claim_news(app: &AppHandle, session: u32, expected_turn: u32) -> NewsClaim`.
Use the following order for every nested acquisition. Read the relay settings
from a cached snapshot in the managed state on this hot path. The server
owner updates it on every apply, including a same-port interval edit.

1. Try_lock processing. Never wait behind a user.
   Take the voice session mutex. Reject a missing or different call as Empty
   without disclosing another call's turn. For this call compare expected
   with current and return Stale with the current turn on mismatch. If
   processing was unavailable, still check for mismatch before returning Busy.
2. Check `AssistantConversation::is_busy` (assistant.rs 1327), dictation hold
   (voice_conversation.rs 360), and the matching call in Shared. Under Shared
   expire abandoned reservations and reject an existing reservation as Busy.
   Require `RelayData::listening()` on this same snapshot. Use `progress_seconds`,
   clamped to 10–300 for hand-edited settings. Do settings I/O outside locks.
3. Propose the next wrapping turn. If `News::claim` finds nothing eligible,
   return Empty without advancing. Otherwise assign that ticket under the
   **same** session lock, return Claimed, and release all guards. Do not
   compose `is_current` and `advance_turn` (99–122), which lock separately.
   Never cancel, stop TTS, clear carried speech, mark submitted, or hold
   processing across the webview round trip. Session locks precede Shared,
   which precedes individual queues. Never call Host or lock voice from Shared.
4. `CLAIM_TIMEOUT` is five seconds. Arm a backend one-shot calling
   `expire(Instant::now())`, also check on claim and begin. Only an unstarted
   reservation can expire. Release and requeue by ticket without rolling the
   turn backwards. A lost IPC response, webview crash or abandoned claim
   cannot block the queue. A running claim has a separate completion guard.

Empty and Busy leave the audio ticket untouched. For Stale adopt just the
turn of the same live call if the generation still matches, then restart
quiet. On Claimed recheck identity, generation, revision, elapsed quiet,
enabled, counters and every quiet condition. If invalid, skip run. The
reservation expires or an interrupt supersedes it. Never overwrite a newer
user ticket. Otherwise install `s.ticket = ticket`, `s.expectedTurn = ticket.turn`,
`s.turnDone = false`, `s.synthesisDone = true`, `s.epoch = null`, clear old
onset and refreshPhase **before** invoking
`commands.claudeRelayRunNews(ticket.session, ticket.turn)`. The first audio
event can precede the command response. Finish like sendText (887–906),
checking session, generation and ticket on both resolve and reject. Set only
turnDone on success. On failure show a recoverable turn error and preserve
any ongoing synthesis and playback. Always clear the matching flight flag.

### 4. Run once, with no user side effects

Delegate to a new `pub(crate) async fn run_news(app: AppHandle, ticket: VoiceTicket) -> Result<(), String>`
in voice_conversation.rs. Try processing again. Recheck enabled, matching call,
ticket, assistant availability and dictation. Under Shared require
`News::begin(ticket, now)` to accept the exact reservation once. Release
Shared before calling `VoiceConversation::claim(ticket)` (80–91). Only a
valid reservation may consume submitted. A duplicate while running or after
completion is a harmless no-op, never a reason to requeue the winner.
On contention leave the unstarted reservation to expire, so a duplicate
cannot take a running batch away from its owner. Recheck current
after claim, and use a guard that settles the exact running ticket on every
return or dropped future. Hold processing through the assistant run as audio
and text do (710–750 and 819–832). A user interrupt bypasses processing.
Avoid STT, `carry`, `with_carried` and `clear_carried`. Preserve fragments
for the user's next spoken turn.

**Origin and prompt.** Add an explicit TurnOrigin parameter to
`run_assistant_turn_inner` (assistant.rs 3892) and `run_text_tool` (3686).
Use User from `run_assistant_turn` (3873) and `run_conversation_turn` (3882),
Replay from `regenerate_last` (5115–5138). Add
`pub(crate) async fn run_news_turn(app: AppHandle, ticket: VoiceTicket, items: Vec<NewsItem>) -> NewsOutcome`
in assistant.rs with `pub(crate) enum NewsOutcome { Recorded, Superseded, Failed(String) }`.
Use ClaudeNews, Some(ticket), no files/images and no question count.
Keep non-news wrapper return types. Carry outcome explicitly through early
returns. The current unit return cannot tell success from a rejected turn.

- Retain current-ticket gates (3900–3909, 3960), busy swap, BusyReset,
  conversation epoch and begin_turn (3945–3963, 3013–3033). Busy is a
  snapshot at claim. Losing the actual swap at run is Superseded. Recheck
  ticket, enabled and cancellation before starting inference and speech,
  including after a slow local load (4424–4449). Never consume the pending
  selection (3918), start a screen capture, run the cat shortcut (3992),
  or use relay content to retrieve personal memory (4256).
- Skip the entire user insertion block (4116–4133) for ClaudeNews. No user
  bubble, stored user entry, `record_question`, `note_turn` or extra call
  count (insights.rs 161–165, voice_conversation.rs 430–438 and 469).
  Set `current_message_skip = 0` for news and 1 otherwise in both history
  calculations (4311–4328). Keep the normal spoken style and language.
- For ClaudeNews set web and screen false, skip meeting loading and every
  tool extension (4053–4106), set capabilities to None, disable provider
  search including any configured OpenRouter `:online` suffix (4109),
  omit tools_system_section, meeting guidance and web note (4175, 4233,
  4271). No clock, reminders, relay tools or tool retry promise. Use only
  `send_chat_stream` (4756–4777). No tools fallback (4401, 4856) and
  no dispatch of model-generated calls, including capture_screen (4661).
- Add a fixed instruction to report the supplied data in third person, give
  progress or an approval in one sentence and an answer in up to three, ask
  for screen approval without granting it. Put framed news in a **request-only**
  final user-role message (4370–4372) for provider compatibility. It has no
  authority to act. Include framed context and latest answers on subsequent
  enabled user turns so requests for the full text can be answered. Keep
  instructions outside the data. Never append raw notes to stored chat.
- `llm_client.rs` 128–140 folds the first system message into the first user
  for the built-in provider before enforcing alternation for all providers.
  Lines 434–459 and 500–525 remove empty plain assistant messages and merge
  adjacent plain same-role messages with a blank line. Consecutive assistant
  entries therefore work. **A leading assistant remains a problem** when
  news is first or history is truncated. For the provider copy only, fold
  leading assistant entries into clearly labelled framed prior context in
  the first user message, and combine system sections before built-in
  folding. Keep genuine assistant history unchanged in storage and display.
- For enabled User turns append `tools::tool_definitions()` alongside meeting
  definitions (4093–4098). Leave `build_assistant_tool_capabilities` (3392)
  and its tests unchanged. Include `prompt_section()` in the replaceable
  tools section (4271–4280), so fallback removes the offer too. Pass origin
  through the parallel text dispatch (4642–4648). In `run_text_tool` check
  `is_relay_tool` and delegate to `execute` only after rechecking eligibility.
  Replay never offers or executes these tools. Regeneration currently pops
  an assistant message before checking for a user (5119). Check the preceding
  user first so an assistant-only update cannot be silently removed.

### 5. Speak, record and settle

Use the existing speaker decision (assistant.rs 3979–3982) and
`SpeechPipeline::start_for_voice` (4471–4494). Only the running speech
pipeline allocates a new TTS epoch. `assistant_token_sink` (7056–7094)
filters reasoning, records partial text, feeds speech and emits display tokens.
`speech_stream.rs` 665–704 emits audio-begin with ticket and epoch, then
local begin/chunk/end (745–780) or remote synthesis (861, 948–965, 998–1006).
Remote audio checks epoch and ticket. Always finish the pipeline, including
error and cancellation paths (745, 804). In the hook, `current` (1014–1019)
requires the right ticket, speaker and no hearing. Keep epoch checks for
audio-begin, chunks and end (1022–1105). Local end feeds the splitter,
then `browserSink.finish` (1193) marks synthesis done. Playing changes via
ConversationAudio (501–506). The panel uses the existing local sink (512–518,
598–599), conversation snapshots, stream and transcript (780–811, 1339–1484).
There is no parallel voice player or synthetic user event.

**Delivery is determined by recorded assistant text.** Mark Recorded at the
actual nonempty assistant append in cancellation (4915–4948) or success
(4950–5003), guarded by the conversation epoch inside the history critical
section. Do not infer delivery from IPC success, HTTP status, busy, first
token timing, a history length difference or `SpeechPipeline::spoke`.
The provider error arm (5004–5020) currently discards partials. For news
record any nonempty filtered partial with INTERRUPTED_MARKER there too.
Preserve the partial in the running reservation as tokens are accepted,
before feeding speech, so a hang-up/reset that replaces history can still
settle a partially heard item without writing into the new chat. Keep that
record bounded and discard it on settlement. Empty or reasoning-only output
does not count. Emit and persist only the matching conversation snapshot.

Recorded calls complete, even when playback was interrupted or disabled.
With no recorded text, requeue Superseded if still relevant, or Failed for
provider/setup/empty output. On failure allow at most two retries after
5 and 30 seconds, then remove from automatic delivery while retaining the
latest answer for questions. Track attempts by revision across polls and
calls. No recursive run or repeated error on each tick. A later answer gets
its own budget. A user interruption never spends a provider retry.

### Races to test

| Interleaving | Required result |
| --- | --- |
| Interrupt before or after reservation | `assistant_conversation_interrupt` (661–675) advances under lock before cancel and stop. Earlier advance gives Stale, later advance makes run stale. No news claim ever calls `request_cancel` or `tts::stop_all`. |
| VAD start between claim and run | The early flag and activity revision block installation even on a later misfire. Confirmed speech advances the backend ticket. Otherwise expiry recovers the abandoned batch. If already running, confirmed speech still wins. |
| Speaking over playback | Preserve pending echo discrimination (hook 696–729, 756–796). Only sustained speech confirms. Interrupt silences locally, advances the gate and sends interruptedReply for playback or unfinished synthesis. Use the cancellation partial marker or `mark_last_reply_interrupted` (voice_conversation.rs 510–529) after generation. Avoid marking an unrelated previous answer if news produced none. |
| Text, stop or chat replacement | sendText and stopReply (870–919) invalidate the gate before awaiting. New/load/branch/discuss go through switchConversation (925–979), CallBar 1172–1189 or AssistantPanel 938–969. Rust `settle_call_for_switch` (838–852, callers 862, 891, 934, 970) advances and cancels. Count the whole operation including lookup before settle. Let Stale repair the cached turn after success or failure. Never append old output to the new epoch. |
| Mute, speaker or dictation | Mute (827–839) and applyHold (469–481, 1130–1139) close input only. Mute permits news. Hold defers new claims and runs, preserving a reply underway. Backend rechecks `dictation_holds_mic`. Speaker off (846–864, Rust 983–996) silences audio, finishes as text and confirms pending real speech. Suppress late audio for the silenced ticket even if speaker returns. |
| Late assistant-error | The payload (assistant.rs 1490–1510) lacks a ticket, and hook 1141–1156 can call recover (297–304), forcing both done flags true for a newer turn. Carry an optional originating ticket for call errors or return news failures via run. Ignore mismatches in both hook and panel (805–812). Untagged errors during a relay call are advisory only. Never reset a newer stream or release its gates. Remote TTS errors (speech_stream.rs 983–1006) still have a ticketed audio-end. |
| End, reload, hidden panel | End/release (248–279), ended/hidden/quick-ask (1108–1127), pagehide/unmount (1175–1183), panel hide (1144–1149) invalidate both gates and clear timers. Pagehide IPC may be lost. Add a panel-only page-load-start hook in `build_assistant_panel` (2367–2407) to end the old session by captured id on reload, and cover window destruction. Preserve existing Windows load handling. Never end a replacement call on a late event. A delayed timer merely defers delivery. |
| Claim without run, duplicate run, newer answer | Exercise expiry, old ticket after expiry, duplicate before and after completion, superseded single-session progress and a mixed batch. Validate both lease identity and submitted ticket. Keep other sessions' progress. |
| Disabled during a turn | Stop new pulls immediately and invalidate pending claims. Deny further tool calls on dispatch. Let an already running reply drain through normal ticket checks and settle once. Suppress further news or retries while off. Keep no stale task for a new listener. Do not cancel an unrelated user reply. |

Backend tests should use injected time and fake hosts/providers, including a
cancelled poll, shutdown with a waiting poll, occupied ephemeral port and
token reuse/permissions. UI tests should use fake clocks, deferred IPC,
both audio routes and old events. Include first-turn news, consecutive
assistant messages, a provider rejecting tools, replay, and a forged delimiter.
