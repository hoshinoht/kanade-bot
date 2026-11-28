//! A read-only dispatch preview for the proposed timing and current answers.

use std::{collections::BTreeMap, sync::Arc};

use axum::{
    Json,
    extract::{State, rejection::JsonRejection},
    http::HeaderMap,
    response::IntoResponse,
};
use chrono::{DateTime, TimeDelta, Utc};
use serde_json::Value;

use super::{Reply, bad_body, desk, origin, patch, state};
use crate::{
    api::{
        admin::{context, write::Refusal},
        auth::AdminSession,
        dto::{
            config::{PingPreview, PingPreviewRow},
            iso_instant,
        },
        error::ApiError,
        listeners::Site,
    },
    app::guild::ChannelList,
    discord::mentions::for_intent,
};
use kanade_domain::{
    ids::RandomIds,
    members::Directory,
    notify::{
        ActiveClaims, ChannelDirectory, DeliverySettings, DeliveryTarget, DispatchInput,
        IntentContent, SendDisposition, SuppressReason, plan_dispatch,
    },
    schedule::{Draft, Reminder, reconcile_reminder_timing},
};

struct Channels<'a>(&'a dyn ChannelList);

impl ChannelDirectory for Channels<'_> {
    fn is_reachable(&self, id: &str) -> bool {
        self.0.can_post(id)
    }
}

pub(super) async fn preview(
    State(site): State<Arc<Site>>,
    session: AdminSession,
    headers: HeaderMap,
    body: Result<Json<Value>, JsonRejection>,
) -> Reply {
    let state = state(&site)?;
    origin(&session, &headers)?;
    let Json(body) = body.map_err(bad_body)?;
    let (name, fields) = patch::section(&body)?;
    if name != "pings" {
        return Err(Refusal::invalid("Send the proposed Pings settings."));
    }
    let settings = desk(state)?.settings().await;
    let zone = state.policy.zone();
    let policy = patch::pings(&settings.pings, fields)?.reminder_policy(zone);
    let now = state.now();
    let through = now
        .checked_add_signed(TimeDelta::days(7))
        .ok_or(ApiError::UNAVAILABLE)?;
    let starts = state
        .policy
        .materialised_weeks(now)
        .map_err(|_| ApiError::UNAVAILABLE)?;
    let snapshot = context::weeks(
        state,
        starts
            .into_iter()
            .map(|week| week.to_fixed().to_utc())
            .collect(),
    )
    .await?;
    let held = state
        .store
        .held_reminders()
        .await
        .map_err(Refusal::unavailable)?;
    let mut draft = Draft::new(snapshot);
    reconcile_reminder_timing(&mut draft, &mut RandomIds, &policy, &held, now)
        .map_err(|_| ApiError::UNAVAILABLE)?;
    let journal = ActiveClaims::new(held.into_iter().map(DeliveryTarget::Reminder).collect());
    let mut schedule = draft.to_snapshot();
    let mut by_time: BTreeMap<DateTime<Utc>, Vec<Reminder>> = BTreeMap::new();
    for row in std::mem::take(&mut schedule.reminders) {
        if row.sent_at.is_none() && row.fire_at <= through {
            by_time.entry(now.max(row.fire_at)).or_default().push(row);
        }
    }
    let profiles = state.store.members().await.map_err(Refusal::unavailable)?;
    let members = context::roster(&profiles);
    let channels = Channels(state.channels.as_ref());
    let names: BTreeMap<_, _> = state
        .channels
        .channels()
        .into_iter()
        .map(|channel| (channel.id, channel.name))
        .collect();
    let delivery = DeliverySettings {
        post_channel_id: settings.posting.channel_id.as_deref(),
        quiet_mode: settings.notifications.quiet_mode,
    };
    let mut result = PingPreview {
        time_zone: zone.to_string(),
        through: iso_instant(through),
        reminders: Vec::new(),
        skipped_mornings: 0,
        unavailable: 0,
    };
    for (at, rows) in by_time {
        schedule.reminders = rows;
        let plan = plan_dispatch(&DispatchInput {
            now: at,
            schedule: &schedule,
            members: &members,
            channels: &channels,
            journal: &journal,
            settings: delivery,
        });
        result.skipped_mornings += plan
            .retire
            .iter()
            .filter(|row| row.reason == SuppressReason::NobodyWaiting)
            .count();
        result.unavailable += plan.queued.len();
        for send in plan
            .sends
            .into_iter()
            .filter(|send| send.disposition == SendDisposition::Send)
        {
            let intent = send.intent;
            let (countdown_minutes, run_count) = match &intent.content {
                IntentContent::DayOf { run_ids } => (None, run_ids.len()),
                IntentContent::Countdown { minutes, .. } => (i32::try_from(*minutes).ok(), 1),
                _ => continue,
            };
            result.reminders.push(PingPreviewRow {
                at: iso_instant(at),
                countdown_minutes,
                channel: names
                    .get(&intent.channel_id)
                    .cloned()
                    .unwrap_or(intent.channel_id.clone()),
                run_count,
                members: for_intent(&intent)
                    .users
                    .into_iter()
                    .map(|id| {
                        let id = id.to_string();
                        members.display_name(&id).unwrap_or(id)
                    })
                    .collect(),
            });
        }
    }
    Ok(Json(result).into_response())
}
