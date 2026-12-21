use crate::settings::{PostProcessApiFormat, PostProcessProvider};
use log::{debug, error, info};
use reqwest::header::{HeaderMap, HeaderValue, AUTHORIZATION, CONTENT_TYPE, USER_AGENT};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashSet;
use std::error::Error as StdError;
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

#[derive(Debug, Serialize)]
struct ChatMessage {
    role: String,
    content: String,
}

#[derive(Debug, Serialize)]
struct JsonSchema {
    name: String,
    strict: bool,
    schema: Value,
}

#[derive(Debug, Serialize)]
struct ResponseFormat {
    #[serde(rename = "type")]
    format_type: String,
    json_schema: JsonSchema,
}

#[derive(Debug, Serialize, Clone, Default, PartialEq)]
struct ReasoningConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    effort: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    exclude: Option<bool>,
}

/// Request fields used to ask an endpoint to skip reasoning/thinking.
/// Providers disagree on the field name and accepted values, so at most one of
/// these is set per request (see `reasoning_disable_params`).
#[derive(Debug, Serialize, Clone, Default, PartialEq)]
struct ReasoningParams {
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning_effort: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning: Option<ReasoningConfig>,
    #[serde(skip_serializing_if = "Option::is_none")]
    thinking: Option<Value>,
}

impl ReasoningParams {
    fn is_empty(&self) -> bool {
        self.reasoning_effort.is_none() && self.reasoning.is_none() && self.thinking.is_none()
    }
}

/// Pick the reasoning-disable request fields an endpoint understands.
/// Unknown endpoints get the common OpenAI-style field; if they reject it,
/// the request is retried without it (see `send_chat_completion_with_schema`).
fn reasoning_disable_params(provider: &PostProcessProvider) -> ReasoningParams {
    let base_url = provider.base_url.to_lowercase();
    if base_url.contains("api.deepseek.com") {
        // DeepSeek rejects reasoning_effort "none" and uses its own field:
        // https://api-docs.deepseek.com/guides/thinking_mode
        ReasoningParams {
            thinking: Some(serde_json::json!({ "type": "disabled" })),
            ..Default::default()
        }
    } else if provider.id == "openrouter" {
        // OpenRouter nested object; exclude:true also keeps reasoning text out
        // of the response so it can't pollute structured-output JSON parsing
        ReasoningParams {
            reasoning: Some(ReasoningConfig {
                effort: Some("none".to_string()),
                exclude: Some(true),
            }),
            ..Default::default()
        }
    } else {
        ReasoningParams {
            reasoning_effort: Some("none".to_string()),
            ..Default::default()
        }
    }
}

/// Endpoints (base_url|model) that rejected the reasoning-disable fields with a
/// 4xx. Remembered for the lifetime of the process so every dictation after the
/// first skips the doomed attempt and goes straight to a plain request.
fn reasoning_rejections() -> &'static Mutex<HashSet<String>> {
    static REJECTED: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    REJECTED.get_or_init(|| Mutex::new(HashSet::new()))
}

fn endpoint_key(provider: &PostProcessProvider, model: &str) -> String {
    format!("{}|{}", provider.base_url.trim_end_matches('/'), model)
}

fn is_known_rejected(key: &str) -> bool {
    reasoning_rejections()
        .lock()
        .map(|set| set.contains(key))
        .unwrap_or(false)
}

fn remember_rejection(key: String) {
    if let Ok(mut set) = reasoning_rejections().lock() {
        set.insert(key);
    }
}

#[derive(Debug, Serialize)]
struct ChatCompletionRequest {
    model: String,
    messages: Vec<ChatMessage>,
    stream: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_tokens: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    response_format: Option<ResponseFormat>,
    #[serde(flatten)]
    reasoning: ReasoningParams,
}

#[derive(Debug, Deserialize)]
struct ChatCompletionResponse {
    choices: Vec<ChatChoice>,
    /// Token counts, when the endpoint reports them. Used only to tell
    /// start-up time from writing time in the dictation timing line, so it is
    /// kept untyped: no shape of `usage` may fail the response it rides on.
    #[serde(default)]
    usage: Option<Value>,
}

#[derive(Debug, Deserialize)]
struct ChatChoice {
    message: ChatMessageResponse,
    finish_reason: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ChatMessageResponse {
    content: Option<String>,
}

/// Build headers for API requests based on provider type
fn build_headers(provider: &PostProcessProvider, api_key: &str) -> Result<HeaderMap, String> {
    let mut headers = HeaderMap::new();

    // Common headers
    headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    headers.insert(
        USER_AGENT,
        HeaderValue::from_static(concat!(env!("APP_NAME"), "/", env!("CARGO_PKG_VERSION"))),
    );
    headers.insert("X-Title", HeaderValue::from_static(env!("APP_NAME")));

    // Provider-specific auth headers
    if !api_key.is_empty() {
        if provider.api_format == PostProcessApiFormat::Anthropic {
            headers.insert(
                "x-api-key",
                HeaderValue::from_str(api_key)
                    .map_err(|e| format!("Invalid API key header value: {}", e))?,
            );
            headers.insert("anthropic-version", HeaderValue::from_static("2023-06-01"));
        } else {
            headers.insert(
                AUTHORIZATION,
                HeaderValue::from_str(&format!("Bearer {}", api_key))
                    .map_err(|e| format!("Invalid authorization header value: {}", e))?,
            );
        }
    }

    Ok(headers)
}

/// HTTP client with provider-specific headers. The headers are set per
/// request, so every instance can share one connection pool and consecutive
/// requests reuse an open connection instead of a new TCP + TLS handshake.
struct ProviderClient {
    client: &'static reqwest::Client,
    headers: HeaderMap,
}

impl ProviderClient {
    fn post(&self, url: &str) -> reqwest::RequestBuilder {
        self.client.post(url).headers(self.headers.clone())
    }

    fn get(&self, url: &str) -> reqwest::RequestBuilder {
        self.client.get(url).headers(self.headers.clone())
    }
}

/// Whether the URL points at this machine. reqwest has no built-in proxy
/// bypass for loopback, so a system proxy would otherwise capture requests to
/// a local server.
fn is_loopback(url: &str) -> bool {
    let Ok(url) = reqwest::Url::parse(url) else {
        return false;
    };
    let Some(host) = url.host_str() else {
        return false;
    };
    let host = host.to_ascii_lowercase();
    host == "localhost"
        || host.ends_with(".localhost")
        || host
            .trim_start_matches('[')
            .trim_end_matches(']')
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

/// Process-wide clients, one that follows the system proxy and one that
/// connects directly for loopback providers. A short idle timeout and TCP
/// keepalive keep the pool from handing out connections that died during sleep
/// or a network change.
fn shared_client(base_url: &str) -> Result<&'static reqwest::Client, String> {
    static PROXIED: OnceLock<reqwest::Client> = OnceLock::new();
    static DIRECT: OnceLock<reqwest::Client> = OnceLock::new();
    let direct = is_loopback(base_url);
    let cell = if direct { &DIRECT } else { &PROXIED };
    if let Some(client) = cell.get() {
        return Ok(client);
    }
    let mut builder = reqwest::Client::builder()
        .pool_idle_timeout(Duration::from_secs(30))
        .tcp_keepalive(Duration::from_secs(15))
        .connect_timeout(Duration::from_secs(10));
    if direct {
        builder = builder.no_proxy();
    }
    let client = builder
        .build()
        .map_err(|e| report_reqwest_error("Failed to build HTTP client", &e))?;
    Ok(cell.get_or_init(|| client))
}

/// Create an HTTP client with provider-specific headers
fn create_client(provider: &PostProcessProvider, api_key: &str) -> Result<ProviderClient, String> {
    Ok(ProviderClient {
        client: shared_client(&provider.base_url)?,
        headers: build_headers(provider, api_key)?,
    })
}

/// Format a bounded error source chain.
///
/// `reqwest::Error`'s Display implementation intentionally gives only a short
/// summary. Nested causes contain the useful transport details, such as a
/// certificate validation failure, an HTTP/2 error, or a connection reset.
/// Callers must skip source types whose Display text can quote payload data.
fn error_source_chain(error: &(dyn StdError + 'static)) -> Vec<String> {
    let mut causes = Vec::new();
    let mut source = error.source();

    // Defensive cap in case a third-party error exposes a cyclic source chain.
    for _ in 0..16 {
        let Some(cause) = source else {
            break;
        };
        causes.push(cause.to_string());
        source = cause.source();
    }

    causes
}

fn reqwest_error_kinds(error: &reqwest::Error) -> String {
    let mut kinds = Vec::new();

    if error.is_builder() {
        kinds.push("builder");
    }
    if error.is_connect() {
        kinds.push("connect");
    }
    if error.is_request() {
        kinds.push("request");
    }
    if error.is_redirect() {
        kinds.push("redirect");
    }
    if error.is_timeout() {
        kinds.push("timeout");
    }
    if error.is_status() {
        kinds.push("status");
    }
    if error.is_body() {
        kinds.push("body");
    }
    if error.is_decode() {
        kinds.push("decode");
    }
    if error.is_upgrade() {
        kinds.push("upgrade");
    }

    if kinds.is_empty() {
        "unknown".to_string()
    } else {
        kinds.join(", ")
    }
}

fn sanitized_url(url: &reqwest::Url) -> String {
    let mut url = url.clone();

    // Custom endpoints should not contain credentials or query-string tokens,
    // but omit them from diagnostics in case one does.
    let _ = url.set_username("");
    let _ = url.set_password(None);
    url.set_query(None);
    url.set_fragment(None);

    url.to_string()
}

fn sanitized_url_for_log(url: &str) -> String {
    reqwest::Url::parse(url)
        .map(|url| sanitized_url(&url))
        // Do not echo an invalid URL: the parse failure might have been caused
        // by sensitive data entered in the custom endpoint field.
        .unwrap_or_else(|_| "<invalid URL>".to_string())
}

fn report_reqwest_error(context: &str, error: &reqwest::Error) -> String {
    let kinds = reqwest_error_kinds(error);
    let url = error
        .url()
        .map(sanitized_url)
        .map(|url| format!(", url: {url}"))
        .unwrap_or_default();

    // serde_json's error text can quote values from a malformed response. That
    // response may contain transcription content, so retain the useful decode
    // classification but never put its nested source in logs or UI errors.
    let causes = if error.is_decode() {
        Vec::new()
    } else {
        error_source_chain(error)
    };
    let cause_details = if !causes.is_empty() {
        format!(": caused by: {}", causes.join(" -> "))
    } else if error.url().is_none() {
        // Reqwest's short Display text is safe when it cannot append a raw URL.
        format!(": {error}")
    } else {
        // The sanitized URL is already included above. Avoid formatting the
        // original error because its Display implementation includes the raw URL.
        String::new()
    };

    let details = format!("{context} (kind: {kinds}{url}){cause_details}");
    error!("{details}");
    details
}

/// Send a chat completion request to an OpenAI-compatible API
/// Returns Ok(Some(content)) on success, Ok(None) if response has no content,
/// or Err on actual errors (HTTP, parsing, etc.)
pub async fn send_chat_completion(
    provider: &PostProcessProvider,
    api_key: String,
    model: &str,
    prompt: String,
    disable_reasoning: bool,
) -> Result<Option<String>, String> {
    if provider.api_format == PostProcessApiFormat::Anthropic {
        // The whole prompt goes as the dictation part: callers of this entry
        // point have no fixed prefix to cache. The dictation rewrite calls
        // `send_anthropic_message` itself with the split prompt.
        return send_anthropic_message(
            provider,
            &api_key,
            model,
            "",
            &prompt,
            ANTHROPIC_GENERIC_TIMEOUT,
        )
        .await;
    }

    send_chat_completion_with_schema(
        provider,
        api_key,
        model,
        prompt,
        None,
        None,
        disable_reasoning,
    )
    .await
}

/// Send a chat completion request with structured output support.
/// When json_schema is provided, uses structured outputs mode.
/// system_prompt is used as the system message when provided.
///
/// When disable_reasoning is set, the request carries the reasoning-disable
/// fields the endpoint is expected to understand. Not every OpenAI-compatible
/// endpoint accepts them (DeepSeek, Gemini's compat layer, and some OpenRouter
/// upstreams reject with 400), so a 400/422 answer to such a request triggers
/// one retry without the fields, and the rejection is remembered per
/// (base_url, model) so later requests skip the failing attempt entirely.
pub async fn send_chat_completion_with_schema(
    provider: &PostProcessProvider,
    api_key: String,
    model: &str,
    user_content: String,
    system_prompt: Option<String>,
    json_schema: Option<Value>,
    disable_reasoning: bool,
) -> Result<Option<String>, String> {
    let base_url = provider.base_url.trim_end_matches('/');
    let url = format!("{}/chat/completions", base_url);

    debug!(
        "Sending chat completion request to: {}",
        sanitized_url_for_log(&url)
    );

    let client = create_client(provider, &api_key)?;

    // Build messages vector
    let mut messages = Vec::new();

    // Add system prompt if provided
    if let Some(system) = system_prompt {
        messages.push(ChatMessage {
            role: "system".to_string(),
            content: system,
        });
    }

    // Add user message
    messages.push(ChatMessage {
        role: "user".to_string(),
        content: user_content,
    });

    // Build response_format if schema is provided
    let response_format = json_schema.map(|schema| ResponseFormat {
        format_type: "json_schema".to_string(),
        json_schema: JsonSchema {
            name: "transcription_output".to_string(),
            strict: true,
            schema,
        },
    });

    let key = endpoint_key(provider, model);
    let reasoning = if disable_reasoning && !is_known_rejected(&key) {
        reasoning_disable_params(provider)
    } else {
        ReasoningParams::default()
    };

    let mut request_body = ChatCompletionRequest {
        model: model.to_string(),
        messages,
        stream: false,
        max_tokens: None,
        response_format,
        reasoning,
    };

    let mut response = client
        .post(&url)
        .json(&request_body)
        .send()
        .await
        .map_err(|e| report_reqwest_error("HTTP request failed", &e))?;
    let mut status = response.status();
    debug!(
        "Chat completion response received with status {} over {:?} from {}",
        status,
        response.version(),
        sanitized_url(response.url())
    );

    // A 400/422 on a request carrying reasoning-disable fields is almost always
    // the endpoint rejecting those fields — retry once without them.
    if !status.is_success()
        && matches!(status.as_u16(), 400 | 422)
        && !request_body.reasoning.is_empty()
    {
        let error_text = response.text().await.unwrap_or_else(|e| {
            report_reqwest_error("Failed to read reasoning rejection response", &e)
        });
        info!(
            "Endpoint rejected request with reasoning disabled (status {}): {}. Retrying without reasoning fields",
            status, error_text
        );

        request_body.reasoning = ReasoningParams::default();
        response = client
            .post(&url)
            .json(&request_body)
            .send()
            .await
            .map_err(|e| report_reqwest_error("HTTP retry failed", &e))?;
        status = response.status();
        debug!(
            "Chat completion retry response received with status {} over {:?} from {}",
            status,
            response.version(),
            sanitized_url(response.url())
        );

        if status.is_success() {
            info!(
                "Retry without reasoning fields succeeded; '{}' (model '{}') will skip them from now on",
                sanitized_url_for_log(base_url), model
            );
            remember_rejection(key);
        }
    }

    if !status.is_success() {
        let error_text = response
            .text()
            .await
            .unwrap_or_else(|e| report_reqwest_error("Failed to read API error response", &e));
        return Err(format!(
            "API request failed with status {}: {}",
            status, error_text
        ));
    }

    let completion: ChatCompletionResponse = response
        .json()
        .await
        .map_err(|e| report_reqwest_error("Failed to parse API response", &e))?;

    if let Some(usage) = &completion.usage {
        if let Some(tokens) = usage.get("prompt_tokens").and_then(Value::as_u64) {
            crate::dictation_timing::note("cleanup_tokens_in", tokens);
        }
        if let Some(tokens) = usage.get("completion_tokens").and_then(Value::as_u64) {
            crate::dictation_timing::note("cleanup_tokens_out", tokens);
        }
    }

    let Some(choice) = completion.choices.into_iter().next() else {
        return Ok(None);
    };

    // A response cut off at the provider's output limit is incomplete; pasting
    // it would silently drop the end of the dictation (or, for structured
    // output, paste unparseable JSON).
    if choice.finish_reason.as_deref() == Some("length") {
        return Err("Response was truncated at the provider's output token limit".to_string());
    }

    Ok(choice.message.content)
}

/// Output budget for Anthropic Messages requests, where `max_tokens` is
/// required. Ample for a rewritten dictation: a reply that reaches it is
/// rejected rather than pasted cut off.
const ANTHROPIC_MAX_TOKENS: u32 = 4096;

/// Bound on an Anthropic request made through `send_chat_completion` (a custom
/// provider set to the Anthropic format, or a history retry). Post-processing
/// as a whole is bounded at 60 s upstream; this stays under it.
const ANTHROPIC_GENERIC_TIMEOUT: Duration = Duration::from_secs(55);

#[derive(Debug, Serialize)]
struct AnthropicTextBlock {
    #[serde(rename = "type")]
    block_type: &'static str,
    text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    cache_control: Option<Value>,
}

#[derive(Debug, Serialize)]
struct AnthropicMessage {
    role: &'static str,
    content: Vec<AnthropicTextBlock>,
}

#[derive(Debug, Serialize)]
struct AnthropicMessagesRequest {
    model: String,
    max_tokens: u32,
    messages: Vec<AnthropicMessage>,
    output_config: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    thinking: Option<Value>,
}

#[derive(Debug, Deserialize)]
struct AnthropicMessagesResponse {
    content: Vec<AnthropicContentBlock>,
    stop_reason: Option<String>,
    /// Kept untyped for the same reason as `ChatCompletionResponse::usage`.
    #[serde(default)]
    usage: Option<Value>,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
enum AnthropicContentBlock {
    Text {
        text: String,
    },
    /// Thinking and any other non-text blocks
    #[serde(other)]
    Other,
}

impl AnthropicMessagesResponse {
    fn into_text(self) -> Option<String> {
        let text: String = self
            .content
            .into_iter()
            .filter_map(|block| match block {
                AnthropicContentBlock::Text { text } => Some(text),
                AnthropicContentBlock::Other => None,
            })
            .collect();
        (!text.trim().is_empty()).then_some(text)
    }
}

/// The value of `name` in `NAME=value` lines (an `export ` prefix and quotes
/// allowed; the last assignment wins, as when the file is sourced). None when
/// the name is missing or its value is empty.
fn env_file_value(text: &str, name: &str) -> Option<String> {
    text.lines()
        .filter_map(|line| {
            let line = line.trim();
            let line = line.strip_prefix("export ").unwrap_or(line);
            let value = line.strip_prefix(name)?.strip_prefix('=')?;
            let value = value.trim().trim_matches('"').trim_matches('\'').trim();
            Some(value.split_whitespace().next().unwrap_or("").to_string())
        })
        .next_back()
        .filter(|value| !value.is_empty())
}

/// The key in a file of `NAME=value` lines (`AppSettings::anthropic_key_file`).
/// Kept there, it stays out of `settings_store.json` and its many backups.
/// Read on each call, so a new key applies on the next dictation. Never logged.
pub fn key_from_file(file: &crate::settings::KeyFile) -> Option<String> {
    let text = std::fs::read_to_string(crate::utils::expand_home(&file.path)).ok()?;
    env_file_value(&text, &file.name)
}

/// The `thinking` value that turns thinking off for `model`. Claude Sonnet 5.5
/// takes `between_tools` and rejects `disabled`; Claude Haiku 5.5 and older
/// models take `disabled`. A model that can't turn it off (Claude Opus 5.5)
/// rejects either with a 400 that names `thinking`, and is asked again
/// without it (see `send_anthropic_message`).
fn thinking_off(model: &str) -> Value {
    if model.starts_with("claude-sonnet-5-5") {
        serde_json::json!({ "type": "between_tools" })
    } else {
        serde_json::json!({ "type": "disabled" })
    }
}

fn anthropic_request(
    model: &str,
    fixed_prompt: &str,
    dictation: &str,
    disable_thinking: bool,
) -> AnthropicMessagesRequest {
    let text = |text: String, cache_control: Option<Value>| AnthropicTextBlock {
        block_type: "text",
        text,
        cache_control,
    };
    // An empty text block is a 400, so a prompt with nothing before the
    // transcript sends it as one block, uncached.
    let content = if fixed_prompt.trim().is_empty() {
        vec![text(format!("{fixed_prompt}{dictation}"), None)]
    } else {
        vec![
            text(
                fixed_prompt.to_string(),
                Some(serde_json::json!({ "type": "ephemeral" })),
            ),
            text(dictation.to_string(), None),
        ]
    };
    AnthropicMessagesRequest {
        model: model.to_string(),
        max_tokens: ANTHROPIC_MAX_TOKENS,
        messages: vec![AnthropicMessage {
            role: "user",
            content,
        }],
        output_config: serde_json::json!({ "effort": "low" }),
        thinking: disable_thinking.then(|| thinking_off(model)),
    }
}

/// Rewrite a dictation with the Anthropic Messages API (`/messages`).
///
/// `fixed_prompt` is the part of the prompt that is the same on every
/// dictation. It is marked for prompt caching: it caches once it reaches the
/// model's minimum (512 tokens on the current models) and silently does not
/// below that. `dictation` is the rest: the transcript and whatever the prompt
/// says after it.
///
/// Effort is low and thinking is asked off: a rewrite needs neither, and each
/// costs seconds. A model that refuses thinking off (a 400 that names
/// `thinking`) is asked once more without it, at low effort, and remembered
/// for the rest of the process. No sampling parameter is sent: current models
/// reject them.
///
/// The whole exchange, retry included, is bounded by `timeout`, so a slow or
/// unreachable API costs the dictation at most that long. Only a complete
/// answer is returned: a reply cut at `max_tokens`, a refusal or any other
/// stop is an error, so the caller falls back to the transcript instead of
/// pasting part of it.
pub async fn send_anthropic_message(
    provider: &PostProcessProvider,
    api_key: &str,
    model: &str,
    fixed_prompt: &str,
    dictation: &str,
    timeout: Duration,
) -> Result<Option<String>, String> {
    tokio::time::timeout(
        timeout,
        send_anthropic_message_unbounded(provider, api_key, model, fixed_prompt, dictation),
    )
    .await
    .map_err(|_| format!("Anthropic request timed out after {:?}", timeout))?
}

async fn send_anthropic_message_unbounded(
    provider: &PostProcessProvider,
    api_key: &str,
    model: &str,
    fixed_prompt: &str,
    dictation: &str,
) -> Result<Option<String>, String> {
    let url = format!("{}/messages", provider.base_url.trim_end_matches('/'));
    debug!(
        "Sending Anthropic Messages request to: {}",
        sanitized_url_for_log(&url)
    );

    // This is the Messages API whatever the stored format says, so it always
    // authenticates with `x-api-key`, never a Bearer header.
    let mut messages_provider = provider.clone();
    messages_provider.api_format = PostProcessApiFormat::Anthropic;
    let client = create_client(&messages_provider, api_key)?;
    let key = endpoint_key(provider, model);
    let mut request = anthropic_request(model, fixed_prompt, dictation, !is_known_rejected(&key));

    let mut response = client
        .post(&url)
        .json(&request)
        .send()
        .await
        .map_err(|e| report_reqwest_error("HTTP request failed", &e))?;
    let mut status = response.status();
    debug!(
        "Anthropic Messages response received with status {} over {:?} from {}",
        status,
        response.version(),
        sanitized_url(response.url())
    );

    if status.as_u16() == 400 && request.thinking.is_some() {
        let error_text = response
            .text()
            .await
            .unwrap_or_else(|e| report_reqwest_error("Failed to read API error response", &e));
        if !error_text.contains("thinking") {
            return Err(format!(
                "API request failed with status {}: {}",
                status, error_text
            ));
        }
        info!(
            "Model '{}' rejected thinking off: {}. Retrying with adaptive thinking at low effort",
            model, error_text
        );
        request.thinking = None;
        response = client
            .post(&url)
            .json(&request)
            .send()
            .await
            .map_err(|e| report_reqwest_error("HTTP retry failed", &e))?;
        status = response.status();
        if status.is_success() {
            remember_rejection(key);
        }
    }

    if !status.is_success() {
        let error_text = response
            .text()
            .await
            .unwrap_or_else(|e| report_reqwest_error("Failed to read API error response", &e));
        return Err(format!(
            "API request failed with status {}: {}",
            status, error_text
        ));
    }

    let message: AnthropicMessagesResponse = response
        .json()
        .await
        .map_err(|e| report_reqwest_error("Failed to parse API response", &e))?;

    if let Some(usage) = &message.usage {
        let tokens = |field: &str| usage.get(field).and_then(Value::as_u64).unwrap_or(0);
        let cache_read = tokens("cache_read_input_tokens");
        crate::dictation_timing::note(
            "cleanup_tokens_in",
            tokens("input_tokens") + tokens("cache_creation_input_tokens") + cache_read,
        );
        crate::dictation_timing::note("cleanup_tokens_cached", cache_read);
        crate::dictation_timing::note("cleanup_tokens_out", tokens("output_tokens"));
    }

    match message.stop_reason.as_deref() {
        Some("end_turn") | Some("stop_sequence") => Ok(message.into_text()),
        other => Err(format!(
            "Response did not complete (stop_reason: {})",
            other.unwrap_or("none")
        )),
    }
}

/// Have the endpoint load `model` and read these messages now, generating a
/// single token, so the real request that follows finds the model in memory
/// and the prompt already read. The reply is discarded: a failure here only
/// means the real request pays that cost itself. Returns the status the
/// endpoint answered with, or an error when it did not answer at all.
pub async fn warm_up(
    provider: &PostProcessProvider,
    api_key: String,
    model: &str,
    system_prompt: Option<String>,
    user_content: String,
) -> Result<reqwest::StatusCode, String> {
    let base_url = provider.base_url.trim_end_matches('/');
    let url = format!("{}/chat/completions", base_url);
    let client = create_client(provider, &api_key)?;

    let mut messages = Vec::new();
    if let Some(system) = system_prompt {
        messages.push(ChatMessage {
            role: "system".to_string(),
            content: system,
        });
    }
    messages.push(ChatMessage {
        role: "user".to_string(),
        content: user_content,
    });

    let request_body = ChatCompletionRequest {
        model: model.to_string(),
        messages,
        stream: false,
        max_tokens: Some(1),
        response_format: None,
        reasoning: ReasoningParams::default(),
    };

    let response = client
        .post(&url)
        .json(&request_body)
        .send()
        .await
        .map_err(|e| report_reqwest_error("Warm-up request failed", &e))?;
    let status = response.status();
    // Drain the body so the connection closes cleanly.
    let _ = response.bytes().await;
    Ok(status)
}

/// Fetch available models from an OpenAI-compatible API
/// Returns a list of model IDs
pub async fn fetch_models(
    provider: &PostProcessProvider,
    api_key: String,
) -> Result<Vec<String>, String> {
    let base_url = provider.base_url.trim_end_matches('/');
    let url = format!("{}/models", base_url);

    debug!("Fetching models from: {}", sanitized_url_for_log(&url));

    let client = create_client(provider, &api_key)?;

    let response = client
        .get(&url)
        .timeout(Duration::from_secs(15))
        .send()
        .await
        .map_err(|e| report_reqwest_error("Failed to fetch models", &e))?;

    let status = response.status();
    debug!(
        "Model list response received with status {} over {:?} from {}",
        status,
        response.version(),
        sanitized_url(response.url())
    );
    if !status.is_success() {
        let error_text = response
            .text()
            .await
            .unwrap_or_else(|e| report_reqwest_error("Failed to read model list error", &e));
        return Err(format!(
            "Model list request failed ({}): {}",
            status, error_text
        ));
    }

    let parsed: serde_json::Value = response
        .json()
        .await
        .map_err(|e| report_reqwest_error("Failed to parse model list response", &e))?;

    let mut models = Vec::new();

    // Handle OpenAI format: { data: [ { id: "..." }, ... ] }
    if let Some(data) = parsed.get("data").and_then(|d| d.as_array()) {
        for entry in data {
            if let Some(id) = entry.get("id").and_then(|i| i.as_str()) {
                models.push(id.to_string());
            } else if let Some(name) = entry.get("name").and_then(|n| n.as_str()) {
                models.push(name.to_string());
            }
        }
    }
    // Handle array format: [ "model1", "model2", ... ]
    else if let Some(array) = parsed.as_array() {
        for entry in array {
            if let Some(model) = entry.as_str() {
                models.push(model.to_string());
            }
        }
    }

    Ok(models)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fmt;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[derive(Debug)]
    struct TestError {
        message: &'static str,
        source: Option<Box<TestError>>,
    }

    impl fmt::Display for TestError {
        fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter.write_str(self.message)
        }
    }

    impl StdError for TestError {
        fn source(&self) -> Option<&(dyn StdError + 'static)> {
            self.source
                .as_deref()
                .map(|source| source as &(dyn StdError + 'static))
        }
    }

    fn provider(id: &str, base_url: &str) -> PostProcessProvider {
        PostProcessProvider {
            id: id.to_string(),
            label: id.to_string(),
            base_url: base_url.to_string(),
            allow_base_url_edit: true,
            models_endpoint: None,
            supports_structured_output: false,
            api_format: PostProcessApiFormat::OpenAi,
        }
    }

    fn anthropic_format_provider(base_url: &str) -> PostProcessProvider {
        PostProcessProvider {
            api_format: PostProcessApiFormat::Anthropic,
            ..provider("custom", base_url)
        }
    }

    fn request_json(reasoning: ReasoningParams) -> Value {
        let request = ChatCompletionRequest {
            model: "test-model".to_string(),
            messages: vec![ChatMessage {
                role: "user".to_string(),
                content: "hi".to_string(),
            }],
            stream: false,
            max_tokens: None,
            response_format: None,
            reasoning,
        };
        serde_json::to_value(&request).unwrap()
    }

    async fn serve_one_response(status: &str, body: &str) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let response = format!(
            "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );

        tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = [0_u8; 2048];
            let _ = stream.read(&mut request).await.unwrap();
            stream.write_all(response.as_bytes()).await.unwrap();
        });

        format!("http://{address}")
    }

    #[test]
    fn error_source_chain_includes_all_nested_causes() {
        let error = TestError {
            message: "request failed",
            source: Some(Box::new(TestError {
                message: "TLS handshake failed",
                source: Some(Box::new(TestError {
                    message: "unknown certificate authority",
                    source: None,
                })),
            })),
        };

        assert_eq!(
            error_source_chain(&error),
            vec!["TLS handshake failed", "unknown certificate authority"]
        );
    }

    #[test]
    fn log_url_sanitization_removes_credentials_and_tokens() {
        let url = "https://user:password@example.com/v1/models?api_key=secret#private";
        assert_eq!(sanitized_url_for_log(url), "https://example.com/v1/models");
    }

    #[test]
    fn loopback_base_urls_bypass_the_proxy() {
        for url in [
            "http://localhost:8080/v1",
            "http://LOCALHOST:8080/v1",
            "http://llm.localhost/v1",
            "http://127.0.0.1:8080/v1",
            "http://127.1.2.3/v1",
            "http://[::1]:8080/v1",
        ] {
            assert!(is_loopback(url), "{url} should be loopback");
        }
        for url in [
            "https://api.openai.com/v1",
            "http://192.168.1.5:8080/v1",
            "http://localhost.example.com/v1",
            "not a URL",
        ] {
            assert!(!is_loopback(url), "{url} should not be loopback");
        }
    }

    #[test]
    fn invalid_log_urls_are_not_echoed() {
        assert_eq!(
            sanitized_url_for_log("not a URL containing secret"),
            "<invalid URL>"
        );
    }

    #[tokio::test]
    async fn decode_error_does_not_echo_response_values() {
        let base_url =
            serve_one_response("200 OK", r#"{"choices":"PRIVATE TRANSCRIPTION CONTENT"}"#).await;
        let error = reqwest::get(base_url)
            .await
            .unwrap()
            .json::<ChatCompletionResponse>()
            .await
            .unwrap_err();

        let details = report_reqwest_error("Failed to parse API response", &error);
        assert!(details.contains("kind: decode"));
        assert!(!details.contains("PRIVATE TRANSCRIPTION CONTENT"));
    }

    #[tokio::test]
    async fn raw_error_url_is_not_reintroduced_without_a_source() {
        let base_url = serve_one_response("400 Bad Request", "bad request").await;
        let error = reqwest::get(format!(
            "{base_url}/private?api_key=SECRET_QUERY_TOKEN#private"
        ))
        .await
        .unwrap()
        .error_for_status()
        .unwrap_err();

        let details = report_reqwest_error("Request failed", &error);
        assert!(details.contains(&format!("url: {base_url}/private")));
        assert!(!details.contains("SECRET_QUERY_TOKEN"));
        assert!(!details.contains("#private"));
    }

    #[test]
    fn requests_explicitly_disable_streaming() {
        let json = request_json(ReasoningParams::default());
        assert_eq!(json["stream"], false);
    }

    #[test]
    fn default_reasoning_params_serialize_to_no_fields() {
        let json = request_json(ReasoningParams::default());
        assert!(json.get("reasoning_effort").is_none());
        assert!(json.get("reasoning").is_none());
        assert!(json.get("thinking").is_none());
    }

    #[test]
    fn custom_provider_uses_top_level_reasoning_effort() {
        let params = reasoning_disable_params(&provider("custom", "http://localhost:11434/v1"));
        let json = request_json(params);
        assert_eq!(json["reasoning_effort"], "none");
        assert!(json.get("reasoning").is_none());
        assert!(json.get("thinking").is_none());
    }

    #[test]
    fn openrouter_uses_nested_reasoning_object() {
        let params =
            reasoning_disable_params(&provider("openrouter", "https://openrouter.ai/api/v1"));
        let json = request_json(params);
        assert!(json.get("reasoning_effort").is_none());
        assert_eq!(json["reasoning"]["effort"], "none");
        assert_eq!(json["reasoning"]["exclude"], true);
        assert!(json.get("thinking").is_none());
    }

    #[test]
    fn deepseek_base_url_uses_thinking_disabled() {
        let params = reasoning_disable_params(&provider("custom", "https://api.deepseek.com"));
        let json = request_json(params);
        assert!(json.get("reasoning_effort").is_none());
        assert!(json.get("reasoning").is_none());
        assert_eq!(json["thinking"]["type"], "disabled");
    }

    #[test]
    fn reasoning_params_is_empty_tracks_all_fields() {
        assert!(ReasoningParams::default().is_empty());
        assert!(!ReasoningParams {
            reasoning_effort: Some("none".to_string()),
            ..Default::default()
        }
        .is_empty());
        assert!(!ReasoningParams {
            thinking: Some(serde_json::json!({ "type": "disabled" })),
            ..Default::default()
        }
        .is_empty());
    }

    #[test]
    fn rejection_memo_is_keyed_by_base_url_and_model() {
        let deepseek = provider("custom", "https://api.deepseek.com/");
        let key = endpoint_key(&deepseek, "deepseek-chat");
        assert_eq!(key, "https://api.deepseek.com|deepseek-chat");
        assert!(!is_known_rejected(&key));
        remember_rejection(key.clone());
        assert!(is_known_rejected(&key));
        // A different model on the same endpoint is tracked separately
        assert!(!is_known_rejected(&endpoint_key(&deepseek, "other-model")));
    }

    /// Serve `responses` to consecutive connections and record each request
    /// (head and body). Connections beyond the list are refused.
    async fn serve_responses(
        responses: Vec<(&'static str, String)>,
    ) -> (String, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let record = seen.clone();
        tokio::spawn(async move {
            for (status, body) in responses {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut request = Vec::new();
                let mut buf = [0_u8; 4096];
                loop {
                    let n = stream.read(&mut buf).await.unwrap();
                    if n == 0 {
                        break;
                    }
                    request.extend_from_slice(&buf[..n]);
                    let text = String::from_utf8_lossy(&request).to_string();
                    if let Some(head_end) = text.find("\r\n\r\n") {
                        let length = text[..head_end]
                            .lines()
                            .find_map(|l| {
                                l.to_ascii_lowercase()
                                    .strip_prefix("content-length:")
                                    .map(|v| v.trim().parse::<usize>().unwrap())
                            })
                            .unwrap_or(0);
                        if request.len() >= head_end + 4 + length {
                            break;
                        }
                    }
                }
                record
                    .lock()
                    .unwrap()
                    .push(String::from_utf8_lossy(&request).to_string());
                let response = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                stream.write_all(response.as_bytes()).await.unwrap();
            }
        });
        (format!("http://{address}"), seen)
    }

    fn request_body(raw: &str) -> Value {
        let body = &raw[raw.find("\r\n\r\n").unwrap() + 4..];
        serde_json::from_str(body).unwrap()
    }

    fn anthropic(base_url: &str) -> PostProcessProvider {
        provider("anthropic", base_url)
    }

    fn message(stop_reason: &str, text: &str) -> String {
        serde_json::json!({
            "type": "message",
            "role": "assistant",
            "content": [
                { "type": "thinking", "thinking": "", "signature": "sig" },
                { "type": "text", "text": text }
            ],
            "stop_reason": stop_reason,
            "usage": { "input_tokens": 20, "cache_read_input_tokens": 1200, "output_tokens": 30 }
        })
        .to_string()
    }

    const LONG: Duration = Duration::from_secs(10);

    #[test]
    fn anthropic_request_caches_the_fixed_prompt_and_sends_no_sampling_parameters() {
        let json = serde_json::to_value(anthropic_request("m", "Rewrite this.\n", "bonjour", true))
            .unwrap();
        let content = &json["messages"][0]["content"];
        assert_eq!(json["messages"][0]["role"], "user");
        assert_eq!(content[0]["text"], "Rewrite this.\n");
        assert_eq!(content[0]["cache_control"]["type"], "ephemeral");
        assert_eq!(content[1]["text"], "bonjour");
        assert!(content[1].get("cache_control").is_none());
        assert_eq!(json["max_tokens"], ANTHROPIC_MAX_TOKENS);
        assert_eq!(json["output_config"]["effort"], "low");
        assert_eq!(json["thinking"]["type"], "disabled");
        for field in [
            "temperature",
            "top_p",
            "top_k",
            "stream",
            "reasoning_effort",
            "system",
        ] {
            assert!(json.get(field).is_none(), "{field} must not be sent");
        }

        let json = serde_json::to_value(anthropic_request("m", "x", "y", false)).unwrap();
        assert!(json.get("thinking").is_none());
    }

    #[test]
    fn thinking_is_turned_off_the_way_each_model_accepts() {
        let thinking = |model| {
            serde_json::to_value(anthropic_request(model, "x", "y", true)).unwrap()["thinking"]
                ["type"]
                .clone()
        };
        assert_eq!(thinking("claude-sonnet-5-5"), "between_tools");
        assert_eq!(thinking("claude-haiku-5-5"), "disabled");
    }

    #[test]
    fn anthropic_request_without_fixed_prompt_sends_one_uncached_block() {
        let json = serde_json::to_value(anthropic_request("m", "", "bonjour", true)).unwrap();
        let content = json["messages"][0]["content"].as_array().unwrap();
        assert_eq!(content.len(), 1);
        assert_eq!(content[0]["text"], "bonjour");
        assert!(content[0].get("cache_control").is_none());
    }

    #[test]
    fn anthropic_format_uses_api_key_headers() {
        let headers = build_headers(
            &anthropic_format_provider("https://example.com/anthropic/v1"),
            "key",
        )
        .unwrap();
        assert_eq!(headers["x-api-key"], "key");
        assert_eq!(headers["anthropic-version"], "2023-06-01");
        assert!(headers.get(AUTHORIZATION).is_none());

        let headers =
            build_headers(&provider("custom", "http://localhost:11434/v1"), "key").unwrap();
        assert_eq!(headers[AUTHORIZATION], "Bearer key");
        assert!(headers.get("x-api-key").is_none());
    }

    #[test]
    fn anthropic_response_keeps_only_text_blocks() {
        let response: AnthropicMessagesResponse = serde_json::from_str(
            r#"{"content":[{"type":"thinking","thinking":"hmm"},{"type":"text","text":"Hello"},{"type":"text","text":" world"}],"stop_reason":"end_turn"}"#,
        )
        .unwrap();
        assert_eq!(response.into_text().as_deref(), Some("Hello world"));

        let blank: AnthropicMessagesResponse =
            serde_json::from_str(r#"{"content":[{"type":"text","text":"  \n"}]}"#).unwrap();
        assert_eq!(blank.into_text(), None);
    }

    #[tokio::test]
    async fn anthropic_message_returns_the_text_of_a_complete_answer() {
        let (base_url, seen) =
            serve_responses(vec![("200 OK", message("end_turn", "- Point un"))]).await;
        let result = send_anthropic_message(
            &anthropic(&base_url),
            "test-key",
            "claude-test-complete",
            "Prompt:\n",
            "point un",
            LONG,
        )
        .await;
        assert_eq!(result, Ok(Some("- Point un".to_string())));

        let raw = seen.lock().unwrap()[0].clone();
        let head = raw[..raw.find("\r\n\r\n").unwrap()].to_ascii_lowercase();
        assert!(head.starts_with("post /messages "), "{head}");
        assert!(head.contains("x-api-key: test-key"), "{head}");
        assert!(head.contains("anthropic-version: 2023-06-01"));
        assert!(!head.contains("authorization"));
        let body = request_body(&raw);
        assert_eq!(body["model"], "claude-test-complete");
        assert_eq!(body["messages"][0]["content"][1]["text"], "point un");
    }

    #[tokio::test]
    async fn anthropic_message_rejects_answers_that_did_not_complete() {
        for stop_reason in ["max_tokens", "refusal", "pause_turn"] {
            let (base_url, _) =
                serve_responses(vec![("200 OK", message(stop_reason, "- Point"))]).await;
            let result = send_anthropic_message(
                &anthropic(&base_url),
                "k",
                "claude-test-incomplete",
                "P:\n",
                "t",
                LONG,
            )
            .await;
            assert!(
                matches!(&result, Err(e) if e.contains(stop_reason)),
                "{stop_reason}: {result:?}"
            );
        }
    }

    #[tokio::test]
    async fn anthropic_message_fails_on_an_error_status() {
        for status in [
            "500 Internal Server Error",
            "529 Overloaded",
            "401 Unauthorized",
        ] {
            let (base_url, _) =
                serve_responses(vec![(status, r#"{"type":"error"}"#.to_string())]).await;
            let result = send_anthropic_message(
                &anthropic(&base_url),
                "k",
                "claude-test-status",
                "P:\n",
                "t",
                LONG,
            )
            .await;
            assert!(result.is_err(), "{status}: {result:?}");
        }
    }

    #[tokio::test]
    async fn anthropic_message_gives_up_at_the_timeout() {
        // Accepts the connection and never answers.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (_stream, _) = listener.accept().await.unwrap();
            tokio::time::sleep(Duration::from_secs(30)).await;
        });
        let started = std::time::Instant::now();
        let result = send_anthropic_message(
            &anthropic(&format!("http://{address}")),
            "k",
            "claude-test-timeout",
            "P:\n",
            "t",
            Duration::from_millis(300),
        )
        .await;
        assert!(
            matches!(&result, Err(e) if e.contains("timed out")),
            "{result:?}"
        );
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[tokio::test]
    async fn anthropic_message_fails_fast_when_nothing_listens() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        drop(listener);
        let result = send_anthropic_message(
            &anthropic(&format!("http://{address}")),
            "k",
            "claude-test-refused",
            "P:\n",
            "t",
            LONG,
        )
        .await;
        assert!(result.is_err(), "{result:?}");
    }

    #[tokio::test]
    async fn anthropic_message_retries_without_thinking_when_the_model_refuses_it_off() {
        let model = "claude-test-thinking-required";
        let (base_url, seen) = serve_responses(vec![
            (
                "400 Bad Request",
                r#"{"type":"error","error":{"type":"invalid_request_error","message":"thinking.type: 'disabled' is not supported for this model"}}"#.to_string(),
            ),
            ("200 OK", message("end_turn", "ok")),
            ("200 OK", message("end_turn", "again")),
        ])
        .await;
        let provider = anthropic(&base_url);
        let result = send_anthropic_message(&provider, "k", model, "P:\n", "t", LONG).await;
        assert_eq!(result, Ok(Some("ok".to_string())));
        assert!(is_known_rejected(&endpoint_key(&provider, model)));

        let result = send_anthropic_message(&provider, "k", model, "P:\n", "t", LONG).await;
        assert_eq!(result, Ok(Some("again".to_string())));

        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 3);
        assert_eq!(request_body(&seen[0])["thinking"]["type"], "disabled");
        assert!(request_body(&seen[1]).get("thinking").is_none());
        assert!(
            request_body(&seen[2]).get("thinking").is_none(),
            "the rejection is remembered: no doomed first attempt"
        );
        assert_eq!(request_body(&seen[1])["output_config"]["effort"], "low");
    }

    #[tokio::test]
    async fn anthropic_message_does_not_retry_a_400_about_something_else() {
        let (base_url, seen) = serve_responses(vec![(
            "400 Bad Request",
            r#"{"type":"error","error":{"type":"invalid_request_error","message":"model: not found"}}"#.to_string(),
        )])
        .await;
        let result = send_anthropic_message(
            &anthropic(&base_url),
            "k",
            "claude-test-bad-model",
            "P:\n",
            "t",
            LONG,
        )
        .await;
        assert!(result.is_err());
        assert_eq!(seen.lock().unwrap().len(), 1);
    }

    #[test]
    fn env_file_value_reads_one_named_key() {
        let text = "# keys\nMY_KEY2=wrong\nexport MY_KEY=\"sk-ant-x\"\nOTHER=y\n";
        assert_eq!(env_file_value(text, "MY_KEY").as_deref(), Some("sk-ant-x"));
        assert_eq!(
            env_file_value("MY_KEY='sk-ant-y'  \n", "MY_KEY").as_deref(),
            Some("sk-ant-y")
        );
        assert_eq!(env_file_value("MY_KEY=\n", "MY_KEY"), None);
        assert_eq!(env_file_value("MY_KEY=\"\"\n", "MY_KEY"), None);
        assert_eq!(env_file_value("# MY_KEY=z\n", "MY_KEY"), None);
        assert_eq!(env_file_value("", "MY_KEY"), None);
    }

    #[tokio::test]
    async fn anthropic_format_parses_messages_response() {
        let base_url = serve_one_response(
            "200 OK",
            r#"{"type":"message","role":"assistant","stop_reason":"end_turn","content":[{"type":"text","text":"Cleaned text"}]}"#,
        )
        .await;
        let result = send_chat_completion(
            &anthropic_format_provider(&base_url),
            "key".to_string(),
            "claude-haiku",
            "raw text".to_string(),
            true,
        )
        .await;
        assert_eq!(result, Ok(Some("Cleaned text".to_string())));
    }

    #[tokio::test]
    async fn chat_completion_rejects_truncated_response() {
        let base_url = serve_one_response(
            "200 OK",
            r#"{"choices":[{"message":{"content":"Cut off"},"finish_reason":"length"}]}"#,
        )
        .await;
        let result = send_chat_completion(
            &provider("custom", &base_url),
            "key".to_string(),
            "test-model",
            "raw text".to_string(),
            false,
        )
        .await;
        assert!(result.unwrap_err().contains("truncated"));
    }

    #[tokio::test]
    async fn anthropic_format_rejects_truncated_response() {
        let base_url = serve_one_response(
            "200 OK",
            r#"{"type":"message","stop_reason":"max_tokens","content":[{"type":"text","text":"Cut off"}]}"#,
        )
        .await;
        let result = send_chat_completion(
            &anthropic_format_provider(&base_url),
            "key".to_string(),
            "claude-haiku",
            "raw text".to_string(),
            true,
        )
        .await;
        assert!(result.unwrap_err().contains("max_tokens"));
    }
}
