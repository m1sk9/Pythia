//! The `/thread` slash command, which moves a channel conversation into a
//! thread started from the bot's newest answer or, given a prompt, starts a
//! new conversation in a thread of its own.

use crate::{
    context::strip_mentions,
    orchestrator::{self, AppState, Venue},
    permissions,
    reply::{self, MAX_PROMPT_CHARS},
    thread::thread_name,
};
use std::{collections::HashMap, sync::Arc};
use twilight_http::{api_error::ApiError, error::ErrorType};
use twilight_model::{
    application::{
        command::{Command, CommandType},
        interaction::{
            Interaction, InteractionContextType, InteractionData,
            application_command::{CommandData, CommandOptionValue},
        },
    },
    channel::{
        Channel, ChannelType, Message,
        message::{MessageFlags, MessageType},
    },
    guild::Permissions,
    http::interaction::{InteractionResponse, InteractionResponseData, InteractionResponseType},
    id::{
        Id,
        marker::{ApplicationMarker, ChannelMarker, MessageMarker, UserMarker},
    },
    util::Timestamp,
};
use twilight_util::builder::command::{CommandBuilder, StringBuilder};

const THREAD_COMMAND: &str = "thread";
const PROMPT_OPTION: &str = "prompt";

// Discord's JSON error codes.
const MISSING_ACCESS: u64 = 50001;
const MISSING_PERMISSIONS: u64 = 50013;
const THREAD_ALREADY_CREATED: u64 = 160004;

pub fn thread_command() -> Command {
    CommandBuilder::new(
        THREAD_COMMAND,
        "Continue from Pythia's latest answer in a thread, or ask something new in one",
        CommandType::ChatInput,
    )
    .contexts([InteractionContextType::Guild])
    .option(
        StringBuilder::new(
            PROMPT_OPTION,
            "Start a new conversation with this question, without the channel's messages",
        )
        .min_length(1)
        .max_length(MAX_PROMPT_CHARS),
    )
    .build()
}

/// How a `/thread` invocation ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Outcome {
    Created(Id<ChannelMarker>),
    AlreadyExists(Id<ChannelMarker>),
    /// The thread was created, but the prompt could not be posted there.
    PromptNotPosted(Id<ChannelMarker>),
    GuildNotAllowed,
    InsideThread,
    /// The invoking user lacks these permissions.
    UserLacks(Permissions),
    /// The bot lacks these permissions.
    BotLacks(Permissions),
    EmptyPrompt,
    /// A turn is running in the channel.
    Answering,
    NoAnswer,
    MissingPermission,
    Failed,
}

impl Outcome {
    /// The outcome of a failed request to read the history or to create a
    /// thread, from `answer` if given, by Discord's error code.
    fn from_error_code(code: Option<u64>, answer: Option<Id<MessageMarker>>) -> Self {
        match (code, answer) {
            // A thread started from a message shares the message's id.
            (Some(THREAD_ALREADY_CREATED), Some(answer)) => Self::AlreadyExists(answer.cast()),
            (Some(MISSING_ACCESS | MISSING_PERMISSIONS), _) => Self::MissingPermission,
            _ => Self::Failed,
        }
    }

    fn text(self) -> String {
        match self {
            Self::Created(thread) => format!("Continue in <#{thread}>."),
            Self::AlreadyExists(thread) => {
                format!("The latest answer already has a thread: <#{thread}>.")
            }
            Self::PromptNotPosted(thread) => format!(
                "Created <#{thread}>, but could not post your prompt there. Check that Pythia can send messages in threads and embed links, and ask again in the thread."
            ),
            Self::GuildNotAllowed => "Pythia is not enabled in this server.".to_string(),
            Self::InsideThread => {
                "This is already a thread. Use `/thread` in a channel.".to_string()
            }
            Self::UserLacks(missing) => format!(
                "You are not allowed to do that here. You need these permissions in this channel: {}.",
                permissions::names(missing)
            ),
            Self::BotLacks(missing) => format!(
                "Pythia is not allowed to do that here. It needs these permissions in this channel: {}.",
                permissions::names(missing)
            ),
            Self::EmptyPrompt => {
                "The prompt is empty. Write a question, or leave `prompt` out to continue from the latest answer."
                    .to_string()
            }
            Self::Answering => {
                "Pythia is still answering in this channel. Run `/thread` again when it is done."
                    .to_string()
            }
            Self::NoAnswer => {
                "There is no recent answer from Pythia in this channel to start a thread from."
                    .to_string()
            }
            Self::MissingPermission => {
                "Pythia is not allowed to do that here. Check that it can view this channel, read its message history, and create public threads."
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

/// The name of the invoking user without the server nickname, which the
/// history used for later turns does not have either: the asker is then
/// called the same in the prompt and in their messages.
fn asker_name(interaction: &Interaction) -> &str {
    interaction.author().map_or("Unknown user", |user| {
        user.global_name.as_deref().unwrap_or(&user.name)
    })
}

/// What an accepted `/thread` should do.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Request {
    /// Start a thread from the newest answer.
    SplitOff,
    /// Start a new conversation with this prompt.
    Ask(String),
}

/// What to do for the interaction, or the outcome that refuses it, as far as
/// the interaction alone can tell.
fn plan(
    interaction: &Interaction,
    command: &CommandData,
    bot_id: Id<UserMarker>,
    allowed_guilds: &[u64],
) -> Result<Request, Outcome> {
    // Commands stay registered in a guild after it leaves the allow list.
    if !interaction
        .guild_id
        .is_some_and(|guild| allowed_guilds.contains(&guild.get()))
    {
        return Err(Outcome::GuildNotAllowed);
    }
    if interaction
        .channel
        .as_ref()
        .is_some_and(|channel| channel.kind.is_thread())
    {
        return Err(Outcome::InsideThread);
    }
    let request = request(command, bot_id)?;

    // The bot creates the thread, so Discord only checks the bot's permissions.
    let mut required = Permissions::CREATE_PUBLIC_THREADS;
    if matches!(request, Request::Ask(_)) {
        required |= Permissions::SEND_MESSAGES_IN_THREADS;
    }
    let granted = interaction
        .member
        .as_ref()
        .and_then(|member| member.permissions)
        .unwrap_or(Permissions::empty());
    let missing = permissions::missing(granted, required);
    if !missing.is_empty() {
        return Err(Outcome::UserLacks(missing));
    }

    // Discord returns an empty history instead of an error without Read
    // Message History, and a thread the bot cannot answer in is of no use.
    let required = permissions::to_answer(true) | Permissions::CREATE_PUBLIC_THREADS;
    let missing = interaction
        .app_permissions
        .map(|granted| permissions::missing(granted, required))
        .unwrap_or(Permissions::empty());
    if !missing.is_empty() {
        return Err(Outcome::BotLacks(missing));
    }
    Ok(request)
}

/// The request in the command's options. Mentions of the bot are removed from
/// the prompt.
fn request(command: &CommandData, bot_id: Id<UserMarker>) -> Result<Request, Outcome> {
    let Some(value) = command
        .options
        .iter()
        .find_map(|option| match &option.value {
            CommandOptionValue::String(value) if option.name == PROMPT_OPTION => Some(value),
            _ => None,
        })
    else {
        return Ok(Request::SplitOff);
    };
    let prompt = strip_mentions(value, bot_id, &[], &HashMap::new());
    if prompt.is_empty() {
        Err(Outcome::EmptyPrompt)
    } else {
        Ok(Request::Ask(prompt))
    }
}

/// The kind of public thread that a channel of `parent` kind can hold.
fn thread_kind(parent: ChannelType) -> ChannelType {
    if parent == ChannelType::GuildAnnouncement {
        ChannelType::AnnouncementThread
    } else {
        ChannelType::PublicThread
    }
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
    if command.name != THREAD_COMMAND {
        return;
    }
    let Some(channel) = &interaction.channel else {
        return;
    };

    let client = state.http.interaction(interaction.application_id);
    // Discord drops the interaction after 3 s, which the requests below may exceed.
    let deferred = InteractionResponse {
        kind: InteractionResponseType::DeferredChannelMessageWithSource,
        data: Some(InteractionResponseData {
            flags: Some(MessageFlags::EPHEMERAL),
            ..Default::default()
        }),
    };
    if let Err(error) = client
        .create_response(interaction.id, &interaction.token, &deferred)
        .await
    {
        tracing::warn!(%error, "failed to acknowledge /thread");
        return;
    }

    let invoker = invoker_name(&interaction);
    let allowed_guilds = &state.config.discord.allowed_guilds;
    let outcome = match plan(&interaction, command, bot_id, allowed_guilds) {
        Err(refused) => refused,
        Ok(Request::SplitOff) => split_off(&state, bot_id, channel, invoker).await,
        Ok(Request::Ask(prompt)) => {
            let asker = asker_name(&interaction);
            ask_in_thread(&state, bot_id, channel, invoker, asker, &prompt).await
        }
    };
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
    // The thread would start from the part posted last, and the parts after it
    // would stay outside the thread's context.
    if state.scheduler.is_busy(channel.id) {
        return Outcome::Answering;
    }
    let history = match orchestrator::fetch_history(state, channel.id, None).await {
        Ok(history) => history,
        Err(error) => {
            tracing::warn!(error = format!("{error:#}"), channel_id = %channel.id, "failed to fetch history");
            let code = error.downcast_ref().and_then(error_code);
            return Outcome::from_error_code(code, None);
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
            Outcome::from_error_code(error_code(&error), Some(answer.id))
        }
    }
}

/// Starts a thread that is independent of the messages in `channel`, posts the
/// prompt there, and answers it.
#[cfg_attr(coverage_nightly, coverage(off))]
async fn ask_in_thread(
    state: &Arc<AppState>,
    bot_id: Id<UserMarker>,
    channel: &Channel,
    invoker: &str,
    asker: &str,
    prompt: &str,
) -> Outcome {
    let Ok(now) = Timestamp::from_micros(jiff::Timestamp::now().as_microsecond()) else {
        return Outcome::Failed;
    };
    let name = thread_name(invoker, now, &state.timezone);
    let created = match state
        .http
        .create_thread(channel.id, &name, thread_kind(channel.kind))
        .await
    {
        Ok(response) => response.model().await,
        Err(error) => {
            tracing::warn!(%error, channel_id = %channel.id, "failed to create thread");
            return Outcome::from_error_code(error_code(&error), None);
        }
    };
    let thread = match created {
        Ok(thread) => thread.id,
        Err(error) => {
            tracing::warn!(%error, channel_id = %channel.id, "failed to read the created thread");
            return Outcome::Failed;
        }
    };
    state.registry.set(thread, true);

    let embed = reply::prompt_embed(asker, prompt);
    if let Err(error) = reply::post_embed(&state.http, thread, None, embed).await {
        tracing::warn!(%error, thread_id = %thread, "failed to post the prompt");
        return Outcome::PromptNotPosted(thread);
    }
    let venue = Venue::Thread {
        parent: Some(channel.id),
    };
    orchestrator::schedule_turns(Arc::clone(state), bot_id, thread, venue);
    Outcome::Created(thread)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use twilight_model::application::command::CommandOptionType;

    const BOT: u64 = 1000;
    const ALICE: u64 = 2000;
    const GUILD: u64 = 3;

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
            "guild_id": GUILD.to_string(),
            "authorizing_integration_owners": {},
            "attachment_size_limit": 10485760,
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
                "permissions": Permissions::all().bits().to_string(),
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
    fn thread_command_is_valid_and_takes_an_optional_prompt() {
        let command = thread_command();

        assert_eq!(command.name, "thread");
        let [option] = command.options.as_slice() else {
            panic!("expected one option, got {:?}", command.options);
        };
        assert_eq!(option.name, "prompt");
        assert_eq!(option.kind, CommandOptionType::String);
        assert_ne!(option.required, Some(true));
        assert_eq!(option.max_length, Some(4096));
        assert!(
            CommandBuilder::new(command.name, command.description, command.kind)
                .option(option.clone())
                .validate()
                .is_ok()
        );
    }

    fn command_with(options: serde_json::Value) -> CommandData {
        serde_json::from_value(json!({
            "id": "4", "name": "thread", "type": 1, "options": options,
        }))
        .unwrap()
    }

    fn with_prompt(value: &str) -> CommandData {
        command_with(json!([{"name": "prompt", "type": 3, "value": value}]))
    }

    fn request_of(command: &CommandData) -> Result<Request, Outcome> {
        request(command, Id::new(BOT))
    }

    fn channel(kind: ChannelType) -> Channel {
        serde_json::from_value(json!({"id": "20", "type": u8::from(kind)})).unwrap()
    }

    fn plan_in(kind: ChannelType, command: &CommandData) -> Result<Request, Outcome> {
        let mut interaction = interaction(None, None);
        interaction.channel = Some(channel(kind));
        plan(&interaction, command, Id::new(BOT), &[GUILD])
    }

    #[test]
    fn command_is_refused_outside_allowed_guilds() {
        let command = command_with(json!([]));
        let elsewhere = interaction(None, None);
        let mut direct = interaction(None, None);
        direct.guild_id = None;

        assert_eq!(
            plan(&elsewhere, &command, Id::new(BOT), &[GUILD + 1]),
            Err(Outcome::GuildNotAllowed)
        );
        assert_eq!(
            plan(&direct, &command, Id::new(BOT), &[GUILD]),
            Err(Outcome::GuildNotAllowed)
        );
    }

    fn plan_with(
        command: &CommandData,
        user: Permissions,
        bot: Option<Permissions>,
    ) -> Result<Request, Outcome> {
        let mut interaction = interaction(None, None);
        interaction.member.as_mut().unwrap().permissions = Some(user);
        interaction.app_permissions = bot;
        plan(&interaction, command, Id::new(BOT), &[GUILD])
    }

    #[test]
    fn users_need_the_permissions_to_do_it_themselves() {
        let create = Permissions::CREATE_PUBLIC_THREADS;
        let send = Permissions::SEND_MESSAGES_IN_THREADS;
        let split = command_with(json!([]));
        let ask = with_prompt("question");

        assert_eq!(
            plan_with(&split, Permissions::empty(), None),
            Err(Outcome::UserLacks(create))
        );
        assert_eq!(plan_with(&split, create, None), Ok(Request::SplitOff));
        assert_eq!(plan_with(&ask, create, None), Err(Outcome::UserLacks(send)));
        assert!(plan_with(&ask, create | send, None).is_ok());
        assert!(plan_with(&ask, Permissions::ADMINISTRATOR, None).is_ok());
    }

    #[test]
    fn permissions_the_bot_lacks_are_reported() {
        let needed = permissions::to_answer(true) | Permissions::CREATE_PUBLIC_THREADS;
        let user = Permissions::all();

        for command in [command_with(json!([])), with_prompt("question")] {
            assert_eq!(
                plan_with(
                    &command,
                    user,
                    Some(needed - Permissions::READ_MESSAGE_HISTORY)
                ),
                Err(Outcome::BotLacks(Permissions::READ_MESSAGE_HISTORY))
            );
            assert!(plan_with(&command, user, Some(needed)).is_ok());
            assert!(plan_with(&command, user, None).is_ok());
        }
    }

    #[test]
    fn command_is_refused_inside_a_thread() {
        for command in [command_with(json!([])), with_prompt("question")] {
            assert_eq!(
                plan_in(ChannelType::PublicThread, &command),
                Err(Outcome::InsideThread)
            );
        }
        assert_eq!(
            plan_in(ChannelType::GuildText, &command_with(json!([]))),
            Ok(Request::SplitOff)
        );
    }

    #[test]
    fn prompt_is_read_from_the_option_without_mentions_of_the_bot() {
        assert_eq!(
            request_of(&with_prompt("question")),
            Ok(Request::Ask("question".to_string()))
        );
        assert_eq!(
            request_of(&with_prompt("<@1000> ask <@2000>")),
            Ok(Request::Ask("ask <@2000>".to_string()))
        );
    }

    #[test]
    fn prompt_without_anything_to_answer_is_refused() {
        for empty in ["  ", "<@1000>"] {
            assert_eq!(request_of(&with_prompt(empty)), Err(Outcome::EmptyPrompt));
        }
        assert_eq!(request_of(&command_with(json!([]))), Ok(Request::SplitOff));
    }

    #[test]
    fn asker_is_named_as_in_the_history_without_the_nickname() {
        assert_eq!(
            asker_name(&interaction(Some("Ali"), Some("Alice"))),
            "Alice"
        );
        assert_eq!(asker_name(&interaction(Some("Ali"), None)), "alice");
    }

    #[test]
    fn announcement_channels_get_announcement_threads() {
        assert_eq!(
            thread_kind(ChannelType::GuildAnnouncement),
            ChannelType::AnnouncementThread
        );
        assert_eq!(
            thread_kind(ChannelType::GuildText),
            ChannelType::PublicThread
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
            Outcome::from_error_code(Some(160004), Some(Id::new(7))),
            Outcome::AlreadyExists(Id::new(7))
        );
    }

    #[test]
    fn permission_errors_are_told_apart_from_other_failures() {
        for code in [50001, 50013] {
            assert_eq!(
                Outcome::from_error_code(Some(code), None),
                Outcome::MissingPermission
            );
        }
        for code in [Some(1), None] {
            assert_eq!(
                Outcome::from_error_code(code, Some(Id::new(7))),
                Outcome::Failed
            );
        }
    }

    #[test]
    fn outcomes_with_a_thread_link_to_it() {
        assert!(Outcome::Created(Id::new(7)).text().contains("<#7>"));
        assert!(Outcome::AlreadyExists(Id::new(7)).text().contains("<#7>"));
        assert!(Outcome::PromptNotPosted(Id::new(7)).text().contains("<#7>"));
    }

    #[test]
    fn failures_say_what_went_wrong() {
        assert!(Outcome::InsideThread.text().contains("already a thread"));
        assert!(Outcome::GuildNotAllowed.text().contains("not enabled"));
        assert!(
            Outcome::UserLacks(Permissions::CREATE_PUBLIC_THREADS)
                .text()
                .contains("Create Public Threads")
        );
        assert!(
            Outcome::BotLacks(Permissions::READ_MESSAGE_HISTORY)
                .text()
                .contains("Read Message History")
        );
        assert!(Outcome::EmptyPrompt.text().contains("prompt is empty"));
        assert!(Outcome::Answering.text().contains("still answering"));
        assert!(Outcome::NoAnswer.text().contains("no recent answer"));
        assert!(
            Outcome::MissingPermission
                .text()
                .contains("create public threads")
        );
        assert!(Outcome::Failed.text().contains("Could not start a thread"));
    }
}
