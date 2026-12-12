use feno_plugin_sdk::chat::{FinishRunArgs, PromptApprovalArgs, UpsertStatusArgs};
use matrix_sdk::ruma::{EventId, UserId};
use serde_json::{Value, json};

pub(crate) const CARD: &str = "dev.fenocroft.chat";
pub(crate) const APPROVE: &str = "✅";
pub(crate) const DENY: &str = "❌";
pub(crate) const CANCEL: &str = "🛑";

pub(crate) fn status(req: &UpsertStatusArgs) -> Value {
    let mode = req.mode.as_str();
    let mut body = format!(
        "[#{}] {}\nState: {} ({mode})\nGoal: {}\nStep: {}/{}\nActive tool: {}\nCache hit: {}%",
        clipped(&req.short_code, 24),
        clipped(&req.agent_id, 128),
        clipped(&req.state, 64),
        clipped(&req.goal, 2500),
        req.step_current,
        req.step_budget,
        clipped(req.active_tool.as_deref().unwrap_or("—"), 256),
        req.cache_hit_pct,
    );
    let mut content = json!({"msgtype": "m.text"});
    if req.show_cancel_button {
        body.push_str("\nReact with 🛑 to cancel this run.");
        content[CARD] = json!({"kind": "status", "run_id": req.run_id});
    }
    content["body"] = json!(body);
    content
}

pub(crate) fn approval(req: &PromptApprovalArgs) -> Value {
    let mut mentions = Vec::new();
    for id in req.mention_actor_ids.iter().take(32) {
        if <&UserId>::try_from(id.as_str()).is_ok() && !mentions.contains(&id.as_str()) {
            mentions.push(id.as_str());
        }
    }
    let title = format!(
        "[#{}] {} — Approval required",
        clipped(&req.short_code, 24),
        clipped(&req.agent_id, 128),
    );
    let tool = clipped(&req.tool_name, 256);
    let arguments = clipped(&req.tool_args_preview, 1800);
    let risk = clipped(&req.risk_summary, 1000);
    let mut body = format!("{title}\nTool: {tool}\nArguments:\n{arguments}\nRisk: {risk}");
    let mut html = format!(
        "<strong>{}</strong><br>Tool: {}<br>Arguments:<pre><code>{}</code></pre>Risk: {}",
        escape(&title),
        escape(&tool),
        escape(&arguments),
        escape(&risk),
    );
    if !mentions.is_empty() {
        let list = mentions.join(", ");
        body.push_str(&format!("\nApprovers: {list}"));
        html.push_str(&format!("<br>Approvers: {}", escape(&list)));
    }
    if let Some(diff) = &req.diff_preview {
        let diff = clipped(diff, 1800);
        body.push_str(&format!("\nDiff:\n{diff}"));
        html.push_str(&format!(
            "<pre><code class=\"language-diff\">{}</code></pre>",
            escape(&diff)
        ));
    }
    let hint = "React with ✅ to approve or ❌ to deny. In the thread, reply with approve or deny: <note>.";
    body.push_str(&format!("\n{hint}"));
    html.push_str(&format!("<br>{}", escape(hint)));
    json!({
        "msgtype": "m.text",
        "body": body,
        "format": "org.matrix.custom.html",
        "formatted_body": html,
        "m.mentions": {"user_ids": mentions},
        CARD: {"kind": "approval", "approval_id": req.approval_id},
    })
}

pub(crate) fn finish(req: &FinishRunArgs) -> Value {
    json!({
        "msgtype": "m.text",
        "body": format!(
            "[#{}] {} — {}\n{}",
            clipped(&req.short_code, 24),
            clipped(&req.agent_id, 128),
            clipped(&req.state, 64),
            clipped(&req.summary_markdown, 8_000),
        ),
    })
}

pub(crate) fn in_thread(mut content: Value, thread: Option<&EventId>) -> Value {
    if let Some(thread) = thread {
        content["m.relates_to"] = json!({
            "rel_type": "m.thread",
            "event_id": thread,
            "is_falling_back": true,
            "m.in_reply_to": {"event_id": thread},
        });
    }
    content
}

pub(crate) fn replacement(content: Value, target: &EventId) -> Value {
    let body = content["body"].as_str().unwrap_or_default();
    json!({
        "msgtype": "m.text",
        "body": format!("* {body}"),
        "m.new_content": content,
        "m.relates_to": {"rel_type": "m.replace", "event_id": target},
    })
}

pub(crate) fn reaction(target: &EventId, key: &str) -> Value {
    json!({"m.relates_to": {"rel_type": "m.annotation", "event_id": target, "key": key}})
}

fn clipped(text: &str, limit: usize) -> String {
    // Matrix limits the serialized event size, including copies in edits and encryption overhead.
    let end = text.floor_char_boundary(limit);
    let mut output: String = text[..end]
        .chars()
        .filter(|ch| !ch.is_control() || matches!(ch, '\n' | '\t'))
        .collect();
    if end < text.len() {
        output.push('…');
    }
    output
}

fn escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}
