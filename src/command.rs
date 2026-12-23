//! The `/thread` slash command, which moves a channel conversation into a
//! thread started from the bot's newest answer.

use crate::{
    orchestrator::{self, AppState},
    thread::thread_name,
};
use std::sync::Arc;
use twilight_http::{api_error::ApiError, error::ErrorType};
use twilight_model::{
    application::{
        command::{Command, CommandType},
        interaction::{Interaction, InteractionContextType, InteractionData},
    },
    channel::{
        Channel, Message,
        message::{MessageFlags, MessageType},
    },
    http::interaction::{InteractionResponse, InteractionResponseType},
    id::{
        Id,
        marker::{ApplicationMarker, ChannelMarker, MessageMarker, UserMarker},
    },
    util::Timestamp,
};
use twilight_util::builder::{InteractionResponseDataBuilder, command::CommandBuilder};

const THREAD_COMMAND: &str = "thread";

// Discord's JSON error codes.
const MISSING_ACCESS: u64 = 50001;
const MISSING_PERMISSIONS: u64 = 50013;
const THREAD_ALREADY_CREATED: u64 = 160004;

pub fn thread_command() -> Command {
    CommandBuilder::new(
        THREAD_COMMAND,
        "Continue the conversation in a thread from Pythia's latest answer",
        CommandType::ChatInput,
    )
    .contexts([InteractionContextType::Guild])
    .build()
}

/// How a `/thread` invocation ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Outcome {
    Created(Id<ChannelMarker>),
    AlreadyExists(Id<ChannelMarker>),
    InsideThread,
    NoAnswer,
    MissingPermission,
    Failed,
}

impl Outcome {
    /// The outcome of a failed request about `answer`, by Discord's error code.
    fn from_error_code(code: Option<u64>, answer: Id<MessageMarker>) -> Self {
        match code {
            // A thread started from a message shares the message's id.
            Some(THREAD_ALREADY_CREATED) => Self::AlreadyExists(answer.cast()),
            Some(MISSING_ACCESS | MISSING_PERMISSIONS) => Self::MissingPermission,
            _ => Self::Failed,
        }
    }

    fn text(self) -> String {
        match self {
            Self::Created(thread) => format!("Continue in <#{thread}>."),
            Self::AlreadyExists(thread) => {
                format!("The latest answer already has a thread: <#{thread}>.")
            }
            Self::InsideThread => {
                "This is already a thread. Use `/thread` in a channel.".to_string()
            }
            Self::NoAnswer => {
                "There is no recent answer from Pythia in this channel to start a thread from."
                    .to_string()
            }
            Self::MissingPermission => {
                "Pythia is not allowed to do that here. Check that it can create public threads in this channel."
                    .to_string()
            }
            Self::Failed => "Could not start a thread. Try again later.".to_string(),
        }
    }
}

/// The bot's newest answer. Error embeds have no content and are skipped.
fn newest_bot_answer(history_newest_first: &[Message], bot_id: Id<UserMarker>) -> Option<&Message> {
    history_newest_first.iter().find(|message| {
        message.author.id == bot_id
            && matches!(message.kind, MessageType::Regular | MessageType::Reply)
            && !message.content.is_empty()
    })
}

/// The name of the invoking user, chosen as `context::display_name` does.
fn invoker_name(interaction: &Interaction) -> &str {
    interaction
        .member
        .as_ref()
        .and_then(|member| member.nick.as_deref())
        .or_else(|| {
            let user = interaction.author()?;
            Some(user.global_name.as_deref().unwrap_or(&user.name))
        })
        .unwrap_or("Pythia")
}

fn error_code(error: &twilight_http::Error) -> Option<u64> {
    match error.kind() {
        ErrorType::Response {
            error: ApiError::General(error),
            ..
        } => Some(error.code),
        _ => None,
    }
}

/// Registers the commands in every allowed guild.
#[cfg_attr(coverage_nightly, coverage(off))]
pub async fn register(state: Arc<AppState>, application_id: Id<ApplicationMarker>) {
    let commands = [thread_command()];
    let guilds = &state.config.discord.allowed_guilds;
    for guild in guilds.iter().copied().filter_map(Id::new_checked) {
        if let Err(error) = state
            .http
            .interaction(application_id)
            .set_guild_commands(guild, &commands)
            .await
        {
            tracing::warn!(%error, guild_id = %guild, "failed to register commands");
        }
    }
}

#[cfg_attr(coverage_nightly, coverage(off))]
pub async fn handle(state: Arc<AppState>, bot_id: Id<UserMarker>, interaction: Interaction) {
    let Some(InteractionData::ApplicationCommand(command)) = &interaction.data else {
        return;
    };
    // Commands stay registered in a guild after it leaves the allow list.
    let allowed = interaction
        .guild_id
        .is_some_and(|guild| state.config.discord.allowed_guilds.contains(&guild.get()));
    if command.name != THREAD_COMMAND || !allowed {
        return;
    }
    let Some(channel) = &interaction.channel else {
        return;
    };

    let client = state.http.interaction(interaction.application_id);
    // Discord drops the interaction after 3 s, which the requests below may exceed.
    let deferred = InteractionResponse {
        kind: InteractionResponseType::DeferredChannelMessageWithSource,
        data: Some(
            InteractionResponseDataBuilder::new()
                .flags(MessageFlags::EPHEMERAL)
                .build(),
        ),
    };
    if let Err(error) = client
        .create_response(interaction.id, &interaction.token, &deferred)
        .await
    {
        tracing::warn!(%error, "failed to acknowledge /thread");
        return;
    }

    let outcome = split_off(&state, bot_id, channel, invoker_name(&interaction)).await;
    if let Err(error) = client
        .update_response(&interaction.token)
        .content(Some(&outcome.text()))
        .await
    {
        tracing::warn!(%error, "failed to respond to /thread");
    }
}

/// Starts a thread from the newest answer in `channel`.
#[cfg_attr(coverage_nightly, coverage(off))]
async fn split_off(
    state: &AppState,
    bot_id: Id<UserMarker>,
    channel: &Channel,
    invoker: &str,
) -> Outcome {
    if channel.kind.is_thread() {
        return Outcome::InsideThread;
    }
    let history = match orchestrator::fetch_history(state, channel.id, None).await {
        Ok(history) => history,
        Err(error) => {
            tracing::warn!(error = format!("{error:#}"), channel_id = %channel.id, "failed to fetch history");
            return Outcome::Failed;
        }
    };
    let Some(answer) = newest_bot_answer(&history, bot_id) else {
        return Outcome::NoAnswer;
    };

    let now =
        Timestamp::from_micros(jiff::Timestamp::now().as_microsecond()).unwrap_or(answer.timestamp);
    let name = thread_name(invoker, now, &state.timezone);
    match state
        .http
        .create_thread_from_message(channel.id, answer.id, &name)
        .await
    {
        Ok(_) => {
            let thread = answer.id.cast();
            state.registry.set(thread, true);
            Outcome::Created(thread)
        }
        Err(error) => {
            tracing::warn!(%error, channel_id = %channel.id, "failed to create thread");
            Outcome::from_error_code(error_code(&error), answer.id)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const BOT: u64 = 1000;
    const ALICE: u64 = 2000;

    fn message(id: u64, author_id: u64, content: &str) -> Message {
        serde_json::from_value(json!({
            "id": id.to_string(),
            "channel_id": "1",
            "author": {"id": author_id.to_string(), "username": "someone", "discriminator": "0",
                       "avatar": null, "bot": author_id == BOT},
            "content": content,
            "timestamp": "2026-10-02T14:40:00.000000+00:00",
            "edited_timestamp": null,
            "tts": false,
            "mention_everyone": false,
            "mentions": [],
            "mention_roles": [],
            "attachments": [],
            "embeds": [],
            "pinned": false,
            "type": 0,
        }))
        .unwrap()
    }

    fn newest_id(history_newest_first: &[Message]) -> Option<u64> {
        newest_bot_answer(history_newest_first, Id::new(BOT)).map(|message| message.id.get())
    }

    fn interaction(nick: Option<&str>, global_name: Option<&str>) -> Interaction {
        serde_json::from_value(json!({
            "id": "1",
            "application_id": "2",
            "type": 2,
            "data": {"id": "4", "name": "thread", "type": 1},
            "token": "token",
            "version": 1,
            "guild_id": "3",
            "authorizing_integration_owners": {},
            "entitlements": [],
            "member": {
                "user": {"id": ALICE.to_string(), "username": "alice", "discriminator": "0",
                         "avatar": null, "global_name": global_name},
                "nick": nick,
                "roles": [],
                "joined_at": "2026-10-02T14:40:00.000000+00:00",
                "deaf": false,
                "mute": false,
                "flags": 0,
                "permissions": "0",
            },
        }))
        .unwrap()
    }

    #[test]
    fn invoker_is_named_by_nick_then_global_name_then_username() {
        assert_eq!(
            invoker_name(&interaction(Some("Ali"), Some("Alice"))),
            "Ali"
        );
        assert_eq!(invoker_name(&interaction(None, Some("Alice"))), "Alice");
        assert_eq!(invoker_name(&interaction(None, None)), "alice");
    }

    #[test]
    fn invoker_without_a_user_is_named_after_the_bot() {
        let mut anonymous = interaction(None, None);
        anonymous.member = None;

        assert_eq!(invoker_name(&anonymous), "Pythia");
    }

    #[test]
    fn thread_command_is_valid_and_takes_no_options() {
        let command = thread_command();

        assert_eq!(command.name, "thread");
        assert!(command.options.is_empty());
        assert!(
            CommandBuilder::new(command.name, command.description, command.kind)
                .validate()
                .is_ok()
        );
    }

    #[test]
    fn newest_answer_is_the_last_part_the_bot_posted() {
        let history = [
            message(4, ALICE, "thanks"),
            message(3, BOT, "part 2"),
            message(2, BOT, "part 1"),
            message(1, ALICE, "question"),
        ];

        assert_eq!(newest_id(&history), Some(3));
    }

    #[test]
    fn error_embeds_and_system_posts_are_not_answers() {
        let mut pinned = message(3, BOT, "pinned a message");
        pinned.kind = MessageType::ChannelMessagePinned;
        let history = [pinned, message(2, BOT, ""), message(1, BOT, "answer")];

        assert_eq!(newest_id(&history), Some(1));
    }

    #[test]
    fn channel_without_an_answer_has_no_starting_point() {
        assert_eq!(newest_id(&[message(1, ALICE, "hi")]), None);
        assert_eq!(newest_id(&[]), None);
    }

    #[test]
    fn existing_thread_is_linked_by_the_id_of_the_answer() {
        assert_eq!(
            Outcome::from_error_code(Some(160004), Id::new(7)),
            Outcome::AlreadyExists(Id::new(7))
        );
    }

    #[test]
    fn permission_errors_are_told_apart_from_other_failures() {
        for code in [50001, 50013] {
            assert_eq!(
                Outcome::from_error_code(Some(code), Id::new(7)),
                Outcome::MissingPermission
            );
        }
        for code in [Some(1), None] {
            assert_eq!(Outcome::from_error_code(code, Id::new(7)), Outcome::Failed);
        }
    }

    #[test]
    fn outcomes_with_a_thread_link_to_it() {
        assert!(Outcome::Created(Id::new(7)).text().contains("<#7>"));
        assert!(Outcome::AlreadyExists(Id::new(7)).text().contains("<#7>"));
    }

    #[test]
    fn failures_say_what_went_wrong() {
        assert!(Outcome::InsideThread.text().contains("already a thread"));
        assert!(Outcome::NoAnswer.text().contains("no recent answer"));
        assert!(
            Outcome::MissingPermission
                .text()
                .contains("create public threads")
        );
        assert!(Outcome::Failed.text().contains("Could not start a thread"));
    }
}
