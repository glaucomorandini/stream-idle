//! Headless Kick client: account check, channel info, points balance and the
//! viewer-presence websocket the kick.com web player uses to report watch time.
//!
//! Protocol (observed from the kick.com web app; documented in the research
//! notes of github.com/jakeayy/kick-level-farm, which this code does not copy):
//! - every endpoint takes the `session_token` cookie as a Bearer token;
//! - `GET websockets.kick.com/viewer/v1/token` (with the public
//!   `X-CLIENT-TOKEN`) gives a one-shot token for
//!   `wss://websockets.kick.com/viewer/v1/connect?token=…`;
//! - on that socket the player sends a `tracking.user.watch.livestream`
//!   event when playback starts and then every `interval` seconds, a
//!   `channel_handshake` every 15 s and a `ping` every 30 s.
//!
//! Kick's firewall rejects reqwest over HTTP/1.1, so the client must speak HTTP/2.

use std::time::Duration;

use crate::rewards::{self, RawReward, Reward};
use crate::{RateLimited, Unauthorized};
use anyhow::{Context, Result, anyhow, bail};
use futures_util::{SinkExt, StreamExt};
use reqwest::header::{self, AUTHORIZATION, HeaderMap, HeaderValue};
use reqwest::{Client, StatusCode};
use serde_json::{Value, json};
use tokio::time::Instant;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use zeroize::Zeroizing;

const USER_AGENT: &str = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 \
     (KHTML, like Gecko) Chrome/141.0.0.0 Safari/537.36";
/// Public constant from the kick.com web bundle (NEXT_PUBLIC_WEBSOCKET_CLIENT_TOKEN).
const WS_CLIENT_TOKEN: &str = "e1393935a959b4020a4491574f6490129f678acdaa92760471263db43487f823";
const MAIN: &str = "https://kick.com";
const VIEWER_TOKEN_URL: &str = "https://websockets.kick.com/viewer/v1/token";
const VIEWER_WS_URL: &str = "wss://websockets.kick.com/viewer/v1/connect";
const DEFAULT_WATCH_INTERVAL: Duration = Duration::from_secs(120);
const HANDSHAKE_EVERY: Duration = Duration::from_secs(15);
const PING_EVERY: Duration = Duration::from_secs(30);
/// The server answers each ping and sends nothing else: two missed rounds mean a dead socket.
const SILENCE_LIMIT: Duration = Duration::from_secs(75);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Live {
    pub channel_id: u64,
    pub livestream_id: u64,
    pub vod_id: String,
}

#[derive(Clone, Debug)]
pub struct ChannelInfo {
    pub live: Option<Live>,
}

#[derive(Clone)]
pub struct Kick {
    http: Client,
    auth: HeaderValue,
}

impl Kick {
    pub fn new(session_token: &str) -> Result<Self> {
        let mut headers = HeaderMap::new();
        headers.insert(header::ACCEPT, HeaderValue::from_static("application/json"));
        headers.insert(
            header::ACCEPT_LANGUAGE,
            HeaderValue::from_static("en-US,en;q=0.9"),
        );
        headers.insert("x-app-platform", HeaderValue::from_static("web"));
        headers.insert(header::ORIGIN, HeaderValue::from_static(MAIN));
        headers.insert(
            header::REFERER,
            HeaderValue::from_static("https://kick.com/"),
        );
        let http = Client::builder()
            .user_agent(USER_AGENT)
            .default_headers(headers)
            .https_only(true)
            .timeout(Duration::from_secs(20))
            .build()
            .context("cannot build the HTTP client")?;
        let mut auth = HeaderValue::from_str(&format!("Bearer {session_token}"))
            .context("the Kick token is not a valid header value")?;
        auth.set_sensitive(true);
        Ok(Self { http, auth })
    }

    /// GET with the session. A 5xx is retried once after a second (Kick
    /// answers 500 now and then); 429 becomes [`RateLimited`].
    async fn get(&self, url: &str) -> Result<Option<Value>> {
        let mut resp = self.send_get(url).await?;
        if resp.status().is_server_error() {
            tokio::time::sleep(Duration::from_secs(1)).await;
            resp = self.send_get(url).await?;
        }
        match resp.status() {
            s if s.is_success() => Ok(Some(
                resp.json()
                    .await
                    .with_context(|| format!("GET {url}: not JSON"))?,
            )),
            StatusCode::NOT_FOUND => Ok(None),
            StatusCode::UNAUTHORIZED => bail!(Unauthorized("Kick")),
            StatusCode::TOO_MANY_REQUESTS => {
                let retry_after = resp
                    .headers()
                    .get(header::RETRY_AFTER)
                    .and_then(|v| v.to_str().ok())
                    .and_then(|v| v.trim().parse::<u64>().ok())
                    .map(Duration::from_secs);
                Err(anyhow::Error::new(RateLimited {
                    platform: "Kick",
                    retry_after,
                })
                .context(format!("GET {url}")))
            }
            StatusCode::FORBIDDEN => {
                let body = resp.text().await.unwrap_or_default();
                if body.contains("cf-") || body.contains("security policy") {
                    bail!("GET {url}: blocked by Kick's firewall (HTTP 403)");
                }
                bail!("GET {url}: HTTP 403");
            }
            s => bail!("GET {url}: HTTP {s}"),
        }
    }

    async fn send_get(&self, url: &str) -> Result<reqwest::Response> {
        self.http
            .get(url)
            .header(AUTHORIZATION, self.auth.clone())
            .send()
            .await
            .with_context(|| format!("GET {url}"))
    }

    /// The logged-in username, or `None` when Kick does not accept the token.
    /// Kick answers an invalid token with `200 {}`, not 401.
    pub async fn me(&self) -> Result<Option<String>> {
        let v = self
            .get(&format!("{MAIN}/api/v1/user"))
            .await?
            .unwrap_or(Value::Null);
        Ok(match (v["id"].as_u64(), v["username"].as_str()) {
            (Some(_), Some(name)) => Some(name.to_owned()),
            _ => None,
        })
    }

    /// `None` when the channel does not exist.
    pub async fn channel(&self, slug: &str) -> Result<Option<ChannelInfo>> {
        let Some(v) = self
            .get(&format!("{MAIN}/api/v2/channels/{slug}/info"))
            .await?
        else {
            return Ok(None);
        };
        let channel_id = v["id"]
            .as_u64()
            .ok_or_else(|| anyhow!("{slug}: channel info has no id"))?;
        let ls = &v["livestream"];
        let live = match (ls["id"].as_u64(), ls["is_live"].as_bool()) {
            (Some(livestream_id), Some(true)) => Some(Live {
                channel_id,
                livestream_id,
                vod_id: ls["vod_id"].as_str().unwrap_or_default().to_owned(),
            }),
            _ => None,
        };
        Ok(Some(ChannelInfo { live }))
    }

    /// Whether the account follows the channel; `None` when Kick does not say.
    /// (Following is read here only: Kick's bot protection blocks automated follows.)
    pub async fn is_following(&self, slug: &str) -> Result<Option<bool>> {
        let v = self
            .get(&format!("{MAIN}/api/v2/channels/{slug}/me"))
            .await?;
        Ok(v.and_then(|v| v["is_following"].as_bool()))
    }

    /// The channel's PokeIdle rewards.
    pub async fn channel_rewards(&self, slug: &str) -> Result<Vec<Reward>> {
        let v = self
            .get(&format!("{MAIN}/api/v2/channels/{slug}/rewards"))
            .await?
            .ok_or_else(|| anyhow!("channel {slug} not found on Kick"))?;
        let raw = v["data"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|r| RawReward {
                id: match &r["id"] {
                    Value::String(s) => s.clone(),
                    other => other.to_string(),
                },
                title: r["title"].as_str().unwrap_or_default().to_owned(),
                about: r["description"].as_str().unwrap_or_default().to_owned(),
                cost: r["cost"].as_i64().unwrap_or(i64::MAX),
                enabled: r["is_enabled"].as_bool().unwrap_or(false),
                blocked: (r["is_paused"].as_bool() == Some(true))
                    .then(|| "paused by the channel".into()),
            })
            .collect();
        Ok(rewards::pokeidle(raw))
    }

    /// Spends points on a reward (not behind Kick's bot protection, unlike follows).
    pub async fn redeem(&self, slug: &str, reward_id: &str) -> Result<()> {
        let url = format!("{MAIN}/api/v2/channels/{slug}/rewards/{reward_id}/redeem");
        let resp = self
            .http
            .post(&url)
            .header(AUTHORIZATION, self.auth.clone())
            .json(&json!({ "transaction_id": rewards::transaction_id(), "message": "" }))
            .send()
            .await
            .with_context(|| format!("POST {url}"))?;
        let status = resp.status();
        if status.is_success() {
            return Ok(());
        }
        match status {
            StatusCode::UNAUTHORIZED => bail!(Unauthorized("Kick")),
            StatusCode::TOO_MANY_REQUESTS => {
                bail!(RateLimited {
                    platform: "Kick",
                    retry_after: None
                })
            }
            _ => {
                let v: Value = resp.json().await.unwrap_or(Value::Null);
                let msg: String = v["message"]
                    .as_str()
                    .unwrap_or_default()
                    .chars()
                    .take(120)
                    .collect();
                bail!("Kick refused the redeem: HTTP {status} {msg}")
            }
        }
    }

    pub async fn points(&self, slug: &str) -> Result<i64> {
        let v = self
            .get(&format!("{MAIN}/api/v2/channels/{slug}/points"))
            .await?
            .ok_or_else(|| anyhow!("{slug}: no points data"))?;
        v.pointer("/data/points")
            .and_then(Value::as_i64)
            .ok_or_else(|| anyhow!("{slug}: points response has no data.points"))
    }

    /// Whether the channel has points enabled, and how often the player reports watch time.
    pub async fn points_settings(&self, slug: &str) -> (bool, Duration) {
        let url = format!("{MAIN}/api/v2/channels/{slug}/channel-points/channel-settings");
        let Ok(Some(v)) = self.get(&url).await else {
            return (true, DEFAULT_WATCH_INTERVAL);
        };
        let enabled = v
            .pointer("/data/channel_points_enabled")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let interval = v
            .pointer("/data/web_watch_event_interval_seconds")
            .and_then(Value::as_u64)
            .filter(|s| (30..=600).contains(s))
            .map_or(DEFAULT_WATCH_INTERVAL, Duration::from_secs);
        (enabled, interval)
    }

    async fn viewer_token(&self) -> Result<Zeroizing<String>> {
        let resp = self
            .http
            .get(VIEWER_TOKEN_URL)
            .header(AUTHORIZATION, self.auth.clone())
            .header("X-CLIENT-TOKEN", WS_CLIENT_TOKEN)
            .send()
            .await
            .context("viewer token request failed")?;
        if resp.status() == StatusCode::UNAUTHORIZED {
            bail!(Unauthorized("Kick"));
        }
        let v: Value = resp
            .error_for_status()
            .context("viewer token")?
            .json()
            .await?;
        let token = v
            .pointer("/data/token")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow!("viewer token response has no data.token"))?;
        Ok(Zeroizing::new(token.to_owned()))
    }

    /// Keeps a viewer socket open for one live stream and reports watch time
    /// until the socket fails.
    pub async fn watch(&self, live: &Live, interval: Duration) -> Result<()> {
        let token = self.viewer_token().await?;
        let mut req = format!("{VIEWER_WS_URL}?token={}", token.as_str())
            .into_client_request()
            .context("bad viewer socket URL")?;
        let h = req.headers_mut();
        h.insert(header::ORIGIN, HeaderValue::from_static(MAIN));
        h.insert(header::USER_AGENT, HeaderValue::from_static(USER_AGENT));
        h.insert(
            header::ACCEPT_LANGUAGE,
            HeaderValue::from_static("en-US,en;q=0.9"),
        );
        let (mut ws, _) = tokio::time::timeout(
            Duration::from_secs(15),
            tokio_tungstenite::connect_async(req),
        )
        .await
        .context("viewer socket connect timed out")?
        .context("viewer socket connect failed")?;

        let watch = text(json!({"type": "user_event", "data": {"message": {
            "name": "tracking.user.watch.livestream",
            "channel_id": live.channel_id,
            "livestream_id": live.livestream_id,
            "vod_id": live.vod_id,
        }}}));
        let handshake = text(json!({"type": "channel_handshake",
            "data": {"message": {"channelId": live.channel_id.to_string()}}}));
        let ping = text(json!({"type": "ping"}));

        // Mirror the player: watch event on start, then the handshake.
        ws.send(watch.clone()).await?;
        ws.send(handshake.clone()).await?;

        let start = Instant::now();
        let (mut next_watch, mut next_handshake, mut next_ping) = (
            start + interval,
            start + HANDSHAKE_EVERY,
            start + PING_EVERY,
        );
        let mut last_rx = start;
        let mut heard = false;
        let mut tick = tokio::time::interval(Duration::from_secs(1));
        loop {
            tokio::select! {
                m = ws.next() => match m {
                    Some(Ok(Message::Close(f))) => bail!("viewer socket closed by Kick: {f:?}"),
                    Some(Ok(_)) => { last_rx = Instant::now(); heard = true; }
                    Some(Err(e)) => bail!("viewer socket error: {e}"),
                    None => bail!("viewer socket ended"),
                },
                _ = tick.tick() => {
                    let now = Instant::now();
                    // Only after a first reply, so a server that never answers pings
                    // does not cause a reconnect loop.
                    if heard && now - last_rx > SILENCE_LIMIT {
                        bail!("no reply from Kick in {}s", SILENCE_LIMIT.as_secs());
                    }
                    if now >= next_ping { ws.send(ping.clone()).await?; next_ping = now + PING_EVERY; }
                    if now >= next_handshake { ws.send(handshake.clone()).await?; next_handshake = now + HANDSHAKE_EVERY; }
                    if now >= next_watch {
                        ws.send(watch.clone()).await?;
                        next_watch = now + interval;
                    }
                }
            }
        }
    }
}

fn text(v: Value) -> Message {
    Message::Text(v.to_string().into())
}
