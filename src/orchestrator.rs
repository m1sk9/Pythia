//! One conversation turn: history → context → LLM → reply.

use crate::{
    attachments::{self, ImagePolicy},
    config::PythiaConfig,
    context::{self, ContextError, ContextInput, Conversation},
    llm::{ChatRequest, ReasoningEffort, ServerTool, openrouter::OpenRouterClient},
    permissions, reply,
    thread::{ConversationRegistry, TurnScheduler},
};
use jiff::tz::TimeZone;
use std::{
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{sync::Semaphore, task::JoinHandle};
use tracing::Instrument as _;
use twilight_cache_inmemory::DefaultInMemoryCache;
use twilight_model::{
    channel::Message,
    id::{
        Id,
        marker::{ChannelMarker, MessageMarker, UserMarker},
    },
};

/// The typing indicator lasts 10 s; refresh it a little earlier.
const TYPING_INTERVAL: Duration = Duration::from_secs(8);

/// Everything a turn needs, shared by every task.
pub struct AppState {
    pub http: twilight_http::Client,
    /// Shared with the LLM client; used here to download images.
    pub web: reqwest::Client,
    pub images: ImagePolicy,
    /// Server tools sent with every request; empty when disabled.
    pub tools: Vec<ServerTool>,
    /// Sent with every request; `None` leaves reasoning to the model.
    pub reasoning_effort: Option<ReasoningEffort>,
    pub cache: DefaultInMemoryCache,
    pub llm: OpenRouterClient,
    pub config: &'static PythiaConfig,
    pub timezone: TimeZone,
    pub registry: ConversationRegistry,
    pub scheduler: TurnScheduler,
    /// Bounds concurrent turns across all channels and threads (`limits.max_concurrent`).
    pub semaphore: Semaphore,
}

/// Where a turn takes place, which decides what it reads.
#[derive(Debug, Clone, Copy)]
pub enum Venue {
    /// A plain channel: answers the newest message addressed to the bot.
    Channel,
    /// A thread: every message belongs to the conversation.
    Thread { parent: Option<Id<ChannelMarker>> },
}

/// Starts answering in `channel` unless a turn is already running there, in
/// which case that turn is followed by one more covering the new messages.
#[cfg_attr(coverage_nightly, coverage(off))]
pub fn schedule_turns(
    state: Arc<AppState>,
    bot_id: Id<UserMarker>,
    channel: Id<ChannelMarker>,
    venue: Venue,
) {
    if !state.scheduler.try_start(channel) {
        return;
    }
    tokio::spawn(async move {
        loop {
            // A separate task so that a panicking turn cannot leave the channel
            // marked busy forever.
            let turn = tokio::spawn(
                run_turn(Arc::clone(&state), bot_id, channel, venue)
                    .instrument(tracing::info_span!("turn", channel_id = %channel)),
            );
            if let Err(error) = turn.await {
                tracing::error!(%error, channel_id = %channel, "turn task failed");
            }
            if !state.scheduler.finish(channel) {
                break;
            }
        }
    });
}

/// Aborts the wrapped task when dropped.
struct AbortOnDrop(JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

#[cfg_attr(coverage_nightly, coverage(off))]
async fn run_turn(
    state: Arc<AppState>,
    bot_id: Id<UserMarker>,
    channel: Id<ChannelMarker>,
    venue: Venue,
) {
    let Ok(_permit) = state.semaphore.acquire().await else {
        return;
    };
    let place = match venue {
        Venue::Channel => Some((channel, false)),
        Venue::Thread { parent } => parent.map(|parent| (parent, true)),
    };
    // Unknown permissions do not stop the turn: a wrong guess would silence
    // the bot, and looking them up would cost requests on every turn.
    let missing = place.and_then(|(channel, in_thread)| {
        permissions::missing_to_answer(&state.cache, bot_id, channel, in_thread)
    });
    if let Some(missing) = missing.filter(|missing| !missing.is_empty()) {
        tracing::warn!(?missing, "not answering: the bot lacks permissions here");
        return;
    }
    let started = Instant::now();
    let _typing = AbortOnDrop(tokio::spawn(keep_typing(Arc::clone(&state), channel)));

    let fetched = match fetch_history(&state, channel, None).await {
        Ok(history) => history,
        Err(error) => {
            tracing::error!(error = format!("{error:#}"), "failed to fetch history");
            return;
        }
    };
    let origin;
    let (history, starter, channel_messages) = match venue {
        Venue::Channel => {
            let Some((question, before)) = context::addressed_history(&fetched, bot_id) else {
                tracing::debug!("no unanswered message addressed to the bot");
                return;
            };
            (std::slice::from_ref(question), None, before)
        }
        Venue::Thread { parent } => {
            origin = match parent {
                Some(parent) => fetch_origin(&state, bot_id, parent, channel).await,
                None => (None, Vec::new()),
            };
            let (starter, preceding) = &origin;
            if context::is_answered(&fetched, starter.as_ref(), bot_id) {
                tracing::debug!("the newest message already has an answer");
                return;
            }
            (fetched.as_slice(), starter.as_ref(), preceding.as_slice())
        }
    };

    let conversation = match Conversation::select(ContextInput {
        history_newest_first: history,
        starter,
        channel_newest_first: channel_messages,
        bot_id,
        max_surrounding_messages: state.config.context.max_surrounding_messages,
        max_chars: state.config.context.max_chars,
    }) {
        Ok(conversation) => conversation,
        Err(ContextError::NoUserMessage) => {
            tracing::debug!("no user message to answer");
            return;
        }
    };

    let user_messages = conversation.user_messages_newest_first();
    let plan = attachments::select_images(&user_messages, &state.images);
    let images = attachments::fetch_images(&state.web, &plan, &state.images).await;
    tracing::debug!(
        selected = plan.fetch.len(),
        too_large = plan.too_large.len(),
        fetched = images
            .values()
            .filter(|outcome| matches!(outcome, attachments::ImageOutcome::Fetched { .. }))
            .count(),
        "images"
    );

    let built = conversation.into_context(&images);

    // A thread's starter message lives in the parent channel, and a reply cannot
    // point to another channel.
    let reply_to = Some(built.reply_to).filter(|&id| id != channel.cast());
    let request = ChatRequest {
        messages: built.messages,
        max_output_tokens: state.config.llm.max_output_tokens,
        tools: state.tools.clone(),
        reasoning_effort: state.reasoning_effort,
    };
    let posted = match state.llm.chat(&request).await {
        Ok(response) => {
            let usage = response.usage.as_ref();
            tracing::info!(
                model = %response.model,
                reply_to = %built.reply_to,
                prompt_tokens = usage.map(|u| u.prompt_tokens),
                completion_tokens = usage.map(|u| u.completion_tokens),
                cost = usage.and_then(|u| u.cost),
                web_search_requests = usage.and_then(|u| u.web_search_requests),
                server_tool_calls = usage.and_then(|u| u.server_tool_calls),
                citations = response.citations.len(),
                finish = ?response.finish,
                elapsed_ms = started.elapsed().as_millis(),
                "answered"
            );
            let parts = reply::answer_parts(&response, state.config.response.max_parts);
            reply::post_answer(&state.http, channel, reply_to, &parts).await
        }
        Err(error) => {
            let details = error.details();
            tracing::warn!(
                %error,
                model = details.model,
                status = details.status,
                retries = details.retries,
                request_id = details.request_id,
                reply_to = %built.reply_to,
                elapsed_ms = started.elapsed().as_millis(),
                "turn failed"
            );
            let embed = reply::error_embed(&error);
            reply::post_embed(&state.http, channel, reply_to, embed).await
        }
    };
    if let Err(error) = posted {
        tracing::error!(%error, "failed to post to Discord");
    }
}

#[cfg_attr(coverage_nightly, coverage(off))]
async fn keep_typing(state: Arc<AppState>, channel: Id<ChannelMarker>) {
    let mut interval = tokio::time::interval(TYPING_INTERVAL);
    loop {
        interval.tick().await;
        if let Err(error) = state.http.create_typing_trigger(channel).await {
            tracing::debug!(%error, "failed to trigger typing indicator");
        }
    }
}

#[cfg_attr(coverage_nightly, coverage(off))]
pub async fn fetch_history(
    state: &AppState,
    channel: Id<ChannelMarker>,
    before: Option<Id<MessageMarker>>,
) -> anyhow::Result<Vec<Message>> {
    let request = state.http.channel_messages(channel);
    let limit = u16::from(state.config.context.max_messages);
    let response = match before {
        Some(before) => request.before(before).limit(limit).await?,
        None => request.limit(limit).await?,
    };
    Ok(response.models().await?)
}

/// The starter message and, when the bot posted it, the parent-channel
/// messages before it, so that a thread split off from an answer keeps the
/// conversation that led to it.
#[cfg_attr(coverage_nightly, coverage(off))]
async fn fetch_origin(
    state: &AppState,
    bot_id: Id<UserMarker>,
    parent: Id<ChannelMarker>,
    thread: Id<ChannelMarker>,
) -> (Option<Message>, Vec<Message>) {
    let Some(starter) = fetch_starter(state, parent, thread).await else {
        return (None, Vec::new());
    };
    if !context::is_split_off(&starter, bot_id) {
        return (Some(starter), Vec::new());
    }
    let preceding = fetch_history(state, parent, Some(starter.id))
        .await
        .unwrap_or_else(|error| {
            tracing::warn!(
                error = format!("{error:#}"),
                "failed to fetch the history before the starter message"
            );
            Vec::new()
        });
    (Some(starter), preceding)
}

/// The message a thread was started from shares the thread's id. Threads not
/// started from a message, and starters that were deleted or are not
/// readable, yield `None`.
#[cfg_attr(coverage_nightly, coverage(off))]
async fn fetch_starter(
    state: &AppState,
    parent: Id<ChannelMarker>,
    thread: Id<ChannelMarker>,
) -> Option<Message> {
    let fetched = async {
        anyhow::Ok(
            state
                .http
                .message(parent, thread.cast())
                .await?
                .model()
                .await?,
        )
    }
    .await;
    match fetched {
        Ok(message) => Some(message),
        Err(error) => {
            tracing::debug!(error = format!("{error:#}"), "no starter message");
            None
        }
    }
}
