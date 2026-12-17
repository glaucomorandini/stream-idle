//! Headless Twitch client: device-code login, live checks, "minute-watched"
//! events and channel-points bonus claims. No video is decoded: the client
//! fetches only the lowest-quality playlist and HEADs its newest segment, the
//! way a real player would show activity.
//!
//! Protocol details (client id, GQL persisted-query hashes, spade flow) come
//! from the open-source Twitch-Channel-Points-Miner-v2. Twitch can change any
//! of them without notice.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use reqwest::header::{AUTHORIZATION, HeaderValue};
use reqwest::{Client, StatusCode};
use serde_json::{Value, json};
use zeroize::Zeroizing;

use crate::Unauthorized;
use crate::rewards::{self, RawReward, Reward};
use crate::secrets::TwitchCreds;

/// Client id of the Twitch Android TV app. Device-code login works with it.
const CLIENT_ID: &str = "ue6666qo983tsx6so1t0vnawi233wa";
const FALLBACK_CLIENT_VERSION: &str = "ef928475-9403-42f2-8a34-55784bd08e16";
const USER_AGENT: &str = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 \
     (KHTML, like Gecko) Chrome/141.0.0.0 Safari/537.36";
const SCOPES: &str =
    "channel_read chat:read user_blocks_edit user_blocks_read user_follows_edit user_read";
const GQL_URL: &str = "https://gql.twitch.tv/gql";

mod op {
    pub const GET_ID_FROM_LOGIN: (&str, &str) = (
        "GetIDFromLogin",
        "94e82a7b1e3c21e186daa73ee2afc4b8f23bade1fbbff6fe8ac133f50a2f58ca",
    );
    pub const STREAM_INFO: (&str, &str) = (
        "VideoPlayerStreamInfoOverlayChannel",
        "198492e0857f6aedead9665c81c5a06d67b25b58034649687124083ff288597d",
    );
    pub const PLAYBACK_ACCESS_TOKEN: (&str, &str) = (
        "PlaybackAccessToken",
        "ed230aa1e33e07eebb8928504583da78a5173989fadfb1ac94be06a04f3cdbe9",
    );
    pub const CHANNEL_POINTS_CONTEXT: (&str, &str) = (
        "ChannelPointsContext",
        "7fe050e3761eb2cf258d70ee1a21cbd76fa8cf3d7e7b12fc437e7029d446b5e3",
    );
    pub const CLAIM_COMMUNITY_POINTS: (&str, &str) = (
        "ClaimCommunityPoints",
        "46aaeebe02c99afdf4fc97c7c0cba964124bf6b0af229395f1f6d1feed05b3d0",
    );
    pub const JOIN_RAID: (&str, &str) = (
        "JoinRaid",
        "c6a332a86d1087fbbb1a8623aa01bd1313d2386e7c63be60fdb2d1901f01a4ae",
    );
}

pub fn http_client() -> Result<Client> {
    Client::builder()
        .user_agent(USER_AGENT)
        .https_only(true)
        .timeout(Duration::from_secs(20))
        .build()
        .context("cannot build the HTTP client")
}

/// 32 random hex chars from the OS RNG.
fn random_hex32() -> Result<String> {
    let mut buf = [0u8; 16];
    getrandom::fill(&mut buf).map_err(|e| anyhow::anyhow!("cannot read the OS RNG: {e}"))?;
    Ok(buf.iter().map(|b| format!("{b:02x}")).collect())
}

// ---------- login ----------

pub struct DeviceCode {
    pub user_code: String,
    pub verification_uri: String,
    device_code: Zeroizing<String>,
    interval: Duration,
    expires_at: Instant,
}

pub async fn start_device_login(http: &Client) -> Result<DeviceCode> {
    let v: Value = http
        .post("https://id.twitch.tv/oauth2/device")
        .header("Client-Id", CLIENT_ID)
        .form(&[("client_id", CLIENT_ID), ("scopes", SCOPES)])
        .send()
        .await?
        .error_for_status()
        .context("Twitch refused the device-code request")?
        .json()
        .await?;
    let s = |k: &str| {
        v[k].as_str()
            .map(str::to_owned)
            .ok_or_else(|| anyhow!("device-code response has no '{k}'"))
    };
    Ok(DeviceCode {
        user_code: s("user_code")?,
        verification_uri: s("verification_uri")?,
        device_code: Zeroizing::new(s("device_code")?),
        interval: Duration::from_secs(v["interval"].as_u64().unwrap_or(5)),
        expires_at: Instant::now() + Duration::from_secs(v["expires_in"].as_u64().unwrap_or(1800)),
    })
}

/// Polls until the user enters the code at twitch.tv/activate.
pub async fn finish_device_login(http: &Client, code: DeviceCode) -> Result<TwitchCreds> {
    let mut interval = code.interval;
    loop {
        tokio::time::sleep(interval).await;
        if Instant::now() >= code.expires_at {
            bail!("the login code expired: run the login again");
        }
        let resp = http
            .post("https://id.twitch.tv/oauth2/token")
            .form(&[
                ("client_id", CLIENT_ID),
                ("device_code", code.device_code.as_str()),
                ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
            ])
            .send()
            .await?;
        let status = resp.status();
        let v: Value = resp.json().await.unwrap_or(Value::Null);
        if status.is_success() {
            let access_token = v["access_token"]
                .as_str()
                .ok_or_else(|| anyhow!("token response has no access_token"))?
                .to_owned();
            let refresh_token = v["refresh_token"].as_str().map(str::to_owned);
            return Ok(TwitchCreds {
                access_token,
                refresh_token,
            });
        }
        match v["message"].as_str().unwrap_or_default() {
            "authorization_pending" => {}
            "slow_down" => interval += Duration::from_secs(5),
            other => bail!("Twitch login failed ({status}): {other}"),
        }
    }
}

pub struct Identity {
    pub user_id: String,
    pub login: String,
    /// Seconds until the token expires; 0 means it does not expire.
    pub expires_in: u64,
}

pub async fn validate(http: &Client, token: &str) -> Result<Identity> {
    let resp = http
        .get("https://id.twitch.tv/oauth2/validate")
        .header(AUTHORIZATION, sensitive(&format!("OAuth {token}"))?)
        .send()
        .await?;
    if resp.status() == StatusCode::UNAUTHORIZED {
        bail!(Unauthorized("Twitch"));
    }
    let v: Value = resp.error_for_status()?.json().await?;
    Ok(Identity {
        user_id: v["user_id"].as_str().unwrap_or_default().to_owned(),
        login: v["login"].as_str().unwrap_or_default().to_owned(),
        expires_in: v["expires_in"].as_u64().unwrap_or(0),
    })
}

pub async fn revoke(http: &Client, token: &str) -> Result<()> {
    http.post("https://id.twitch.tv/oauth2/revoke")
        .form(&[("client_id", CLIENT_ID), ("token", token)])
        .send()
        .await?
        .error_for_status()
        .context("Twitch refused to revoke the token")?;
    Ok(())
}

fn sensitive(value: &str) -> Result<HeaderValue> {
    let mut h = HeaderValue::from_str(value).context("token is not a valid header value")?;
    h.set_sensitive(true);
    Ok(h)
}

// ---------- session ----------

#[derive(Clone, Debug)]
pub struct StreamInfo {
    pub broadcast_id: String,
}

pub struct Points {
    pub balance: i64,
    pub claim_id: Option<String>,
}

pub struct Twitch {
    http: Client,
    auth: HeaderValue,
    device_id: String,
    session_id: String,
    client_version: String,
    user_id: String,
    spade_url: Option<String>,
}

impl Twitch {
    pub async fn new(http: Client, token: &str, user_id: String) -> Result<Self> {
        let client_version = fetch_client_version(&http)
            .await
            .unwrap_or_else(|| FALLBACK_CLIENT_VERSION.to_owned());
        Ok(Self {
            auth: sensitive(&format!("OAuth {token}"))?,
            device_id: random_hex32()?,
            session_id: random_hex32()?[..16].to_owned(),
            client_version,
            user_id,
            spade_url: None,
            http,
        })
    }

    async fn gql(&self, (name, hash): (&str, &str), variables: Value) -> Result<Value> {
        let body = json!({
            "operationName": name,
            "variables": variables,
            "extensions": { "persistedQuery": { "version": 1, "sha256Hash": hash } },
        });
        self.post_gql(name, &body).await
    }

    /// A full GraphQL document instead of a persisted-query hash. Twitch
    /// accepts these with this client id; used where no stable hash is known.
    async fn gql_raw(&self, name: &str, query: &str, variables: Value) -> Result<Value> {
        self.post_gql(name, &json!({ "query": query, "variables": variables }))
            .await
    }

    async fn post_gql(&self, name: &str, body: &Value) -> Result<Value> {
        let v = self.post_gql_value(name, body, None).await?;
        if let Some(errors) = v.get("errors").and_then(Value::as_array) {
            let msgs: Vec<&str> = errors
                .iter()
                .filter_map(|e| e["message"].as_str())
                .collect();
            bail!("GQL {name}: {}", msgs.join("; "));
        }
        Ok(v)
    }

    /// The raw response, GraphQL errors included; `integrity` is Twitch's
    /// anti-bot token when a mutation asked for one.
    async fn post_gql_value(
        &self,
        name: &str,
        body: &Value,
        integrity: Option<&str>,
    ) -> Result<Value> {
        let mut req = self
            .http
            .post(GQL_URL)
            .header(AUTHORIZATION, self.auth.clone())
            .header("Client-Id", CLIENT_ID)
            .header("Client-Session-Id", &self.session_id)
            .header("Client-Version", &self.client_version)
            .header("X-Device-Id", &self.device_id);
        if let Some(token) = integrity {
            req = req.header("Client-Integrity", token);
        }
        let resp = req
            .json(body)
            .send()
            .await
            .with_context(|| format!("GQL {name}: request failed"))?;
        if resp.status() == StatusCode::UNAUTHORIZED {
            return Err(anyhow::Error::new(Unauthorized("Twitch")).context(format!("GQL {name}")));
        }
        resp.error_for_status()
            .with_context(|| format!("GQL {name}: HTTP error"))?
            .json()
            .await
            .with_context(|| format!("GQL {name}: response is not JSON"))
    }

    /// Twitch's anti-bot token for mutations that ask for one.
    async fn integrity_token(&self) -> Result<String> {
        let v: Value = self
            .http
            .post("https://gql.twitch.tv/integrity")
            .header(AUTHORIZATION, self.auth.clone())
            .header("Client-Id", CLIENT_ID)
            .header("Client-Session-Id", &self.session_id)
            .header("Client-Version", &self.client_version)
            .header("X-Device-Id", &self.device_id)
            .send()
            .await
            .context("integrity token request failed")?
            .error_for_status()
            .context("Twitch refused the integrity token")?
            .json()
            .await?;
        v["token"]
            .as_str()
            .map(str::to_owned)
            .ok_or_else(|| anyhow!("Twitch sent no integrity token"))
    }

    pub async fn channel_id(&self, login: &str) -> Result<Option<String>> {
        let v = self
            .gql(op::GET_ID_FROM_LOGIN, json!({ "login": login }))
            .await?;
        Ok(v.pointer("/data/user/id")
            .and_then(Value::as_str)
            .map(str::to_owned))
    }

    /// `None` when the channel is offline.
    pub async fn stream_info(&self, login: &str) -> Result<Option<StreamInfo>> {
        let v = self
            .gql(op::STREAM_INFO, json!({ "channel": login }))
            .await?;
        Ok(v.pointer("/data/user/stream/id")
            .and_then(Value::as_str)
            .map(|id| StreamInfo {
                broadcast_id: id.to_owned(),
            }))
    }

    pub async fn points(&self, login: &str) -> Result<Points> {
        let v = self
            .gql(op::CHANNEL_POINTS_CONTEXT, json!({ "channelLogin": login }))
            .await?;
        let cp = v
            .pointer("/data/community/channel/self/communityPoints")
            .ok_or_else(|| anyhow!("no channel-points data for {login}"))?;
        Ok(Points {
            balance: cp["balance"].as_i64().unwrap_or(0),
            claim_id: cp
                .pointer("/availableClaim/id")
                .and_then(Value::as_str)
                .map(str::to_owned),
        })
    }

    pub async fn claim_bonus(&self, channel_id: &str, claim_id: &str) -> Result<()> {
        let v = self
            .gql(
                op::CLAIM_COMMUNITY_POINTS,
                json!({ "input": { "channelID": channel_id, "claimID": claim_id } }),
            )
            .await?;
        if let Some(code) = v
            .pointer("/data/claimCommunityPoints/error/code")
            .and_then(Value::as_str)
        {
            bail!("claim refused: {code}");
        }
        Ok(())
    }

    /// Which of `logins` the account follows (missing = no such channel).
    pub async fn follow_status(&self, logins: &[String]) -> Result<HashMap<String, bool>> {
        const QUERY: &str = "query FollowStatus($logins: [String!]) { users(logins: $logins) { login self { follower { followedAt } } } }";
        let mut out = HashMap::new();
        for chunk in logins.chunks(50) {
            let v = self
                .gql_raw("FollowStatus", QUERY, json!({ "logins": chunk }))
                .await?;
            for u in v
                .pointer("/data/users")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                if let Some(login) = u["login"].as_str() {
                    let following = !u.pointer("/self/follower").is_none_or(Value::is_null);
                    out.insert(login.to_lowercase(), following);
                }
            }
        }
        Ok(out)
    }

    /// Follows a channel with go-live notifications off.
    pub async fn follow(&self, channel_id: &str) -> Result<()> {
        const MUTATION: &str = "mutation FollowUser($input: FollowUserInput!) { followUser(input: $input) { follow { disableNotifications } error { code } } }";
        let v = self
            .gql_raw(
                "FollowUser",
                MUTATION,
                json!({ "input": { "targetID": channel_id, "disableNotifications": true } }),
            )
            .await?;
        if let Some(code) = v
            .pointer("/data/followUser/error/code")
            .and_then(Value::as_str)
        {
            bail!("follow refused: {code}");
        }
        if v.pointer("/data/followUser/follow")
            .is_none_or(Value::is_null)
        {
            bail!("follow not confirmed by Twitch");
        }
        Ok(())
    }

    /// A channel's id, the account's balance there and its PokeIdle rewards.
    pub async fn channel_rewards(&self, login: &str) -> Result<(String, Option<i64>, Vec<Reward>)> {
        const QUERY: &str = "query ChannelRewards($login: String!) { user(login: $login) { id channel { self { communityPoints { balance } } communityPointsSettings { customRewards { id title prompt cost isEnabled isPaused isInStock cooldownExpiresAt } } } } }";
        let v = self
            .gql_raw("ChannelRewards", QUERY, json!({ "login": login }))
            .await?;
        let user = v
            .pointer("/data/user")
            .filter(|u| !u.is_null())
            .ok_or_else(|| anyhow!("channel {login} not found on Twitch"))?;
        let id = user["id"]
            .as_str()
            .ok_or_else(|| anyhow!("no id for {login}"))?
            .to_owned();
        let balance = user
            .pointer("/channel/self/communityPoints/balance")
            .and_then(Value::as_i64);
        let raw = user
            .pointer("/channel/communityPointsSettings/customRewards")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .map(|r| RawReward {
                id: r["id"].as_str().unwrap_or_default().to_owned(),
                title: r["title"].as_str().unwrap_or_default().to_owned(),
                about: r["prompt"].as_str().unwrap_or_default().to_owned(),
                cost: r["cost"].as_i64().unwrap_or(i64::MAX),
                enabled: r["isEnabled"].as_bool().unwrap_or(false),
                blocked: if r["isPaused"].as_bool() == Some(true) {
                    Some("paused by the channel".into())
                } else if r["isInStock"].as_bool() == Some(false) {
                    Some("out of stock".into())
                } else if !r["cooldownExpiresAt"].is_null() {
                    Some("cooling down".into())
                } else {
                    None
                },
            })
            .collect();
        Ok((id, balance, rewards::pokeidle(raw)))
    }

    /// Spends points on a reward. If Twitch asks for its anti-bot token,
    /// it is fetched once and the request is repeated.
    pub async fn redeem(&self, channel_id: &str, reward: &Reward) -> Result<()> {
        const MUTATION: &str = "mutation Redeem($input: RedeemCommunityPointsCustomRewardInput!) { redeemCommunityPointsCustomReward(input: $input) { redemption { id } error { code } } }";
        let prompt = (!reward.prompt.is_empty()).then_some(reward.prompt.as_str());
        let body = json!({ "query": MUTATION, "variables": { "input": {
            "channelID": channel_id, "cost": reward.cost, "prompt": prompt,
            "rewardID": reward.id, "title": reward.title, "transactionID": random_hex32()?,
        } } });
        let mut integrity: Option<String> = None;
        loop {
            let v = self
                .post_gql_value("Redeem", &body, integrity.as_deref())
                .await?;
            let errors = v["errors"].as_array().cloned().unwrap_or_default();
            let challenged = v.pointer("/extensions/challenge").is_some()
                || errors.iter().any(|e| {
                    e.pointer("/extensions/code").and_then(Value::as_str)
                        == Some("IntegrityCheckFailed")
                });
            if !challenged {
                if let Some(code) = v
                    .pointer("/data/redeemCommunityPointsCustomReward/error/code")
                    .and_then(Value::as_str)
                {
                    bail!("Twitch refused the redeem: {code}");
                }
                if let Some(msg) = errors.first().and_then(|e| e["message"].as_str()) {
                    bail!("Twitch refused the redeem: {msg}");
                }
                if v.pointer("/data/redeemCommunityPointsCustomReward/redemption/id")
                    .is_none_or(Value::is_null)
                {
                    bail!("Twitch did not confirm the redeem");
                }
                return Ok(());
            }
            if integrity.is_some() {
                bail!("Twitch's anti-bot check refused the redeem");
            }
            integrity = Some(self.integrity_token().await?);
        }
    }

    pub async fn join_raid(&self, raid_id: &str) -> Result<()> {
        self.gql(op::JOIN_RAID, json!({ "input": { "raidID": raid_id } }))
            .await?;
        Ok(())
    }

    /// One "minute" of watching: touch the lowest-quality stream, then send
    /// the minute-watched event to the spade endpoint.
    pub async fn watch_minute(
        &mut self,
        login: &str,
        channel_id: &str,
        s: &StreamInfo,
    ) -> Result<()> {
        self.touch_lowest_quality(login).await?;
        let spade = self.spade_url(login).await?.to_owned();
        let event = json!([{
            "event": "minute-watched",
            "properties": {
                "channel_id": channel_id,
                "broadcast_id": s.broadcast_id,
                "player": "site",
                "user_id": self.user_id,
                "live": true,
                "channel": login,
            }
        }]);
        let data = BASE64.encode(serde_json::to_vec(&event)?);
        let resp = self
            .http
            .post(&spade)
            .form(&[("data", data)])
            .send()
            .await?;
        if resp.status() != StatusCode::NO_CONTENT {
            bail!("minute-watched rejected: HTTP {}", resp.status());
        }
        Ok(())
    }

    async fn touch_lowest_quality(&self, login: &str) -> Result<()> {
        let v = self
            .gql(
                op::PLAYBACK_ACCESS_TOKEN,
                json!({
                    "login": login, "isLive": true, "isVod": false, "vodID": "",
                    "playerType": "site", "platform": "web",
                }),
            )
            .await?;
        let tok = v
            .pointer("/data/streamPlaybackAccessToken")
            .ok_or_else(|| anyhow!("no playback token for {login}"))?;
        let (Some(sig), Some(value)) = (tok["signature"].as_str(), tok["value"].as_str()) else {
            bail!("playback token for {login} has no signature/value");
        };
        // These URLs carry playback tokens: keep them out of error messages and logs.
        let master = self
            .http
            .get(format!(
                "https://usher.ttvnw.net/api/channel/hls/{login}.m3u8"
            ))
            .query(&[("sig", sig), ("token", value)])
            .send()
            .await
            .and_then(reqwest::Response::error_for_status)
            .map_err(reqwest::Error::without_url)
            .context("master playlist")?
            .text()
            .await?;
        // Twitch lists variants from best to worst: the last one is the lowest.
        let variant = last_uri(&master).ok_or_else(|| anyhow!("empty master playlist"))?;
        let media = self
            .http
            .get(variant)
            .send()
            .await
            .and_then(reqwest::Response::error_for_status)
            .map_err(reqwest::Error::without_url)
            .context("media playlist")?
            .text()
            .await?;
        let segment = last_uri(&media).ok_or_else(|| anyhow!("empty media playlist"))?;
        self.http
            .head(segment)
            .send()
            .await
            .and_then(reqwest::Response::error_for_status)
            .map_err(reqwest::Error::without_url)
            .context("stream segment")?;
        Ok(())
    }

    /// Spade URL comes from the web player's settings script; cached after the first fetch.
    async fn spade_url(&mut self, login: &str) -> Result<&str> {
        if self.spade_url.is_none() {
            let page = self
                .http
                .get(format!("https://www.twitch.tv/{login}"))
                .send()
                .await?
                .text()
                .await?;
            let settings = [
                "https://static.twitchcdn.net/config/settings.",
                "https://assets.twitch.tv/config/settings.",
            ]
            .iter()
            .find_map(|p| between_incl(&page, p, ".js"))
            .ok_or_else(|| anyhow!("settings script not found on the channel page"))?;
            let js = self.http.get(settings).send().await?.text().await?;
            let spade = between(&js, "\"spade_url\":\"", "\"")
                .ok_or_else(|| anyhow!("spade_url not found in the settings script"))?;
            self.spade_url = Some(spade.to_owned());
        }
        Ok(self.spade_url.as_deref().unwrap_or_default())
    }
}

async fn fetch_client_version(http: &Client) -> Option<String> {
    let page = http
        .get("https://www.twitch.tv")
        .send()
        .await
        .ok()?
        .text()
        .await
        .ok()?;
    let id = between(&page, "window.__twilightBuildID=\"", "\"")?;
    (id.len() == 36 && id.chars().all(|c| c.is_ascii_hexdigit() || c == '-')).then(|| id.to_owned())
}

fn last_uri(playlist: &str) -> Option<&str> {
    playlist
        .lines()
        .map(str::trim)
        .rfind(|l| !l.is_empty() && !l.starts_with('#'))
}

/// Text between `start` and the next `end`, both excluded.
fn between<'a>(hay: &'a str, start: &str, end: &str) -> Option<&'a str> {
    let from = hay.find(start)? + start.len();
    let len = hay[from..].find(end)?;
    Some(&hay[from..from + len])
}

/// Text from `start` up to and including the next `end`.
fn between_incl<'a>(hay: &'a str, start: &str, end: &str) -> Option<&'a str> {
    let from = hay.find(start)?;
    let len = hay[from..].find(end)? + end.len();
    Some(&hay[from..from + len])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn last_uri_skips_tags_and_blank_lines() {
        let m3u8 = "#EXTM3U\n#EXT-X-STREAM-INF:X\nhttps://a/720.m3u8\n#EXT-X-STREAM-INF:Y\nhttps://a/160.m3u8\n\n";
        assert_eq!(last_uri(m3u8), Some("https://a/160.m3u8"));
        assert_eq!(last_uri("#EXTM3U\n"), None);
    }

    #[test]
    fn between_helpers() {
        let s = r#"x "spade_url":"https://spade.example/a" y"#;
        assert_eq!(
            between(s, "\"spade_url\":\"", "\""),
            Some("https://spade.example/a")
        );
        let p = r#"<script src="https://assets.twitch.tv/config/settings.abc123.js"></script>"#;
        assert_eq!(
            between_incl(p, "https://assets.twitch.tv/config/settings.", ".js"),
            Some("https://assets.twitch.tv/config/settings.abc123.js")
        );
    }
}
