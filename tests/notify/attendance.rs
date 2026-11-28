//! v5 attendance in dispatch planning: the morning ping names only unknown
//! members, countdowns keep v4 (everyone not declined).

use std::collections::BTreeSet;

use chrono::{DateTime, NaiveTime, TimeZone, Utc, Weekday};
use kanade_domain::attendance::{AttendanceDefault, StandingAnswer};
use kanade_domain::ids::RandomIds;
use kanade_domain::members::{Member, PingLevel, Roster};
use kanade_domain::notify::{
    DeliverySettings, DeliveryTarget, DispatchInput, DispatchPlan, IntentContent, SuppressReason,
    plan_dispatch,
};
use kanade_domain::schedule::{
    Draft, FixedRun, Reminder, ReminderPolicy, Rsvp, RsvpSource, RsvpState, Run, RunSource,
    RunStatus, ScheduleSnapshot, reconcile_reminder_timing,
};

fn at(hour: u32, minute: u32) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 9, 12, hour, minute, 0).unwrap()
}

fn roster() -> Roster {
    let mut roster = Roster::new();
    for user in ["1001", "1002", "1003", "1004"] {
        roster.upsert(Member {
            user_id: user.into(),
            has_role: true,
            ping_level: PingLevel::All,
            ..Member::default()
        });
    }
    roster
}

/// One run of a weekly timing: 1001 said ✅, 1002 has "always in", 1003
/// never answered, 1004 said ❌; its day-of and 60-minute pings are due.
fn schedule(default: AttendanceDefault) -> ScheduleSnapshot {
    let party: Vec<String> = ["1001", "1002", "1003", "1004"]
        .into_iter()
        .map(str::to_owned)
        .collect();
    let answer = |user: &str, state| Rsvp {
        run_id: "r".into(),
        user_id: user.into(),
        state,
        source: RsvpSource::Reaction,
        at: at(0, 0),
    };
    let reminder = |id: &str, kind: &str, fire_at| Reminder {
        id: id.into(),
        run_id: "r".into(),
        kind: kind.into(),
        fire_at,
        sent_at: None,
        message_id: None,
    };
    ScheduleSnapshot {
        revision: 1,
        fixed_runs: vec![FixedRun {
            owner_pinned: false,
            id: "f".into(),
            owner_id: "1001".into(),
            channel_id: Some("222".into()),
            bosses: vec!["Kalos".into()],
            weekday: Weekday::Sat,
            time: NaiveTime::from_hms_opt(21, 0, 0).unwrap(),
            participants: party.clone(),
            note: None,
            attendance_default: default,
            standing: vec![StandingAnswer {
                user_id: "1002".into(),
                set_by: "member:1002".into(),
                at: at(0, 0),
            }],
        }],
        runs: vec![Run {
            id: "r".into(),
            fixed_run_id: Some("f".into()),
            channel_id: Some("222".into()),
            week_start: at(0, 0),
            datetime: at(13, 0),
            bosses: vec!["Kalos".into()],
            participants: party,
            status: RunStatus::AtRisk,
            source: RunSource::Fixed,
            attendance: Vec::new(),
            status_pin: None,
        }],
        reminders: vec![
            reminder("m-day", "day_of", at(1, 0)),
            reminder("m-60", "countdown_60", at(12, 0)),
        ],
        rsvps: vec![
            answer("1001", RsvpState::Yes),
            answer("1004", RsvpState::No),
        ],
        unproven_retired: BTreeSet::new(),
    }
}

fn dispatch(schedule: &ScheduleSnapshot) -> DispatchPlan {
    let roster = roster();
    let channels: BTreeSet<String> = ["222".to_owned()].into();
    let journal: BTreeSet<DeliveryTarget> = BTreeSet::new();
    plan_dispatch(&DispatchInput {
        now: at(12, 1),
        schedule,
        members: &roster,
        channels: &channels,
        journal: &journal,
        settings: DeliverySettings {
            post_channel_id: None,
            quiet_mode: false,
        },
    })
}

fn mentions(plan: &DispatchPlan, day_of: bool) -> Option<Vec<String>> {
    plan.sends
        .iter()
        .find(|send| matches!(send.intent.content, IntentContent::DayOf { .. }) == day_of)
        .map(|send| send.intent.mentions.clone())
}

#[test]
fn the_morning_ping_names_unknown_members_only() {
    let plan = dispatch(&schedule(AttendanceDefault::OptIn));
    let not_declined = ["1001", "1002", "1003"];
    assert_eq!(
        (mentions(&plan, true), mentions(&plan, false)),
        (
            Some(vec!["1003".to_owned()]),
            Some(not_declined.map(str::to_owned).to_vec())
        ),
        "only the unknown member in the morning"
    );
}

#[test]
fn fully_answered_runs_skip_morning_without_suppressing_the_countdown() {
    let plan = dispatch(&schedule(AttendanceDefault::AssumeComing));
    assert!(mentions(&plan, true).is_none());
    assert!(mentions(&plan, false).is_some());
    assert!(matches!(
        plan.retire.as_slice(),
        [row] if row.reason == SuppressReason::NobodyWaiting && row.reminder_id == "m-day"
    ));
}

#[test]
fn new_timing_reschedules_pending_rows_and_preserves_delivered_and_held_rows() {
    let mut schedule = schedule(AttendanceDefault::OptIn);
    schedule.reminders[1].sent_at = Some(at(12, 0));
    schedule.reminders[1].message_id = Some("888".into());
    let delivered = schedule.reminders[1].clone();
    let removed = Reminder {
        id: "removed".into(),
        kind: "countdown_45".into(),
        fire_at: at(12, 15),
        ..schedule.reminders[0].clone()
    };
    let held = Reminder {
        id: "held".into(),
        kind: "countdown_30".into(),
        fire_at: at(12, 30),
        ..schedule.reminders[0].clone()
    };
    schedule.reminders.extend([removed, held.clone()]);
    let mut draft = Draft::new(schedule);
    let policy = ReminderPolicy {
        zone: chrono_tz::UTC,
        ping_time: NaiveTime::from_hms_opt(12, 15, 0).unwrap(),
        countdowns: vec![75, 15],
    };
    let claimed = BTreeSet::from([held.id.clone()]);
    reconcile_reminder_timing(&mut draft, &mut RandomIds, &policy, &claimed, at(12, 1)).unwrap();
    assert_eq!(draft.reminder("m-day").unwrap().fire_at, at(12, 15));
    assert_eq!(draft.reminder("m-60"), Some(&delivered));
    assert_eq!(draft.reminder("held"), Some(&held));
    assert!(draft.reminder("removed").is_none());
    let new = draft.reminders("r");
    assert!(
        new.iter()
            .any(|row| row.kind == "countdown_15" && row.fire_at == at(12, 45))
    );
    assert!(!new.iter().any(|row| row.kind == "countdown_75"));
    reconcile_reminder_timing(&mut draft, &mut RandomIds, &policy, &claimed, at(12, 2)).unwrap();
    assert_eq!(draft.reminders("r"), new);
}
