//! OpenRouter chat-completions client.
//!
//! Network calls are thin wrappers; request building, response parsing, and the
//! retry policy are pure functions so they can be tested without a server.

use super::{
    ChatRequest, ChatResponse, Citation, Content, Finish, LlmError, ModelCapabilities, Part,
    ReasoningSupport, Role, ServerTool, Usage, WebFetchEngine, WebSearchEngine,
};
use anyhow::Context as _;
use bytes::Bytes;
use reqwest::{
    StatusCode,
    header::{AUTHORIZATION, CONTENT_TYPE, HeaderMap, RETRY_AFTER},
};
use serde::{Deserialize, Serialize};
use std::{collections::HashSet, fmt::Display, future::Future, time::Duration};

const CHAT_COMPLETIONS_URL: &str = "https://openrouter.ai/api/v1/chat/completions";
const MODELS_URL: &str = "https://openrouter.ai/api/v1/models";
const REFERER: &str = "https://github.com/m1sk9/Pythia";
const TITLE: &str = "Pythia";

/// Model id suffixes that OpenRouter accepts but does not list in `/models`.
const ROUTING_VARIANTS: [&str; 4] = [":nitro", ":floor", ":exacto", ":online"];

/// Delays before the first and subsequent retries.
const RETRY_DELAYS: [Duration; 2] = [Duration::from_secs(1), Duration::from_secs(3)];
/// `Retry-After` values above this fall back to [`RETRY_DELAYS`].
const MAX_RETRY_AFTER: Duration = Duration::from_secs(30);

/// Limit for one attempt at the model list. Not `llm.timeout_secs`: that one is
/// sized for long generations and would hold up startup once per attempt.
const LOOKUP_TIMEOUT: Duration = Duration::from_secs(15);
/// Not `llm.max_retries`: a high value there would hold up startup, and 0 would
/// let a single failure disable features until the next restart.
const LOOKUP_RETRY_POLICY: RetryPolicy = RetryPolicy {
    max_retries: RETRY_DELAYS.len() as u32,
    billed: false,
};

/// Client for OpenRouter's chat-completions endpoint.
// Not `Debug`: it holds the API key.
pub struct OpenRouterClient {
    http: reqwest::Client,
    url: String,
    api_key: String,
    model: String,
    system_prompt: String,
    max_retries: u32,
}

impl OpenRouterClient {
    /// Creates a client. `http` is expected to carry the request timeout
    /// (`llm.timeout_secs`); [`fetch_capabilities`] sets its own.
    pub fn new(
        http: reqwest::Client,
        api_key: String,
        model: String,
        system_prompt: String,
        max_retries: u32,
    ) -> Self {
        Self {
            http,
            url: CHAT_COMPLETIONS_URL.to_string(),
            api_key,
            model,
            system_prompt,
            max_retries,
        }
    }

    /// Sends one non-streaming chat request, retrying transient failures.
    #[cfg_attr(coverage_nightly, coverage(off))]
    pub async fn chat(&self, request: &ChatRequest) -> Result<ChatResponse, LlmError> {
        // `Bytes` so that a retry shares the body instead of copying it;
        // base64 images can make it tens of megabytes.
        let body = Bytes::from(request_body(&self.model, &self.system_prompt, request));
        let policy = RetryPolicy {
            max_retries: self.max_retries,
            billed: true,
        };
        with_retries(policy, "chat request", |retries| {
            self.send_once(body.clone(), retries)
        })
        .await
    }

    #[cfg_attr(coverage_nightly, coverage(off))]
    async fn send_once(
        &self,
        body: Bytes,
        retries: u32,
    ) -> Result<ChatResponse, (Outcome, LlmError)> {
        let transport = |source: reqwest::Error| {
            let outcome = transport_outcome(&source);
            let error = if source.is_timeout() {
                LlmError::Timeout {
                    model: self.model.clone(),
                    retries,
                    status: None,
                }
            } else {
                LlmError::Transport {
                    model: self.model.clone(),
                    retries,
                    source,
                }
            };
            (outcome, error)
        };

        let response = self
            .http
            .post(&self.url)
            .header(AUTHORIZATION, format!("Bearer {}", self.api_key))
            .header("HTTP-Referer", REFERER)
            .header("X-Title", TITLE)
            .header(CONTENT_TYPE, "application/json")
            .body(body)
            .send()
            .await
            .map_err(transport)?;

        let status = response.status();
        let retry_after = retry_after(response.headers());
        let bytes = response.bytes().await.map_err(transport)?;

        if status.is_success() {
            parse_completion(&bytes, &self.model, retries).map_err(|e| (Outcome::Other, e))
        } else {
            Err((
                Outcome::Status {
                    status: status.as_u16(),
                    retry_after,
                },
                error_from_status(status, &bytes, &self.model, retries),
            ))
        }
    }
}

/// Looks up what `model` accepts (images, tools, reasoning) via OpenRouter's
/// public model list, retrying transient failures.
#[cfg_attr(coverage_nightly, coverage(off))]
pub async fn fetch_capabilities(
    http: &reqwest::Client,
    model: &str,
) -> anyhow::Result<ModelCapabilities> {
    fetch_capabilities_from(http, MODELS_URL, model).await
}

async fn fetch_capabilities_from(
    http: &reqwest::Client,
    url: &str,
    model: &str,
) -> anyhow::Result<ModelCapabilities> {
    let body = with_retries(LOOKUP_RETRY_POLICY, "model capability lookup", |_| {
        fetch_models_once(http, url, LOOKUP_TIMEOUT)
    })
    .await?;
    // Parsed outside the retries: asking again would not change the list.
    parse_capabilities(&body, model)
}

async fn fetch_models_once(
    http: &reqwest::Client,
    url: &str,
    timeout: Duration,
) -> Result<Bytes, (Outcome, anyhow::Error)> {
    let failure = |outcome, error: reqwest::Error, context: &'static str| {
        (outcome, anyhow::Error::new(error).context(context))
    };
    let fetch_failed = "failed to fetch the OpenRouter model list";

    let response = http
        .get(url)
        .header("HTTP-Referer", REFERER)
        .header("X-Title", TITLE)
        .timeout(timeout)
        .send()
        .await
        .map_err(|error| failure(transport_outcome(&error), error, fetch_failed))?;
    let outcome = Outcome::Status {
        status: response.status().as_u16(),
        retry_after: retry_after(response.headers()),
    };
    response
        .error_for_status()
        .map_err(|error| failure(outcome, error, fetch_failed))?
        .bytes()
        .await
        .map_err(|error| {
            failure(
                transport_outcome(&error),
                error,
                "failed to read the OpenRouter model list",
            )
        })
}

/// How often a request may be retried, and after which failures.
#[derive(Debug, Clone, Copy)]
struct RetryPolicy {
    max_retries: u32,
    /// Whether a request that reached the provider may have been billed, so
    /// that repeating it could be billed twice.
    billed: bool,
}

/// Repeats `send` until it succeeds or [`should_retry`] calls its failure final.
/// `send` receives the number of retries already made.
async fn with_retries<T, E, F, Fut>(
    policy: RetryPolicy,
    request: &'static str,
    mut send: F,
) -> Result<T, E>
where
    E: Display,
    F: FnMut(u32) -> Fut,
    Fut: Future<Output = Result<T, (Outcome, E)>>,
{
    let mut retries = 0;
    loop {
        let (outcome, error) = match send(retries).await {
            Ok(value) => return Ok(value),
            Err(failure) => failure,
        };
        let Some(delay) = should_retry(&outcome, retries, policy) else {
            return Err(error);
        };
        retries += 1;
        tracing::warn!(
            error = format!("{error:#}"),
            ?delay,
            retry = retries,
            max_retries = policy.max_retries,
            "retrying {request}"
        );
        tokio::time::sleep(delay).await;
    }
}

/// The result of one attempt, as far as the retry policy is concerned.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Outcome {
    Status {
        status: u16,
        retry_after: Option<Duration>,
    },
    Connect,
    Timeout,
    /// The connection broke after it was established.
    Interrupted,
    Other,
}

/// Classifies a transport failure for the retry policy.
fn transport_outcome(error: &reqwest::Error) -> Outcome {
    if error.is_timeout() {
        Outcome::Timeout
    // Only a failed connect guarantees the request never reached the server;
    // other send errors may follow a processed (and billed) request.
    } else if error.is_connect() {
        Outcome::Connect
    } else if error.is_builder() || error.is_redirect() {
        Outcome::Other
    } else {
        Outcome::Interrupted
    }
}

/// Returns the delay before the next attempt, or `None` if the failure is final.
///
/// `retries` is the number of retries already made.
fn should_retry(outcome: &Outcome, retries: u32, policy: RetryPolicy) -> Option<Duration> {
    if retries >= policy.max_retries {
        return None;
    }
    let fallback = RETRY_DELAYS[(retries as usize).min(RETRY_DELAYS.len() - 1)];
    match *outcome {
        Outcome::Status {
            status,
            retry_after,
        } if status == 429 || (500..600).contains(&status) => Some(
            retry_after
                .filter(|delay| *delay <= MAX_RETRY_AFTER)
                .unwrap_or(fallback),
        ),
        Outcome::Connect => Some(fallback),
        Outcome::Status { status: 408, .. } | Outcome::Timeout | Outcome::Interrupted
            if !policy.billed =>
        {
            Some(fallback)
        }
        Outcome::Status { .. } | Outcome::Timeout | Outcome::Interrupted | Outcome::Other => None,
    }
}

/// Parses `Retry-After` given in seconds; HTTP-date values are ignored.
fn retry_after(headers: &HeaderMap) -> Option<Duration> {
    let seconds = headers
        .get(RETRY_AFTER)?
        .to_str()
        .ok()?
        .trim()
        .parse()
        .ok()?;
    Some(Duration::from_secs(seconds))
}

#[derive(Serialize)]
struct WireRequest<'a> {
    model: &'a str,
    messages: Vec<WireMessage<'a>>,
    max_tokens: u32,
    stream: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    tools: Vec<WireTool<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning: Option<WireReasoning>,
}

#[derive(Serialize)]
struct WireReasoning {
    effort: &'static str,
    // Pythia never reads the reasoning text; it is billed either way.
    exclude: bool,
}

#[derive(Serialize)]
struct WireTool<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    #[serde(skip_serializing_if = "WireToolParameters::is_empty")]
    parameters: WireToolParameters<'a>,
}

#[derive(Serialize, Default)]
struct WireToolParameters<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    engine: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    mode: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    timezone: Option<&'a str>,
}

impl WireToolParameters<'_> {
    fn is_empty(&self) -> bool {
        self.engine.is_none() && self.mode.is_none() && self.timezone.is_none()
    }
}

#[derive(Serialize)]
struct WireMessage<'a> {
    role: &'static str,
    content: WireContent<'a>,
}

#[derive(Serialize)]
#[serde(untagged)]
enum WireContent<'a> {
    Text(&'a str),
    Parts(Vec<WirePart<'a>>),
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum WirePart<'a> {
    Text { text: &'a str },
    ImageUrl { image_url: WireImageUrl },
}

#[derive(Serialize)]
struct WireImageUrl {
    url: String,
}

fn role_name(role: Role) -> &'static str {
    match role {
        Role::System => "system",
        Role::User => "user",
        Role::Assistant => "assistant",
    }
}

fn wire_content(content: &Content) -> WireContent<'_> {
    match content {
        Content::Text(text) => WireContent::Text(text),
        Content::Parts(parts) => {
            let texts = parts.iter().filter_map(|part| match part {
                Part::Text(text) => Some(WirePart::Text { text }),
                Part::ImageDataUrl { .. } => None,
            });
            let images = parts.iter().filter_map(|part| match part {
                Part::Text(_) => None,
                Part::ImageDataUrl { mime, base64 } => Some(WirePart::ImageUrl {
                    image_url: WireImageUrl {
                        url: format!("data:{mime};base64,{base64}"),
                    },
                }),
            });
            WireContent::Parts(texts.chain(images).collect())
        }
    }
}

fn wire_tool(tool: &ServerTool) -> WireTool<'_> {
    match tool {
        ServerTool::WebSearch { engine, mode } => WireTool {
            kind: "openrouter:web_search",
            parameters: WireToolParameters {
                engine: engine.map(search_engine_name),
                mode: mode.as_deref(),
                ..Default::default()
            },
        },
        ServerTool::WebFetch { engine } => WireTool {
            kind: "openrouter:web_fetch",
            parameters: WireToolParameters {
                engine: engine.map(fetch_engine_name),
                ..Default::default()
            },
        },
        ServerTool::Datetime { timezone } => WireTool {
            kind: "openrouter:datetime",
            parameters: WireToolParameters {
                timezone: Some(timezone),
                ..Default::default()
            },
        },
    }
}

fn fetch_engine_name(engine: WebFetchEngine) -> &'static str {
    match engine {
        WebFetchEngine::Auto => "auto",
        WebFetchEngine::Native => "native",
        WebFetchEngine::Exa => "exa",
        WebFetchEngine::OpenRouter => "openrouter",
        WebFetchEngine::Firecrawl => "firecrawl",
        WebFetchEngine::Parallel => "parallel",
    }
}

fn search_engine_name(engine: WebSearchEngine) -> &'static str {
    match engine {
        WebSearchEngine::Auto => "auto",
        WebSearchEngine::Native => "native",
        WebSearchEngine::Exa => "exa",
        WebSearchEngine::Firecrawl => "firecrawl",
        WebSearchEngine::Parallel => "parallel",
        WebSearchEngine::Perplexity => "perplexity",
    }
}

/// Serialises the request body: the system prompt first, then the request messages.
fn request_body(model: &str, system_prompt: &str, request: &ChatRequest) -> Vec<u8> {
    let system = WireMessage {
        role: role_name(Role::System),
        content: WireContent::Text(system_prompt),
    };
    let messages = std::iter::once(system)
        .chain(request.messages.iter().map(|message| WireMessage {
            role: role_name(message.role),
            content: wire_content(&message.content),
        }))
        .collect();
    let body = WireRequest {
        model,
        messages,
        max_tokens: request.max_output_tokens,
        stream: false,
        tools: request.tools.iter().map(wire_tool).collect(),
        reasoning: request.reasoning_effort.map(|effort| WireReasoning {
            effort: effort.as_str(),
            exclude: true,
        }),
    };
    serde_json::to_vec(&body).expect("request body contains only strings and integers")
}

#[derive(Deserialize)]
struct WireResponse {
    id: Option<String>,
    model: Option<String>,
    #[serde(default)]
    choices: Vec<WireChoice>,
    usage: Option<WireUsage>,
    /// Set instead of `choices` when the provider fails after a 200 was sent.
    error: Option<WireError>,
}

#[derive(Deserialize)]
struct WireChoice {
    message: Option<WireResponseMessage>,
    finish_reason: Option<String>,
    error: Option<WireError>,
}

#[derive(Deserialize)]
struct WireResponseMessage {
    content: Option<String>,
    annotations: Option<Vec<WireAnnotation>>,
}

// Every field is optional so that an annotation of another shape cannot turn
// an answer into a decode failure.
#[derive(Deserialize)]
struct WireAnnotation {
    #[serde(rename = "type")]
    kind: Option<String>,
    url_citation: Option<WireUrlCitation>,
}

#[derive(Deserialize)]
struct WireUrlCitation {
    url: Option<String>,
    title: Option<String>,
}

#[derive(Deserialize)]
struct WireUsage {
    prompt_tokens: u64,
    completion_tokens: u64,
    total_tokens: u64,
    cost: Option<f64>,
    // Chat completions report `server_tool_use_details`; the docs only show
    // the Responses API's `server_tool_use`.
    #[serde(alias = "server_tool_use_details")]
    server_tool_use: Option<WireServerToolUse>,
}

#[derive(Deserialize)]
struct WireServerToolUse {
    web_search_requests: Option<u64>,
    tool_calls_executed: Option<u64>,
}

#[derive(Deserialize)]
struct WireErrorBody {
    error: WireError,
}

#[derive(Deserialize)]
struct WireError {
    // A number per the OpenRouter docs; kept loose so an upstream string code
    // does not turn a readable error into a decode failure.
    code: Option<serde_json::Value>,
    message: Option<String>,
}

impl WireError {
    fn status(&self) -> Option<u16> {
        self.code
            .as_ref()?
            .as_u64()
            .and_then(|code| u16::try_from(code).ok())
    }
}

/// Turns a 200 body into a response, or into the error it describes.
fn parse_completion(body: &[u8], model: &str, retries: u32) -> Result<ChatResponse, LlmError> {
    let response: WireResponse =
        serde_json::from_slice(body).map_err(|source| LlmError::Decode {
            model: model.to_string(),
            retries,
            status: Some(200),
            request_id: None,
            source,
        })?;
    let request_id = response.id;
    let model = response.model.unwrap_or_else(|| model.to_string());
    let empty = |request_id, model| LlmError::EmptyResponse {
        model,
        retries,
        request_id,
    };

    let Some(choice) = response.choices.into_iter().next() else {
        return Err(match response.error {
            Some(error) => LlmError::InResponse {
                status: error.status(),
                provider_message: error.message,
                model,
                retries,
                request_id,
            },
            None => empty(request_id, model),
        });
    };
    if let Some(error) = choice.error {
        return Err(LlmError::InResponse {
            status: error.status(),
            provider_message: error.message,
            model,
            retries,
            request_id,
        });
    }
    let finish = match choice.finish_reason.as_deref() {
        Some("content_filter") => {
            return Err(LlmError::ContentFilter {
                model,
                retries,
                request_id,
            });
        }
        // Some providers omit the reason on a normal stop; reporting `Other`
        // would mark every such answer as abnormal.
        None | Some("stop") => Finish::Stop,
        Some("length") => Finish::Length,
        Some(other) => Finish::Other(other.to_string()),
    };
    let (content, annotations) = match choice.message {
        Some(message) => (message.content, message.annotations.unwrap_or_default()),
        None => (None, Vec::new()),
    };
    let text = match content {
        Some(text) if !text.trim().is_empty() => text,
        _ if finish == Finish::Length => {
            return Err(LlmError::OutputTokenLimit {
                model,
                retries,
                request_id,
            });
        }
        _ => return Err(empty(request_id, model)),
    };

    Ok(ChatResponse {
        text,
        finish,
        model,
        request_id,
        usage: response.usage.map(|usage| Usage {
            prompt_tokens: usage.prompt_tokens,
            completion_tokens: usage.completion_tokens,
            total_tokens: usage.total_tokens,
            cost: usage.cost,
            web_search_requests: usage
                .server_tool_use
                .as_ref()
                .and_then(|tools| tools.web_search_requests),
            server_tool_calls: usage
                .server_tool_use
                .and_then(|tools| tools.tool_calls_executed),
        }),
        citations: citations(annotations),
    })
}

/// The `url_citation` annotations as citations, keeping the first of each URL.
fn citations(annotations: Vec<WireAnnotation>) -> Vec<Citation> {
    let mut seen = HashSet::new();
    annotations
        .into_iter()
        .filter(|annotation| annotation.kind.as_deref() == Some("url_citation"))
        .filter_map(|annotation| {
            let citation = annotation.url_citation?;
            let url = citation.url.filter(|url| !url.is_empty())?;
            Some(Citation {
                url,
                title: citation.title.filter(|title| !title.trim().is_empty()),
            })
        })
        .filter(|citation| seen.insert(citation.url.clone()))
        .collect()
}

/// Parses an OpenRouter error body (`{"error": {"code", "message", "metadata"}}`).
fn parse_error_body(body: &[u8]) -> Option<WireError> {
    serde_json::from_slice::<WireErrorBody>(body)
        .ok()
        .map(|body| body.error)
}

/// Maps a non-2xx response to an error. Whether to retry is decided separately.
fn error_from_status(status: StatusCode, body: &[u8], model: &str, retries: u32) -> LlmError {
    let provider_message = match parse_error_body(body) {
        Some(error) => error.message,
        None => Some(String::from_utf8_lossy(body).trim().to_string()).filter(|m| !m.is_empty()),
    };
    let model = model.to_string();
    match status.as_u16() {
        408 => LlmError::Timeout {
            model,
            retries,
            status: Some(408),
        },
        429 => LlmError::RateLimited {
            model,
            retries,
            status: Some(429),
            provider_message,
            request_id: None,
        },
        status => LlmError::Provider {
            model,
            retries,
            status,
            provider_message,
            request_id: None,
        },
    }
}

#[derive(Deserialize)]
struct WireModels {
    data: Vec<WireModel>,
}

#[derive(Deserialize)]
struct WireModel {
    id: String,
    architecture: Option<WireArchitecture>,
    #[serde(default)]
    supported_parameters: Vec<String>,
    // Decoded only for the configured model, so that an unexpected shape on
    // another model cannot fail the whole list and disable images and tools.
    reasoning: Option<serde_json::Value>,
}

#[derive(Deserialize, Default)]
struct WireModelReasoning {
    supported_efforts: Option<Vec<String>>,
    mandatory: Option<bool>,
}

#[derive(Deserialize)]
struct WireArchitecture {
    #[serde(default)]
    input_modalities: Vec<String>,
}

/// Finds `model` in a `/models` body and reads its input modalities, whether
/// it takes `tools`, and how it takes `reasoning`.
///
/// Routing variants (`:nitro` etc.) are accepted on any model id but are not
/// listed, so they are looked up by their base id.
fn parse_capabilities(body: &[u8], model: &str) -> anyhow::Result<ModelCapabilities> {
    let models: WireModels =
        serde_json::from_slice(body).context("unexpected OpenRouter model list body")?;
    let base = ROUTING_VARIANTS
        .iter()
        .find_map(|variant| model.strip_suffix(variant))
        .unwrap_or(model);
    let entry = models
        .data
        .into_iter()
        .find(|entry| entry.id == base)
        .with_context(|| format!("model `{model}` is not in the OpenRouter model list"))?;
    let accepts_images = entry
        .architecture
        .is_some_and(|arch| arch.input_modalities.iter().any(|m| m == "image"));
    let accepts_tools = entry.supported_parameters.iter().any(|p| p == "tools");
    let reasoning = entry
        .supported_parameters
        .iter()
        .any(|p| p == "reasoning")
        .then(|| {
            let wire = match entry.reasoning.map(serde_json::from_value) {
                None => WireModelReasoning::default(),
                Some(Ok(wire)) => wire,
                Some(Err(error)) => {
                    tracing::warn!(
                        model,
                        %error,
                        "unexpected reasoning object in the model list; assuming no effort list and optional reasoning"
                    );
                    WireModelReasoning::default()
                }
            };
            ReasoningSupport {
                // An empty list would reject every effort.
                supported_efforts: wire.supported_efforts.filter(|list| !list.is_empty()),
                mandatory: wire.mandatory.unwrap_or(false),
            }
        });
    Ok(ModelCapabilities {
        accepts_images,
        accepts_tools,
        reasoning,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::{ChatMessage, ReasoningEffort};
    use serde_json::{Value, json};
    use std::{
        io::{BufRead as _, BufReader, Read as _, Write as _},
        net::{TcpListener, TcpStream},
        sync::Mutex,
    };
    use tracing::{Dispatch, subscriber::NoSubscriber};

    const MODEL: &str = "openai/gpt-4o-mini";
    const CHAT: RetryPolicy = RetryPolicy {
        max_retries: 2,
        billed: true,
    };

    fn body_json(request: &ChatRequest) -> Value {
        serde_json::from_slice(&request_body(MODEL, "be helpful", request)).unwrap()
    }

    fn user(content: Content) -> ChatMessage {
        ChatMessage {
            role: Role::User,
            content,
        }
    }

    fn completion(choice: Value) -> Vec<u8> {
        serde_json::to_vec(&json!({
            "id": "gen-123",
            "model": MODEL,
            "choices": [choice],
        }))
        .unwrap()
    }

    fn status(status: u16) -> Outcome {
        Outcome::Status {
            status,
            retry_after: None,
        }
    }

    #[test]
    fn request_body_puts_system_prompt_first_and_text_content_as_string() {
        let request = ChatRequest {
            messages: vec![
                user(Content::Text("hello".to_string())),
                ChatMessage {
                    role: Role::Assistant,
                    content: Content::Text("hi".to_string()),
                },
            ],
            max_output_tokens: 256,
            tools: Vec::new(),
            reasoning_effort: None,
        };

        assert_eq!(
            body_json(&request),
            json!({
                "model": MODEL,
                "messages": [
                    {"role": "system", "content": "be helpful"},
                    {"role": "user", "content": "hello"},
                    {"role": "assistant", "content": "hi"},
                ],
                "max_tokens": 256,
                "stream": false,
            })
        );
    }

    #[test]
    fn request_body_orders_text_parts_before_image_parts_as_data_urls() {
        let request = ChatRequest {
            messages: vec![user(Content::Parts(vec![
                Part::ImageDataUrl {
                    mime: "image/png".to_string(),
                    base64: "AAAA".to_string(),
                },
                Part::Text("what is this?".to_string()),
                Part::ImageDataUrl {
                    mime: "image/jpeg".to_string(),
                    base64: "BBBB".to_string(),
                },
            ]))],
            max_output_tokens: 256,
            tools: Vec::new(),
            reasoning_effort: None,
        };

        assert_eq!(
            body_json(&request)["messages"][1]["content"],
            json!([
                {"type": "text", "text": "what is this?"},
                {"type": "image_url", "image_url": {"url": "data:image/png;base64,AAAA"}},
                {"type": "image_url", "image_url": {"url": "data:image/jpeg;base64,BBBB"}},
            ])
        );
    }

    #[test]
    fn request_body_omits_tools_when_none_are_enabled() {
        let request = ChatRequest {
            messages: vec![user(Content::Text("hello".to_string()))],
            max_output_tokens: 256,
            tools: Vec::new(),
            reasoning_effort: None,
        };
        assert_eq!(body_json(&request).get("tools"), None);
    }

    #[test]
    fn request_body_omits_reasoning_when_no_effort_is_set() {
        let request = ChatRequest {
            messages: vec![user(Content::Text("hello".to_string()))],
            max_output_tokens: 256,
            tools: Vec::new(),
            reasoning_effort: None,
        };
        assert_eq!(body_json(&request).get("reasoning"), None);
    }

    #[test]
    fn request_body_sends_the_reasoning_effort_without_asking_for_the_reasoning_text() {
        let request = ChatRequest {
            messages: vec![user(Content::Text("hello".to_string()))],
            max_output_tokens: 256,
            tools: Vec::new(),
            reasoning_effort: Some(ReasoningEffort::Low),
        };
        assert_eq!(
            body_json(&request)["reasoning"],
            json!({"effort": "low", "exclude": true})
        );
    }

    #[test]
    fn request_body_declares_enabled_server_tools() {
        let request = ChatRequest {
            messages: vec![user(Content::Text("hello".to_string()))],
            max_output_tokens: 256,
            tools: vec![
                ServerTool::WebSearch {
                    engine: None,
                    mode: None,
                },
                ServerTool::WebSearch {
                    engine: Some(WebSearchEngine::Parallel),
                    mode: Some("fast".to_string()),
                },
                ServerTool::WebFetch { engine: None },
                ServerTool::WebFetch {
                    engine: Some(WebFetchEngine::OpenRouter),
                },
                ServerTool::Datetime {
                    timezone: "Asia/Tokyo".to_string(),
                },
            ],
            reasoning_effort: None,
        };

        assert_eq!(
            body_json(&request)["tools"],
            json!([
                {"type": "openrouter:web_search"},
                {"type": "openrouter:web_search", "parameters": {"engine": "parallel", "mode": "fast"}},
                {"type": "openrouter:web_fetch"},
                {"type": "openrouter:web_fetch", "parameters": {"engine": "openrouter"}},
                {"type": "openrouter:datetime", "parameters": {"timezone": "Asia/Tokyo"}},
            ])
        );
    }

    #[test]
    fn server_tool_engines_are_sent_by_their_config_names() {
        let search = [
            "auto",
            "native",
            "exa",
            "firecrawl",
            "parallel",
            "perplexity",
        ];
        let fetch = [
            "auto",
            "native",
            "exa",
            "openrouter",
            "firecrawl",
            "parallel",
        ];
        let tools = search
            .iter()
            .map(|name| ServerTool::WebSearch {
                engine: Some(serde_json::from_value(json!(name)).unwrap()),
                mode: None,
            })
            .chain(fetch.iter().map(|name| ServerTool::WebFetch {
                engine: Some(serde_json::from_value(json!(name)).unwrap()),
            }))
            .collect();
        let request = ChatRequest {
            messages: vec![user(Content::Text("hello".to_string()))],
            max_output_tokens: 256,
            tools,
            reasoning_effort: None,
        };

        let sent: Vec<Value> = body_json(&request)["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|tool| tool["parameters"]["engine"].clone())
            .collect();
        let expected: Vec<Value> = search.iter().chain(&fetch).map(|n| json!(n)).collect();
        assert_eq!(sent, expected);
    }

    #[test]
    fn annotations_without_the_url_citation_type_or_a_url_are_ignored() {
        let body = completion(json!({
            "finish_reason": "stop",
            "message": {
                "content": "answer",
                "annotations": [
                    {"url_citation": {"url": "https://untyped.example/"}},
                    {"type": "url_citation", "url_citation": {"url": "", "title": "empty"}},
                    {"type": "url_citation"},
                ],
            },
        }));

        assert!(
            parse_completion(&body, MODEL, 0)
                .unwrap()
                .citations
                .is_empty()
        );
    }

    #[test]
    fn url_citations_become_citations_without_duplicate_urls() {
        let body = completion(json!({
            "finish_reason": "stop",
            "message": {
                "content": "answer",
                "annotations": [
                    {"type": "url_citation", "url_citation": {"url": "https://a.example/", "title": "A", "content": "excerpt", "start_index": 0, "end_index": 6}},
                    {"type": "file", "file": {"name": "x"}},
                    {"type": "url_citation", "url_citation": {"url": "https://b.example/", "title": " "}},
                    {"type": "url_citation", "url_citation": {"url": "https://a.example/", "title": "A again"}},
                    {"type": "url_citation", "url_citation": {"title": "no url"}},
                ],
            },
        }));

        let response = parse_completion(&body, MODEL, 0).unwrap();

        assert_eq!(
            response.citations,
            [
                Citation {
                    url: "https://a.example/".to_string(),
                    title: Some("A".to_string()),
                },
                Citation {
                    url: "https://b.example/".to_string(),
                    title: None,
                },
            ]
        );
    }

    #[test]
    fn missing_or_null_annotations_yield_no_citations() {
        for message in [
            json!({"content": "answer"}),
            json!({"content": "answer", "annotations": null}),
        ] {
            let body = completion(json!({"finish_reason": "stop", "message": message}));
            assert!(
                parse_completion(&body, MODEL, 0)
                    .unwrap()
                    .citations
                    .is_empty()
            );
        }
    }

    #[test]
    fn server_tool_use_details_report_searches_and_executed_tool_calls() {
        for key in ["server_tool_use_details", "server_tool_use"] {
            let body = serde_json::to_vec(&json!({
                "id": "gen-123",
                "choices": [{"finish_reason": "stop", "message": {"content": "answer"}}],
                "usage": {
                    "prompt_tokens": 1768,
                    "completion_tokens": 208,
                    "total_tokens": 1976,
                    "cost": 0.007,
                    key: {"web_search_requests": 1, "tool_calls_requested": 3, "tool_calls_executed": 2},
                },
            }))
            .unwrap();

            let usage = parse_completion(&body, MODEL, 0).unwrap().usage.unwrap();
            assert_eq!(usage.web_search_requests, Some(1), "{key}");
            assert_eq!(usage.server_tool_calls, Some(2), "{key}");
        }
    }

    #[test]
    fn success_body_with_unknown_fields_yields_text_finish_id_and_usage() {
        let body = br#"{
            "id": "gen-1759420000-abc",
            "provider": "OpenAI",
            "model": "openai/gpt-4o-mini",
            "object": "chat.completion",
            "created": 1759420000,
            "choices": [{
                "logprobs": null,
                "finish_reason": "stop",
                "native_finish_reason": "stop",
                "index": 0,
                "message": {"role": "assistant", "content": "pong", "refusal": null, "reasoning": null}
            }],
            "system_fingerprint": "fp_1",
            "usage": {
                "prompt_tokens": 12,
                "completion_tokens": 2,
                "total_tokens": 14,
                "cost": 0.0000027,
                "prompt_tokens_details": {"cached_tokens": 0}
            }
        }"#;

        let response = parse_completion(body, "configured/model", 0).unwrap();

        assert_eq!(
            response,
            ChatResponse {
                text: "pong".to_string(),
                finish: Finish::Stop,
                model: "openai/gpt-4o-mini".to_string(),
                request_id: Some("gen-1759420000-abc".to_string()),
                usage: Some(Usage {
                    prompt_tokens: 12,
                    completion_tokens: 2,
                    total_tokens: 14,
                    cost: Some(0.0000027),
                    web_search_requests: None,
                    server_tool_calls: None,
                }),
                citations: Vec::new(),
            }
        );
    }

    #[test]
    fn length_finish_reason_is_a_successful_truncated_response() {
        let body =
            completion(json!({"finish_reason": "length", "message": {"content": "partial"}}));
        let response = parse_completion(&body, MODEL, 0).unwrap();
        assert_eq!(response.finish, Finish::Length);
        assert_eq!(response.text, "partial");
    }

    #[test]
    fn content_filter_finish_reason_is_a_content_filter_error() {
        let body =
            completion(json!({"finish_reason": "content_filter", "message": {"content": ""}}));
        let error = parse_completion(&body, MODEL, 0).unwrap_err();
        assert!(matches!(error, LlmError::ContentFilter { .. }), "{error:?}");
    }

    #[test]
    fn null_or_blank_content_is_an_empty_response_error() {
        for content in [Value::Null, json!("  \n ")] {
            let body =
                completion(json!({"finish_reason": "stop", "message": {"content": content}}));
            let error = parse_completion(&body, MODEL, 0).unwrap_err();
            assert!(matches!(error, LlmError::EmptyResponse { .. }), "{error:?}");
        }
    }

    #[test]
    fn length_finish_without_text_is_an_output_token_limit_error() {
        for message in [
            json!({"content": null}),
            json!({"content": " \n"}),
            json!({"content": null, "reasoning": "long chain of thought"}),
        ] {
            let body = completion(json!({"finish_reason": "length", "message": message}));
            let error = parse_completion(&body, MODEL, 0).unwrap_err();
            assert!(
                matches!(error, LlmError::OutputTokenLimit { .. }),
                "{error:?}"
            );
        }
        let body = completion(json!({"finish_reason": "length"}));
        let error = parse_completion(&body, MODEL, 0).unwrap_err();
        assert!(
            matches!(error, LlmError::OutputTokenLimit { .. }),
            "{error:?}"
        );
    }

    #[test]
    fn empty_text_with_a_finish_reason_other_than_length_is_never_an_output_token_limit_error() {
        for finish_reason in [json!("stop"), Value::Null, json!("tool_calls")] {
            let body =
                completion(json!({"finish_reason": finish_reason, "message": {"content": null}}));
            let error = parse_completion(&body, MODEL, 0).unwrap_err();
            assert!(matches!(error, LlmError::EmptyResponse { .. }), "{error:?}");
        }
    }

    #[test]
    fn choice_error_is_an_in_response_error_with_code_and_message() {
        let body = completion(json!({
            "finish_reason": "error",
            "message": {"content": ""},
            "error": {"code": 502, "message": "upstream died"},
        }));

        match parse_completion(&body, MODEL, 1).unwrap_err() {
            LlmError::InResponse {
                status,
                provider_message,
                request_id,
                retries,
                ..
            } => {
                assert_eq!(status, Some(502));
                assert_eq!(provider_message.as_deref(), Some("upstream died"));
                assert_eq!(request_id.as_deref(), Some("gen-123"));
                assert_eq!(retries, 1);
            }
            other => panic!("expected InResponse, got {other:?}"),
        }
    }

    #[test]
    fn success_status_with_only_a_top_level_error_is_an_in_response_error() {
        let body = br#"{"error": {"code": 502, "message": "provider failed after headers"}}"#;

        match parse_completion(body, MODEL, 0).unwrap_err() {
            LlmError::InResponse {
                status,
                provider_message,
                ..
            } => {
                assert_eq!(status, Some(502));
                assert_eq!(
                    provider_message.as_deref(),
                    Some("provider failed after headers")
                );
            }
            other => panic!("expected InResponse, got {other:?}"),
        }
    }

    #[test]
    fn unexpected_success_body_is_a_decode_error() {
        let error = parse_completion(b"<html>bad gateway</html>", MODEL, 0).unwrap_err();
        assert!(matches!(error, LlmError::Decode { .. }), "{error:?}");
    }

    #[test]
    fn error_bodies_for_402_and_429_keep_code_and_message() {
        let body_402 = br#"{"error": {"code": 402, "message": "Insufficient credits"}}"#;
        let body_429 = br#"{"error": {"code": 429, "message": "Rate limit exceeded", "metadata": {"provider_name": "x"}}}"#;

        let error = parse_error_body(body_402).unwrap();
        assert_eq!(error.status(), Some(402));
        assert_eq!(error.message.as_deref(), Some("Insufficient credits"));
        let error = parse_error_body(body_429).unwrap();
        assert_eq!(error.status(), Some(429));
        assert_eq!(error.message.as_deref(), Some("Rate limit exceeded"));
    }

    #[test]
    fn http_status_maps_to_error_variant() {
        let body = br#"{"error": {"code": 0, "message": "m"}}"#;
        let variant = |code| error_from_status(StatusCode::from_u16(code).unwrap(), body, MODEL, 0);

        assert!(matches!(
            variant(408),
            LlmError::Timeout {
                status: Some(408),
                ..
            }
        ));
        assert!(matches!(variant(429), LlmError::RateLimited { .. }));
        for code in [400, 401, 402, 403, 404, 500, 503] {
            assert!(
                matches!(variant(code), LlmError::Provider { status, .. } if status == code),
                "{code}"
            );
        }
    }

    #[test]
    fn non_json_error_body_is_kept_as_provider_message() {
        let error = error_from_status(StatusCode::BAD_GATEWAY, b"Bad Gateway\n", MODEL, 0);
        assert!(
            matches!(&error, LlmError::Provider { provider_message: Some(m), .. } if m == "Bad Gateway"),
            "{error:?}"
        );
    }

    #[test]
    fn rate_limit_retries_with_1s_then_3s_then_stops_at_the_limit() {
        assert_eq!(
            should_retry(&status(429), 0, CHAT),
            Some(Duration::from_secs(1))
        );
        assert_eq!(
            should_retry(&status(429), 1, CHAT),
            Some(Duration::from_secs(3))
        );
        assert_eq!(should_retry(&status(429), 2, CHAT), None);
    }

    #[test]
    fn server_errors_and_connection_errors_are_retried() {
        assert!(should_retry(&status(503), 0, CHAT).is_some());
        assert!(should_retry(&Outcome::Connect, 0, CHAT).is_some());
    }

    #[test]
    fn chat_is_not_retried_after_client_errors_or_failures_that_may_have_been_billed() {
        for outcome in [
            status(400),
            status(402),
            status(408),
            Outcome::Timeout,
            Outcome::Interrupted,
            Outcome::Other,
        ] {
            assert_eq!(should_retry(&outcome, 0, CHAT), None, "{outcome:?}");
        }
    }

    #[test]
    fn capability_lookup_is_retried_twice_after_any_transient_failure() {
        for outcome in [
            status(408),
            status(429),
            status(503),
            Outcome::Connect,
            Outcome::Timeout,
            Outcome::Interrupted,
        ] {
            let delays = [0, 1, 2].map(|n| should_retry(&outcome, n, LOOKUP_RETRY_POLICY));
            assert_eq!(
                delays,
                [
                    Some(Duration::from_secs(1)),
                    Some(Duration::from_secs(3)),
                    None
                ],
                "{outcome:?}"
            );
        }
    }

    #[test]
    fn capability_lookup_is_not_retried_after_a_lasting_failure() {
        for outcome in [status(400), status(404), Outcome::Other] {
            assert_eq!(
                should_retry(&outcome, 0, LOOKUP_RETRY_POLICY),
                None,
                "{outcome:?}"
            );
        }
    }

    /// Answers one connection per response on a local port, then stops listening.
    fn serve(responses: Vec<String>) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            for response in responses {
                let (mut stream, _) = listener.accept().unwrap();
                read_request(&stream);
                stream.write_all(response.as_bytes()).unwrap();
            }
        });
        url
    }

    // Closing a connection with unread data resets it, which can discard the
    // response, so the body has to be read too.
    fn read_request(stream: &TcpStream) {
        let mut reader = BufReader::new(stream);
        let mut body_len = 0;
        loop {
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            let line = line.trim_end().to_ascii_lowercase();
            if line.is_empty() {
                break;
            }
            if let Some(len) = line.strip_prefix("content-length:") {
                body_len = len.trim().parse().unwrap();
            }
        }
        reader.read_exact(&mut vec![0; body_len]).unwrap();
    }

    /// `Retry-After: 0` keeps the tests from waiting out the real delays.
    fn http_response(status: &str, body: &str) -> String {
        format!(
            "HTTP/1.1 {status}\r\nRetry-After: 0\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        )
    }

    fn model_list(model: &str) -> String {
        let list = json!({"data": [{"id": model, "supported_parameters": ["tools"]}]});
        http_response("200 OK", &list.to_string())
    }

    fn local_client() -> reqwest::Client {
        reqwest::Client::builder().no_proxy().build().unwrap()
    }

    #[tokio::test]
    async fn capabilities_are_found_when_the_last_retry_succeeds() {
        let url = serve(vec![
            http_response("503 Service Unavailable", ""),
            http_response("429 Too Many Requests", ""),
            model_list(MODEL),
        ]);

        let capabilities = fetch_capabilities_from(&local_client(), &url, MODEL)
            .await
            .unwrap();

        assert!(capabilities.accepts_tools);
    }

    #[tokio::test]
    async fn capability_lookup_gives_up_with_the_last_error_after_two_retries() {
        let url = serve(vec![
            http_response("503 Service Unavailable", ""),
            http_response("503 Service Unavailable", ""),
            http_response("502 Bad Gateway", ""),
            model_list(MODEL),
        ]);

        let error = fetch_capabilities_from(&local_client(), &url, MODEL)
            .await
            .unwrap_err();

        assert!(format!("{error:#}").contains("502"), "{error:#}");
    }

    #[tokio::test]
    async fn capability_lookup_does_not_ask_again_when_the_answer_is_final() {
        for (first, expected) in [
            (http_response("404 Not Found", ""), "404"),
            (
                http_response("200 OK", "{"),
                "unexpected OpenRouter model list",
            ),
            (
                model_list("other/model"),
                "is not in the OpenRouter model list",
            ),
        ] {
            let url = serve(vec![first, model_list(MODEL)]);

            let error = fetch_capabilities_from(&local_client(), &url, MODEL)
                .await
                .unwrap_err();

            assert!(format!("{error:#}").contains(expected), "{error:#}");
        }
    }

    fn chat_client(url: String, timeout: Duration) -> OpenRouterClient {
        let http = reqwest::Client::builder()
            .no_proxy()
            .timeout(timeout)
            .build()
            .unwrap();
        let mut client = OpenRouterClient::new(http, String::new(), MODEL.into(), String::new(), 2);
        client.url = url;
        client
    }

    fn ping() -> ChatRequest {
        ChatRequest {
            messages: vec![user(Content::Text("ping".to_string()))],
            max_output_tokens: 32,
            tools: Vec::new(),
            reasoning_effort: None,
        }
    }

    fn answer() -> String {
        let body = completion(json!({"message": {"content": "pong"}, "finish_reason": "stop"}));
        http_response("200 OK", &String::from_utf8(body).unwrap())
    }

    #[tokio::test]
    async fn chat_answers_after_retrying_a_server_error() {
        let url = serve(vec![http_response("503 Service Unavailable", ""), answer()]);

        let response = chat_client(url, LOOKUP_TIMEOUT)
            .chat(&ping())
            .await
            .unwrap();

        assert_eq!(response.text, "pong");
    }

    #[tokio::test]
    async fn chat_sends_a_request_that_may_have_been_billed_only_once() {
        let request_timeout = serve(vec![http_response("408 Request Timeout", ""), answer()]);
        let cut_body = serve(vec![
            "HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\n{".to_string(),
            answer(),
        ]);
        let silent = TcpListener::bind("127.0.0.1:0").unwrap();
        let silent_url = format!("http://{}", silent.local_addr().unwrap());

        let status_error = chat_client(request_timeout, LOOKUP_TIMEOUT)
            .chat(&ping())
            .await;
        let cut_error = chat_client(cut_body, LOOKUP_TIMEOUT).chat(&ping()).await;
        let timeout_error = chat_client(silent_url, Duration::from_millis(50))
            .chat(&ping())
            .await;

        assert!(
            matches!(
                status_error,
                Err(LlmError::Timeout {
                    retries: 0,
                    status: Some(408),
                    ..
                })
            ),
            "{status_error:?}"
        );
        assert!(
            matches!(cut_error, Err(LlmError::Transport { retries: 0, .. })),
            "{cut_error:?}"
        );
        assert!(
            matches!(
                timeout_error,
                Err(LlmError::Timeout {
                    retries: 0,
                    status: None,
                    ..
                })
            ),
            "{timeout_error:?}"
        );
    }

    #[tokio::test]
    async fn every_retry_is_logged_with_its_cause_and_delay() {
        let (mut log, writer) = std::io::pipe().unwrap();
        // A lone dispatcher is only consulted on its own thread, so a parallel
        // test reaching the log line first would turn it off for this one.
        let _second = Dispatch::new(NoSubscriber::new());
        let dispatch = Dispatch::new(
            tracing_subscriber::fmt()
                .with_ansi(false)
                .with_writer(Mutex::new(writer))
                .finish(),
        );
        let guard = tracing::dispatcher::set_default(&dispatch);

        let result: Result<(), _> = with_retries(CHAT, "test request", |retries| async move {
            let outcome = Outcome::Status {
                status: 503,
                retry_after: Some(Duration::ZERO),
            };
            Err((outcome, format!("failure {retries}")))
        })
        .await;

        // Closes the pipe so that reading it ends.
        drop((guard, dispatch));
        let mut text = String::new();
        log.read_to_string(&mut text).unwrap();
        let lines: Vec<_> = text.lines().collect();
        assert_eq!(result, Err("failure 2".to_string()));
        assert_eq!(lines.len(), 2, "{text}");
        for (line, retry) in lines.iter().zip(1..) {
            assert!(line.contains("WARN"), "{line}");
            assert!(line.contains("retrying test request"), "{line}");
            assert!(line.contains(&format!("failure {}", retry - 1)), "{line}");
            assert!(line.contains("delay=0ns"), "{line}");
            assert!(
                line.contains(&format!("retry={retry} max_retries=2")),
                "{line}"
            );
        }
    }

    #[tokio::test]
    async fn silent_server_is_a_timeout_and_a_cut_body_is_an_interruption() {
        let silent = TcpListener::bind("127.0.0.1:0").unwrap();
        let silent_url = format!("http://{}", silent.local_addr().unwrap());
        let cut_url = serve(vec![
            "HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\n{".to_string(),
        ]);
        let http = local_client();

        let (timeout, _) = fetch_models_once(&http, &silent_url, Duration::from_millis(50))
            .await
            .unwrap_err();
        let (cut, _) = fetch_models_once(&http, &cut_url, LOOKUP_TIMEOUT)
            .await
            .unwrap_err();

        assert_eq!(timeout, Outcome::Timeout);
        assert_eq!(cut, Outcome::Interrupted);
    }

    #[test]
    fn retry_after_is_honoured_up_to_30s_and_falls_back_beyond() {
        let with_retry_after = |seconds| Outcome::Status {
            status: 429,
            retry_after: Some(Duration::from_secs(seconds)),
        };
        assert_eq!(
            should_retry(&with_retry_after(10), 0, CHAT),
            Some(Duration::from_secs(10))
        );
        assert_eq!(
            should_retry(&with_retry_after(120), 0, CHAT),
            Some(Duration::from_secs(1))
        );
    }

    #[tokio::test]
    async fn refused_connection_is_retried_but_a_request_that_was_not_sent_is_not() {
        let http = reqwest::Client::new();
        let refused = http.get("http://127.0.0.1:1").send().await.unwrap_err();
        let unbuildable = http.get("not a url").build().unwrap_err();

        assert_eq!(transport_outcome(&refused), Outcome::Connect);
        assert_eq!(transport_outcome(&unbuildable), Outcome::Other);
    }

    #[test]
    fn retry_after_header_is_read_as_seconds() {
        let mut headers = HeaderMap::new();
        assert_eq!(retry_after(&headers), None);
        headers.insert(RETRY_AFTER, "10".parse().unwrap());
        assert_eq!(retry_after(&headers), Some(Duration::from_secs(10)));
        headers.insert(
            RETRY_AFTER,
            "Wed, 21 Oct 2015 07:28:00 GMT".parse().unwrap(),
        );
        assert_eq!(retry_after(&headers), None);
    }

    #[test]
    fn error_display_never_contains_the_api_key() {
        const API_KEY: &str = "sk-or-v1-secret-key";
        let client = OpenRouterClient::new(
            reqwest::Client::new(),
            API_KEY.to_string(),
            MODEL.to_string(),
            "be helpful".to_string(),
            2,
        );
        let model = || client.model.clone();
        let message = || Some("provider said no".to_string());
        let errors = [
            LlmError::Timeout {
                model: model(),
                retries: 0,
                status: None,
            },
            LlmError::RateLimited {
                model: model(),
                retries: 2,
                status: Some(429),
                provider_message: message(),
                request_id: None,
            },
            LlmError::Provider {
                model: model(),
                retries: 0,
                status: 401,
                provider_message: message(),
                request_id: None,
            },
            LlmError::Transport {
                model: model(),
                retries: 2,
                source: client.http.get("not a url").build().unwrap_err(),
            },
            LlmError::ContentFilter {
                model: model(),
                retries: 0,
                request_id: Some("gen-1".to_string()),
            },
            LlmError::OutputTokenLimit {
                model: model(),
                retries: 0,
                request_id: Some("gen-1".to_string()),
            },
            LlmError::EmptyResponse {
                model: model(),
                retries: 0,
                request_id: Some("gen-1".to_string()),
            },
            LlmError::InResponse {
                model: model(),
                retries: 0,
                status: Some(502),
                provider_message: message(),
                request_id: Some("gen-1".to_string()),
            },
            LlmError::Decode {
                model: model(),
                retries: 0,
                status: Some(200),
                request_id: None,
                source: serde_json::from_str::<Value>("{").unwrap_err(),
            },
        ];

        for error in errors {
            let shown = format!("{:#}", anyhow::Error::from(error));
            assert!(!shown.contains(API_KEY), "{shown}");
        }
    }

    #[test]
    fn long_provider_message_is_truncated_to_1024_chars_in_display() {
        let error = LlmError::Provider {
            model: MODEL.to_string(),
            retries: 0,
            status: 500,
            provider_message: Some("x".repeat(5000)),
            request_id: None,
        };
        let shown = error.to_string();
        assert!(shown.contains(&format!("{}…", "x".repeat(1024))), "{shown}");
        assert!(!shown.contains(&"x".repeat(1025)), "{shown}");
    }

    #[test]
    fn capabilities_follow_the_models_input_modalities() {
        let body = br#"{"data": [
            {"id": "vision/model", "architecture": {"input_modalities": ["text", "image", "file"], "output_modalities": ["text"]}},
            {"id": "text/model", "architecture": {"input_modalities": ["text"]}}
        ]}"#;

        assert!(
            parse_capabilities(body, "vision/model")
                .unwrap()
                .accepts_images
        );
        assert!(
            !parse_capabilities(body, "text/model")
                .unwrap()
                .accepts_images
        );
        let error = parse_capabilities(body, "missing/model").unwrap_err();
        assert!(error.to_string().contains("missing/model"), "{error}");
    }

    #[test]
    fn tool_support_follows_the_models_supported_parameters() {
        let body = br#"{"data": [
            {"id": "tool/model", "supported_parameters": ["max_tokens", "tools", "tool_choice"]},
            {"id": "plain/model", "supported_parameters": ["max_tokens"]},
            {"id": "unknown/model"}
        ]}"#;

        assert!(
            parse_capabilities(body, "tool/model")
                .unwrap()
                .accepts_tools
        );
        assert!(
            !parse_capabilities(body, "plain/model")
                .unwrap()
                .accepts_tools
        );
        assert!(
            !parse_capabilities(body, "unknown/model")
                .unwrap()
                .accepts_tools
        );
    }

    #[test]
    fn reasoning_support_follows_supported_parameters_and_the_reasoning_object() {
        let body = br#"{"data": [
            {"id": "effort/model", "supported_parameters": ["reasoning"],
             "reasoning": {"mandatory": true, "supported_efforts": ["high", "medium", "low"], "default_effort": "medium"}},
            {"id": "budget/model", "supported_parameters": ["reasoning"], "reasoning": {"mandatory": false}},
            {"id": "router/model", "supported_parameters": ["reasoning"]},
            {"id": "empty/model", "supported_parameters": ["reasoning"],
             "reasoning": {"supported_efforts": [], "mandatory": false}},
            {"id": "plain/model", "supported_parameters": ["max_tokens"], "reasoning": {"mandatory": false}}
        ]}"#;
        let reasoning = |model| parse_capabilities(body, model).unwrap().reasoning;

        assert_eq!(
            reasoning("effort/model"),
            Some(ReasoningSupport {
                supported_efforts: Some(vec!["high".into(), "medium".into(), "low".into()]),
                mandatory: true,
            })
        );
        assert_eq!(
            reasoning("budget/model"),
            Some(ReasoningSupport {
                supported_efforts: None,
                mandatory: false,
            })
        );
        assert_eq!(reasoning("router/model"), Some(ReasoningSupport::default()));
        assert_eq!(
            reasoning("empty/model"),
            Some(ReasoningSupport {
                supported_efforts: None,
                mandatory: false,
            })
        );
        assert_eq!(reasoning("plain/model"), None);
    }

    #[test]
    fn unexpected_reasoning_object_does_not_hide_the_models_capabilities() {
        let body = br#"{"data": [
            {"id": "odd/model", "supported_parameters": ["reasoning"], "reasoning": {"mandatory": null}},
            {"id": "vision/model", "architecture": {"input_modalities": ["image"]},
             "supported_parameters": ["tools", "reasoning"], "reasoning": "yes"}
        ]}"#;

        let capabilities = parse_capabilities(body, "vision/model").unwrap();
        assert!(capabilities.accepts_images);
        assert!(capabilities.accepts_tools);
        assert_eq!(capabilities.reasoning, Some(ReasoningSupport::default()));
    }

    #[test]
    fn null_mandatory_keeps_the_rest_of_the_reasoning_object() {
        let body = br#"{"data": [
            {"id": "odd/model", "supported_parameters": ["reasoning"],
             "reasoning": {"mandatory": null, "supported_efforts": ["high", "low"]}}
        ]}"#;

        assert_eq!(
            parse_capabilities(body, "odd/model").unwrap().reasoning,
            Some(ReasoningSupport {
                supported_efforts: Some(vec!["high".into(), "low".into()]),
                mandatory: false,
            })
        );
    }

    #[test]
    fn routing_variant_uses_the_capabilities_of_its_base_model() {
        let body = br#"{"data": [
            {"id": "vision/model", "architecture": {"input_modalities": ["text", "image"]}},
            {"id": "vision/model:free", "architecture": {"input_modalities": ["text"]}}
        ]}"#;

        assert!(
            parse_capabilities(body, "vision/model:nitro")
                .unwrap()
                .accepts_images
        );
        assert!(
            !parse_capabilities(body, "vision/model:free")
                .unwrap()
                .accepts_images
        );
    }

    /// Manual check against the live API: `cargo test live_ping -- --ignored --nocapture`.
    #[tokio::test]
    #[ignore = "calls the live OpenRouter API"]
    #[cfg_attr(coverage_nightly, coverage(off))]
    async fn live_ping() {
        let (http, api_key, model) = live_setup();

        println!("{:?}", fetch_capabilities(&http, &model).await);
        let client =
            OpenRouterClient::new(http, api_key, model, "Reply with one word.".to_string(), 2);
        let request = ChatRequest {
            messages: vec![user(Content::Text("ping".to_string()))],
            max_output_tokens: 32,
            tools: Vec::new(),
            reasoning_effort: None,
        };
        println!("{:#?}", client.chat(&request).await.unwrap());
    }

    /// Manual check of server tools: `cargo test live_web_search -- --ignored --nocapture`.
    /// Prints the citations and the usage, including cost and search count.
    #[tokio::test]
    #[ignore = "calls the live OpenRouter API and is billed per search"]
    #[cfg_attr(coverage_nightly, coverage(off))]
    async fn live_web_search() {
        let (http, api_key, model) = live_setup();

        println!("{:?}", fetch_capabilities(&http, &model).await);
        let client = OpenRouterClient::new(
            http,
            api_key,
            model,
            "Answer briefly and cite your sources.".to_string(),
            2,
        );
        let request = ChatRequest {
            messages: vec![user(Content::Text(
                "What is today's date, and what is the latest stable Rust release?".to_string(),
            ))],
            max_output_tokens: 1024,
            tools: vec![
                ServerTool::WebSearch {
                    engine: None,
                    mode: None,
                },
                ServerTool::Datetime {
                    timezone: "Asia/Tokyo".to_string(),
                },
            ],
            reasoning_effort: None,
        };
        println!("{:#?}", client.chat(&request).await.unwrap());
    }

    /// Manual check of the reasoning effort:
    /// `cargo test live_reasoning_effort -- --ignored --nocapture`.
    /// `OPENROUTER_REASONING_EFFORT` defaults to `low`. Errors are printed rather
    /// than unwrapped so that models without reasoning can be probed too.
    #[tokio::test]
    #[ignore = "calls the live OpenRouter API"]
    #[cfg_attr(coverage_nightly, coverage(off))]
    async fn live_reasoning_effort() {
        let (http, api_key, model) = live_setup();
        let name = std::env::var("OPENROUTER_REASONING_EFFORT").unwrap_or_else(|_| "low".into());
        let effort = ReasoningEffort::parse(&name).expect("OPENROUTER_REASONING_EFFORT");

        println!("{:#?}", fetch_capabilities(&http, &model).await);
        let client =
            OpenRouterClient::new(http, api_key, model, "Reply with one word.".to_string(), 2);
        let request = ChatRequest {
            messages: vec![user(Content::Text("ping".to_string()))],
            // Budget-based providers reserve at least 1024 reasoning tokens and
            // some reject a limit that is not above that reservation.
            max_output_tokens: 2048,
            tools: Vec::new(),
            reasoning_effort: Some(effort),
        };
        println!("{:#?}", client.chat(&request).await);
    }

    /// Reads `OPENROUTER_API_KEY` from the environment or `.env`; the model is
    /// `OPENROUTER_MODEL` if set, otherwise `llm.model` from `CONFIG_FILE_PATH`.
    #[cfg_attr(coverage_nightly, coverage(off))]
    fn live_setup() -> (reqwest::Client, String, String) {
        dotenvy::dotenv().ok();
        let api_key = std::env::var("OPENROUTER_API_KEY").expect("OPENROUTER_API_KEY");
        let model = std::env::var("OPENROUTER_MODEL").unwrap_or_else(|_| {
            let path =
                std::env::var("CONFIG_FILE_PATH").expect("OPENROUTER_MODEL or CONFIG_FILE_PATH");
            let config: crate::config::PythiaConfig =
                std::fs::read_to_string(path).unwrap().parse().unwrap();
            config.llm.model
        });
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(60))
            .build()
            .unwrap();
        (http, api_key, model)
    }
}
