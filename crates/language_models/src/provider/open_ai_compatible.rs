use anyhow::Result;
use collections::HashSet;
use credentials_provider::CredentialsProvider;
use futures::{AsyncReadExt, FutureExt, StreamExt, future::BoxFuture};
use gpui::{App, AppContext, AsyncApp, Entity, Task};

use http_client::{
    AsyncBody, CustomHeaders, HttpClient, Method, Request as HttpRequest, RequestBuilderExt as _,
};
use language_model::chat_completion::ChatCompletionEventMapper;
use language_model::{
    AuthenticateError, IconOrSvg, LanguageModel, LanguageModelClient, LanguageModelCompletionError,
    LanguageModelCompletionStream, LanguageModelEffortLevel, LanguageModelId, LanguageModelName,
    LanguageModelProvider, LanguageModelProviderId, LanguageModelProviderName,
    LanguageModelProviderState, LanguageModelRequest, LanguageModelToolChoiceSupport,
    ModelRateLimiters, PromptCompactionStrategy, ProviderSettingsView, RateLimiter,
    SubPageProviderSettings, unavailable_error,
};
use open_ai::{
    ResponseStreamEvent,
    responses::{Request as ResponseRequest, StreamEvent as ResponsesStreamEvent, stream_response},
    stream_completion,
};
use serde::Deserialize;
use settings::Settings;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;
use ui::IconName;

use crate::provider::api_compatible::{
    ApiCompatibleProviderConfigurationView, ApiCompatibleProviderSettings,
    ApiCompatibleProviderState,
};
use crate::provider::command_code;
use crate::provider::open_ai::{OpenAiResponseEventMapper, into_open_ai, into_open_ai_response};
pub use settings::OpenAiCompatibleAvailableModel as AvailableModel;
pub use settings::OpenAiCompatibleModelCapabilities as ModelCapabilities;

const API_KEY_PLACEHOLDER: &str = "000000000000000000000000000000000000000000000000000";

#[derive(Default, Clone, Debug, PartialEq)]
pub struct OpenAiCompatibleSettings {
    pub api_url: String,
    pub available_models: Vec<AvailableModel>,
    pub custom_headers: CustomHeaders,
    pub discover_models: bool,
    pub api_key: Option<String>,
    pub api_key_env: Option<String>,
}

impl ApiCompatibleProviderSettings for OpenAiCompatibleSettings {
    fn api_url(&self) -> &str {
        &self.api_url
    }

    fn api_key(&self) -> Option<&str> {
        self.api_key.as_deref()
    }

    fn api_key_env_var_name(&self) -> Option<&str> {
        self.api_key_env.as_deref()
    }
}

pub type State = ApiCompatibleProviderState<OpenAiCompatibleSettings>;

pub struct OpenAiCompatibleLanguageModelProvider {
    id: LanguageModelProviderId,
    name: LanguageModelProviderName,
    http_client: Arc<dyn HttpClient>,
    state: Entity<State>,
    request_limiters: ModelRateLimiters,
    /// Models reported by the endpoint's `/models` route, refreshed in the
    /// background when `discover_models` is enabled. Configured models always
    /// take precedence over these.
    discovered_models: Arc<Mutex<Vec<AvailableModel>>>,
}

impl OpenAiCompatibleLanguageModelProvider {
    pub fn new(
        id: Arc<str>,
        http_client: Arc<dyn HttpClient>,
        credentials_provider: Arc<dyn CredentialsProvider>,
        cx: &mut App,
    ) -> Self {
        let state = State::new(
            id.clone(),
            credentials_provider,
            |id, cx| {
                crate::AllLanguageModelSettings::get_global(cx)
                    .openai_compatible
                    .get(id)
            },
            cx,
        );

        let provider = Self {
            id: id.clone().into(),
            name: id.into(),
            http_client,
            state,
            request_limiters: ModelRateLimiters::default(),
            discovered_models: Arc::new(Mutex::new(Vec::new())),
        };
        provider.spawn_model_discovery(cx);
        provider
    }

    /// Every model this provider offers: configured models first, then any
    /// extra ones discovered from the endpoint.
    fn available_models(&self, cx: &App) -> Vec<AvailableModel> {
        let mut models = self.state.read(cx).settings.available_models.clone();
        let discovered = self
            .discovered_models
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        for model in discovered.iter() {
            if !models.iter().any(|existing| existing.name == model.name) {
                models.push(model.clone());
            }
        }
        models
    }

    /// Fetches `GET {api_url}/models` in the background and stores any model
    /// ids that settings do not already configure. Retries for a while so a
    /// provider configured at startup is picked up once the API key and the
    /// network become available, then stops.
    fn spawn_model_discovery(&self, cx: &mut App) {
        let http_client = self.http_client.clone();
        let state = self.state.clone();
        let discovered_models = self.discovered_models.clone();
        let provider_name = self.name.clone();
        cx.spawn(async move |cx| {
            // Discovery is kicked off once when the provider is created, which
            // usually happens before the user has entered an API key and before
            // the network is reachable, so it retries with a delay instead of
            // giving up on the first failure.
            const RETRY_DELAY: Duration = Duration::from_secs(60);
            const MAX_ATTEMPTS: usize = 20;
            for attempt in 0..MAX_ATTEMPTS {
                if attempt > 0 {
                    cx.background_executor().timer(RETRY_DELAY).await;
                }
                // Entities are always readable from the foreground executor; a
                // missing key simply means there is nothing to discover yet.
                let config = state.read_with(cx, |state, _cx| {
                    let settings = &state.settings;
                    if !settings.discover_models || settings.api_url.is_empty() {
                        return None;
                    }
                    Some((
                        settings.api_url.clone(),
                        state.api_key_state.key(&settings.api_url),
                        settings.custom_headers.clone(),
                        settings
                            .available_models
                            .iter()
                            .map(|model| model.name.clone())
                            .collect::<HashSet<_>>(),
                        settings
                            .available_models
                            .iter()
                            .map(|model| model.max_tokens)
                            .max()
                            .unwrap_or(128_000),
                    ))
                });
                let Some((api_url, api_key, custom_headers, known, default_max_tokens)) = config
                else {
                    return;
                };
                let Some(api_key) = api_key else {
                    log::debug!("Waiting for an API key to discover models for {provider_name}");
                    continue;
                };

                let models_url = format!("{api_url}/models");
                let fetched = cx
                    .background_spawn({
                        let api_url = api_url.clone();
                        let http_client = http_client.clone();
                        async move {
                            fetch_discovered_models(
                                http_client,
                                api_url,
                                Some(api_key.to_string()),
                                custom_headers,
                                known,
                                default_max_tokens,
                            )
                            .await
                        }
                    })
                    .await;

                let models = match fetched {
                    Ok(models) => models,
                    Err(error) => {
                        log::debug!("Model discovery for {provider_name} failed: {error:#}");
                        continue;
                    }
                };
                let discovered_count = models.len();
                {
                    let mut discovered = discovered_models
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    *discovered = models;
                }
                log::info!(
                    "Discovered {discovered_count} models for {provider_name} from {models_url}"
                );
                state.update(cx, |_, cx| cx.notify());
                return;
            }
        })
        .detach();
    }

    fn language_model(&self, model: &AvailableModel) -> LanguageModel {
        LanguageModel {
            supports_tools: model.capabilities.tools,
            supports_images: model.capabilities.images,
            tool_choice_support: LanguageModelToolChoiceSupport {
                auto: model.capabilities.tools,
                any: model.capabilities.tools,
                none: true,
            },
            prompt_compaction_strategy: PromptCompactionStrategy::RebuildPrompt,
            supports_streaming_tools: true,
            supports_thinking: default_thinking_reasoning_effort(model).is_some(),
            supported_effort_levels: supported_thinking_effort_levels(model).into(),
            supports_split_token_display: true,
            max_output_tokens: model.max_output_tokens,
            ..LanguageModel::new(
                LanguageModelId::from(model.name.clone()),
                LanguageModelName::from(
                    model
                        .display_name
                        .clone()
                        .unwrap_or_else(|| model.name.clone()),
                ),
                self.id.clone(),
                self.name.clone(),
                format!("openai/{}", model.name),
                model.max_tokens,
            )
        }
    }

    /// The current configuration of `model`, if this provider still offers it.
    fn config(
        &self,
        model: &LanguageModel,
        cx: &App,
    ) -> Result<AvailableModel, LanguageModelCompletionError> {
        self.available_models(cx)
            .into_iter()
            .find(|available| available.name == model.id.0.as_ref())
            .ok_or_else(|| unavailable_error(model))
    }

    fn stream_chat_completion(
        &self,
        request_limiter: &RateLimiter,
        request: open_ai::Request,
        session_id: String,
        cx: &AsyncApp,
    ) -> BoxFuture<
        'static,
        Result<
            futures::stream::BoxStream<
                'static,
                Result<ResponseStreamEvent, LanguageModelCompletionError>,
            >,
            LanguageModelCompletionError,
        >,
    > {
        let http_client = self.http_client.clone();

        let (api_key, api_url, extra_headers) = self.state.read_with(cx, |state, _cx| {
            let api_url = &state.settings.api_url;
            (
                state.api_key_state.key(api_url),
                state.settings.api_url.clone(),
                state.settings.custom_headers.clone(),
            )
        });

        let provider = self.name.clone();
        let http_client = command_code::http_client_for_session(
            http_client,
            provider.0.as_str(),
            &api_url,
            &session_id,
        );
        let future = request_limiter.stream(async move {
            let Some(api_key) = api_key else {
                return Err(LanguageModelCompletionError::NoApiKey { provider });
            };
            let request = stream_completion(
                http_client.as_ref(),
                provider.0.as_str(),
                &api_url,
                &api_key,
                request,
                &extra_headers,
            );
            let response = request.await?;
            Ok(response)
        });

        async move { Ok(future.await?.boxed()) }.boxed()
    }

    fn stream_response(
        &self,
        request_limiter: &RateLimiter,
        request: ResponseRequest,
        session_id: String,
        cx: &AsyncApp,
    ) -> BoxFuture<
        'static,
        Result<
            futures::stream::BoxStream<
                'static,
                Result<ResponsesStreamEvent, open_ai::RequestError>,
            >,
        >,
    > {
        let http_client = self.http_client.clone();

        let (api_key, api_url, extra_headers) = self.state.read_with(cx, |state, _cx| {
            let api_url = &state.settings.api_url;
            (
                state.api_key_state.key(api_url),
                state.settings.api_url.clone(),
                state.settings.custom_headers.clone(),
            )
        });

        let provider = self.name.clone();
        let http_client = command_code::http_client_for_session(
            http_client,
            provider.0.as_str(),
            &api_url,
            &session_id,
        );
        let future = request_limiter.stream(async move {
            let Some(api_key) = api_key else {
                return Err(LanguageModelCompletionError::NoApiKey { provider });
            };
            let request = stream_response(
                http_client.as_ref(),
                provider.0.as_str(),
                &api_url,
                &api_key,
                request,
                &extra_headers,
            );
            let response = request.await?;
            Ok(response)
        });

        async move { Ok(future.await?.boxed()) }.boxed()
    }
}

impl LanguageModelProviderState for OpenAiCompatibleLanguageModelProvider {
    type ObservableEntity = State;

    fn observable_entity(&self) -> Option<Entity<Self::ObservableEntity>> {
        Some(self.state.clone())
    }
}

impl LanguageModelProvider for OpenAiCompatibleLanguageModelProvider {
    fn id(&self) -> LanguageModelProviderId {
        self.id.clone()
    }

    fn name(&self) -> LanguageModelProviderName {
        self.name.clone()
    }

    fn icon(&self) -> IconOrSvg {
        IconOrSvg::Icon(IconName::AiOpenAiCompat)
    }

    fn default_model(&self, cx: &App) -> Option<LanguageModel> {
        self.available_models(cx)
            .first()
            .map(|model| self.language_model(model))
    }

    fn default_fast_model(&self, _cx: &App) -> Option<LanguageModel> {
        None
    }

    fn provided_models(&self, cx: &App) -> Vec<LanguageModel> {
        self.available_models(cx)
            .iter()
            .map(|model| self.language_model(model))
            .collect()
    }

    fn is_authenticated(&self, cx: &App) -> bool {
        self.state.read(cx).is_authenticated()
    }

    fn authenticate(&self, cx: &mut App) -> Task<Result<(), AuthenticateError>> {
        self.state.update(cx, |state, cx| state.authenticate(cx))
    }

    fn settings_view(&self, _cx: &mut App) -> Option<ProviderSettingsView> {
        let state = self.state.clone();
        Some(ProviderSettingsView::SubPage(SubPageProviderSettings::new(
            move |window, cx| {
                cx.new(|cx| {
                    ApiCompatibleProviderConfigurationView::new(
                        state.clone(),
                        "OpenAI",
                        API_KEY_PLACEHOLDER,
                        window,
                        cx,
                    )
                })
                .into()
            },
        )))
    }

    fn set_api_key(&self, api_key: Option<String>, cx: &mut App) -> Task<Result<()>> {
        self.state
            .update(cx, |state, cx| state.set_api_key(api_key, cx))
    }
}

impl LanguageModelClient for OpenAiCompatibleLanguageModelProvider {
    fn stream_completion(
        &self,
        model: &LanguageModel,
        mut request: LanguageModelRequest,
        cx: &AsyncApp,
    ) -> BoxFuture<'static, Result<LanguageModelCompletionStream, LanguageModelCompletionError>>
    {
        let config = match cx.update(|cx| self.config(model, cx)) {
            Ok(config) => config,
            Err(error) => return async move { Err(error) }.boxed(),
        };
        let request_limiter = self.request_limiters.for_model(&model.id);
        // `speed` can leak in from a parent thread's model; this provider never
        // supports fast mode, and arbitrary compatible endpoints reject `service_tier`.
        request.speed = None;
        let session_id = command_code::session_id_for_request(&request);

        if config.capabilities.chat_completions {
            let reasoning_effort = chat_completion_reasoning_effort(&request, &config);
            // Gateways like Command Code treat a missing `reasoning_effort` as
            // "reasoning on", so turning thinking off has to be spelled out.
            let off_reasoning_effort =
                chat_completion_off_reasoning_effort(reasoning_effort, &config);
            let mut request = match into_open_ai(
                request,
                &config.name,
                config.capabilities.parallel_tool_calls,
                config.capabilities.prompt_cache_key,
                config.max_output_tokens,
                chat_completion_max_tokens_parameter(&config),
                reasoning_effort,
                config.capabilities.interleaved_reasoning,
            ) {
                Ok(request) => request,
                Err(error) => return async move { Err(error.into()) }.boxed(),
            };
            request.reasoning_effort = off_reasoning_effort;
            let completions =
                self.stream_chat_completion(&request_limiter, request, session_id, cx);
            let executor = cx.background_executor().clone();
            async move {
                let mapper = ChatCompletionEventMapper::new();
                Ok(language_model::stream_in_background(
                    mapper.map_stream(completions.await?).boxed(),
                    executor,
                ))
            }
            .boxed()
        } else {
            disable_response_thinking_for_none_effort(&mut request, &config);
            let request = match into_open_ai_response(
                request,
                &config.name,
                config.capabilities.parallel_tool_calls,
                config.capabilities.prompt_cache_key,
                config.max_output_tokens,
                default_thinking_reasoning_effort(&config),
                supports_none_reasoning_effort(&config),
                &self.id,
            ) {
                Ok(request) => request,
                Err(error) => return async move { Err(error.into()) }.boxed(),
            };
            let completions = self.stream_response(&request_limiter, request, session_id, cx);
            let compaction_state_owner = self.id.clone();
            let executor = cx.background_executor().clone();
            async move {
                let mapper = OpenAiResponseEventMapper::new(compaction_state_owner);
                Ok(language_model::stream_in_background(
                    mapper.map_stream(completions.await?).boxed(),
                    executor,
                ))
            }
            .boxed()
        }
    }
}

#[derive(Deserialize)]
struct ModelListResponse {
    #[serde(default)]
    data: Vec<ModelListEntry>,
}

#[derive(Deserialize)]
struct ModelListEntry {
    id: String,
    #[serde(default, rename = "type")]
    r#type: Option<String>,
}

/// Fetches the provider's model catalog and reduces it to the identifiers we
/// do not already know about from settings. Runs off the foreground executor.
async fn discover_model_ids(
    client: Arc<dyn HttpClient>,
    api_url: String,
    api_key: Option<String>,
    extra_headers: CustomHeaders,
    known: HashSet<String>,
) -> Result<Vec<String>, LanguageModelCompletionError> {
    let uri = format!("{}/models", api_url.trim_end_matches('/'));
    let mut request_builder = HttpRequest::builder()
        .method(Method::GET)
        .uri(uri)
        .header("Accept", "application/json");
    if let Some(api_key) = api_key.as_deref().filter(|key| !key.is_empty()) {
        request_builder = request_builder.header("Authorization", format!("Bearer {api_key}"));
    }
    request_builder = request_builder.extra_headers(&extra_headers);

    let request = request_builder
        .body(AsyncBody::default())
        .map_err(|error| LanguageModelCompletionError::Other(anyhow::anyhow!(error)))?;
    let mut response = client
        .send(request)
        .await
        .map_err(|error| LanguageModelCompletionError::Other(anyhow::anyhow!(error)))?;

    if !response.status().is_success() {
        return Err(LanguageModelCompletionError::Other(anyhow::anyhow!(
            "model discovery failed with status {}",
            response.status()
        )));
    }

    let mut body = String::new();
    response
        .body_mut()
        .read_to_string(&mut body)
        .await
        .map_err(|error| LanguageModelCompletionError::Other(anyhow::anyhow!(error)))?;

    let response: ModelListResponse = serde_json::from_str(&body)
        .map_err(|error| LanguageModelCompletionError::Other(anyhow::anyhow!(error)))?;

    Ok(response
        .data
        .into_iter()
        .filter(|model| {
            model
                .r#type
                .as_deref()
                .is_none_or(|model_type| model_type == "language")
        })
        .map(|model| model.id)
        .filter(|id| !known.contains(id))
        .collect())
}

/// Turns discovered model identifiers into usable models. Context windows are
/// unknown here, so the caller supplies a default that is derived from the
/// configured models.
fn discovered_models(ids: Vec<String>, default_max_tokens: u64) -> Vec<AvailableModel> {
    ids.into_iter()
        .map(|id| AvailableModel {
            display_name: Some(id.clone()),
            name: id,
            max_tokens: default_max_tokens,
            max_output_tokens: None,
            max_completion_tokens: None,
            reasoning_effort: None,
            reasoning_effort_off: None,
            capabilities: Default::default(),
        })
        .collect()
}

/// Fetches the provider's catalog and returns the models not already known to
/// settings. Called from `fetch_models` off the foreground executor.
async fn fetch_discovered_models(
    client: Arc<dyn HttpClient>,
    api_url: String,
    api_key: Option<String>,
    extra_headers: CustomHeaders,
    known: HashSet<String>,
    default_max_tokens: u64,
) -> Result<Vec<AvailableModel>, LanguageModelCompletionError> {
    let ids = discover_model_ids(client, api_url, api_key, extra_headers, known).await?;
    Ok(discovered_models(ids, default_max_tokens))
}

fn default_thinking_reasoning_effort(model: &AvailableModel) -> Option<open_ai::ReasoningEffort> {
    model
        .reasoning_effort
        .filter(|effort| *effort != open_ai::ReasoningEffort::None)
}

fn supported_thinking_effort_levels(model: &AvailableModel) -> Vec<LanguageModelEffortLevel> {
    let Some(default_effort) = default_thinking_reasoning_effort(model) else {
        return Vec::new();
    };

    open_ai::ReasoningEffort::OPENAI_COMPATIBLE_SELECTABLE
        .into_iter()
        .map(|effort| LanguageModelEffortLevel {
            name: effort.label().into(),
            value: effort.value().into(),
            is_default: effort == default_effort,
            supports_disabling_thinking: None,
        })
        .collect()
}

fn selected_thinking_reasoning_effort(
    request: &LanguageModelRequest,
    model: &AvailableModel,
) -> Option<open_ai::ReasoningEffort> {
    let effort = request
        .thinking_effort
        .as_deref()
        .and_then(|effort| effort.parse::<open_ai::ReasoningEffort>().ok())
        .filter(|effort| *effort != open_ai::ReasoningEffort::None)?;
    // A thread can carry an effort that this endpoint does not accept (for
    // example `minimal`, persisted before the model was switched). Sending it
    // fails the whole request, so fall back to the configured default instead.
    if supported_thinking_effort_levels(model)
        .iter()
        .any(|level| level.value == effort.value())
    {
        Some(effort)
    } else {
        log::debug!(
            "Ignoring unsupported reasoning effort {effort:?} for OpenAI-compatible model {}",
            model.name
        );
        None
    }
}

fn chat_completion_max_tokens_parameter(
    model: &AvailableModel,
) -> crate::provider::open_ai::ChatCompletionMaxTokensParameter {
    if model.capabilities.max_tokens_parameter {
        crate::provider::open_ai::ChatCompletionMaxTokensParameter::MaxTokens
    } else {
        crate::provider::open_ai::ChatCompletionMaxTokensParameter::MaxCompletionTokens
    }
}

fn supports_none_reasoning_effort(model: &AvailableModel) -> bool {
    model.reasoning_effort.is_some()
}

fn chat_completion_reasoning_effort(
    request: &LanguageModelRequest,
    model: &AvailableModel,
) -> Option<open_ai::ReasoningEffort> {
    if model.reasoning_effort == Some(open_ai::ReasoningEffort::None) {
        return None;
    }

    // An explicit `Off` in the effort picker means the same as switching the
    // toggle off; without this it would fall through to the default effort and
    // quietly turn thinking back on.
    if !request.thinking_allowed || thinking_explicitly_off(request) {
        None
    } else {
        selected_thinking_reasoning_effort(request, model)
            .or_else(|| default_thinking_reasoning_effort(model))
    }
}

fn thinking_explicitly_off(request: &LanguageModelRequest) -> bool {
    request
        .thinking_effort
        .as_deref()
        .and_then(|effort| effort.parse::<open_ai::ReasoningEffort>().ok())
        == Some(open_ai::ReasoningEffort::None)
}

/// Literal to send when thinking is off and the endpoint has no `none` level.
/// Without an explicit value such gateways keep reasoning enabled.
fn chat_completion_off_reasoning_effort(
    reasoning_effort: Option<open_ai::ReasoningEffort>,
    model: &AvailableModel,
) -> Option<String> {
    if reasoning_effort.is_some() || default_thinking_reasoning_effort(model).is_none() {
        return None;
    }
    model.reasoning_effort_off.clone()
}

fn disable_response_thinking_for_none_effort(
    request: &mut LanguageModelRequest,
    model: &AvailableModel,
) {
    if model.reasoning_effort == Some(open_ai::ReasoningEffort::None) {
        request.thinking_allowed = false;
        request.thinking_effort = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use serde_json::json;

    fn available_model(reasoning_effort: Option<open_ai::ReasoningEffort>) -> AvailableModel {
        AvailableModel {
            name: "custom-model".to_string(),
            display_name: None,
            max_tokens: 128_000,
            max_output_tokens: None,
            max_completion_tokens: None,
            reasoning_effort,
            reasoning_effort_off: None,
            capabilities: ModelCapabilities {
                chat_completions: false,
                ..Default::default()
            },
        }
    }

    #[test]
    fn configured_reasoning_effort_supports_thinking() {
        assert_eq!(
            default_thinking_reasoning_effort(&available_model(Some(
                open_ai::ReasoningEffort::High
            ))),
            Some(open_ai::ReasoningEffort::High)
        );
    }

    #[test]
    fn missing_or_none_reasoning_effort_does_not_support_thinking() {
        assert_eq!(
            default_thinking_reasoning_effort(&available_model(None)),
            None
        );
        assert_eq!(
            default_thinking_reasoning_effort(&available_model(Some(
                open_ai::ReasoningEffort::None
            ))),
            None
        );
    }

    #[test]
    fn supported_thinking_effort_levels_use_configured_effort_as_default() {
        let effort_levels = supported_thinking_effort_levels(&available_model(Some(
            open_ai::ReasoningEffort::High,
        )));
        let values = effort_levels
            .iter()
            .map(|level| level.value.as_ref())
            .collect::<Vec<_>>();

        assert_eq!(values, ["none", "low", "medium", "high", "xhigh", "max"]);
        assert_eq!(
            effort_levels
                .iter()
                .find(|level| level.is_default)
                .map(|level| level.value.as_ref()),
            Some("high")
        );
    }

    #[test]
    fn supported_thinking_effort_levels_hide_missing_or_none_effort() {
        assert!(supported_thinking_effort_levels(&available_model(None)).is_empty());
        assert!(
            supported_thinking_effort_levels(&available_model(Some(
                open_ai::ReasoningEffort::None
            )))
            .is_empty()
        );
    }

    #[test]
    fn unsupported_requested_effort_falls_back_instead_of_being_sent() {
        // A thread persisted `minimal` before the model was switched to a
        // gateway that rejects it; sending it would fail the whole request.
        let model = available_model(Some(open_ai::ReasoningEffort::Medium));
        let request = LanguageModelRequest {
            thinking_allowed: true,
            thinking_effort: Some("minimal".to_string()),
            ..Default::default()
        };

        assert_eq!(selected_thinking_reasoning_effort(&request, &model), None);
    }

    #[test]
    fn supported_requested_effort_is_sent_verbatim() {
        let model = available_model(Some(open_ai::ReasoningEffort::Medium));
        let request = LanguageModelRequest {
            thinking_allowed: true,
            thinking_effort: Some("xhigh".to_string()),
            ..Default::default()
        };

        assert_eq!(
            selected_thinking_reasoning_effort(&request, &model),
            Some(open_ai::ReasoningEffort::XHigh)
        );
    }

    #[test]
    fn chat_completion_reasoning_effort_honors_request_and_configured_effort() {
        let model = available_model(Some(open_ai::ReasoningEffort::Medium));
        let mut request = LanguageModelRequest {
            thinking_allowed: true,
            ..Default::default()
        };

        assert_eq!(
            chat_completion_reasoning_effort(&request, &model),
            Some(open_ai::ReasoningEffort::Medium)
        );

        request.thinking_effort = Some("high".to_string());
        assert_eq!(
            chat_completion_reasoning_effort(&request, &model),
            Some(open_ai::ReasoningEffort::High)
        );

        request.thinking_effort = Some("not-supported".to_string());
        assert_eq!(
            chat_completion_reasoning_effort(&request, &model),
            Some(open_ai::ReasoningEffort::Medium)
        );

        request.thinking_allowed = false;
        assert_eq!(chat_completion_reasoning_effort(&request, &model), None);
    }

    #[test]
    fn chat_completion_reasoning_effort_omits_missing_effort() {
        let model = available_model(None);
        let request = LanguageModelRequest {
            thinking_allowed: false,
            ..Default::default()
        };

        assert_eq!(chat_completion_reasoning_effort(&request, &model), None);
    }

    #[test]
    fn chat_completion_reasoning_effort_preserves_explicit_none() {
        let model = available_model(Some(open_ai::ReasoningEffort::None));
        let request = LanguageModelRequest {
            thinking_allowed: true,
            thinking_effort: Some("high".to_string()),
            ..Default::default()
        };

        assert_eq!(chat_completion_reasoning_effort(&request, &model), None);
    }

    #[test]
    fn chat_completion_reasoning_effort_treats_explicit_off_as_disabled() {
        let model = available_model(Some(open_ai::ReasoningEffort::Medium));
        let request = LanguageModelRequest {
            thinking_allowed: true,
            thinking_effort: Some("none".to_string()),
            ..Default::default()
        };

        assert_eq!(chat_completion_reasoning_effort(&request, &model), None);
        assert_eq!(
            chat_completion_off_reasoning_effort(
                None,
                &available_model(Some(open_ai::ReasoningEffort::Medium))
            ),
            None,
            "without a configured literal the parameter stays omitted"
        );
    }

    #[test]
    fn chat_completion_sends_configured_off_literal_only_when_disabled() {
        let mut model = available_model(Some(open_ai::ReasoningEffort::Medium));
        model.reasoning_effort_off = Some("off".to_string());

        assert_eq!(
            chat_completion_off_reasoning_effort(None, &model),
            Some("off".to_string())
        );
        assert_eq!(
            chat_completion_off_reasoning_effort(Some(open_ai::ReasoningEffort::High), &model),
            None,
            "an enabled effort must not be overridden by the off literal"
        );

        let mut plain = available_model(None);
        plain.reasoning_effort_off = Some("off".to_string());
        assert_eq!(
            chat_completion_off_reasoning_effort(None, &plain),
            None,
            "models without thinking never receive an off literal"
        );
    }

    #[test]
    fn chat_completion_max_tokens_parameter_defaults_to_max_completion_tokens() {
        let model = available_model(Some(open_ai::ReasoningEffort::Medium));

        assert_eq!(
            chat_completion_max_tokens_parameter(&model),
            crate::provider::open_ai::ChatCompletionMaxTokensParameter::MaxCompletionTokens
        );
    }

    #[test]
    fn chat_completion_max_tokens_parameter_uses_max_tokens_when_configured() {
        let mut model = available_model(Some(open_ai::ReasoningEffort::Medium));
        model.capabilities.max_tokens_parameter = true;

        assert_eq!(
            chat_completion_max_tokens_parameter(&model),
            crate::provider::open_ai::ChatCompletionMaxTokensParameter::MaxTokens
        );
    }

    #[test]
    fn response_request_includes_reasoning_when_effort_is_configured() {
        let model = available_model(Some(open_ai::ReasoningEffort::High));
        let request = LanguageModelRequest {
            thinking_allowed: true,
            ..Default::default()
        };

        let request = into_open_ai_response(
            request,
            &model.name,
            model.capabilities.parallel_tool_calls,
            model.capabilities.prompt_cache_key,
            model.max_output_tokens,
            default_thinking_reasoning_effort(&model),
            supports_none_reasoning_effort(&model),
            &LanguageModelProviderId::new("test-compatible-provider"),
        )
        .unwrap();
        let serialized = serde_json::to_value(request).unwrap();

        assert_eq!(
            serialized["reasoning"],
            json!({ "effort": "high", "summary": "auto" })
        );
        assert_eq!(
            serialized["include"],
            json!(["reasoning.encrypted_content"])
        );
    }

    #[test]
    fn response_request_omits_reasoning_when_effort_is_missing() {
        let model = available_model(None);
        let request = LanguageModelRequest {
            thinking_allowed: true,
            ..Default::default()
        };

        let request = into_open_ai_response(
            request,
            &model.name,
            model.capabilities.parallel_tool_calls,
            model.capabilities.prompt_cache_key,
            model.max_output_tokens,
            default_thinking_reasoning_effort(&model),
            supports_none_reasoning_effort(&model),
            &LanguageModelProviderId::new("test-compatible-provider"),
        )
        .unwrap();
        let serialized = serde_json::to_value(request).unwrap();

        assert_eq!(serialized.get("reasoning"), None);
        assert_eq!(serialized.get("include"), None);
    }

    #[test]
    fn chat_completion_request_includes_selected_reasoning_effort() {
        let mut model = available_model(Some(open_ai::ReasoningEffort::Medium));
        model.capabilities.chat_completions = true;
        let request = LanguageModelRequest {
            thinking_allowed: true,
            thinking_effort: Some("high".to_string()),
            ..Default::default()
        };
        let reasoning_effort = chat_completion_reasoning_effort(&request, &model);

        let request = into_open_ai(
            request,
            &model.name,
            model.capabilities.parallel_tool_calls,
            model.capabilities.prompt_cache_key,
            model.max_output_tokens,
            chat_completion_max_tokens_parameter(&model),
            reasoning_effort,
            model.capabilities.interleaved_reasoning,
        )
        .unwrap();
        let serialized = serde_json::to_value(request).unwrap();

        assert_eq!(serialized["reasoning_effort"], json!("high"));
    }

    #[test]
    fn configured_reasoning_effort_supports_none_reasoning_effort() {
        assert!(supports_none_reasoning_effort(&available_model(Some(
            open_ai::ReasoningEffort::Medium
        ))));
        assert!(supports_none_reasoning_effort(&available_model(Some(
            open_ai::ReasoningEffort::None
        ))));
        assert!(!supports_none_reasoning_effort(&available_model(None)));
    }

    #[test]
    fn response_thinking_effort_preserves_explicit_none() {
        let model = available_model(Some(open_ai::ReasoningEffort::None));
        let mut request = LanguageModelRequest {
            thinking_allowed: true,
            thinking_effort: Some("high".to_string()),
            ..Default::default()
        };

        disable_response_thinking_for_none_effort(&mut request, &model);
        assert!(!request.thinking_allowed);
        assert_eq!(request.thinking_effort, None);
    }
}
