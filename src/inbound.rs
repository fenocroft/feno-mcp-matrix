use std::time::Duration;

use anyhow::Result;
use feno_plugin_sdk::chat::{ChatInboundEmitter, InboundChatAction, InboundChatParams};
use matrix_sdk::{
    Client, Room,
    config::{RequestConfig, SyncSettings},
    ruma::{EventId, RoomId, UserId},
};
use serde_json::Value;

use crate::{
    SYNC_TIMEOUT,
    render::{APPROVE, CANCEL, CARD, DENY},
};

pub(crate) async fn listen(
    client: &Client,
    own_user: &UserId,
    mut token: String,
    emitter: &ChatInboundEmitter,
) -> Result<()> {
    let mut backoff = Duration::from_secs(1);
    loop {
        let batch = match client
            .sync_once(
                SyncSettings::new()
                    .token(token.clone())
                    .timeout(SYNC_TIMEOUT),
            )
            .await
        {
            Ok(batch) => batch,
            Err(_) => {
                tracing::warn!(
                    ?backoff,
                    "Matrix sync failed; retrying with the previous token"
                );
                tokio::time::sleep(backoff).await;
                backoff = (backoff * 2).min(Duration::from_secs(60));
                continue;
            }
        };
        backoff = Duration::from_secs(1);
        for (room_id, updates) in batch.rooms.joined {
            for event in updates.timeline.events {
                if let Ok(event) = serde_json::from_str(event.raw().json().get())
                    && let Some(params) = normalize(client, own_user, &room_id, &event).await
                {
                    emitter.emit(params).await?;
                }
            }
        }
        token = batch.next_batch;
    }
}

async fn normalize(
    client: &Client,
    own_user: &UserId,
    room_id: &RoomId,
    event: &Value,
) -> Option<InboundChatParams> {
    let actor = <&UserId>::try_from(event["sender"].as_str()?).ok()?;
    if actor == own_user
        || event.get("state_key").is_some()
        || !event["unsigned"]["redacted_because"].is_null()
    {
        return None;
    }
    let source = valid_event_id(&event["event_id"])?;
    let content = &event["content"];
    let (thread, reply, action) = match event["type"].as_str()? {
        "m.room.message" => message(own_user, content)?,
        "m.reaction" => {
            let relation = &content["m.relates_to"];
            if relation["rel_type"] != "m.annotation" {
                return None;
            }
            let key = relation["key"].as_str()?.trim_end_matches('\u{fe0f}');
            if !matches!(key, APPROVE | DENY | CANCEL) {
                return None;
            }
            let target = valid_event_id(&relation["event_id"])?;
            let room = client.get_room(room_id)?;
            let card = fetch_card(&room, target, own_user).await?;
            let marker = &card["content"][CARD];
            let (thread, _) = relations(&card["content"]);
            let (thread, action) = match (marker["kind"].as_str()?, key) {
                ("approval", APPROVE | DENY) => (
                    thread,
                    InboundChatAction::ApprovalDecision {
                        approval_id: marker["approval_id"].as_str()?.to_owned(),
                        approved: key == APPROVE,
                        note: None,
                    },
                ),
                ("status", CANCEL) => (
                    thread.or(Some(target)),
                    InboundChatAction::CancelRun {
                        run_id: marker["run_id"].as_str()?.to_owned(),
                    },
                ),
                _ => return None,
            };
            (
                thread.map(ToString::to_string),
                Some(target.to_string()),
                action,
            )
        }
        _ => return None,
    };
    Some(InboundChatParams {
        platform: None,
        actor_id: actor.to_string(),
        channel_id: room_id.to_string(),
        thread_id: thread,
        source_msg_id: source.to_string(),
        reply_to_msg_id: reply,
        action,
    })
}

async fn fetch_card(room: &Room, target: &EventId, own_user: &UserId) -> Option<Value> {
    let request = RequestConfig::default()
        .timeout(Duration::from_secs(5))
        .retry_limit(2);
    let event = match room.event(target, Some(request)).await {
        Ok(event) => event,
        Err(_) => {
            tracing::warn!("could not resolve a Matrix reaction target");
            return None;
        }
    };
    let card: Value = serde_json::from_str(event.raw().json().get()).ok()?;
    // Only the dedicated bot account can designate approval and cancellation targets.
    (card["sender"] == own_user.as_str()
        && card["event_id"] == target.as_str()
        && card["room_id"]
            .as_str()
            .is_none_or(|id| id == room.room_id().as_str())
        && card.get("state_key").is_none()
        && card["type"] == "m.room.message"
        && card["unsigned"]["redacted_because"].is_null()
        && card["content"]["m.relates_to"]["rel_type"] != "m.replace")
        .then_some(card)
}

fn message(
    own_user: &UserId,
    content: &Value,
) -> Option<(Option<String>, Option<String>, InboundChatAction)> {
    if content["msgtype"] != "m.text" || content["m.relates_to"]["rel_type"] == "m.replace" {
        return None;
    }
    let (thread, reply) = relations(content);
    let mut text = content["body"].as_str()?;
    if valid_event_id(&content["m.relates_to"]["m.in_reply_to"]["event_id"]).is_some()
        && (text.starts_with("> <@") || text.starts_with("> * <@"))
        && let Some((fallback, body)) = text.split_once("\n\n")
        && fallback.lines().all(|line| line.starts_with('>'))
    {
        text = body;
    }
    let text = text.trim();
    if text.is_empty() {
        return None;
    }
    if thread.is_some() || reply.is_some() {
        return Some((
            thread.map(ToString::to_string),
            reply.map(ToString::to_string),
            InboundChatAction::ThreadMessage { text: text.into() },
        ));
    }

    let mentioned = content["m.mentions"]["user_ids"]
        .as_array()
        .is_some_and(|users| users.iter().any(|user| user == own_user.as_str()));
    let local_mention = format!("@{}", own_user.localpart());
    let prompt = ["/feno", own_user.as_str(), &local_mention]
        .iter()
        .find_map(|command| strip_command(text, command))
        .or_else(|| mentioned.then_some(text))?;
    if prompt.is_empty() {
        return None;
    }
    Some((
        None,
        None,
        InboundChatAction::Trigger {
            agent_id: None,
            mode: None,
            prompt: prompt.into(),
        },
    ))
}

fn strip_command<'a>(text: &'a str, command: &str) -> Option<&'a str> {
    let remainder = text.strip_prefix(command)?;
    let remainder = remainder.strip_prefix([':', ',']).unwrap_or(remainder);
    match remainder.chars().next() {
        None => Some(""),
        Some(c) if c.is_whitespace() => Some(remainder.trim()),
        _ => None,
    }
}

fn relations(content: &Value) -> (Option<&EventId>, Option<&EventId>) {
    let relation = &content["m.relates_to"];
    let thread = (relation["rel_type"] == "m.thread")
        .then(|| valid_event_id(&relation["event_id"]))
        .flatten();
    let reply = (relation["is_falling_back"] != true)
        .then(|| valid_event_id(&relation["m.in_reply_to"]["event_id"]))
        .flatten();
    (thread, reply)
}

fn valid_event_id(value: &Value) -> Option<&EventId> {
    <&EventId>::try_from(value.as_str()?).ok()
}
