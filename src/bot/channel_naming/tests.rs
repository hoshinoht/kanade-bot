use std::path::Path;

use kanade_domain::schedule::{Change, ChangeSet, FixedRun};
use kanade_store::SqliteStore;
use serde_json::json;
use twilight_model::{channel::Channel, id::Id};

use super::*;
use crate::discord::transport::{FakeDiscord, Op, RejectionKind, Step};

fn channel(id: &str, name: &str, topic: &str) -> Channel {
    serde_json::from_value(json!({
        "id": id, "guild_id": "1", "type": 0, "name": name, "topic": topic
    }))
    .unwrap()
}

fn catalog() -> BossTable {
    kanade_files::load_catalog(&Path::new(env!("CARGO_MANIFEST_DIR")).join("boss/bosses.yaml"))
        .unwrap()
}

async fn assign(store: &SqliteStore, timing_id: &str, channel: &str) {
    let timing = FixedRun {
        id: timing_id.into(),
        owner_id: "11".into(),
        channel_id: Some(channel.into()),
        bosses: vec!["XKalos".into()],
        weekday: chrono::Weekday::Sat,
        time: chrono::NaiveTime::from_hms_opt(20, 0, 0).unwrap(),
        participants: vec!["11".into(), "12".into(), "13".into()],
        note: None,
        attendance_default: Default::default(),
        standing: vec![],
        owner_pinned: false,
    };
    let revision = store
        .load(&Scope::Weeks(Vec::new()))
        .await
        .unwrap()
        .revision;
    store
        .commit(
            revision,
            ChangeSet {
                changes: vec![Change::PutFixedRun(timing)],
            },
            kanade_store::conformance::meta(),
        )
        .await
        .unwrap();
}

#[tokio::test]
async fn moves_restore_the_old_channel_and_rename_only_opted_in_destinations() {
    let store = SqliteStore::open_temp().await;
    let discord = FakeDiscord::new();
    let cache = GuildCache::new(Id::new(1));
    let catalog = catalog();
    let sync = || reconcile(&store, &discord, &cache, &catalog);
    let edit = Op::EditChannelNameTopic;
    let original = channel("100", "first-party", "Party notes\n[kanade-runs]");
    let destination = channel("200", "second-party", "[kanade-runs jomi]");
    assign(&store, "weekly", "100").await;
    sync().await;
    assert_eq!(discord.count(Op::NamingChannel), 0);

    for entry in [&original, &destination] {
        cache.put_channel(entry);
    }
    discord.seed_channels(
        cache.guild_id(),
        vec![original.clone(), destination.clone()],
    );
    discord.script(edit, Step::Reject(RejectionKind::MissingPermissions));
    sync().await;
    sync().await;
    sync().await;
    assert_eq!(
        discord.count(edit),
        2,
        "one rejection, one retry, then idempotent"
    );
    let Outcome::Delivered(channels) = discord.guild_channels(cache.guild_id()).await else {
        panic!("seeded channels")
    };
    assert_eq!(channels[0].name.as_deref(), Some("xkalos"));
    assert!(
        channels[0]
            .topic
            .as_deref()
            .unwrap()
            .contains("Extreme 3-man")
    );
    assert_eq!(channels[1], destination);

    assign(&store, "weekly", "200").await;
    sync().await;
    assert_eq!(discord.count(edit), 4);
    let Outcome::Delivered(mut channels) = discord.guild_channels(cache.guild_id()).await else {
        panic!("seeded channels")
    };
    assert_eq!(channels[0], original);
    assert_eq!(channels[1].name.as_deref(), Some("jomi-xkalos"));

    // Staff opt out in Discord before the channel update reaches the cache.
    channels[0].topic = Some("Staff-managed notes".into());
    discord.seed_channels(cache.guild_id(), channels);
    assign(&store, "weekly", "100").await;
    sync().await;
    assert_eq!(
        discord.count(edit),
        5,
        "only the vacated channel is restored"
    );
    let Outcome::Delivered(channels) = discord.guild_channels(cache.guild_id()).await else {
        panic!("seeded channels")
    };
    assert_eq!(channels[0].name, original.name);
    assert_eq!(channels[0].topic.as_deref(), Some("Staff-managed notes"));
    assert_eq!(channels[1], destination);
}

#[tokio::test]
async fn opt_out_while_an_earlier_channel_is_being_renamed_takes_effect_in_the_same_pass() {
    let store = SqliteStore::open_temp().await;
    let discord = FakeDiscord::new();
    let cache = GuildCache::new(Id::new(1));
    let catalog = catalog();
    let first = channel("100", "first-party", "[kanade-runs]");
    let mut second = channel("200", "second-party", "[kanade-runs]");
    for entry in [&first, &second] {
        cache.put_channel(entry);
    }
    discord.seed_channels(cache.guild_id(), vec![first.clone(), second.clone()]);
    assign(&store, "weekly-a", "100").await;
    assign(&store, "weekly-b", "200").await;
    let first_edit = discord.hold(Op::EditChannelNameTopic);
    let work = reconcile(&store, &discord, &cache, &catalog);
    tokio::pin!(work);
    tokio::select! {
        () = first_edit.entered() => {}
        () = &mut work => panic!("first channel was never renamed"),
    }
    second.topic = Some("Staff took over".into());
    discord.seed_channels(cache.guild_id(), vec![first, second.clone()]);
    first_edit.release();
    work.await;

    assert_eq!(discord.count(Op::EditChannelNameTopic), 1);
    let Outcome::Delivered(channels) = discord.guild_channels(cache.guild_id()).await else {
        panic!("seeded channels")
    };
    assert_eq!(channels[0].name.as_deref(), Some("xkalos"));
    assert_eq!(channels[1], second);
}
