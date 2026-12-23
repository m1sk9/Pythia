//! Which Discord permissions the bot needs, and which of them are missing.

use twilight_cache_inmemory::DefaultInMemoryCache;
use twilight_model::{
    channel::ChannelType,
    guild::Permissions,
    id::{
        Id,
        marker::{ChannelMarker, UserMarker},
    },
};

/// What the bot needs to read a conversation and answer in it. Discord checks
/// a separate permission for messages in threads.
pub fn to_answer(in_thread: bool) -> Permissions {
    let send = if in_thread {
        Permissions::SEND_MESSAGES_IN_THREADS
    } else {
        Permissions::SEND_MESSAGES
    };
    Permissions::VIEW_CHANNEL | Permissions::READ_MESSAGE_HISTORY | send
}

/// The permissions in `required` that `granted` lacks.
pub fn missing(granted: Permissions, required: Permissions) -> Permissions {
    if granted.contains(Permissions::ADMINISTRATOR) {
        Permissions::empty()
    } else {
        required.difference(granted)
    }
}

/// The names of `permissions` as Discord's settings show them, for the ones
/// Pythia asks for.
pub fn names(permissions: Permissions) -> String {
    [
        (Permissions::VIEW_CHANNEL, "View Channels"),
        (Permissions::READ_MESSAGE_HISTORY, "Read Message History"),
        (Permissions::SEND_MESSAGES, "Send Messages"),
        (
            Permissions::SEND_MESSAGES_IN_THREADS,
            "Send Messages in Threads",
        ),
        (Permissions::CREATE_PUBLIC_THREADS, "Create Public Threads"),
    ]
    .into_iter()
    .filter(|&(permission, _)| permissions.contains(permission))
    .map(|(_, name)| name)
    .collect::<Vec<_>>()
    .join(", ")
}

/// What the bot lacks to answer in `channel`, or in the threads of `channel`
/// with `in_thread`; `None` when the cache cannot tell.
pub fn missing_to_answer(
    cache: &DefaultInMemoryCache,
    bot_id: Id<UserMarker>,
    channel: Id<ChannelMarker>,
    in_thread: bool,
) -> Option<Permissions> {
    let kind = cache.channel(channel)?.kind;
    // twilight 0.18 leaves the text permissions out for these, although they
    // have a text chat.
    if matches!(kind, ChannelType::GuildVoice | ChannelType::GuildStageVoice) {
        return None;
    }
    let granted = cache.permissions().in_channel(bot_id, channel).ok()?;
    Some(missing(granted, to_answer(in_thread)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};
    use twilight_cache_inmemory::ResourceType;
    use twilight_model::gateway::payload::incoming::{ChannelCreate, MemberAdd, RoleCreate};

    const GUILD: u64 = 1;
    const BOT: u64 = 1000;
    const CHANNEL: u64 = 10;

    fn granting(permissions: Permissions) -> DefaultInMemoryCache {
        let cache = DefaultInMemoryCache::builder()
            .resource_types(ResourceType::CHANNEL | ResourceType::MEMBER | ResourceType::ROLE)
            .build();
        let everyone: RoleCreate = serde_json::from_value(json!({
            "guild_id": GUILD.to_string(),
            "role": {
                "id": GUILD.to_string(), "name": "@everyone", "color": 0,
                "colors": {"primary_color": 0, "secondary_color": null, "tertiary_color": null},
                "hoist": false, "managed": false, "mentionable": false, "position": 0,
                "flags": 0, "permissions": permissions.bits().to_string(),
            },
        }))
        .unwrap();
        cache.update(&everyone);
        let bot: MemberAdd = serde_json::from_value(json!({
            "guild_id": GUILD.to_string(),
            "user": {"id": BOT.to_string(), "username": "pythia", "discriminator": "0",
                     "avatar": null, "bot": true},
            "roles": [], "joined_at": null, "deaf": false, "mute": false, "flags": 0,
        }))
        .unwrap();
        cache.update(&bot);
        cache
    }

    fn add_channel(cache: &DefaultInMemoryCache, kind: ChannelType, overwrites: Value) {
        let channel = serde_json::from_value(json!({
            "id": CHANNEL.to_string(), "guild_id": GUILD.to_string(),
            "type": u8::from(kind), "permission_overwrites": overwrites,
        }))
        .unwrap();
        cache.update(&ChannelCreate(channel));
    }

    fn missing_in(cache: &DefaultInMemoryCache, in_thread: bool) -> Option<Permissions> {
        missing_to_answer(cache, Id::new(BOT), Id::new(CHANNEL), in_thread)
    }

    #[test]
    fn channels_and_threads_need_different_permissions_to_send() {
        let cache = granting(to_answer(false));
        add_channel(&cache, ChannelType::GuildText, json!([]));

        assert_eq!(missing_in(&cache, false), Some(Permissions::empty()));
        assert_eq!(
            missing_in(&cache, true),
            Some(Permissions::SEND_MESSAGES_IN_THREADS)
        );
    }

    #[test]
    fn channel_overwrites_are_respected() {
        let cache = granting(to_answer(false));
        add_channel(
            &cache,
            ChannelType::GuildText,
            json!([{
                "id": GUILD.to_string(), "type": 0, "allow": "0",
                "deny": Permissions::SEND_MESSAGES.bits().to_string(),
            }]),
        );

        assert_eq!(missing_in(&cache, false), Some(Permissions::SEND_MESSAGES));
    }

    #[test]
    fn every_required_permission_has_a_name() {
        let required = to_answer(false) | to_answer(true) | Permissions::CREATE_PUBLIC_THREADS;

        assert_eq!(names(required).split(", ").count(), required.iter().count());
    }

    #[test]
    fn administrators_lack_nothing() {
        assert_eq!(
            missing(Permissions::ADMINISTRATOR, to_answer(true)),
            Permissions::empty()
        );
    }

    #[test]
    fn unknown_permissions_are_not_reported_as_missing() {
        let cache = granting(Permissions::empty());
        assert_eq!(missing_in(&cache, false), None);

        add_channel(&cache, ChannelType::GuildVoice, json!([]));
        assert_eq!(missing_in(&cache, false), None);
    }
}
