//! Gateway event loop: receives events from the shard, keeps the cache up to
//! date, decides which messages to answer, hands slash commands over, and shuts
//! the connection down on Ctrl-C / SIGTERM. In a thread, a reply to someone
//! other than the bot does not start a turn unless it starts with a mention of
//! the bot.

use crate::{
    command,
    context::{addresses_bot, asks_bot},
    orchestrator::{self, AppState, Venue},
};
use std::sync::{Arc, OnceLock};
use twilight_gateway::{CloseFrame, Event, EventTypeFlags, Shard, StreamExt};
use twilight_model::{
    channel::{Channel, ChannelType, Message, message::MessageType},
    gateway::{
        payload::outgoing::update_presence::UpdatePresencePayload,
        presence::{Activity, ActivityType, MinimalActivity, Status},
    },
    id::{
        Id,
        marker::{ChannelMarker, UserMarker},
    },
};

/// The bot's own user id, known once the first Ready event arrives.
static BOT_USER_ID: OnceLock<Id<UserMarker>> = OnceLock::new();

/// Returns the bot's user id, or `None` before the first Ready event.
pub fn bot_user_id() -> Option<Id<UserMarker>> {
    BOT_USER_ID.get().copied()
}

/// An online presence with `text` as a custom status, sent when identifying.
pub fn presence(text: String) -> UpdatePresencePayload {
    // A custom status shows `state` as is; other activity types prefix the
    // name with "Playing" and the like.
    let activity = Activity {
        state: Some(text),
        ..MinimalActivity {
            kind: ActivityType::Custom,
            name: "Custom Status".to_string(),
            url: None,
        }
        .into()
    };
    UpdatePresencePayload {
        activities: vec![activity],
        afk: false,
        since: None,
        status: Status::Online,
    }
}

/// What the trigger decision needs to know about a channel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChannelInfo {
    pub kind: ChannelType,
    pub owner_id: Option<Id<UserMarker>>,
    pub parent_id: Option<Id<ChannelMarker>>,
    pub locked: bool,
}

impl From<&Channel> for ChannelInfo {
    fn from(channel: &Channel) -> Self {
        Self {
            kind: channel.kind,
            owner_id: channel.owner_id,
            parent_id: channel.parent_id,
            locked: channel
                .thread_metadata
                .as_ref()
                .is_some_and(|metadata| metadata.locked),
        }
    }
}

/// What to do with a message that passed [`is_candidate`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Trigger {
    Ignore,
    /// Answer in the message's channel or thread; `register` marks the thread as a
    /// conversation first.
    Continue {
        register: bool,
    },
    /// The thread has not been checked yet: look for the bot in its history.
    ProbeHistory,
}

/// Whether a message can trigger a turn at all, before looking at its channel.
pub fn is_candidate(message: &Message, bot_id: Id<UserMarker>, allowed_guilds: &[u64]) -> bool {
    !message.author.bot
        && message.author.system != Some(true)
        && message.author.id != bot_id
        && message
            .guild_id
            .is_some_and(|guild| allowed_guilds.contains(&guild.get()))
        && matches!(message.kind, MessageType::Regular | MessageType::Reply)
}

/// Whether the message is a reply to someone other than the bot.
fn replies_to_someone_else(message: &Message, bot_id: Id<UserMarker>) -> bool {
    // A reply whose target is gone (`referenced_message` is `None`) does not
    // count, so that a question to the bot is never dropped.
    message.kind == MessageType::Reply
        && message
            .referenced_message
            .as_ref()
            .is_some_and(|target| target.author.id != bot_id)
}

/// Decides how to respond to a candidate message posted in `channel`.
/// `registry` is the conversation registry's entry for the channel.
/// In a plain channel, only messages that ask the bot something are answered.
/// In a thread, a reply to someone other than the bot is ignored unless it
/// starts with a mention of the bot.
pub fn decide(
    message: &Message,
    bot_id: Id<UserMarker>,
    channel: &ChannelInfo,
    registry: Option<bool>,
) -> Trigger {
    if !channel.kind.is_thread() {
        // A message with nothing to answer would otherwise get an answer to an
        // older question that is still open in the history.
        return if asks_bot(message, bot_id) {
            Trigger::Continue { register: false }
        } else {
            Trigger::Ignore
        };
    }

    let addressed = addresses_bot(message, bot_id);
    if channel.locked || (!addressed && replies_to_someone_else(message, bot_id)) {
        Trigger::Ignore
    } else if channel.owner_id == Some(bot_id) || registry == Some(true) {
        Trigger::Continue { register: false }
    } else if addressed {
        Trigger::Continue { register: true }
    } else if registry.is_none() {
        Trigger::ProbeHistory
    } else {
        Trigger::Ignore
    }
}

/// Runs the shard until a shutdown signal is received or the connection fatally closes.
#[cfg_attr(coverage_nightly, coverage(off))]
pub async fn run(mut shard: Shard, state: Arc<AppState>) -> anyhow::Result<()> {
    let mut shutdown = std::pin::pin!(shutdown_signal());
    let mut closing = false;

    loop {
        tokio::select! {
            _ = &mut shutdown, if !closing => {
                tracing::info!("shutdown signal received; closing gateway connection");
                shard.close(CloseFrame::NORMAL);
                closing = true;
            }
            item = shard.next_event(EventTypeFlags::all()) => {
                // twilight 0.18 has no `ReceiveMessageError::is_fatal`; the stream
                // yields `None` once the shard is fatally closed, so errors are only logged.
                let event = match item {
                    None => break,
                    Some(Err(source)) => {
                        tracing::warn!(?source, "error receiving gateway event");
                        continue;
                    }
                    Some(Ok(event)) => event,
                };
                state.cache.update(&event);

                match event {
                    Event::Ready(ready) => {
                        tracing::info!(
                            version = ready.version,
                            user = %ready.user.name,
                            user_id = %ready.user.id,
                            "connected to Discord gateway"
                        );
                        let _ = BOT_USER_ID.set(ready.user.id);
                        tokio::spawn(command::register(Arc::clone(&state), ready.application.id));
                    }
                    Event::InteractionCreate(interaction) if !closing => {
                        if let Some(bot_id) = bot_user_id() {
                            tokio::spawn(command::handle(Arc::clone(&state), bot_id, interaction.0));
                        }
                    }
                    Event::MessageCreate(message) if !closing => {
                        if let Some(bot_id) = bot_user_id() {
                            tokio::spawn(handle_message(Arc::clone(&state), bot_id, message.message));
                        }
                    }
                    // `close` does not end the stream by itself; the shard reports
                    // the close it initiated and would otherwise keep running.
                    Event::GatewayClose(_) if closing => break,
                    _ => {}
                }
            }
        }
    }

    if closing {
        tracing::info!("gateway connection closed");
        Ok(())
    } else {
        anyhow::bail!(
            "gateway connection fatally closed (state: {:?})",
            shard.state()
        )
    }
}

#[cfg_attr(coverage_nightly, coverage(off))]
async fn handle_message(state: Arc<AppState>, bot_id: Id<UserMarker>, message: Message) {
    if !is_candidate(&message, bot_id, &state.config.discord.allowed_guilds) {
        return;
    }
    let channel = match resolve_channel(&state, message.channel_id).await {
        Ok(channel) => channel,
        Err(error) => {
            tracing::warn!(error = format!("{error:#}"), channel_id = %message.channel_id, "failed to look up channel");
            return;
        }
    };
    let channel_id = message.channel_id;
    let registry = state.registry.get(channel_id);
    let venue = if channel.kind.is_thread() {
        Venue::Thread {
            parent: channel.parent_id,
        }
    } else {
        Venue::Channel
    };

    match decide(&message, bot_id, &channel, registry) {
        Trigger::Ignore => {}
        Trigger::Continue { register } => {
            if register {
                state.registry.set(channel_id, true);
            }
            orchestrator::schedule_turns(state, bot_id, channel_id, venue);
        }
        Trigger::ProbeHistory => match has_bot_message(&state, bot_id, channel_id).await {
            Ok(is_conversation) => {
                state.registry.set(channel_id, is_conversation);
                if is_conversation {
                    orchestrator::schedule_turns(state, bot_id, channel_id, venue);
                }
            }
            Err(error) => {
                tracing::warn!(error = format!("{error:#}"), thread_id = %channel_id, "failed to read thread history");
            }
        },
    }
}

#[cfg_attr(coverage_nightly, coverage(off))]
async fn resolve_channel(
    state: &AppState,
    channel_id: Id<ChannelMarker>,
) -> anyhow::Result<ChannelInfo> {
    if let Some(channel) = state.cache.channel(channel_id) {
        return Ok(ChannelInfo::from(channel.value()));
    }
    let channel = state.http.channel(channel_id).await?.model().await?;
    Ok(ChannelInfo::from(&channel))
}

#[cfg_attr(coverage_nightly, coverage(off))]
async fn has_bot_message(
    state: &AppState,
    bot_id: Id<UserMarker>,
    thread: Id<ChannelMarker>,
) -> anyhow::Result<bool> {
    let history = state
        .http
        .channel_messages(thread)
        .limit(u16::from(state.config.context.max_messages))
        .await?
        .models()
        .await?;
    Ok(history.iter().any(|message| message.author.id == bot_id))
}

/// Resolves on Ctrl-C, or on SIGTERM where available (`docker stop`).
#[cfg_attr(coverage_nightly, coverage(off))]
async fn shutdown_signal() {
    let ctrl_c = tokio::signal::ctrl_c();

    // `tokio::signal::unix` does not exist on Windows, which CI also builds for.
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut sigterm =
            signal(SignalKind::terminate()).expect("failed to install SIGTERM handler");
        tokio::select! {
            _ = ctrl_c => {}
            _ = sigterm.recv() => {}
        }
    }

    #[cfg(not(unix))]
    {
        let _ = ctrl_c.await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use twilight_model::channel::message::{MessageReference, MessageReferenceType};

    #[test]
    fn presence_shows_the_text_as_an_online_custom_status() {
        let presence = presence("vendor/model".to_string());

        assert_eq!(presence.status, Status::Online);
        assert!(!presence.afk);
        let [activity] = presence.activities.as_slice() else {
            panic!("expected one activity, got {:?}", presence.activities);
        };
        assert_eq!(activity.kind, ActivityType::Custom);
        assert_eq!(activity.state.as_deref(), Some("vendor/model"));
    }

    const BOT: u64 = 1000;
    const ALICE: u64 = 2000;
    const BOB: u64 = 3000;
    const GUILD: u64 = 500;

    /// With `mentions_bot`, `content` follows a mention of the bot.
    fn message(content: &str, mentions_bot: bool) -> Message {
        let content = if mentions_bot {
            format!("<@{BOT}> {content}")
        } else {
            content.to_string()
        };
        let mentions = if mentions_bot {
            json!([{"id": BOT.to_string(), "username": "pythia", "discriminator": "0",
                    "avatar": null, "bot": true, "public_flags": 0}])
        } else {
            json!([])
        };
        serde_json::from_value(json!({
            "id": "10",
            "channel_id": "20",
            "guild_id": GUILD.to_string(),
            "author": {"id": ALICE.to_string(), "username": "alice", "discriminator": "0", "avatar": null},
            "content": content,
            "timestamp": "2026-10-02T14:40:00.000000+00:00",
            "edited_timestamp": null,
            "tts": false,
            "mention_everyone": false,
            "mentions": mentions,
            "mention_roles": [],
            "attachments": [],
            "embeds": [],
            "pinned": false,
            "type": 0,
        }))
        .unwrap()
    }

    fn reply(content: &str, mentions_bot: bool, target_author: u64) -> Message {
        let mut target = message("target", false);
        target.id = Id::new(9);
        target.author.id = Id::new(target_author);
        target.author.bot = target_author == BOT;
        let mut reply = message(content, mentions_bot);
        reply.kind = MessageType::Reply;
        reply.referenced_message = Some(Box::new(target));
        reply
    }

    fn mentioning_later(mut message: Message) -> Message {
        message.content = format!("ask <@{BOT}> about it");
        message
    }

    fn channel(kind: ChannelType) -> ChannelInfo {
        ChannelInfo {
            kind,
            owner_id: Some(Id::new(ALICE)),
            parent_id: kind.is_thread().then(|| Id::new(30)),
            locked: false,
        }
    }

    fn bot() -> Id<UserMarker> {
        Id::new(BOT)
    }

    #[test]
    fn bot_and_system_authors_are_not_candidates() {
        let mut from_bot = message("hi", true);
        from_bot.author.bot = true;
        let mut from_system = message("hi", true);
        from_system.author.system = Some(true);

        assert!(is_candidate(&message("hi", true), bot(), &[GUILD]));
        assert!(!is_candidate(&from_bot, bot(), &[GUILD]));
        assert!(!is_candidate(&from_system, bot(), &[GUILD]));
    }

    #[test]
    fn messages_outside_allowed_guilds_are_not_candidates() {
        let mut direct = message("hi", true);
        direct.guild_id = None;

        assert!(!is_candidate(&message("hi", true), bot(), &[GUILD + 1]));
        assert!(!is_candidate(&message("hi", true), bot(), &[]));
        assert!(!is_candidate(&direct, bot(), &[GUILD]));
    }

    #[test]
    fn non_regular_messages_are_not_candidates() {
        let mut pinned = message("", false);
        pinned.kind = MessageType::ChannelMessagePinned;
        let mut reply = message("hi", true);
        reply.kind = MessageType::Reply;

        assert!(!is_candidate(&pinned, bot(), &[GUILD]));
        assert!(is_candidate(&reply, bot(), &[GUILD]));
    }

    #[test]
    fn mention_in_a_plain_channel_is_answered_there() {
        let text = channel(ChannelType::GuildText);

        assert_eq!(
            decide(&message("hi", true), bot(), &text, None),
            Trigger::Continue { register: false }
        );
        assert_eq!(
            decide(&message("hi", false), bot(), &text, None),
            Trigger::Ignore
        );
    }

    #[test]
    fn reply_to_the_bot_without_a_ping_in_a_plain_channel_is_answered() {
        let text = channel(ChannelType::GuildText);

        assert_eq!(
            decide(&reply("hi", false, BOT), bot(), &text, None),
            Trigger::Continue { register: false }
        );
    }

    #[test]
    fn reply_to_another_user_in_a_plain_channel_is_answered_only_when_mentioned() {
        let text = channel(ChannelType::GuildText);

        assert_eq!(
            decide(&reply("hi", true, BOB), bot(), &text, None),
            Trigger::Continue { register: false }
        );
        assert_eq!(
            decide(&reply("hi", false, BOB), bot(), &text, None),
            Trigger::Ignore
        );
    }

    #[test]
    fn mention_later_in_a_message_does_not_trigger_an_answer() {
        let thread = channel(ChannelType::PublicThread);
        let later = mentioning_later(message("", true));
        let reply_to_bob = mentioning_later(reply("", true, BOB));

        assert_eq!(
            decide(&later, bot(), &channel(ChannelType::GuildText), None),
            Trigger::Ignore
        );
        assert_eq!(decide(&later, bot(), &thread, Some(false)), Trigger::Ignore);
        assert_eq!(
            decide(&reply_to_bob, bot(), &owned_thread(), None),
            Trigger::Ignore
        );
    }

    #[test]
    fn mention_later_in_a_message_does_not_stop_a_conversation() {
        let later = mentioning_later(message("", true));
        let thread = channel(ChannelType::PublicThread);

        assert_eq!(
            decide(&later, bot(), &owned_thread(), None),
            Trigger::Continue { register: false }
        );
        assert_eq!(
            decide(&later, bot(), &thread, Some(true)),
            Trigger::Continue { register: false }
        );
        assert_eq!(decide(&later, bot(), &thread, None), Trigger::ProbeHistory);
    }

    #[test]
    fn reply_to_the_bot_joins_an_unregistered_thread() {
        for registry in [None, Some(false)] {
            assert_eq!(
                decide(
                    &reply("hi", false, BOT),
                    bot(),
                    &channel(ChannelType::PublicThread),
                    registry
                ),
                Trigger::Continue { register: true }
            );
        }
    }

    #[test]
    fn message_without_anything_to_answer_is_ignored_in_a_plain_channel() {
        let text = channel(ChannelType::GuildText);

        for empty in [message("", true), reply("", false, BOT)] {
            assert_eq!(decide(&empty, bot(), &text, None), Trigger::Ignore);
        }
    }

    #[test]
    fn bare_mention_joins_a_thread() {
        assert_eq!(
            decide(
                &message("", true),
                bot(),
                &channel(ChannelType::PublicThread),
                None
            ),
            Trigger::Continue { register: true }
        );
    }

    #[test]
    fn mention_everyone_alone_does_not_count_as_a_mention() {
        let mut everyone = message("@everyone hi", false);
        everyone.mention_everyone = true;

        assert_eq!(
            decide(&everyone, bot(), &channel(ChannelType::GuildText), None),
            Trigger::Ignore
        );
    }

    #[test]
    fn locked_threads_are_ignored_even_when_mentioned() {
        let mut locked = channel(ChannelType::PublicThread);
        locked.locked = true;
        locked.owner_id = Some(bot());

        assert_eq!(
            decide(&message("hi", true), bot(), &locked, Some(true)),
            Trigger::Ignore
        );
    }

    #[test]
    fn threads_owned_by_the_bot_or_registered_continue() {
        let mut owned = channel(ChannelType::PublicThread);
        owned.owner_id = Some(bot());
        let other = channel(ChannelType::PrivateThread);

        assert_eq!(
            decide(&message("hi", false), bot(), &owned, None),
            Trigger::Continue { register: false }
        );
        assert_eq!(
            decide(&message("hi", false), bot(), &other, Some(true)),
            Trigger::Continue { register: false }
        );
    }

    #[test]
    fn mention_in_an_unregistered_thread_continues_and_registers() {
        for registry in [None, Some(false)] {
            assert_eq!(
                decide(
                    &message("hi", true),
                    bot(),
                    &channel(ChannelType::AnnouncementThread),
                    registry
                ),
                Trigger::Continue { register: true }
            );
        }
    }

    #[test]
    fn unchecked_thread_without_mention_needs_a_history_probe() {
        let thread = channel(ChannelType::PublicThread);

        assert_eq!(
            decide(&message("hi", false), bot(), &thread, None),
            Trigger::ProbeHistory
        );
        assert_eq!(
            decide(&message("hi", false), bot(), &thread, Some(false)),
            Trigger::Ignore
        );
    }

    fn owned_thread() -> ChannelInfo {
        let mut owned = channel(ChannelType::PublicThread);
        owned.owner_id = Some(bot());
        owned
    }

    #[test]
    fn reply_to_another_user_in_a_conversation_is_ignored() {
        assert_eq!(
            decide(&reply("hi", false, BOB), bot(), &owned_thread(), None),
            Trigger::Ignore
        );
        assert_eq!(
            decide(
                &reply("hi", false, BOB),
                bot(),
                &channel(ChannelType::PublicThread),
                Some(true)
            ),
            Trigger::Ignore
        );
    }

    #[test]
    fn reply_to_the_bot_continues() {
        assert_eq!(
            decide(&reply("hi", false, BOT), bot(), &owned_thread(), None),
            Trigger::Continue { register: false }
        );
    }

    #[test]
    fn reply_to_another_user_that_mentions_the_bot_continues() {
        assert_eq!(
            decide(&reply("hi", true, BOB), bot(), &owned_thread(), None),
            Trigger::Continue { register: false }
        );
        for registry in [None, Some(false)] {
            assert_eq!(
                decide(
                    &reply("hi", true, BOB),
                    bot(),
                    &channel(ChannelType::PublicThread),
                    registry
                ),
                Trigger::Continue { register: true }
            );
        }
    }

    #[test]
    fn reply_whose_target_is_gone_continues() {
        let mut orphan = reply("hi", false, BOB);
        orphan.referenced_message = None;

        assert_eq!(
            decide(&orphan, bot(), &owned_thread(), None),
            Trigger::Continue { register: false }
        );
    }

    #[test]
    fn forwarded_message_is_not_treated_as_a_reply() {
        let mut forwarded = message("", false);
        forwarded.reference = Some(MessageReference {
            channel_id: None,
            guild_id: None,
            kind: MessageReferenceType::Forward,
            message_id: Some(Id::new(9)),
            fail_if_not_exists: None,
        });

        assert_eq!(
            decide(&forwarded, bot(), &owned_thread(), None),
            Trigger::Continue { register: false }
        );
    }

    #[test]
    fn reply_to_another_user_in_an_unchecked_thread_is_ignored() {
        assert_eq!(
            decide(
                &reply("hi", false, BOB),
                bot(),
                &channel(ChannelType::PublicThread),
                None
            ),
            Trigger::Ignore
        );
    }
}
