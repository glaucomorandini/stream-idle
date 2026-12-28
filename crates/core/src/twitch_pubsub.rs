//! Twitch PubSub listener for raids. When a watched channel raids another
//! one, Twitch offers its viewers to join, which is worth channel points.
//!
//! `raid.<channel_id>` topics need no login. Protocol: LISTEN/UNLISTEN with
//! topics, a PING at least every 5 minutes, RECONNECT means reconnect.
//! Messages arrive as `{"type":"MESSAGE","data":{"topic":..,"message":"<json>"}}`;
//! a raid is an inner `{"type":"raid_update_v2","raid":{"id":..,"target_login":..}}`.

use std::time::Duration;

use anyhow::{Result, bail};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::sync::{mpsc, watch};
use tokio::time::Instant;
use tokio_tungstenite::tungstenite::Message;

const URL: &str = "wss://pubsub-edge.twitch.tv/v1";
const PING_EVERY: Duration = Duration::from_secs(240);
const PONG_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Raid {
    pub id: String,
    /// Channel id of the raiding channel (the one we watch).
    pub from_channel_id: String,
    pub target_login: String,
}

/// Runs until `topics` is closed. `topics` holds the channel ids to follow;
/// raids are sent to `raids`.
/// `tag` prefixes the log lines, e.g. `twitch[main]`.
pub async fn run(
    tag: String,
    mut topics: watch::Receiver<Vec<String>>,
    raids: mpsc::Sender<Raid>,
) {
    let mut backoff = Duration::from_secs(2);
    loop {
        // Idle without a socket while nothing is watched.
        while topics.borrow_and_update().is_empty() {
            if topics.changed().await.is_err() {
                return;
            }
        }
        let started = Instant::now();
        match session(&tag, &mut topics, &raids).await {
            Ok(()) => return, // topics closed
            Err(e) => {
                if started.elapsed() > Duration::from_secs(300) {
                    backoff = Duration::from_secs(2);
                }
                eprintln!(
                    "{tag}: raid listener: {e:#}; reconnecting in {}s",
                    backoff.as_secs()
                );
                tokio::time::sleep(backoff).await;
                backoff = (backoff * 2).min(Duration::from_secs(300));
            }
        }
    }
}

fn listen(kind: &str, ids: &[String]) -> Message {
    let topics: Vec<String> = ids.iter().map(|id| format!("raid.{id}")).collect();
    Message::Text(
        json!({"type": kind, "nonce": kind.to_lowercase(), "data": {"topics": topics}})
            .to_string()
            .into(),
    )
}

/// One connection. `Ok` only when `topics` is closed.
async fn session(
    tag: &str,
    topics: &mut watch::Receiver<Vec<String>>,
    raids: &mpsc::Sender<Raid>,
) -> Result<()> {
    let (mut ws, _) = tokio::time::timeout(
        Duration::from_secs(15),
        tokio_tungstenite::connect_async(URL),
    )
    .await??;
    let mut current = topics.borrow_and_update().clone();
    ws.send(listen("LISTEN", &current)).await?;

    let mut next_ping = Instant::now() + PING_EVERY;
    let mut pong_deadline: Option<Instant> = None;
    let mut tick = tokio::time::interval(Duration::from_secs(1));
    loop {
        tokio::select! {
            changed = topics.changed() => {
                if changed.is_err() {
                    let _ = ws.close(None).await;
                    return Ok(());
                }
                let wanted = topics.borrow_and_update().clone();
                let gone: Vec<String> = current.iter().filter(|t| !wanted.contains(t)).cloned().collect();
                let new: Vec<String> = wanted.iter().filter(|t| !current.contains(t)).cloned().collect();
                if !gone.is_empty() { ws.send(listen("UNLISTEN", &gone)).await?; }
                if !new.is_empty() { ws.send(listen("LISTEN", &new)).await?; }
                current = wanted;
                if current.is_empty() {
                    let _ = ws.close(None).await;
                    bail!("nothing to follow");
                }
            }
            m = ws.next() => match m {
                Some(Ok(Message::Text(t))) => {
                    let v: Value = serde_json::from_str(&t).unwrap_or(Value::Null);
                    match v["type"].as_str() {
                        Some("PONG") => pong_deadline = None,
                        Some("RECONNECT") => bail!("Twitch asked to reconnect"),
                        Some("RESPONSE") => {
                            if let Some(err) = v["error"].as_str().filter(|e| !e.is_empty()) {
                                eprintln!("{tag}: raid listener: Twitch refused the topics: {err}");
                            }
                        }
                        Some("MESSAGE") => {
                            if let Some(raid) = parse_raid(&v)
                                && raids.send(raid).await.is_err()
                            {
                                return Ok(());
                            }
                        }
                        _ => {}
                    }
                }
                Some(Ok(Message::Close(f))) => bail!("closed by Twitch: {f:?}"),
                Some(Ok(_)) => {}
                Some(Err(e)) => bail!("socket error: {e}"),
                None => bail!("socket ended"),
            },
            _ = tick.tick() => {
                let now = Instant::now();
                if pong_deadline.is_some_and(|d| now > d) {
                    bail!("no PONG from Twitch");
                }
                if now >= next_ping {
                    ws.send(Message::Text(r#"{"type":"PING"}"#.into())).await?;
                    pong_deadline = Some(now + PONG_TIMEOUT);
                    next_ping = now + PING_EVERY;
                }
            }
        }
    }
}

fn parse_raid(v: &Value) -> Option<Raid> {
    let topic = v.pointer("/data/topic")?.as_str()?;
    let from_channel_id = topic.strip_prefix("raid.")?.to_owned();
    let inner: Value = serde_json::from_str(v.pointer("/data/message")?.as_str()?).ok()?;
    if inner["type"].as_str()? != "raid_update_v2" {
        return None;
    }
    Some(Raid {
        id: inner.pointer("/raid/id")?.as_str()?.to_owned(),
        from_channel_id,
        target_login: inner
            .pointer("/raid/target_login")
            .and_then(Value::as_str)
            .unwrap_or("?")
            .to_owned(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn raid_messages_are_parsed() {
        let inner =
            json!({"type": "raid_update_v2", "raid": {"id": "r1", "target_login": "someone"}})
                .to_string();
        let v = json!({"type": "MESSAGE", "data": {"topic": "raid.123", "message": inner}});
        assert_eq!(
            parse_raid(&v),
            Some(Raid {
                id: "r1".into(),
                from_channel_id: "123".into(),
                target_login: "someone".into()
            })
        );
        let other = json!({"type": "MESSAGE", "data": {"topic": "raid.123",
            "message": json!({"type": "raid_cancel_v2"}).to_string()}});
        assert_eq!(parse_raid(&other), None);
    }
}
