//! The Codex protocol through its public entry. What the driver writes is
//! checked against the stable schema Codex 0.179.0 generates; what Codex
//! writes is decoded, from a transcript of a real app-server and from
//! samples of that schema with what Codex may add.
//!
//! `transcript.jsonl` is everything but repeats of what `codex app-server`
//! 0.179.0 wrote to a client that declared no `experimentalApi`, run in a
//! scratch `CODEX_HOME` without a login, so the turn failed on
//! authentication. The client's requests are not in it; by id they were:
//! 1 `initialize`, 2 `thread/start`, 3 a `turn/start` with a granular
//! approval policy, 4 a `turn/start` with `clientUserMessageId`
//! `probe-attempt-1`, 5 `thread/read` with turns, 6 `thread/turns/list`,
//! 7 a `turn/interrupt` of no turn, 8 an unknown method. Paths, the host
//! name, the installation id and the API's request ids are replaced, and
//! the list of methods in the last error is cut short.
use super::*;

const SCHEMA: &str = include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/codex-0.179.0/schema.json"));
const TRANSCRIPT: &str =
    include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/codex-0.179.0/transcript.jsonl"));

const THREAD: &str = "01a2a83c-c9ac-7821-95ad-b3fc605e6a18";
const TURN: &str = "01a2a83c-c9b4-77d2-b3de-2edece747c40";
const PROJECT: &str = "/Users/owner/project";

#[derive(Clone, Copy)]
enum Reading {
    /// What the driver sends: only keys the stable definition names (the
    /// generated schema lets any other key through, so an experimental
    /// field would pass), and nothing that leads to a definition the
    /// fixture left out.
    Sent,
    /// What Codex sends: other keys pass, and what the fixture left out
    /// matches anything.
    Received,
}

/// How `value` breaks the stable definition `name` (`v2/TurnStartParams`);
/// empty when it conforms.
fn violations(name: &str, value: &Value, reading: Reading) -> Vec<String> {
    let schema: Value = serde_json::from_str(SCHEMA).unwrap();
    let defined = &schema["definitions"];
    assert!(lookup(defined, name).is_some(), "the fixture has no {name}");
    let mut definitions = defined.clone();
    tighten(&mut definitions, defined, reading);
    let root = json!({
        "$schema": "http://json-schema.org/draft-07/schema#",
        "definitions": definitions,
        "allOf": [{"$ref": format!("#/definitions/{name}")}],
    });
    let validator = jsonschema::validator_for(&root).unwrap();
    validator.iter_errors(value).map(|e| format!("{}: {e}", e.instance_path())).collect()
}

fn lookup<'a>(definitions: &'a Value, name: &str) -> Option<&'a Value> {
    name.split('/').try_fold(definitions, |at, key| at.get(key))
}

/// Applies `reading` to every subschema: a reference to a left-out
/// definition becomes `false` (sent) or `true` (received), and a sent object
/// that lists its properties admits no others.
fn tighten(node: &mut Value, defined: &Value, reading: Reading) {
    if let Some(target) = node.get("$ref").and_then(Value::as_str) {
        if lookup(defined, target.strip_prefix("#/definitions/").unwrap()).is_none() {
            *node = Value::Bool(matches!(reading, Reading::Received));
            return;
        }
    }
    match node {
        Value::Object(map) => {
            if matches!(reading, Reading::Sent) && map.contains_key("properties") && !map.contains_key("additionalProperties") {
                map.insert("additionalProperties".into(), false.into());
            }
            map.values_mut().for_each(|v| tighten(v, defined, reading));
        }
        Value::Array(items) => items.iter_mut().for_each(|v| tighten(v, defined, reading)),
        _ => {}
    }
}

pub(in crate::harness::drivers::codex) fn sent(name: &str, value: &Value) {
    let errors = violations(name, value, Reading::Sent);
    assert!(errors.is_empty(), "{name} does not take {value}: {errors:?}");
}

fn received(name: &str, value: &Value) {
    let errors = violations(name, value, Reading::Received);
    assert!(errors.is_empty(), "{value} is not a {name}: {errors:?}");
}

/// The params of `call`, after checking that the request line holds only
/// its id, its method and them.
fn params_of<C: Call>(call: &C) -> Value {
    let line = request(7, call).unwrap();
    let keys: Vec<&str> = line.as_object().unwrap().keys().map(String::as_str).collect();
    assert_eq!((keys, &line["id"], line["method"].as_str()), (vec!["id", "method", "params"], &json!(7), Some(C::METHOD)));
    line["params"].clone()
}

/// The result of an answer to request 3.
fn result_of(line: Value) -> Value {
    assert_eq!(line.as_object().unwrap().len(), 2, "{line}");
    assert_eq!(line["id"], 3);
    line["result"].clone()
}

fn decode(line: Value) -> Incoming {
    Incoming::decode(line).unwrap()
}

/// The rows of design §3.6: the permissions of a turn in each mode MiuMiu
/// runs Codex in, and how `turn/start` carries them.
fn mode_rows() -> [(&'static str, TurnPolicy, Value); 5] {
    let read_only = SandboxPolicy::ReadOnly { network_access: false };
    let workspace = SandboxPolicy::WorkspaceWrite { writable_roots: vec![PROJECT.into()], network_access: false };
    let policy = |approval_policy, approvals_reviewer, sandbox_policy| TurnPolicy { approval_policy, approvals_reviewer, sandbox_policy };
    let read_only_wire = json!({"type": "readOnly", "networkAccess": false});
    let workspace_wire = json!({"type": "workspaceWrite", "writableRoots": [PROJECT], "networkAccess": false});
    [
        (
            "plan",
            policy(AskForApproval::Never, ApprovalsReviewer::User, read_only.clone()),
            json!({"approvalPolicy": "never", "approvalsReviewer": "user", "sandboxPolicy": read_only_wire}),
        ),
        (
            "approval-required",
            policy(AskForApproval::Untrusted, ApprovalsReviewer::User, read_only),
            json!({"approvalPolicy": "untrusted", "approvalsReviewer": "user", "sandboxPolicy": read_only_wire}),
        ),
        (
            "auto-accept-edits",
            policy(AskForApproval::OnRequest, ApprovalsReviewer::User, workspace.clone()),
            json!({"approvalPolicy": "on-request", "approvalsReviewer": "user", "sandboxPolicy": workspace_wire}),
        ),
        (
            "auto",
            policy(AskForApproval::OnRequest, ApprovalsReviewer::AutoReview, workspace),
            json!({"approvalPolicy": "on-request", "approvalsReviewer": "auto_review", "sandboxPolicy": workspace_wire}),
        ),
        (
            "full-access",
            policy(AskForApproval::Never, ApprovalsReviewer::User, SandboxPolicy::DangerFullAccess),
            json!({"approvalPolicy": "never", "approvalsReviewer": "user", "sandboxPolicy": {"type": "dangerFullAccess"}}),
        ),
    ]
}

/// Every request the driver makes takes only what the stable protocol
/// names, and each mode's `turn/start` carries the §3.6 row.
#[test]
fn what_the_driver_requests_is_stable_protocol() {
    let init = params_of(&Initialize::stable());
    assert_eq!((&init["clientInfo"]["name"], &init["capabilities"]), (&json!("miumiu"), &json!({"experimentalApi": false})));
    sent("InitializeParams", &init);
    assert_eq!(initialized(), json!({"method": "initialized"}));

    for sandbox in [SandboxMode::ReadOnly, SandboxMode::WorkspaceWrite, SandboxMode::DangerFullAccess] {
        let start = ThreadStart { cwd: PROJECT.into(), approval_policy: AskForApproval::Never, approvals_reviewer: ApprovalsReviewer::User, sandbox, config: None };
        sent("v2/ThreadStartParams", &params_of(&start));
    }
    let resume = params_of(&ThreadResume::new(THREAD.into(), PROJECT.into(), AskForApproval::OnRequest, ApprovalsReviewer::AutoReview, SandboxMode::ReadOnly, None));
    assert_eq!(
        resume,
        json!({"threadId": THREAD, "cwd": PROJECT, "approvalPolicy": "on-request", "approvalsReviewer": "auto_review", "sandbox": "read-only", "excludeTurns": true})
    );
    sent("v2/ThreadResumeParams", &resume);

    // A plan thread turns every MCP server off. The stable schema takes any
    // `config`, so the keys are pinned here: they are the ones Codex 0.179.0
    // was seen to honour (design §6.10).
    let off = ThreadConfig::without_mcp(["node_repl".to_owned(), "my.server".to_owned()]);
    let off_wire = json!({"mcp_servers": {"my.server": {"enabled": false}, "node_repl": {"enabled": false}}, "features": {"plugins": false, "apps": false}});
    let start = ThreadStart {
        cwd: PROJECT.into(),
        approval_policy: AskForApproval::Never,
        approvals_reviewer: ApprovalsReviewer::User,
        sandbox: SandboxMode::ReadOnly,
        config: Some(off.clone()),
    };
    let start = params_of(&start);
    assert_eq!(start["config"], off_wire);
    sent("v2/ThreadStartParams", &start);
    let resume = params_of(&ThreadResume::new(THREAD.into(), PROJECT.into(), AskForApproval::Never, ApprovalsReviewer::User, SandboxMode::ReadOnly, Some(off)));
    assert_eq!(resume["config"], off_wire);
    sent("v2/ThreadResumeParams", &resume);
    let read = params_of(&ConfigRead::at(PROJECT.into()));
    assert_eq!(read, json!({"cwd": PROJECT, "includeLayers": false}));
    sent("v2/ConfigReadParams", &read);
    for cursor in [None, Some("page-2".to_owned())] {
        let list = params_of(&McpServerStatusList::of(THREAD.into(), cursor.clone()));
        let mut expected = json!({"threadId": THREAD, "detail": "toolsAndAuthOnly"});
        if let Some(cursor) = cursor {
            expected["cursor"] = json!(cursor);
        }
        assert_eq!(list, expected);
        sent("v2/ListMcpServerStatusParams", &list);
    }

    for (mode, policy, wire) in mode_rows() {
        let input = vec![UserInput::Text { text: "the disclosed package".into() }];
        let start = params_of(&TurnStart { thread_id: THREAD.into(), input, cwd: PROJECT.into(), policy, client_user_message_id: "attempt-1".into() });
        let mut expected = json!({"threadId": THREAD, "input": [{"type": "text", "text": "the disclosed package"}], "cwd": PROJECT, "clientUserMessageId": "attempt-1"});
        expected.as_object_mut().unwrap().extend(wire.as_object().unwrap().clone());
        assert_eq!(start, expected, "{mode}");
        sent("v2/TurnStartParams", &start);
    }

    sent("v2/TurnInterruptParams", &params_of(&TurnInterrupt { thread_id: THREAD.into(), turn_id: TURN.into() }));
    for (cursor, limit, items_view) in [(None, None, None), (Some("page-2".to_owned()), Some(8), None), (Some("page-2".to_owned()), Some(2), Some(ItemsView::Full))] {
        sent("v2/ThreadTurnsListParams", &params_of(&ThreadTurnsList { thread_id: THREAD.into(), cursor, limit, items_view }));
    }
    let full = params_of(&ThreadTurnsList { thread_id: THREAD.into(), cursor: None, limit: Some(1), items_view: Some(ItemsView::Full) });
    assert_eq!(full, json!({"threadId": THREAD, "limit": 1, "itemsView": "full"}));
}

/// The check above would pass anything if it did not bite: the 0.167.2
/// reviewer's experimental fields and a misspelt key, at the top or nested,
/// are refused, and so is a stable field whose definition the fixture left
/// out (the driver does not send `effort`; when it does, the fixture gains
/// `ReasoningEffort`). The granular approval policy is in the stable schema,
/// yet Codex refuses it at run time (transcript line 4), and
/// `AskForApproval` cannot express it.
#[test]
fn the_stable_check_refuses_what_a_stable_client_may_not_send() {
    let start = json!({"threadId": THREAD, "input": [{"type": "text", "text": "hi"}], "sandboxPolicy": {"type": "readOnly"}});
    sent("v2/TurnStartParams", &start);
    let refused = |name: &str, value: &Value| assert!(!violations(name, value, Reading::Sent).is_empty(), "{name} took {value}");
    for (key, value) in [
        ("permissions", json!("miumiu_review")),
        ("runtimeWorkspaceRoots", json!([])),
        ("environments", json!([])),
        ("client_user_message_id", json!("attempt-1")),
        ("sandboxPolicy", json!({"type": "readOnly", "writableRoots": []})),
        ("effort", json!("high")),
    ] {
        let mut changed = start.clone();
        changed[key] = value;
        refused("v2/TurnStartParams", &changed);
    }
    refused("v2/ThreadStartParams", &json!({"cwd": PROJECT, "dynamicTools": []}));
    refused("v2/ThreadStartParams", &json!({"cwd": PROJECT, "historyMode": "legacy"}));
}

/// Every answer the driver gives takes only what the stable protocol names.
#[test]
fn what_the_driver_answers_is_stable_protocol() {
    let id = RequestId::Number(3);
    for (decision, wire) in [(Decision::Accept, "accept"), (Decision::Decline, "decline"), (Decision::Cancel, "cancel")] {
        let result = result_of(answer(&id, &ApprovalAnswer { decision }));
        assert_eq!(result, json!({"decision": wire}));
        sent("CommandExecutionRequestApprovalResponse", &result);
        sent("FileChangeRequestApprovalResponse", &result);
    }

    let none = result_of(answer(&id, &PermissionsAnswer::for_turn(PermissionProfile::default())));
    assert_eq!(none, json!({"permissions": {}, "scope": "turn"}));
    sent("PermissionsRequestApprovalResponse", &none);

    let declined = result_of(answer(&id, &ElicitationAnswer::DECLINE));
    assert_eq!(declined, json!({"action": "decline"}));
    sent("McpServerElicitationRequestResponse", &declined);

    let unanswered = result_of(answer(&id, &UserInputAnswer::default()));
    assert_eq!(unanswered, json!({"answers": {}}));
    sent("ToolRequestUserInputResponse", &unanswered);

    for (decision, wire) in [
        (ReviewDecision::Approved, json!("approved")),
        (ReviewDecision::Denied { rejection: "the owner declined".into() }, json!({"denied": {"rejection": "the owner declined"}})),
        (ReviewDecision::Abort, json!("abort")),
    ] {
        let result = result_of(answer(&id, &LegacyApprovalAnswer { decision }));
        assert_eq!(result, json!({"decision": wire}));
        sent("ApplyPatchApprovalResponse", &result);
        sent("ExecCommandApprovalResponse", &result);
    }
}

/// Decodes `params` as Codex's request `method` with `id`, after checking
/// that they are what the stable definition `name` describes and adding a
/// field the schema does not know, at the top and in the envelope.
fn requested(id: &RequestId, method: &str, name: &str, mut params: Value) -> ServerRequest {
    received(name, &params);
    params["experimentalField"] = json!({"nested": [1, 2]});
    match decode(json!({"id": id, "method": method, "params": params, "trace": null})) {
        Incoming::Request { id: got, request } => {
            assert_eq!(&got, id);
            request
        }
        other => panic!("{method} decoded as {other:?}"),
    }
}

/// Each request Codex makes is dispatched on its method; the ones the driver
/// does not serve or cannot read get a refusal that echoes the id as it came.
#[test]
fn codex_requests_are_dispatched_by_method() {
    let id = RequestId::Number(11);
    let started = 1798118887090_i64;

    let command = requested(&id, "item/commandExecution/requestApproval", "CommandExecutionRequestApprovalParams", json!({
        "threadId": THREAD, "turnId": TURN, "itemId": "item-1", "approvalId": null, "command": "cargo test",
        "cwd": PROJECT, "reason": "needs the network", "startedAtMs": started, "kind": "command", "commandActions": [],
    }));
    let expected = CommandApproval {
        thread_id: THREAD.into(),
        turn_id: TURN.into(),
        item_id: "item-1".into(),
        approval_id: None,
        kind: CommandApprovalKind::Command,
        command: Some("cargo test".into()),
        cwd: Some(PROJECT.into()),
        reason: Some("needs the network".into()),
        network_approval_context: None,
    };
    assert!(matches!(&command, ServerRequest::CommandApproval(got) if *got == expected), "{command:?}");
    assert_eq!(command.refusal(), None);
    // Without a kind, Codex asks to run the command.
    let retry = requested(&id, "item/commandExecution/requestApproval", "CommandExecutionRequestApprovalParams", json!({
        "threadId": THREAD, "turnId": TURN, "itemId": "item-1", "approvalId": "retry-1", "startedAtMs": started,
    }));
    let expected = CommandApproval { approval_id: Some("retry-1".into()), command: None, cwd: None, reason: None, ..expected };
    assert!(matches!(&retry, ServerRequest::CommandApproval(got) if *got == expected), "{retry:?}");

    let file_change = requested(&id, "item/fileChange/requestApproval", "FileChangeRequestApprovalParams", json!({
        "threadId": THREAD, "turnId": TURN, "itemId": "item-2", "reason": null, "grantRoot": PROJECT, "startedAtMs": started,
    }));
    let expected =
        FileChangeApproval { thread_id: THREAD.into(), turn_id: TURN.into(), item_id: "item-2".into(), reason: None, grant_root: Some(PROJECT.into()) };
    assert!(matches!(&file_change, ServerRequest::FileChangeApproval(got) if *got == expected), "{file_change:?}");

    // A grant echoes the permissions as Codex asked for them.
    let asked = json!({"fileSystem": {"write": [format!("{PROJECT}/out")]}, "network": {"enabled": true}});
    let permissions = requested(&id, "item/permissions/requestApproval", "PermissionsRequestApprovalParams", json!({
        "threadId": THREAD, "turnId": TURN, "itemId": "item-3", "cwd": PROJECT, "permissions": asked,
        "reason": "write the build output", "startedAtMs": started, "environmentId": null,
    }));
    let ServerRequest::PermissionsApproval(approval) = permissions else { panic!("{permissions:?}") };
    assert_eq!(
        (approval.thread_id.as_str(), approval.turn_id.as_str(), approval.item_id.as_str(), approval.cwd.as_str(), approval.reason.as_deref()),
        (THREAD, TURN, "item-3", PROJECT, Some("write the build output"))
    );
    assert_eq!(approval.permissions.file_system.as_ref(), Some(&asked["fileSystem"]));
    assert_eq!(approval.permissions.network.as_ref(), Some(&asked["network"]));
    let granted = result_of(answer(&RequestId::Number(3), &PermissionsAnswer::for_turn(approval.permissions)));
    assert_eq!(granted, json!({"permissions": asked, "scope": "turn"}));
    sent("PermissionsRequestApprovalResponse", &granted);

    let input = requested(&id, "item/tool/requestUserInput", "ToolRequestUserInputParams", json!({
        "threadId": THREAD, "turnId": TURN, "itemId": "item-4", "isBlocking": true, "questions": [],
    }));
    let expected = UserInputRequest { thread_id: THREAD.into(), turn_id: TURN.into(), item_id: "item-4".into() };
    assert!(matches!(&input, ServerRequest::UserInput(got) if *got == expected), "{input:?}");

    let elicitation = requested(&id, "mcpServer/elicitation/request", "McpServerElicitationRequestParams", json!({
        "threadId": THREAD, "turnId": null, "serverName": "docs", "mode": "url", "message": "Sign in to docs",
        "url": "https://docs.example/login", "elicitationId": "elicit-1",
    }));
    let expected = Elicitation { thread_id: THREAD.into(), turn_id: None, server_name: "docs".into(), message: Some("Sign in to docs".into()) };
    assert!(matches!(&elicitation, ServerRequest::Elicitation(got) if *got == expected), "{elicitation:?}");

    let change = json!({"type": "update", "unified_diff": "@@ -1 +1 @@\n-a\n+b\n"});
    let patch = requested(&id, "applyPatchApproval", "ApplyPatchApprovalParams", json!({
        "conversationId": THREAD, "callId": "call-1", "fileChanges": {format!("{PROJECT}/a.rs"): change}, "reason": null, "grantRoot": null,
    }));
    let expected = LegacyPatchApproval {
        conversation_id: THREAD.into(),
        call_id: "call-1".into(),
        file_changes: BTreeMap::from([(format!("{PROJECT}/a.rs"), change)]),
        reason: None,
        grant_root: None,
    };
    assert!(matches!(&patch, ServerRequest::LegacyPatchApproval(got) if *got == expected), "{patch:?}");

    let exec = requested(&id, "execCommandApproval", "ExecCommandApprovalParams", json!({
        "conversationId": THREAD, "callId": "call-2", "approvalId": null, "command": ["cargo", "test"], "cwd": PROJECT,
        "parsedCmd": [], "reason": "run the tests",
    }));
    let expected = LegacyCommandApproval {
        conversation_id: THREAD.into(),
        call_id: "call-2".into(),
        approval_id: None,
        command: vec!["cargo".into(), "test".into()],
        cwd: PROJECT.into(),
        reason: Some("run the tests".into()),
    };
    assert!(matches!(&exec, ServerRequest::LegacyCommandApproval(got) if *got == expected), "{exec:?}");

    // What the driver does not serve is refused as an unknown method, with
    // the id echoed whether Codex numbered it or named it.
    for (id, method) in [
        (RequestId::Number(12), "item/tool/call"),
        (RequestId::Text("req-13".into()), "account/chatgptAuthTokens/refresh"),
        (RequestId::Number(14), "attestation/generate"),
        (RequestId::Text("req-15".into()), "thread/somethingNew"),
    ] {
        let Incoming::Request { id: got, request } = decode(json!({"id": id, "method": method, "params": {"threadId": THREAD}})) else {
            panic!("{method} is not a request")
        };
        assert!(matches!(&request, ServerRequest::Unsupported { method: m } if m == method), "{request:?}");
        let refusal = refuse(&got, &request.refusal().unwrap());
        assert_eq!((&refusal["id"], &refusal["error"]["code"]), (&json!(id), &json!(-32601)));
        sent("JSONRPCErrorError", &refusal["error"]);
    }

    // A known request whose params do not fit is refused as invalid params,
    // naming what did not fit.
    let Incoming::Request { request, .. } =
        decode(json!({"id": 16, "method": "item/fileChange/requestApproval", "params": {"turnId": TURN, "itemId": "item-5"}}))
    else {
        panic!("not a request")
    };
    let ServerRequest::Malformed { method, reason } = &request else { panic!("{request:?}") };
    assert_eq!(method, "item/fileChange/requestApproval");
    assert!(reason.contains("threadId"), "{reason}");
    let refusal = request.refusal().unwrap();
    assert_eq!(refusal.code, -32602);
    assert!(refusal.message.contains("threadId"), "{}", refusal.message);
    sent("JSONRPCErrorError", &refuse(&RequestId::Number(16), &refusal)["error"]);
}

/// Approvals of one command in one directory differ in what they are about:
/// running it, writing to its stdin, or its reaching a host. What MiuMiu
/// cannot tell reads as `Unknown`; what does not fit is refused, never read
/// as running the command or as reaching no host.
#[test]
fn a_command_approval_says_what_it_is_about() {
    let id = RequestId::Number(21);
    let with = |extra: Value| {
        let mut params = json!({"threadId": THREAD, "turnId": TURN, "itemId": "item-6", "command": "npm install", "cwd": PROJECT, "startedAtMs": 1798118887090_i64});
        params.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        params
    };
    let approval = |params: Value| match requested(&id, "item/commandExecution/requestApproval", "CommandExecutionRequestApprovalParams", params) {
        ServerRequest::CommandApproval(approval) => approval,
        other => panic!("{other:?}"),
    };

    let run = approval(with(json!({"kind": "command"})));
    assert_eq!((run.kind, &run.network_approval_context), (CommandApprovalKind::Command, &None));
    let stdin = approval(with(json!({"kind": "writeStdin", "approvalId": "stdin-1"})));
    assert_eq!(stdin, CommandApproval { kind: CommandApprovalKind::WriteStdin, approval_id: Some("stdin-1".into()), ..run.clone() });
    let host = NetworkApprovalContext { host: "registry.npmjs.org".into(), protocol: NetworkProtocol::Https };
    // Asking for a host, Codex leaves out the command and its directory.
    let mut asks_host = with(json!({"kind": "command", "networkApprovalContext": {"host": "registry.npmjs.org", "protocol": "https"}}));
    asks_host.as_object_mut().unwrap().retain(|key, _| key != "command" && key != "cwd");
    let network = approval(asks_host);
    assert_eq!(network, CommandApproval { command: None, cwd: None, network_approval_context: Some(host), ..run.clone() });
    for (wire, read) in [("http", NetworkProtocol::Http), ("socks5Tcp", NetworkProtocol::Socks5Tcp), ("socks5Udp", NetworkProtocol::Socks5Udp)] {
        let context = approval(with(json!({"networkApprovalContext": {"host": "proxy.example", "protocol": wire}}))).network_approval_context;
        assert_eq!(context.map(|c| c.protocol), Some(read), "{wire}");
    }
    assert_eq!(approval(with(json!({"kind": "humanCommand"}))).kind, CommandApprovalKind::Unknown);

    // Values the schema does not list, so not checked against it.
    let unchecked = |params: Value| match decode(json!({"id": 22, "method": "item/commandExecution/requestApproval", "params": params})) {
        Incoming::Request { request, .. } => request,
        other => panic!("{other:?}"),
    };
    let later = unchecked(with(json!({"kind": "launchRocket", "networkApprovalContext": {"host": "relay.example", "protocol": "quic"}})));
    let ServerRequest::CommandApproval(later) = later else { panic!("{later:?}") };
    assert_eq!((later.kind, later.network_approval_context.map(|c| c.protocol)), (CommandApprovalKind::Unknown, Some(NetworkProtocol::Unknown)));

    for extra in [
        json!({"kind": 3}),
        json!({"kind": null}),
        json!({"networkApprovalContext": {"protocol": "https"}}),
        json!({"networkApprovalContext": "registry.npmjs.org"}),
    ] {
        let request = unchecked(with(extra.clone()));
        assert!(matches!(&request, ServerRequest::Malformed { .. }), "{extra}: {request:?}");
        assert_eq!(request.refusal().map(|e| e.code), Some(-32602), "{extra}");
    }
}

/// Decodes `params` as Codex's notification `method`, sent with the
/// top-level `emittedAtMs` Codex puts on every notification.
fn notify(method: &str, params: Value) -> Notification {
    match decode(json!({"method": method, "params": params, "emittedAtMs": 1798118887090_i64})) {
        Incoming::Notification(notification) => notification,
        other => panic!("{method} decoded as {other:?}"),
    }
}

fn completed_item(item: Value) -> ThreadItem {
    match notify("item/completed", json!({"threadId": THREAD, "turnId": TURN, "completedAtMs": 1, "item": item})) {
        Notification::ItemCompleted(completed) => {
            assert_eq!((completed.thread_id.as_str(), completed.turn_id.as_str()), (THREAD, TURN));
            completed.item
        }
        other => panic!("{other:?}"),
    }
}

/// What a turn reports decodes, and so does what Codex may add to it: fields
/// the schema does not know, values of an enum it does not list, item types
/// and methods the driver does not read.
#[test]
fn notifications_tolerate_what_codex_may_add() {
    let delta = json!({"threadId": THREAD, "turnId": TURN, "itemId": "msg-2", "delta": "Hel", "experimentalField": true});
    received("v2/AgentMessageDeltaNotification", &delta);
    let Notification::AgentMessageDelta(got) = notify("item/agentMessage/delta", delta) else { panic!() };
    assert_eq!(got, AgentMessageDelta { thread_id: THREAD.into(), turn_id: TURN.into(), item_id: "msg-2".into(), delta: "Hel".into() });

    let final_answer = json!({"type": "agentMessage", "id": "msg-2", "text": "Hello", "phase": "final_answer", "memoryCitation": null});
    received("v2/ItemCompletedNotification", &json!({"threadId": THREAD, "turnId": TURN, "completedAtMs": 1, "item": final_answer}));
    let agent = |phase| ThreadItem::AgentMessage { id: "msg-2".into(), text: "Hello".into(), phase };
    assert_eq!(completed_item(final_answer.clone()), agent(Some(MessagePhase::FinalAnswer)));
    let with = |key: &str, value: Value| {
        let mut item = final_answer.clone();
        item[key] = value;
        item
    };
    assert_eq!(completed_item(with("phase", json!(null))), agent(None));
    assert_eq!(completed_item(with("phase", json!("closing_remark"))), agent(Some(MessagePhase::Unknown)));
    assert_eq!(completed_item(with("delivery", json!({"kind": "newKind"}))), agent(Some(MessagePhase::FinalAnswer)));
    assert_eq!(completed_item(json!({"type": "computerUse", "id": "item-9", "screen": {"w": 1}})), ThreadItem::Unknown);
    assert_eq!(
        completed_item(json!({"type": "commandExecution", "id": "item-8", "command": "ls", "commandActions": [], "cwd": PROJECT, "status": "completed"})),
        ThreadItem::Unknown
    );

    // A file-change item names the changes its approval request does not.
    let file_change = json!({"type": "fileChange", "id": "item-2", "status": "inProgress", "changes": [
        {"path": format!("{PROJECT}/new.rs"), "kind": {"type": "add"}, "diff": "fn main() {}\n"},
        {"path": format!("{PROJECT}/old.rs"), "kind": {"type": "delete"}, "diff": ""},
        {"path": format!("{PROJECT}/a.rs"), "kind": {"type": "update", "move_path": null}, "diff": "@@ -1 +1 @@\n-a\n+b\n"},
        {"path": format!("{PROJECT}/b.rs"), "kind": {"type": "update", "move_path": format!("{PROJECT}/c.rs")}, "diff": ""},
    ]});
    let started = json!({"threadId": THREAD, "turnId": TURN, "startedAtMs": 1, "item": file_change.clone()});
    received("v2/ItemStartedNotification", &started);
    let change = |path: &str, kind| FileUpdateChange { path: format!("{PROJECT}/{path}"), kind };
    let changes = ThreadItem::FileChange {
        id: "item-2".into(),
        changes: vec![
            change("new.rs", PatchChangeKind::Add),
            change("old.rs", PatchChangeKind::Delete),
            change("a.rs", PatchChangeKind::Update { move_path: None }),
            change("b.rs", PatchChangeKind::Update { move_path: Some(format!("{PROJECT}/c.rs")) }),
        ],
    };
    let Notification::ItemStarted(got) = notify("item/started", started) else { panic!() };
    assert_eq!((got.thread_id.as_str(), got.turn_id.as_str(), &got.item), (THREAD, TURN, &changes));
    assert_eq!(completed_item(file_change), changes);
    let chmod = json!({"type": "fileChange", "id": "item-3", "status": "completed", "changes": [
        {"path": "x.sh", "kind": {"type": "chmod", "mode": 755}, "diff": ""},
    ]});
    let unknown = FileUpdateChange { path: "x.sh".into(), kind: PatchChangeKind::Unknown };
    assert_eq!(completed_item(chmod), ThreadItem::FileChange { id: "item-3".into(), changes: vec![unknown] });
    let bare = notify("item/started", json!({"threadId": THREAD, "turnId": TURN, "item": {"type": "fileChange", "id": "item-4", "status": "inProgress"}}));
    assert!(matches!(&bare, Notification::Malformed { method, reason } if method == "item/started" && reason.contains("changes")), "{bare:?}");

    let commentary = json!({"type": "agentMessage", "id": "msg-1", "text": "Looking.", "phase": "commentary"});
    let turn = json!({
        "id": TURN, "status": "completed", "items": [commentary, final_answer], "error": null, "itemsView": "full",
        "clientTurnId": null, "startedAt": 1798118885_i64, "completedAt": 1798118920_i64, "durationMs": 34202,
    });
    received("v2/TurnCompletedNotification", &json!({"threadId": THREAD, "turn": turn}));
    let finished = |turn: Value| match notify("turn/completed", json!({"threadId": THREAD, "turn": turn})) {
        Notification::TurnCompleted(done) => {
            assert_eq!(done.thread_id, THREAD);
            done.turn
        }
        other => panic!("{other:?}"),
    };
    let items = vec![
        ThreadItem::AgentMessage { id: "msg-1".into(), text: "Looking.".into(), phase: Some(MessagePhase::Commentary) },
        agent(Some(MessagePhase::FinalAnswer)),
    ];
    assert_eq!(
        finished(turn.clone()),
        Turn { id: TURN.into(), status: TurnStatus::Completed, items: items.clone(), items_view: ItemsView::Full, error: None }
    );
    for (status, read) in [("interrupted", TurnStatus::Interrupted), ("inProgress", TurnStatus::InProgress), ("parked", TurnStatus::Unknown)] {
        let mut changed = turn.clone();
        changed["status"] = json!(status);
        assert_eq!(finished(changed).status, read, "{status}");
    }
    // A Codex that does not say how many items it loaded loaded them all.
    for (view, read) in [(Some("summary"), ItemsView::Summary), (Some("partial"), ItemsView::Unknown), (None, ItemsView::Full)] {
        let mut changed = turn.clone();
        match view {
            Some(view) => changed["itemsView"] = json!(view),
            None => drop(changed.as_object_mut().unwrap().remove("itemsView")),
        }
        assert_eq!(finished(changed).items_view, read, "{view:?}");
    }

    let count = |input: u64, output: u64| json!({"inputTokens": input, "cachedInputTokens": 20, "outputTokens": output, "reasoningOutputTokens": 5, "totalTokens": input + output});
    let usage = json!({"threadId": THREAD, "turnId": TURN, "tokenUsage": {"last": count(120, 30), "total": count(900, 200), "modelContextWindow": 272000}});
    received("v2/ThreadTokenUsageUpdatedNotification", &usage);
    let Notification::TokenUsage(got) = notify("thread/tokenUsage/updated", usage) else { panic!() };
    assert_eq!((got.thread_id.as_str(), got.turn_id.as_str()), (THREAD, TURN));
    assert_eq!(
        got.token_usage,
        ThreadTokenUsage { last: TokenCount { input_tokens: 120, output_tokens: 30 }, total: TokenCount { input_tokens: 900, output_tokens: 200 } }
    );

    let other = notify("item/computerUse/frame", json!({"threadId": THREAD, "frame": [1, 2, 3]}));
    assert!(matches!(&other, Notification::Other { method } if method == "item/computerUse/frame"), "{other:?}");
    let malformed = notify("turn/completed", json!({"threadId": THREAD}));
    assert!(matches!(&malformed, Notification::Malformed { method, reason } if method == "turn/completed" && reason.contains("turn")), "{malformed:?}");
}

/// What Codex tells of the MCP servers decodes (the shapes Codex 0.179.0
/// answered while the plan thread's override was tried, design §6.10): the
/// names of the owner's servers from `config/read`, whose schema does not
/// declare `mcp_servers`; each server of a thread with its state, an
/// unknown state or none at all read as not off.
#[test]
fn what_codex_tells_of_its_mcp_servers_decodes() {
    let read = json!({
        "config": {"model": "gpt-5.5", "mcp_servers": {"pencil": {"command": "/opt/pencil", "enabled": true}, "node_repl": {"command": "node", "env": {"A": "b"}}}},
        "origins": {},
        "layers": null,
    });
    received("v2/ConfigReadResponse", &read);
    let names: Vec<String> = response::<ConfigRead>(read).unwrap().config.mcp_servers().collect();
    assert_eq!(names, ["node_repl", "pencil"]);
    let none: Vec<String> = response::<ConfigRead>(json!({"config": {"model": null}, "origins": {}})).unwrap().config.mcp_servers().collect();
    assert!(none.is_empty());

    let server = |name: &str, state: Value| {
        json!({
            "name": name, "environmentId": null, "runtimeStatus": state, "pluginId": null, "httpOrigin": null, "httpUrl": null,
            "serverInfo": null, "serverCapabilities": null, "toolListMeta": null, "tools": {}, "toolsError": null,
            "resources": [], "resourceTemplates": [], "authStatus": "unsupported",
        })
    };
    let page = json!({"data": [server("node_repl", json!("disabled")), server("cua_repl", json!("connected")), server("later", Value::Null)], "nextCursor": "page-2"});
    received("v2/ListMcpServerStatusResponse", &page);
    let mut wider = page.clone();
    wider["data"][1]["runtimeStatus"] = json!("hibernating");
    wider["data"][2].as_object_mut().unwrap().remove("runtimeStatus");
    wider["data"][0]["experimentalField"] = json!(true);
    let state = |page: Value| -> Vec<(String, Option<McpServerState>)> {
        let page = response::<McpServerStatusList>(page).unwrap();
        assert_eq!(page.next_cursor.as_deref(), Some("page-2"));
        page.data.into_iter().map(|server| (server.name, server.runtime_status)).collect()
    };
    let named = |states: [Option<McpServerState>; 3]| -> Vec<(String, Option<McpServerState>)> {
        ["node_repl", "cua_repl", "later"].into_iter().map(String::from).zip(states).collect()
    };
    assert_eq!(state(page), named([Some(McpServerState::Disabled), Some(McpServerState::Connected), None]));
    assert_eq!(state(wider), named([Some(McpServerState::Disabled), Some(McpServerState::Unknown), None]));
}

/// What Codex 0.179.0 really wrote decodes: experimental fields in a stable
/// client's answers, notifications the driver does not read, the user
/// message that carries `clientUserMessageId` back, a turn that failed, and
/// Codex's own refusals.
#[test]
fn a_real_app_server_transcript_decodes() {
    let lines: Vec<Incoming> = TRANSCRIPT.lines().map(|line| decode(serde_json::from_str(line).unwrap())).collect();
    assert_eq!(lines.len(), 15);
    let answered = |at: usize, request: i64| match &lines[at] {
        Incoming::Response { id, result: Ok(result) } if *id == RequestId::Number(request) => result.clone(),
        other => panic!("line {}: {other:?}", at + 1),
    };
    let refused = |at: usize, request: i64| match &lines[at] {
        Incoming::Response { id, result: Err(error) } if *id == RequestId::Number(request) => error.clone(),
        other => panic!("line {}: {other:?}", at + 1),
    };
    let notified = |at: usize| match &lines[at] {
        Incoming::Notification(notification) => notification,
        other => panic!("line {}: {other:?}", at + 1),
    };

    let init = response::<Initialize>(answered(0, 1)).unwrap();
    assert_eq!((init.codex_version(), init.codex_home.as_path()), (Some("0.179.0"), std::path::Path::new("/tmp/codex-probe/home")));
    let other_client = InitializeResponse { user_agent: "codex_cli_rs/0.179.0 (Mac OS)".into(), codex_home: init.codex_home.clone() };
    assert_eq!(other_client.codex_version(), None);

    for (at, method) in [(1, "remoteControl/status/changed"), (5, "turn/started"), (10, "deprecationNotice")] {
        assert!(matches!(notified(at), Notification::Other { method: m } if m == method), "line {}", at + 1);
    }

    // `runtimeWorkspaceRoots`, `activePermissionProfile`, the thread's
    // `environments` and more come even though the client is stable.
    assert!(answered(2, 2).get("runtimeWorkspaceRoots").is_some());
    let started = response::<ThreadStart>(answered(2, 2)).unwrap();
    assert_eq!(started.thread, Thread { id: THREAD.into() });

    let granular = refused(3, 3);
    assert_eq!(granular.code, -32600);
    assert!(granular.requires_experimental_api(), "{}", granular.message);

    let receipt = response::<TurnStart>(answered(4, 4)).unwrap();
    let not_loaded = Turn { id: TURN.into(), status: TurnStatus::InProgress, items: vec![], items_view: ItemsView::NotLoaded, error: None };
    assert_eq!(receipt.turn, not_loaded);

    let user_message = ThreadItem::UserMessage { id: "01a2a83c-ceb1-7230-8358-ed37d711b720".into(), client_id: Some("probe-attempt-1".into()) };
    let Notification::ItemCompleted(item) = notified(6) else { panic!("line 7: {:?}", notified(6)) };
    assert_eq!((item.thread_id.as_str(), item.turn_id.as_str(), &item.item), (THREAD, TURN, &user_message));

    // Codex reports each retry, then the error it gives up on.
    let errors: Vec<TurnErrorEvent> = [7, 8]
        .into_iter()
        .map(|at| match notified(at) {
            Notification::Error(error) => error.clone(),
            other => panic!("line {}: {other:?}", at + 1),
        })
        .collect();
    assert!(errors.iter().all(|e| e.thread_id == THREAD && e.turn_id == TURN));
    assert_eq!((errors[0].will_retry, errors[0].error.message.as_str()), (true, "Reconnecting... 2/5"));
    assert!(!errors[1].will_retry && errors[1].error.message.starts_with("unexpected status 401"), "{:?}", errors[1]);

    // `turn/completed` carries none of the turn's items; reading the thread
    // gives all of them, and listing its turns a summary.
    let failed = Turn { status: TurnStatus::Failed, error: Some(errors[1].error.clone()), ..not_loaded };
    let Notification::TurnCompleted(done) = notified(9) else { panic!("line 10: {:?}", notified(9)) };
    assert_eq!((done.thread_id.as_str(), &done.turn), (THREAD, &failed));

    let with_message = |items_view| Turn { items: vec![user_message.clone()], items_view, ..failed.clone() };
    let turns: Vec<Turn> = serde_json::from_value(answered(11, 5)["thread"]["turns"].clone()).unwrap();
    assert_eq!(turns, [with_message(ItemsView::Full)]);
    let page = response::<ThreadTurnsList>(answered(12, 6)).unwrap();
    assert_eq!(page, TurnPage { data: vec![with_message(ItemsView::Summary)], next_cursor: None });

    let no_turn = refused(13, 7);
    assert_eq!((no_turn.code, no_turn.message.as_str(), no_turn.requires_experimental_api()), (-32600, "no active turn to interrupt", false));
    let unknown = refused(14, 8);
    assert_eq!(unknown.code, -32600);
    assert!(unknown.message.contains("unknown variant `no/such/method`"), "{}", unknown.message);
}

/// A line is a request, a notification or a response by the keys it has;
/// anything else is not a message.
#[test]
fn lines_are_told_apart_by_their_keys() {
    let response = |line: Value| match decode(line) {
        Incoming::Response { id, result } => (id, result),
        other => panic!("{other:?}"),
    };
    assert_eq!(response(json!({"id": 9, "result": null})), (RequestId::Number(9), Ok(Value::Null)));
    assert_eq!(
        response(json!({"id": "nine", "result": {}, "error": {"code": -32000, "message": "busy", "data": [1]}})),
        (RequestId::Text("nine".into()), Err(RpcError { code: -32000, message: "busy".into() }))
    );
    assert!(matches!(decode(json!({"method": "thread/closed"})), Incoming::Notification(Notification::Other { method }) if method == "thread/closed"));
    assert!(matches!(
        decode(json!({"id": "abc", "method": "attestation/generate"})),
        Incoming::Request { id: RequestId::Text(id), request: ServerRequest::Unsupported { .. } } if id == "abc"
    ));
    for line in [json!({"id": 9}), json!({"emittedAtMs": 1}), json!([1]), json!({"id": 9, "error": {"message": "no code"}}), json!({"id": 1.5, "result": {}})] {
        assert!(Incoming::decode(line.clone()).is_err(), "{line} decoded");
    }
}
