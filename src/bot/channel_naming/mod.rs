//! Keep opted-in party channels in sync with their weekly timings.
mod render;
#[cfg(test)]
mod tests;
mod topic;

use std::sync::Arc;
use std::time::Duration;

use kanade_domain::catalog::BossTable;
use kanade_domain::scheduler::{ScheduleStore, Scope};
use tokio::sync::watch;
use twilight_model::channel::ChannelType;

use crate::discord::guild_cache::GuildCache;
use crate::discord::transport::{DiscordTransport, Outcome};
use topic::ManagedTopic;

pub(crate) async fn run(
    store: Arc<impl ScheduleStore + Send + Sync>,
    transport: Arc<impl DiscordTransport>,
    cache: Arc<GuildCache>,
    catalog: Arc<BossTable>,
    mut ready: watch::Receiver<bool>,
    mut stop: watch::Receiver<bool>,
) {
    tokio::select! {
        biased;
        _ = stop.wait_for(|s| *s) => return,
        result = ready.wait_for(|r| *r) => if result.is_err() { return },
    }
    loop {
        tokio::select! {
            biased;
            _ = stop.wait_for(|s| *s) => return,
            () = reconcile(&*store, &*transport, &cache, &catalog) => {}
        }
        tokio::select! {
            _ = stop.wait_for(|s| *s) => return,
            () = tokio::time::sleep(Duration::from_secs(300)) => {}
        }
    }
}

async fn reconcile(
    store: &impl ScheduleStore,
    transport: &impl DiscordTransport,
    cache: &GuildCache,
    catalog: &BossTable,
) {
    let mut managed_channels = cache.channels();
    managed_channels.retain(|channel| {
        channel.kind == ChannelType::GuildText
            && channel
                .topic
                .as_deref()
                .and_then(ManagedTopic::parse)
                .is_some()
    });
    if managed_channels.is_empty() {
        return;
    }
    let snapshot = match store.load(&Scope::Weeks(Vec::new())).await {
        Ok(snapshot) => snapshot,
        Err(error) => {
            kanade_log::log!(
                warn,
                "channel_naming_read_failed",
                error = error.to_string()
            );
            return;
        }
    };
    managed_channels.sort_unstable_by_key(|channel| channel.id);
    for cached in managed_channels {
        // A staff edit or opt-out can arrive while an earlier channel waits for Discord.
        let channel = match transport.naming_channel(cached.id).await {
            Outcome::Delivered(channel) => channel,
            failure => {
                kanade_log::log!(
                    warn,
                    "channel_naming_read_failed",
                    channel = cached.id.to_string(),
                    error = failure.failure_label()
                );
                continue;
            }
        };
        if channel.guild_id != Some(cache.guild_id()) || channel.kind != ChannelType::GuildText {
            continue;
        }
        let (Some(name), Some(topic)) = (channel.name.as_deref(), channel.topic.as_deref()) else {
            continue;
        };
        let Some(managed) = ManagedTopic::parse(topic) else {
            continue;
        };
        let channel_id = channel.id.to_string();
        let timings: Vec<_> = snapshot
            .fixed_runs
            .iter()
            .filter(|run| run.channel_id.as_deref() == Some(&channel_id))
            .collect();
        let rendered = render::render(&timings, managed.label(), catalog);
        let Some((next_name, next_topic)) = managed.desired(name, rendered) else {
            kanade_log::log!(warn, "channel_naming_topic_unusable", channel = channel_id);
            continue;
        };
        if next_name == name && next_topic == topic {
            continue;
        }
        let result = transport
            .edit_channel_name_topic(channel.id, &next_name, &next_topic)
            .await;
        if let Some(error) = result.failure_label() {
            kanade_log::log!(
                warn,
                "channel_naming_edit_failed",
                channel = channel_id,
                error
            );
        }
    }
}
