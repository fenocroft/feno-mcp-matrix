use std::{process::Command, time::Duration};

use feno_mcp_matrix::Matrix;
use feno_plugin_sdk::{
    chat::{self, FenoChatPlugin, METHOD_CHAT_INBOUND_NOTIFICATION, UpsertStatusArgs},
    testing::{self, StdioHarness},
};
use serde_json::{Value, json};
use tokio::time::timeout;
use wiremock::{
    Mock, MockServer, Request, ResponseTemplate,
    matchers::{header, method, path, path_regex, query_param},
};

const ROOM: &str = "!chat:example.test";
const BOT: &str = "@feno:example.test";
const ALICE: &str = "@alice:example.test";
const TOKEN: &str = "synthetic-test-token";
const CARD: &str = "dev.fenocroft.chat";

#[test]
fn offline_tool_schemas_and_visible_budget() {
    let output = Command::new(env!("CARGO_BIN_EXE_feno-mcp-matrix"))
        .env_clear()
        .arg("--tools-json")
        .output()
        .unwrap();
    assert!(output.status.success(), "{:?}", output);
    let tools: Vec<Value> = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(tools, chat::tools());
    let visible: Vec<_> = tools
        .into_iter()
        .filter(|tool| {
            !tool["name"]
                .as_str()
                .unwrap()
                .starts_with(chat::FENO_CHAT_TOOL_PREFIX)
        })
        .collect();
    assert!(visible.is_empty());
    testing::assert_tools_token_budget(&visible, 600);
}

#[tokio::test]
async fn duplex_tools_and_inbound_matrix_events() {
    timeout(Duration::from_secs(30), duplex_scenario())
        .await
        .unwrap();
}

#[tokio::test]
async fn encrypted_room_never_sends_plaintext_status() {
    let server = MockServer::start().await;
    let sessions = if cfg!(feature = "e2ee") { 2 } else { 1 };
    mount_session(&server, sessions).await;
    let mut encryption = event(
        "m.room.encryption",
        "$encryption",
        BOT,
        json!({"algorithm":"m.megolm.v1.aes-sha2"}),
    );
    encryption["state_key"] = json!("");
    let mut membership = event("m.room.member", "$join", BOT, json!({"membership":"join"}));
    membership["state_key"] = json!(BOT);
    let mut bootstrap = sync("baseline", vec![]);
    bootstrap["rooms"]["join"][ROOM]["state"]["events"] = json!([encryption, membership]);
    Mock::given(method("GET"))
        .and(path("/_matrix/client/v3/sync"))
        .and(query_param("timeout", "0"))
        .respond_with(ResponseTemplate::new(200).set_body_json(bootstrap))
        .expect(sessions)
        .mount(&server)
        .await;
    #[cfg(feature = "e2ee")]
    {
        membership["room_id"] = json!(ROOM);
        Mock::given(method("GET"))
            .and(path_regex("/members$"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"chunk":[membership]})))
            .mount(&server)
            .await;
        Mock::given(method("PUT"))
            .and(path_regex("/send/m.room.encrypted/"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({"event_id":"$encrypted"})),
            )
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("PUT"))
            .and(path_regex("/send/m.reaction/"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"event_id":"$seed"})))
            .expect(1)
            .mount(&server)
            .await;
    }
    Mock::given(method("PUT"))
        .and(path_regex("/send/m.room.message/"))
        .respond_with(ResponseTemplate::new(500))
        .expect(0)
        .mount(&server)
        .await;
    #[cfg(feature = "e2ee")]
    let crypto = tempfile::tempdir().unwrap();
    let matrix = Matrix::connect(
        &server.uri(),
        BOT,
        TOKEN,
        #[cfg(feature = "e2ee")]
        crypto.path(),
    )
    .await
    .unwrap();
    let args: UpsertStatusArgs = serde_json::from_value(json!({
        "channel_id":ROOM,"thread_id":null,"status_msg_id":null,
        "run_id":"private-run","short_code":"PRIV","agent_id":"alpha","mode":"readonly","state":"RUNNING",
        "goal":"private status goal","step_current":0,"step_budget":10,"active_tool":null,"cache_hit_pct":0,
        "show_cancel_button":true
    })).unwrap();
    let result = timeout(Duration::from_secs(15), matrix.upsert_status(args))
        .await
        .unwrap();
    #[cfg(not(feature = "e2ee"))]
    assert!(result.unwrap_err().to_string().contains("e2ee feature"));
    #[cfg(feature = "e2ee")]
    {
        assert_eq!(result.unwrap().status_msg_id, "$encrypted");
        let requests = server.received_requests().await.unwrap();
        let encrypted = sent_bodies(&requests, "m.room.encrypted");
        assert_eq!(encrypted[0]["algorithm"], "m.megolm.v1.aes-sha2");
        assert!(encrypted[0]["ciphertext"].as_str().is_some());
        assert!(!encrypted[0].to_string().contains("private status goal"));
        let mut stores = std::fs::read_dir(crypto.path()).unwrap();
        let directory = stores.next().unwrap().unwrap().path();
        assert!(directory.join("matrix-sdk-crypto.sqlite3").exists());
        assert!(stores.next().is_none());
        drop(matrix);
        verify_restarted_crypto(&server, crypto.path(), encrypted[0].clone()).await;
    }
}

#[cfg(feature = "e2ee")]
async fn verify_restarted_crypto(
    server: &MockServer,
    directory: &std::path::Path,
    encrypted: Value,
) {
    let mut card = event("m.room.encrypted", "$encrypted", BOT, encrypted);
    card["room_id"] = json!(ROOM);
    Mock::given(method("GET"))
        .and(path_regex(r"/event/(?:%24|\$)encrypted$"))
        .respond_with(ResponseTemplate::new(200).set_body_json(card))
        .expect(1)
        .mount(server)
        .await;
    Mock::given(method("GET"))
        .and(path("/_matrix/client/v3/sync"))
        .and(query_param("since", "baseline"))
        .respond_with(ResponseTemplate::new(200).set_body_json(sync(
            "delta",
            vec![reaction("$cancel-encrypted", "$encrypted", "🛑")],
        )))
        .expect(1)
        .mount(server)
        .await;
    Mock::given(method("GET"))
        .and(path("/_matrix/client/v3/sync"))
        .and(query_param("since", "delta"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_delay(Duration::from_secs(30))
                .set_body_json(sync("delta", vec![])),
        )
        .mount(server)
        .await;
    let plugin = Matrix::connect(&server.uri(), BOT, TOKEN, directory)
        .await
        .unwrap();
    let mut harness = testing::spawn_chat(plugin);
    harness.initialize().await.unwrap();
    let frame = timeout(Duration::from_secs(10), harness.recv())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(frame["method"], METHOD_CHAT_INBOUND_NOTIFICATION);
    assert_eq!(
        frame["params"],
        json!({
            "actor_id":ALICE,"channel_id":ROOM,"source_msg_id":"$cancel-encrypted",
            "thread_id":"$encrypted","reply_to_msg_id":"$encrypted",
            "action":{"kind":"cancel_run","run_id":"private-run"}
        })
    );
    harness.shutdown().await.unwrap();
}

async fn duplex_scenario() {
    let server = MockServer::start().await;
    mount_session(&server, 1).await;
    Mock::given(method("GET"))
        .and(path("/_matrix/client/v3/sync"))
        .and(query_param("timeout", "0"))
        .and(header("authorization", format!("Bearer {TOKEN}")))
        .respond_with(ResponseTemplate::new(200).set_body_json(sync(
            "baseline",
            vec![event(
                "m.room.message",
                "$old",
                ALICE,
                json!({"msgtype":"m.text", "body":"/feno old history"}),
            )],
        )))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/_matrix/client/v3/sync"))
        .and(query_param("since", "baseline"))
        .and(query_param("timeout", "30000"))
        .respond_with(ResponseTemplate::new(200).set_delay(Duration::from_millis(40)).set_body_json(sync("delta", vec![
            event("m.room.message", "$own", BOT, json!({"msgtype":"m.text","body":"/feno must ignore own message"})),
            event("m.room.message", "$edit", ALICE, json!({
                "msgtype":"m.text", "body":"/feno edited", "m.relates_to":{"rel_type":"m.replace","event_id":"$old"}
            })),
            event("m.room.message", "$wrong-user", ALICE, json!({
                "msgtype":"m.text", "body":"@feno:other.test an unrelated user"
            })),
            event("m.room.message", "$trigger", ALICE, json!({
                "msgtype":"m.text","body":"@feno:example.test: inspect logs", "m.mentions":{"user_ids":[BOT]}
            })),
            event("m.room.message", "$steer", ALICE, json!({
                "msgtype":"m.text","body":"use release logs",
                "m.relates_to":thread("$run", "$run", true)
            })),
            event("m.room.message", "$note", ALICE, json!({
                "msgtype":"m.text","body":"> <@feno:example.test> Approval required\n\ndeny: hold the rollout",
                "m.relates_to":thread("$run", "$approval", false)
            })),
            event("m.room.message", "$approve-text", ALICE, json!({
                "msgtype":"m.text","body":"approve", "m.relates_to":thread("$run", "$approval", false)
            })),
            reaction("$forged-reaction", "$forged", "✅"),
            reaction("$approve", "$approval", "✅"),
            reaction("$deny", "$approval", "❌"),
            reaction("$cancel", "$status", "🛑"),
        ])))
        .expect(1)
        .mount(&server).await;
    Mock::given(method("GET"))
        .and(path("/_matrix/client/v3/sync"))
        .and(query_param("since", "delta"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_delay(Duration::from_secs(30))
                .set_body_json(sync("delta", vec![])),
        )
        .mount(&server)
        .await;

    for (id, sender, marker, relates_to) in [
        (
            "$approval",
            BOT,
            json!({"kind":"approval","approval_id":"gate-1"}),
            thread("$run", "$run", true),
        ),
        (
            "$forged",
            ALICE,
            json!({"kind":"approval","approval_id":"gate-1"}),
            thread("$run", "$run", true),
        ),
        (
            "$status",
            BOT,
            json!({"kind":"status","run_id":"run-1"}),
            thread("$run", "$run", true),
        ),
    ] {
        let mut card = event(
            "m.room.message",
            id,
            sender,
            json!({"msgtype":"m.text","body":"feno card",CARD:marker}),
        );
        card["room_id"] = json!(ROOM);
        if !relates_to.is_null() {
            card["content"]["m.relates_to"] = relates_to;
        }
        Mock::given(method("GET"))
            .and(path_regex(format!(r"/event/(?:%24|\$){}$", &id[1..])))
            .respond_with(ResponseTemplate::new(200).set_body_json(card))
            .mount(&server)
            .await;
    }

    Mock::given(method("PUT"))
        .and(path_regex("/send/m.room.message/"))
        .and(header("authorization", format!("Bearer {TOKEN}")))
        .respond_with(|request: &Request| {
            let body: Value = request.body_json().unwrap();
            let id = match body["m.relates_to"]["rel_type"].as_str() {
                Some("m.replace") => "$edit-response",
                _ if body[CARD]["kind"] == "approval" => "$approval",
                _ if body["body"].as_str().unwrap().contains("COMPLETED") => "$finish",
                _ if body["body"].as_str().unwrap().starts_with("[#ROOT]") => "$root",
                _ => "$status",
            };
            ResponseTemplate::new(200).set_body_json(json!({"event_id":id}))
        })
        .expect(6)
        .mount(&server)
        .await;
    Mock::given(method("PUT"))
        .and(path_regex("/send/m.reaction/"))
        .and(header("authorization", format!("Bearer {TOKEN}")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"event_id":"$reaction"})))
        .expect(6)
        .mount(&server)
        .await;

    #[cfg(feature = "e2ee")]
    let state = tempfile::tempdir().unwrap();
    let plugin = Matrix::connect(
        &server.uri(),
        BOT,
        TOKEN,
        #[cfg(feature = "e2ee")]
        state.path(),
    )
    .await
    .unwrap();
    let mut stdio = testing::spawn_chat(plugin);
    stdio.initialize().await.unwrap();

    let mut status = json!({
        "channel_id":ROOM,"thread_id":"$run","status_msg_id":null,
        "run_id":"run-1","short_code":"ABCD","agent_id":"alpha","mode":"readonly","state":"RUNNING",
        "goal":"inspect <logs>","step_current":0,"step_budget":10,"active_tool":null,"cache_hit_pct":0,
        "show_cancel_button":true
    });
    let mut inbound = Vec::new();
    let created = call(&mut stdio, 2, "upsert_status", status.clone(), &mut inbound).await;
    assert_eq!(
        created,
        json!({"thread_id":"$run","status_msg_id":"$status"})
    );
    status["status_msg_id"] = json!("$status");
    status["step_current"] = json!(4);
    status["active_tool"] = json!("read_logs");
    status["show_cancel_button"] = json!(false);
    assert_eq!(
        call(&mut stdio, 3, "upsert_status", status.clone(), &mut inbound).await,
        created
    );
    assert_eq!(call(&mut stdio, 4, "prompt_approval", json!({
        "channel_id":ROOM,"thread_id":"$run","run_id":"run-1","short_code":"ABCD","approval_id":"gate-1",
        "agent_id":"alpha","tool_name":"diff","tool_args_preview":"<tag> & \"value\"","risk_summary":"change <none>",
        "diff_preview":"+ <script>&","mention_actor_ids":[ALICE,"not-a-user",ALICE]
    }), &mut inbound).await, json!({"message_id":"$approval"}));
    assert_eq!(call(&mut stdio, 5, "finish_run", json!({
        "channel_id":ROOM,"thread_id":"$run","status_msg_id":"$status","run_id":"run-1","short_code":"ABCD",
        "agent_id":"alpha","state":"COMPLETED","summary_markdown":"done & reviewed"
    }), &mut inbound).await, json!({"message_id":"$finish"}));
    assert_eq!(
        call(
            &mut stdio,
            6,
            "ack_input",
            json!({
                "channel_id":ROOM,"message_id":"$steer","reaction":"eyes"
            }),
            &mut inbound
        )
        .await,
        json!({"ok":true})
    );
    assert_eq!(
        call(
            &mut stdio,
            7,
            "ack_input",
            json!({
                "channel_id":ROOM,"message_id":"$note","reaction":"no_entry"
            }),
            &mut inbound
        )
        .await,
        json!({"ok":true})
    );
    assert_eq!(
        call(
            &mut stdio,
            8,
            "ack_input",
            json!({
                "channel_id":ROOM,"message_id":"$approve","reaction":"white_check_mark"
            }),
            &mut inbound
        )
        .await,
        json!({"ok":true})
    );
    status["thread_id"] = Value::Null;
    status["status_msg_id"] = Value::Null;
    status["run_id"] = json!("another-run");
    status["short_code"] = json!("ROOT");
    assert_eq!(
        call(&mut stdio, 9, "upsert_status", status, &mut inbound).await,
        json!({"thread_id":"$root","status_msg_id":"$root"}),
    );

    while inbound.len() < 7 {
        let notification = stdio.recv().await.unwrap().unwrap();
        assert_eq!(notification["method"], METHOD_CHAT_INBOUND_NOTIFICATION);
        inbound.push(notification["params"].clone());
    }
    let expected = [
        (
            "$trigger",
            None,
            None,
            json!({"kind":"trigger","agent_id":null,"mode":null,"prompt":"inspect logs"}),
        ),
        (
            "$steer",
            Some("$run"),
            None,
            json!({"kind":"thread_message","text":"use release logs"}),
        ),
        (
            "$note",
            Some("$run"),
            Some("$approval"),
            json!({"kind":"thread_message","text":"deny: hold the rollout"}),
        ),
        (
            "$approve-text",
            Some("$run"),
            Some("$approval"),
            json!({"kind":"thread_message","text":"approve"}),
        ),
        (
            "$approve",
            Some("$run"),
            Some("$approval"),
            json!({"kind":"approval_decision","approval_id":"gate-1","approved":true,"note":null}),
        ),
        (
            "$deny",
            Some("$run"),
            Some("$approval"),
            json!({"kind":"approval_decision","approval_id":"gate-1","approved":false,"note":null}),
        ),
        (
            "$cancel",
            Some("$run"),
            Some("$status"),
            json!({"kind":"cancel_run","run_id":"run-1"}),
        ),
    ];
    let expected: Vec<_> = expected.into_iter().map(|(source, thread, reply, action)| json!({
        "actor_id":ALICE,"channel_id":ROOM,"source_msg_id":source,"thread_id":thread,"reply_to_msg_id":reply,"action":action,
    })).collect();
    assert_eq!(inbound, expected);

    let requests = server.received_requests().await.unwrap();
    let messages = sent_bodies(&requests, "m.room.message");
    let thread = thread("$run", "$run", true);
    assert_eq!(
        messages[0],
        json!({
            "msgtype":"m.text", CARD:{"kind":"status","run_id":"run-1"},
            "body":"[#ABCD] alpha\nState: RUNNING (readonly)\nGoal: inspect <logs>\nStep: 0/10\nActive tool: —\nCache hit: 0%\nReact with 🛑 to cancel this run.",
            "m.relates_to":thread
        })
    );
    assert_eq!(
        messages[1],
        json!({
            "msgtype":"m.text","body":"* [#ABCD] alpha\nState: RUNNING (readonly)\nGoal: inspect <logs>\nStep: 4/10\nActive tool: read_logs\nCache hit: 0%",
            "m.relates_to":{"rel_type":"m.replace","event_id":"$status"},
            "m.new_content":{"msgtype":"m.text","body":"[#ABCD] alpha\nState: RUNNING (readonly)\nGoal: inspect <logs>\nStep: 4/10\nActive tool: read_logs\nCache hit: 0%"}
        })
    );
    assert_eq!(messages[2]["m.relates_to"], thread);
    assert_eq!(
        messages[2][CARD],
        json!({"kind":"approval","approval_id":"gate-1"})
    );
    assert_eq!(messages[2]["m.mentions"], json!({"user_ids":[ALICE]}));
    assert_eq!(
        messages[2]["formatted_body"],
        format!(
            "<strong>[#ABCD] alpha — Approval required</strong><br>Tool: diff<br>Arguments:<pre><code>&lt;tag&gt; &amp; &quot;value&quot;</code></pre>Risk: change &lt;none&gt;<br>Approvers: {ALICE}<pre><code class=\"language-diff\">+ &lt;script&gt;&amp;</code></pre><br>React with ✅ to approve or ❌ to deny. In the thread, reply with approve or deny: &lt;note&gt;."
        )
    );
    assert_eq!(
        messages[3]["m.relates_to"],
        json!({"rel_type":"m.replace","event_id":"$status"})
    );
    assert_eq!(
        messages[3]["m.new_content"],
        json!({"msgtype":"m.text","body":"[#ABCD] alpha — COMPLETED\ndone & reviewed"}),
    );
    assert_eq!(
        messages[4],
        json!({"msgtype":"m.text","body":"[#ABCD] alpha — COMPLETED\ndone & reviewed","m.relates_to":thread})
    );
    assert!(messages[5].get("m.relates_to").is_none());

    let expected_reactions = [
        ("$status", "🛑"),
        ("$approval", "✅"),
        ("$approval", "❌"),
        ("$steer", "👀"),
        ("$note", "⛔"),
        ("$approve", "✅"),
    ]
    .map(|(event_id, key)| reaction_content(event_id, key));
    assert_eq!(sent_bodies(&requests, "m.reaction"), expected_reactions);
    stdio.shutdown().await.unwrap();
}

async fn call(
    stdio: &mut StdioHarness,
    id: u32,
    tool: &str,
    arguments: Value,
    inbound: &mut Vec<Value>,
) -> Value {
    stdio
        .send(&json!({
            "jsonrpc":"2.0","id":id,"method":"tools/call",
            "params":{"name":format!("feno_chat.{tool}"),"arguments":arguments}
        }))
        .await
        .unwrap();
    loop {
        let frame = stdio.recv().await.unwrap().unwrap();
        if frame["method"] == METHOD_CHAT_INBOUND_NOTIFICATION {
            inbound.push(frame["params"].clone());
        } else {
            assert_eq!(frame["id"], id, "{frame}");
            assert!(frame["error"].is_null(), "{frame}");
            assert_ne!(frame["result"]["isError"], true, "{frame}");
            return frame["result"]["structuredContent"].clone();
        }
    }
}

async fn mount_session(server: &MockServer, sessions: u64) {
    Mock::given(method("GET"))
        .and(path("/_matrix/client/v3/account/whoami"))
        .and(header("authorization", format!("Bearer {TOKEN}")))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"user_id":BOT,"device_id":"BOT_DEVICE"})),
        )
        .expect(sessions)
        .mount(server)
        .await;
    Mock::given(method("GET"))
        .and(path("/_matrix/client/versions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"versions":["v1.11"]})))
        .mount(server)
        .await;
    Mock::given(method("GET"))
        .and(path_regex("/state/m.room.encryption/?$"))
        .respond_with(
            ResponseTemplate::new(404)
                .set_body_json(json!({"errcode":"M_NOT_FOUND","error":"not encrypted"})),
        )
        .mount(server)
        .await;
    #[cfg(feature = "e2ee")]
    for (endpoint, response) in [
        (
            "upload",
            json!({"one_time_key_counts":{"signed_curve25519":50}}),
        ),
        ("query", json!({"device_keys":{}})),
    ] {
        Mock::given(method("POST"))
            .and(path(format!("/_matrix/client/v3/keys/{endpoint}")))
            .respond_with(ResponseTemplate::new(200).set_body_json(response))
            .mount(server)
            .await;
    }
}

fn sent_bodies(requests: &[Request], event_type: &str) -> Vec<Value> {
    requests
        .iter()
        .filter(|r| r.url.path().contains(&format!("/send/{event_type}/")))
        .map(|r| r.body_json().unwrap())
        .collect()
}

fn event(event_type: &str, id: &str, sender: &str, content: Value) -> Value {
    json!({"type":event_type,"event_id":id,"sender":sender,"origin_server_ts":1_700_000_000_000u64,"content":content})
}

fn reaction(id: &str, target: &str, key: &str) -> Value {
    event("m.reaction", id, ALICE, reaction_content(target, key))
}

fn reaction_content(target: &str, key: &str) -> Value {
    json!({"m.relates_to":{"rel_type":"m.annotation","event_id":target,"key":key}})
}

fn thread(root: &str, reply: &str, fallback: bool) -> Value {
    json!({"rel_type":"m.thread","event_id":root,"is_falling_back":fallback,"m.in_reply_to":{"event_id":reply}})
}

fn sync(token: &str, events: Vec<Value>) -> Value {
    json!({
        "next_batch":token,
        "rooms":{"join":{ROOM:{"timeline":{"events":events,"limited":false,"prev_batch":"older"}}}}
    })
}
