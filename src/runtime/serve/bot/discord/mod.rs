//! The Discord side of live serve: one gateway session for the configured
//! guild, the roster task, the reaction worker, the chat pilot
//! (`super::chat`), extraction (`super::extract`) and the delivery tick, all
//! sharing one `GuildCache`, one `LiveRoster`, one `CardDesk` and the API's
//! store, sessions and access policy.
//!
//! Shutdown order: gateway close (then its spawned interaction and
//! registration tasks) → chat stops (waiting questions refunded, running
//! ones finish within the grace or are cut, each concluded) → extraction
//! (feed, pipeline, `Rescans::close`; calls in flight cancelled) → roster and
//! reaction, card-refresh, header pre-generation, manual header rewrite and
//! guide publisher (module `guides`; it stops between ops) workers drain (a
//! header rewrite in flight is abandoned) → the running tick finishes (polled throughout) →
//! (caller) HTTP drain → store close.

mod ports;
mod stop_aware;

use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::JoinHandle;

use stop_aware::StopAware;

#[cfg(feature = "web")]
use crate::api::state::ApplicationPort;
#[cfg(feature = "web")]
use crate::app::{
    ports::{DigestPost, DigestPostRequest, DigestPostResult, GuidePort, ProposalCardRefresh},
    rescan::RescanDesk,
};
#[cfg(feature = "web")]
use crate::discord::transport::{DiscordTransport, Outcome};
use crate::runtime::serve::{
    bot::{
        chat::{self, ChatInputs, ChatRuntime, ServeAnswerer},
        chat_cards::ChatDesk,
        commands,
        extract::{self, Extraction, ExtractionStatus, Timing},
        health::GatewayProbe,
        tick::{self, TickLoop, TickStatus, card_kit, delivery_config},
    },
    budget::ShutdownClock,
    composition::Composition,
    guild::{StoreRoster, difficulty_marks, scope, watch_list},
    late::GatewayTransport,
};
use crate::{
    app::{
        clock::Clock,
        guild::GuildAccess,
        ports::{DeclineRetraction, HeaderRewritePort, ManualRequest},
        write::ApiClock,
    },
    bot::{
        cards::{CardDesk, CardSettings, DeskDeps},
        chardata::DiscordPosts,
        commands::CharacterParts,
        delivery::{CardRefresh, Delivery, HeaderPregen, LogAlerts, ManualRewrite, RefreshQueue},
        events::{ReactionRouter, Router},
        gateway::{ConnectionStatus, EventSource, GatewayError, Live, RunExit, run_live},
        guides::{GuideChannels, Pauses, Publisher, PublisherParts},
        handler::{Fanout, MessageCounts, Reactions, press_port},
        roster::RosterTask,
    },
    cards::{
        CardKit,
        estimates::{CachedEstimates, PartyEstimates},
    },
    discord::{guild_cache::GuildCache, identity, roster::LiveRoster},
    runtime::{config::ServeConfig, error::Error},
};
use kanade_chardata::character_data::PostDesk;
use kanade_chat::driver::DriverConfig;
use kanade_domain::{ids::RandomIds, schedule::SchedulePolicy, scheduler::SchedulerService};
use kanade_files::GuideFiles;
use kanade_store::SqliteStore;
use kanade_voice::nudge::StoreRewriteSink;

use ports::{StaffAuthority, StoreIndex};

/// How long the gateway waits for its close handshake on shutdown.
pub const DRAIN_TIMEOUT: Duration = Duration::from_secs(5);

/// The gateway source and transport, the loop's clock and period, and
/// extraction's debounce and backlog pace.
pub struct Wiring<S, T> {
    pub source: S,
    pub transport: Arc<T>,
    pub clock: Clock,
    pub tick: Duration,
    pub extraction: Timing,
}

/// Shared state created before the API is composed (health reads it).
pub struct Prepared {
    pub cache: Arc<GuildCache>,
    pub probe: GatewayProbe,
    pub tick_status: Arc<TickStatus>,
    pub extraction: Arc<ExtractionStatus>,
    /// Bounds the stop phases and the tick's Discord calls once started.
    pub shutdown: ShutdownClock,
    live: Live,
}

pub fn prepare(config: &ServeConfig, tick: Duration) -> Prepared {
    let scope = scope(config);
    let cache = Arc::new(GuildCache::new(scope.guild_id));
    let router = Router::with_cache(scope, Arc::clone(&cache));
    let connection = ConnectionStatus::new();
    let probe = GatewayProbe {
        connection: connection.clone(),
        dropped: router.dropped(),
    };
    Prepared {
        cache,
        probe,
        tick_status: Arc::new(TickStatus::new(tick)),
        extraction: Arc::new(ExtractionStatus::default()),
        shutdown: ShutdownClock::default(),
        live: Live {
            router,
            status: connection,
        },
    }
}

/// The running Discord side.
pub struct Discord {
    stop_gateway: Option<oneshot::Sender<()>>,
    gateway: Option<JoinHandle<RunExit>>,
    stop_workers: watch::Sender<bool>,
    workers: Vec<JoinHandle<()>>,
    extraction: Extraction,
    /// Polled by [`Discord::until`] rather than spawned: the tick's future
    /// is not provably `Send` (async-closure lease helper).
    tick: Option<Pin<Box<dyn Future<Output = ()>>>>,
    /// How the gateway task ended; `Err` if it panicked.
    exit: Option<Result<RunExit, ()>>,
    pub messages: MessageCounts,
    connection: ConnectionStatus,
    chat: Option<ChatRuntime>,
    /// Completed shutdown steps, in order.
    steps: Vec<&'static str>,
    /// Started when the shutdown signal fires; bounds every stop phase.
    pub shutdown: ShutdownClock,
}

/// One card desk (journalled posts, ✅/❌ answers) over the shared store,
/// rendering in the card kit's live style.
#[allow(clippy::too_many_arguments)]
fn card_desk<T: GatewayTransport>(
    config: &ServeConfig,
    store: &Arc<SqliteStore>,
    transport: &Arc<T>,
    clock: &Clock,
    roster: &Arc<LiveRoster>,
    access: &Arc<GuildAccess>,
    policy: &SchedulePolicy,
    decline_retraction: Option<DeclineRetraction>,
    cards: CardKit,
) -> ChatDesk<T> {
    CardDesk::new(
        DeskDeps {
            store: Arc::clone(store),
            transport: Arc::clone(transport),
            ids: RandomIds,
            clock: Arc::new(ApiClock(Arc::clone(clock))),
            directory: roster.clone(),
            authority: Arc::new(StaffAuthority {
                roster: Arc::clone(roster),
                access: Arc::clone(access),
            }),
            alerts: Arc::new(LogAlerts),
            decline_retraction,
        },
        CardSettings {
            zone: config.runtime.timezone,
            policy: policy.clone(),
            instance_id: config.instance_id.clone(),
        },
    )
    .with_cards(cards)
}

/// Recover the delivery journal, list the application's emojis for the
/// difficulty marks, then start everything. Nothing else calls Discord
/// until the gateway task first polls the source. With the `web` feature it
/// attaches the rescan runner, the marks and its other ports to the API
/// state, so call it before HTTP serves.
pub async fn start<S, T>(
    config: &ServeConfig,
    store: Arc<SqliteStore>,
    composition: &mut Composition,
    prepared: Prepared,
    wiring: Wiring<S, T>,
) -> Result<Discord, Error>
where
    S: EventSource + 'static,
    T: GatewayTransport,
{
    // Before anything that can send: the reaction worker and commands post
    // as soon as the gateway is up, not only the tick.
    tick::recover(&store, (wiring.clock)()).await?;
    // Read once, before the card kit and the admin preview are composed.
    let marks = difficulty_marks(&*wiring.transport).await;
    let Prepared {
        cache,
        tick_status,
        extraction: extraction_status,
        shutdown,
        live,
        probe,
    } = prepared;
    // Every Discord call made from here on (tick, card desk, manual digest,
    // card refresh, decline retraction, commands, chat, extraction, roster,
    // identity) ends by the shutdown deadline with the outcome the
    // transport's own deadline would give, so a journalled send in flight at
    // the cutoff is finalised, not dropped. A pass-through until shutdown.
    let transport = Arc::new(StopAware::new(
        Arc::clone(&wiring.transport),
        shutdown.clone(),
    ));
    let connection = live.status.clone();
    let scope = scope(config);
    let access = Arc::clone(&composition.access);
    let policy = composition.policy.clone();
    cache.set_watch(watch_list(&composition.settings));
    let roster = Arc::new(LiveRoster::new(Arc::clone(&cache)));
    let (stop_workers, stopped) = watch::channel(false);

    let (roster_jobs, roster_queue) = mpsc::unbounded_channel();
    let roster_task = RosterTask::new(
        StoreRoster {
            store: Arc::clone(&store),
            hooks: composition.roster_hooks(),
            access: Arc::clone(&access),
        },
        Arc::clone(&transport),
        Arc::clone(&cache),
        scope,
        Arc::clone(&roster),
        connection.clone(),
        stopped.clone(),
    );

    let decline_retraction: DeclineRetraction = {
        let store = Arc::clone(&store);
        let transport = Arc::clone(&transport);
        let roster = Arc::clone(&roster);
        let cache = Arc::clone(&cache);
        let config = delivery_config(&config.instance_id, policy.clone(), &composition.settings);
        Arc::new(move |run_id, user_id, now| {
            let store = Arc::clone(&store);
            let transport = Arc::clone(&transport);
            let roster = Arc::clone(&roster);
            let cache = Arc::clone(&cache);
            let config = config.clone();
            Box::pin(async move {
                let alerts = LogAlerts;
                let mut delivery = Delivery::new(
                    &*store,
                    RandomIds,
                    &*transport,
                    &alerts,
                    &*roster,
                    &*cache,
                    config,
                );
                let _ = delivery
                    .retract_decline_notice(&run_id, &user_id, now)
                    .await;
            })
        })
    };
    // Every card user (tick, refresh, digest post, debug, header
    // pre-generation, the only one that calls the model, and the proposal
    // card desk) shares the kit, so no heading rewrite outlasts the
    // shutdown deadline, and all of them share one record of which posts
    // are Components V2.
    let mut kit = card_kit(
        config.runtime.http.boss_dir.as_deref(),
        Arc::clone(&composition.catalog),
        marks.clone(),
        composition.models.as_ref(),
        Arc::clone(&composition.personas),
        composition.config.subscribe(),
        Arc::new(StoreRewriteSink::new(
            Arc::clone(&store),
            Arc::clone(&wiring.clock),
        )),
    );
    kit.v2.avatar = Some({
        let cache = Arc::clone(&cache);
        Arc::new(move || cache.self_avatar_url())
    });
    // Members open the public portal; the admin host is tailnet-only, so
    // without a public listener the digest has no portal button, notices a
    // plain "via portal" mark and cards no links (nor while the live
    // `self_service.public_portal` switch is off, see `card_kit` and
    // extraction's live self-service settings).
    let portal = config
        .runtime
        .public_bind
        .and(config.runtime.http.public_host.as_deref())
        .map(|host| format!("https://{host}"));
    kit.v2.portal = portal.clone();
    // The redesigned run cards' share chart reads the roster and the
    // estimates memory, so it needs both modules and a scouter URL.
    // The Discord side is the service's last holder besides the API.
    let character_data = composition.character_data.take();
    kit.estimates = character_data
        .clone()
        .filter(|module| composition.characters.is_some() && module.estimates().is_some())
        .map(|module| {
            Arc::new(CachedEstimates::new(Arc::clone(&store), module)) as Arc<dyn PartyEstimates>
        });
    let privacy_url = crate::runtime::serve::character_data::privacy_url(config);
    let cards = stop_aware::cards(kit, shutdown.clone());
    // One desk for extraction cards, chat cards and the reaction worker's
    // ✅/❌, which all read the same stored cards.
    let desk = Arc::new(
        card_desk(
            config,
            &store,
            &transport,
            &wiring.clock,
            &roster,
            &access,
            &policy,
            Some(Arc::clone(&decline_retraction)),
            cards.clone(),
        )
        .with_run_ends(composition.run_ends_source())
        .with_writer(Arc::clone(&composition.writer)),
    );
    #[cfg(feature = "web")]
    {
        let proposal_refresh: ProposalCardRefresh = {
            let desk = Arc::clone(&desk);
            Arc::new(move |proposal_ids| {
                let desk = Arc::clone(&desk);
                Box::pin(async move { desk.refresh_proposals(&proposal_ids).await })
            })
        };
        match Arc::get_mut(&mut composition.admin.state) {
            Some(state) => {
                state.proposal_refresh = Some(proposal_refresh);
                state.decline_retraction = Some(Arc::clone(&decline_retraction));
                state.marks = marks;
            }
            None => {
                return Err(Error::Startup(
                    "the proposal-card refresh could not be attached".into(),
                ));
            }
        }
    }
    let rsvp = ReactionRouter::new(
        StoreIndex(Arc::clone(&store)),
        SchedulerService::new(
            Arc::clone(&store),
            RandomIds,
            ApiClock(Arc::clone(&wiring.clock)),
        )
        .with_attendance(policy.attendance)
        .with_run_ends(composition.run_ends_source()),
    );
    let rsvp_replay = crate::bot::rsvp_replay::RsvpReplay::new(
        Arc::clone(&store),
        Arc::clone(&transport),
        Arc::clone(&wiring.clock),
        Arc::new(LogAlerts),
    );
    let (reaction_jobs, reaction_queue) = mpsc::unbounded_channel();
    // V2 proposal-card presses go to the same sequential worker.
    let (press_jobs, press_queue) = mpsc::unbounded_channel();

    let (guild_ready, ready) = watch::channel(false);
    let mut extraction = extract::start(extract::Inputs {
        store: Arc::clone(&store),
        models: composition.models.clone(),
        settings: composition.settings.clone(),
        changes: Some(composition.config.subscribe()),
        desk: Arc::clone(&desk),
        transport: Arc::clone(&transport),
        cache: Arc::clone(&cache),
        roster: Arc::clone(&roster),
        bosses: Arc::clone(&composition.catalog),
        policy: policy.clone(),
        zone: config.runtime.timezone,
        clock: Arc::clone(&wiring.clock),
        status: extraction_status,
        timing: wiring.extraction,
        guild_ready: ready.clone(),
        portal,
        run_ends: composition.run_ends_source(),
    });
    // Nothing has cloned the state yet: compose returned the only handle.
    #[cfg(feature = "web")]
    match Arc::get_mut(&mut composition.admin.state) {
        Some(state) => {
            state.rescans = extraction
                .rescans
                .clone()
                .map(|runner| Arc::new(RescanDesk::new(runner)));
        }
        None => {
            extraction.stop(&ShutdownClock::default()).await;
            return Err(Error::Startup(
                "the rescan runner could not be attached".into(),
            ));
        }
    }
    // The kit composed above, shared with every card user below.
    let quiet = Arc::new(AtomicBool::new(
        composition.settings.notifications.quiet_mode,
    ));
    let post_channel = Arc::new(RwLock::new(composition.settings.posting.channel_id.clone()));
    #[cfg(feature = "web")]
    {
        let digest_post: DigestPost = {
            let store = Arc::clone(&store);
            let transport = Arc::clone(&transport);
            let roster = Arc::clone(&roster);
            let cache = Arc::clone(&cache);
            let cards = cards.clone();
            let post_channel = Arc::clone(&post_channel);
            let delivery =
                delivery_config(&config.instance_id, policy.clone(), &composition.settings);
            let connection = connection.clone();
            Arc::new(move |request: DigestPostRequest| {
                let store = Arc::clone(&store);
                let transport = Arc::clone(&transport);
                let roster = Arc::clone(&roster);
                let cache = Arc::clone(&cache);
                let cards = cards.clone();
                let post_channel = Arc::clone(&post_channel);
                let mut delivery_config = delivery.clone();
                let connection = connection.clone();
                Box::pin(async move {
                    delivery_config.post_channel_id = post_channel
                        .read()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .clone();
                    let alerts = LogAlerts;
                    let mut delivery = Delivery::new(
                        &*store,
                        RandomIds,
                        &*transport,
                        &alerts,
                        &*roster,
                        &*cache,
                        delivery_config,
                    )
                    .with_cards(cards)
                    .with_admission_gate(move || connection.delivery_eligibility());
                    let result = delivery
                        .post_requested_digest(
                            request.at,
                            request.week_start,
                            request.channel_id.as_deref(),
                        )
                        .await;
                    match &result {
                        Ok(report) => kanade_log::log!(
                            info,
                            "manual_digest_finished",
                            week_start = request.week_start.to_string(),
                            channel_id = request.channel_id,
                            outcome = format!("{:?}", report.outcome),
                            send = report
                                .send
                                .as_ref()
                                .map(|send| format!("{:?}", send.outcome)),
                        ),
                        Err(_) => kanade_log::log!(warn, "manual_digest_failed"),
                    }
                    result
                        .as_ref()
                        .map_or(DigestPostResult::Unavailable, ports::digest_result)
                })
            })
        };
        match Arc::get_mut(&mut composition.admin.state) {
            Some(state) => state.digest_post = Some(digest_post),
            None => {
                extraction.stop(&ShutdownClock::default()).await;
                return Err(Error::Startup(
                    "the manual digest post could not be attached".into(),
                ));
            }
        }
    }
    let debug = commands::DebugParts {
        cards: cards.clone(),
        roster: Arc::clone(&roster),
        quiet: Arc::clone(&quiet),
        post_channel: Arc::clone(&post_channel),
        test_channel: config.guild.test_channel_id.map(|id| id.to_string()),
        instance_id: config.instance_id.clone(),
    };
    let refresh = Arc::new(CardRefresh {
        store: Arc::clone(&store),
        transport: Arc::clone(&transport),
        members: roster.clone(),
        cards: cards.clone(),
        policy: policy.clone(),
        quiet: Arc::clone(&quiet),
        now: Arc::clone(&wiring.clock),
    });
    // `/debug rewrite` and the admin portal's manual header rewrite: one
    // worker, editing through the refresh path.
    let manual = Arc::new(ManualRewrite::new(Arc::clone(&refresh)));
    let header_rewrite: HeaderRewritePort = {
        let manual = Arc::clone(&manual);
        Arc::new(move |request: ManualRequest| {
            let manual = Arc::clone(&manual);
            Box::pin(async move { manual.start(request).await })
        })
    };
    #[cfg(feature = "web")]
    {
        // Admin Setup's application read (intents, invite link), through the
        // same shutdown-bounded transport.
        let application: ApplicationPort = {
            let transport = Arc::clone(&transport);
            Arc::new(move || {
                let transport = Arc::clone(&transport);
                Box::pin(async move {
                    match transport.application_info().await {
                        Outcome::Delivered(info) => Some(info),
                        _ => None,
                    }
                })
            })
        };
        match Arc::get_mut(&mut composition.admin.state) {
            Some(state) => {
                state.header_rewrite = Some(Arc::clone(&header_rewrite));
                state.application = Some(application);
            }
            None => {
                extraction.stop(&ShutdownClock::default()).await;
                return Err(Error::Startup(
                    "the manual header rewrite could not be attached".into(),
                ));
            }
        }
    }
    // Module `guides`: the single-flight publish worker, rendering through
    // the same files adapter as the API preview so plan hashes agree.
    let guides = config.modules.guides.then(|| {
        Arc::new(Publisher::new(PublisherParts {
            store: Arc::clone(&store),
            transport: Arc::clone(&transport),
            channels: Arc::clone(&cache) as Arc<dyn GuideChannels>,
            catalog: Arc::clone(&composition.catalog),
            sources: Arc::new(GuideFiles::new(
                config.runtime.http.boss_dir.as_deref(),
                composition
                    .knowledge
                    .as_deref()
                    .map(|knowledge| knowledge.path.as_path()),
            )),
            self_id: {
                let cache = Arc::clone(&cache);
                Arc::new(move || cache.self_id())
            },
            clock: Arc::clone(&wiring.clock),
            instance_id: config.instance_id.clone(),
            pauses: Pauses::default(),
        }))
    });
    #[cfg(feature = "web")]
    if let Some(guides) = &guides {
        match Arc::get_mut(&mut composition.admin.state) {
            Some(state) => state.guides = Some(Arc::clone(guides) as Arc<dyn GuidePort>),
            None => {
                extraction.stop(&ShutdownClock::default()).await;
                return Err(Error::Startup(
                    "the guide publisher could not be attached".into(),
                ));
            }
        }
    }
    // Every committed run write (reactions, commands, API, chat, proposals,
    // the tick) queues a card refresh; one task drains it.
    let refresh_queue = Arc::new(RefreshQueue::default());
    let queued = Arc::clone(&refresh_queue);
    store.observe_run_writes(Arc::new(move |runs: &[String]| queued.request(runs)));
    // Persona headers are rewritten ahead of their sends (a daily batch and
    // catch-up), never on them.
    // The daily batch time is read live, like the message style.
    let header_time = composition.config.subscribe();
    let pregen = HeaderPregen::new(
        Arc::clone(&store),
        roster.clone(),
        cards.clone(),
        policy.clone(),
        Arc::clone(&wiring.clock),
    )
    .with_time(Arc::new(move || {
        header_time
            .borrow()
            .settings
            .notifications
            .header_generation_time
    }));
    let tick = TickLoop {
        store: Arc::clone(&store),
        writer: Arc::clone(&composition.writer),
        transport: Arc::clone(&transport),
        cache: Arc::clone(&cache),
        roster: Arc::clone(&roster),
        clock: Arc::clone(&wiring.clock),
        period: wiring.tick,
        seeds: config.seeds.clone(),
        config: delivery_config(&config.instance_id, policy, &composition.settings),
        status: tick_status,
        claim_gate: {
            let connection = connection.clone();
            Arc::new(move || connection.delivery_eligibility())
        },
        cards,
        quiet,
        post_channel,
    };
    // Module `character_data`: share cards are posted and stripped through
    // this transport; the `CharacterData` task strips due ones through it.
    let character = character_data.as_ref().map(|service| {
        let posts = Arc::new(DiscordPosts {
            transport: Arc::clone(&transport),
            self_id: {
                let cache = Arc::clone(&cache);
                Arc::new(move || cache.self_id())
            },
            search_pause: Duration::from_secs(1),
        });
        service.attach_posts(Arc::clone(&posts) as Arc<dyn PostDesk>);
        CharacterParts {
            service: Arc::clone(service),
            posts,
            privacy_url,
        }
    });
    let dispatcher = match commands::factory(
        commands::Shared {
            store: Arc::clone(&store),
            writer: Arc::clone(&composition.writer),
            policy: composition.policy.clone(),
            catalog: Arc::clone(&composition.catalog),
            access: Arc::clone(&composition.access),
            config: Arc::clone(&composition.config),
            rescans: extraction.rescans.clone(),
            chat: composition.health.chat(),
            decline_retraction: Arc::clone(&decline_retraction),
            header_rewrite,
            clock: Arc::clone(&composition.clock),
        },
        Arc::clone(&cache),
        Arc::clone(&transport),
        debug,
        press_port(press_jobs),
        character,
    ) {
        Ok(dispatcher) => dispatcher,
        Err(error) => {
            extraction.stop(&ShutdownClock::default()).await;
            return Err(error);
        }
    };
    let ready_transport = Arc::clone(&transport);
    let owner_access = Arc::clone(&access);
    let chat_roster = Arc::clone(&roster);
    let mut handler = Fanout::new(
        scope.guild_id,
        Arc::clone(&transport),
        dispatcher,
        Arc::new(move || owner_access.owner()),
        roster,
        roster_jobs,
        reaction_jobs,
        connection.clone(),
        Box::new(move |application| ready_transport.application_ready(application)),
        guild_ready,
        Arc::clone(&wiring.clock),
    )
    .with_feed(extraction.feed.take());
    let messages = handler.messages.clone();
    let started = chat::start(ChatInputs {
        config: DriverConfig::default(),
        answerer: ServeAnswerer {
            store: Arc::clone(&store),
            models: composition.models.clone(),
            personas: Arc::clone(&composition.personas),
            config: Arc::clone(&composition.config),
            settings: composition.config.subscribe(),
            cache: Arc::clone(&cache),
            catalog: Arc::clone(&composition.catalog),
            guides: composition.knowledge.clone(),
            policy: composition.policy.clone(),
            guild_id: config.guild.guild_id.to_string(),
            pilot_role: access.pilot_role.clone(),
            clock: Arc::clone(&wiring.clock),
            desk: Arc::clone(&desk),
        },
        transport: Arc::clone(&transport),
        handle: Some(composition.health.chat()),
        roster: chat_roster,
        access: Arc::clone(&access),
    })
    .await;
    let (feed, chat) = match started {
        Ok(started) => started,
        Err(error) => {
            extraction.stop(&ShutdownClock::default()).await;
            return Err(error);
        }
    };
    let follow_up = chat.rejection_follow_up();
    handler.chat = Some(feed);

    let mut workers = vec![
        tokio::spawn(roster_task.run(roster_queue)),
        tokio::spawn(
            Reactions {
                desk,
                rsvp,
                rsvp_replay: Some(rsvp_replay),
                follow_up: Some(follow_up),
                decline_retraction: Some(decline_retraction),
                clock: Arc::clone(&wiring.clock),
            }
            .run_with_replay(
                reaction_queue,
                press_queue,
                connection.clone(),
                stopped.clone(),
            ),
        ),
    ];
    workers.push(tokio::spawn(crate::bot::channel_naming::run(
        Arc::clone(&store),
        Arc::clone(&transport),
        Arc::clone(&cache),
        Arc::clone(&composition.catalog),
        ready.clone(),
        stopped.clone(),
    )));
    let refresh_stop = stopped.clone();
    workers.push(tokio::spawn(async move {
        refresh.run(&refresh_queue, refresh_stop).await;
    }));
    let pregen_stop = stopped.clone();
    workers.push(tokio::spawn(async move { pregen.run(pregen_stop).await }));
    let manual_stop = stopped.clone();
    workers.push(tokio::spawn(async move { manual.run(manual_stop).await }));
    if let Some(guides) = guides {
        // Joined with the other workers before the store closes; it stops
        // between ops, and a create cut by the shutdown deadline is
        // reconciled on the next start.
        let (guides_ready, guides_stop) = (ready.clone(), stopped.clone());
        workers.push(tokio::spawn(async move {
            guides.run(guides_ready, guides_stop).await;
        }));
    }
    let identity_dir = config.runtime.http.identity_dir.as_deref();
    workers.extend(identity::spawn(
        identity_dir,
        Arc::clone(&transport),
        Arc::clone(&cache),
        stopped.clone(),
    ));
    let tick: Pin<Box<dyn Future<Output = ()>>> = Box::pin(tick.run(ready, stopped));
    let (stop_gateway, stop_requested) = oneshot::channel::<()>();
    let mut source = wiring.source;
    let gateway = tokio::spawn(async move {
        let exit = run_live(
            &mut source,
            &mut handler,
            live,
            DRAIN_TIMEOUT,
            async {
                let _ = stop_requested.await;
            },
            gateway_error,
        )
        .await;
        handler.finish().await;
        exit
    });
    Ok(Discord {
        stop_gateway: Some(stop_gateway),
        gateway: Some(gateway),
        stop_workers,
        workers,
        extraction,
        tick: Some(tick),
        exit: None,
        messages,
        connection: probe.connection,
        chat: Some(chat),
        steps: Vec::new(),
        shutdown,
    })
}

fn gateway_error(error: GatewayError) {
    kanade_log::log!(warn, "gateway_receive_failed", error = format!("{error:?}"));
}

impl Discord {
    /// Run until `shutdown` or until the gateway ends on its own (a fatal
    /// close), then stop everything in order.
    pub async fn until(&mut self, shutdown: impl Future<Output = ()>) {
        enum Ended {
            Shutdown,
            Gateway(Result<RunExit, ()>),
            Tick,
        }
        tokio::pin!(shutdown);
        while let Some(gateway) = self.gateway.as_mut() {
            let tick = async {
                match self.tick.as_mut() {
                    Some(tick) => tick.await,
                    None => std::future::pending().await,
                }
            };
            let ended = tokio::select! {
                () = &mut shutdown => Ended::Shutdown,
                exit = gateway => Ended::Gateway(exit.map_err(drop)),
                () = tick => Ended::Tick,
            };
            match ended {
                Ended::Shutdown => {
                    self.shutdown.start();
                    break;
                }
                Ended::Gateway(exit) => {
                    self.gateway = None;
                    let fatal = matches!(exit, Ok(RunExit::Closed { .. }));
                    self.exit = Some(exit);
                    if fatal {
                        self.closed_for_good().await;
                        shutdown.await;
                        self.shutdown.start();
                        return;
                    }
                }
                // Only when its guild-ready sender went away with the gateway.
                Ended::Tick => self.tick = None,
            }
        }
        self.stop().await;
    }

    /// Idempotent ordered stop; see the module docs.
    pub async fn stop(&mut self) {
        // The tick is polled from the start: a tick suspended inside a store
        // write would otherwise block every write below (the gateway's
        // spawned tasks, chat, extraction, workers).
        let tick = self.tick.take();
        let steps = &mut self.steps;
        let (stop_gateway, gateway, exit) = (
            self.stop_gateway.take(),
            self.gateway.take(),
            &mut self.exit,
        );
        let chat = self.chat.take();
        let extraction = &mut self.extraction;
        let stop_workers = &self.stop_workers;
        let workers = &mut self.workers;
        let clock = &self.shutdown;
        let rest = async move {
            if let Some(stop) = stop_gateway {
                let _ = stop.send(());
            }
            if let Some(mut gateway) = gateway {
                // The run's own close and task-drain graces bound it before
                // the deadline does.
                match clock.bounded("gateway", Duration::MAX, &mut gateway).await {
                    Some(joined) => *exit = Some(joined.map_err(drop)),
                    // Cut by the budget: no `RunExit` (its dropped-event
                    // count is unknown) and not a failure; only a panic
                    // fails serve.
                    None => {
                        gateway.abort();
                        if let Err(error) = gateway.await
                            && error.is_panic()
                        {
                            *exit = Some(Err(()));
                        } else {
                            kanade_log::log!(warn, "gateway_aborted");
                        }
                    }
                }
            }
            if !steps.contains(&"gateway_closed") {
                steps.push("gateway_closed");
                kanade_log::log!(info, "gateway_closed", exit = format!("{:?}", exit));
            }
            // No message can reach chat or extraction any more; their cards
            // and replies go out before the workers stop.
            if let Some(mut chat) = chat {
                // Its waits end by the budget, but the cut, abort and join
                // always run, so nothing is dropped half-stopped; the log
                // writes of aborted questions may take up to 1 s past it
                // (`chat::driver::LOG_BUDGET`, out of the store reserve).
                let end = clock.phase_end();
                chat.stop(end).await;
                if end.is_some_and(|end| tokio::time::Instant::now() >= end) {
                    clock.cut("chat");
                }
                kanade_log::log!(info, "chat_stopped");
                steps.push("chat_stopped");
            }
            extraction.stop(clock).await;
            if !steps.contains(&"extraction_stopped") {
                steps.push("extraction_stopped");
            }
            // Every queue sender is gone: workers drain, the tick stops.
            stop_workers.send_replace(true);
            for mut worker in workers.drain(..) {
                if clock
                    .bounded("workers", Duration::MAX, &mut worker)
                    .await
                    .is_none()
                {
                    worker.abort();
                    let _ = worker.await;
                }
            }
            if !steps.contains(&"workers_stopped") {
                steps.push("workers_stopped");
            }
        };
        // The tick is awaited, never cut. It ends near the deadline anyway:
        // its Discord calls end by it (`stop_aware`; it never calls the model),
        // no send is admitted once the gateway has closed, its reads fail
        // at once past the cutoff (`ShutdownClock::refusing_reads`), and
        // what is left are atomic writes, each holding the one writer
        // connection only for its own SQL (SQLite `busy_timeout` 5 s).
        match tick {
            Some(tick) => {
                tokio::join!(rest, tick);
                self.steps.push("tick_stopped");
            }
            None => rest.await,
        }
    }

    /// Parent decision: a fatal close (4004 token, 4014 intents) must not
    /// exit, since a restart policy would re-IDENTIFY with the shared
    /// production token every minute. Log once, stop the Discord side and
    /// keep serving HTTP with health `discord: closed` until shutdown.
    async fn closed_for_good(&mut self) {
        self.connection.closed();
        if let Some(Ok(RunExit::Closed { reason })) = self.exit {
            kanade_log::log!(
                error,
                "gateway_closed_for_good",
                code = reason.code(),
                message = reason.to_string(),
            );
        }
        self.stop().await;
    }

    pub fn steps(&self) -> &[&'static str] {
        &self.steps
    }

    /// A panicked gateway task fails serve; a fatal close does not (see
    /// [`Self::closed_for_good`]).
    pub fn result(&self) -> Result<(), Error> {
        match self.exit {
            Some(Err(())) => Err(Error::Startup("the Discord gateway task failed".into())),
            _ => Ok(()),
        }
    }
}
