//! Listing and redeeming a channel's PokeIdle rewards, for the window and the
//! CLI. Only done when the user asks: nothing here runs on its own.

use anyhow::{Result, anyhow, bail};
use zeroize::Zeroizing;

use crate::kick::Kick;
use crate::rewards::Reward;
use crate::secrets::{self, TwitchCreds};
use crate::twitch::{self, Twitch};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Site {
    Twitch,
    Kick,
}

impl Site {
    pub fn parse(s: &str) -> Option<Site> {
        match s.to_ascii_lowercase().as_str() {
            "twitch" => Some(Site::Twitch),
            "kick" => Some(Site::Kick),
            _ => None,
        }
    }
}

/// A login read from the keyring (blocking: call outside the async runtime).
pub enum Creds {
    Twitch(TwitchCreds),
    Kick(Zeroizing<String>),
}

/// The login of one account.
pub fn load_creds(site: Site, account: &str) -> Result<Creds> {
    match site {
        Site::Twitch => secrets::load_twitch(account)?
            .map(Creds::Twitch)
            .ok_or_else(|| anyhow!("account {account} is not logged in to Twitch")),
        Site::Kick => secrets::load_kick(account)?
            .map(Creds::Kick)
            .ok_or_else(|| anyhow!("account {account} is not logged in to Kick")),
    }
}

#[derive(Clone, Debug, Default)]
pub struct ChannelRewards {
    /// The account's points on the channel, when the platform says.
    pub balance: Option<i64>,
    pub rewards: Vec<Reward>,
}

pub async fn list(creds: &Creds, channel: &str) -> Result<ChannelRewards> {
    match creds {
        Creds::Twitch(c) => {
            let (_, balance, rewards) = twitch_session(c).await?.channel_rewards(channel).await?;
            Ok(ChannelRewards { balance, rewards })
        }
        Creds::Kick(token) => {
            let kick = Kick::new(token)?;
            let rewards = kick.channel_rewards(channel).await?;
            let balance = kick.points(channel).await.ok();
            Ok(ChannelRewards { balance, rewards })
        }
    }
}

/// Re-reads the channel first, so the reward and the balance are current.
pub async fn redeem(creds: &Creds, channel: &str, reward_id: &str) -> Result<Reward> {
    let check = |balance: Option<i64>, rewards: &[Reward]| -> Result<Reward> {
        let reward = rewards
            .iter()
            .find(|r| r.id == reward_id)
            .cloned()
            .ok_or_else(|| anyhow!("that reward is no longer offered on {channel}"))?;
        if let Some(why) = &reward.blocked {
            bail!("{} on {channel} is {why}", reward.title);
        }
        if balance.is_some_and(|b| b < reward.cost) {
            bail!("not enough points on {channel}: {} needed", reward.cost);
        }
        Ok(reward)
    };
    match creds {
        Creds::Twitch(c) => {
            let tw = twitch_session(c).await?;
            let (channel_id, balance, rewards) = tw.channel_rewards(channel).await?;
            let reward = check(balance, &rewards)?;
            tw.redeem(&channel_id, &reward).await?;
            Ok(reward)
        }
        Creds::Kick(token) => {
            let kick = Kick::new(token)?;
            let rewards = kick.channel_rewards(channel).await?;
            let reward = check(kick.points(channel).await.ok(), &rewards)?;
            kick.redeem(channel, &reward.id).await?;
            Ok(reward)
        }
    }
}

async fn twitch_session(c: &TwitchCreds) -> Result<Twitch> {
    let http = twitch::http_client()?;
    let id = twitch::validate(&http, &c.access_token).await?;
    Twitch::new(http, &c.access_token, id.user_id).await
}
