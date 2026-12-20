use std::io;
use std::path::{Path, PathBuf};

use super::ConfigError;
use super::env::{EnvironmentReader, ProcessEnvironment, read_required_secret};
use super::file::{
    AiBackendFileConfig, AiFileConfig, DatadogConnectionFileConfig, FileConfig,
    SlackAuthorizationFileConfig, SlackChannelFileConfig, SlackFileConfig, parse_file_config,
};
use super::github_connection::{GitHubConnectionReference, resolve_github_connection};
use super::model::{
    AnthropicLlmConfig, AppConfig, BedrockAwsConfig, BedrockLlmConfig, BedrockMantleAuthConfig,
    BedrockMantleLlmConfig, DatadogAuthConfig, EsaConfig, GitHubConfig, JiraConfig,
    JudgeProviderConfig, LlmConfig, LlmProviderConfig, OpenAiLlmConfig, OtlpTracingConfig,
    SlackAuthorizationActors, SlackAuthorizationConfig, SlackCanvasMemoryConfig,
    SlackChannelConfig, SlackConnectionMode, VertexAiLlmConfig, WebSearchProviderConfig,
};
use super::named_connector::{NamedSelection, select_named};
use super::objective_loader::{resolve_objectives, resolve_work_state};
use crate::config::SecretString;
use reili_adapters::outbound::agents::BedrockMantleModelFamily;
use reili_core::messaging::slack::SlackChannelNamePattern;
use reili_core::tool_selection::{ToolNamePattern, ToolSelection};

const DEFAULT_WORKER_CONCURRENCY: u32 = 8;
const DEFAULT_JOB_MAX_RETRY: u32 = 2;
const DEFAULT_JOB_BACKOFF_MS: u64 = 1_000;
const SUPPORTED_CONFIG_VERSION: u32 = 1;
const DEFAULT_OPENAI_API_KEY_ENV: &str = "LLM_OPENAI_API_KEY";
const DEFAULT_ANTHROPIC_API_KEY_ENV: &str = "LLM_ANTHROPIC_API_KEY";
const DEFAULT_DATADOG_API_KEY_ENV: &str = "DATADOG_API_KEY";
const DEFAULT_DATADOG_APP_KEY_ENV: &str = "DATADOG_APP_KEY";
const DEFAULT_OPENAI_REASONING_EFFORT: &str = "medium";
const DEFAULT_OTEL_SERVICE_NAME: &str = "reili";

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ConfigLoadOptions {
    pub explicit_path: Option<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ConfigSource {
    ExplicitPath(PathBuf),
    CurrentDir(PathBuf),
}

trait ConfigFileAccess {
    fn current_dir(&self) -> Result<PathBuf, io::Error>;
    fn read_to_string(&self, path: &Path) -> Result<String, io::Error>;
}

struct StdConfigFileAccess;

impl ConfigFileAccess for StdConfigFileAccess {
    fn current_dir(&self) -> Result<PathBuf, io::Error> {
        std::env::current_dir()
    }

    fn read_to_string(&self, path: &Path) -> Result<String, io::Error> {
        std::fs::read_to_string(path)
    }
}

pub fn load_app_config(options: &ConfigLoadOptions) -> Result<AppConfig, ConfigError> {
    load_app_config_with(options, &ProcessEnvironment, &StdConfigFileAccess)
}

fn load_app_config_with(
    options: &ConfigLoadOptions,
    env: &dyn EnvironmentReader,
    access: &dyn ConfigFileAccess,
) -> Result<AppConfig, ConfigError> {
    let source = select_config_source(options, access)?;
    let file_config = load_file_config(&source, access)?;
    resolve_app_config(file_config, env)
}

fn select_config_source(
    options: &ConfigLoadOptions,
    access: &dyn ConfigFileAccess,
) -> Result<ConfigSource, ConfigError> {
    if let Some(path) = options.explicit_path.clone() {
        return Ok(ConfigSource::ExplicitPath(path));
    }

    let current_dir = access
        .current_dir()
        .map_err(|source| ConfigError::CurrentDir { source })?;
    Ok(ConfigSource::CurrentDir(current_dir.join("reili.toml")))
}

fn load_file_config(
    source: &ConfigSource,
    access: &dyn ConfigFileAccess,
) -> Result<FileConfig, ConfigError> {
    match source {
        ConfigSource::ExplicitPath(path) | ConfigSource::CurrentDir(path) => {
            let contents = access
                .read_to_string(path)
                .map_err(|source| ConfigError::ReadFile {
                    path: path.clone(),
                    source,
                })?;
            parse_file_config(path, &contents)
        }
    }
}

fn resolve_app_config(
    file_config: FileConfig,
    env: &dyn EnvironmentReader,
) -> Result<AppConfig, ConfigError> {
    validate_version(file_config.version)?;

    let slack_bot_token = read_required_secret(
        env,
        &file_config.channel.slack.auth.bot_token_env,
        "channel.slack.auth.bot_token_env",
    )?;
    let slack_resolution = resolve_slack_connection_mode(&file_config.channel.slack, env)?;
    let slack_authorization =
        resolve_slack_authorization(file_config.channel.slack.authorization.as_ref());
    let slack_channels = resolve_slack_channels(&file_config.channel.slack.channels)?;
    let (llm_provider, lead_id, lead_field) = resolve_llm_provider(&file_config.ai, env)?;
    let judge_llm = if slack_channels.iter().any(|channel| channel.auto_response) {
        Some(resolve_judge_llm_provider(&file_config.ai, env)?)
    } else {
        None
    };
    let web_search_llm =
        resolve_web_search_llm_provider(&file_config.ai, lead_id, lead_field, env)?;
    let datadog = resolve_datadog_config(&file_config, env)?;
    let github = resolve_github_config(&file_config, env)?;
    let esa = resolve_esa_config(&file_config, env)?;
    let jira = resolve_jira_config(&file_config, env)?;
    let memory = resolve_memory_config(&file_config);
    let otlp_tracing = resolve_otlp_tracing_config(&file_config);
    let objectives = resolve_objectives(&file_config)?;
    let work_state = resolve_work_state(&file_config, env, &objectives)?;

    Ok(AppConfig {
        slack_bot_token,
        slack_signing_secret: slack_resolution.signing_secret,
        slack_connection_mode: slack_resolution.connection_mode,
        slack_authorization,
        slack_channels,
        port: file_config.server.port,
        worker_concurrency: DEFAULT_WORKER_CONCURRENCY,
        job_max_retry: DEFAULT_JOB_MAX_RETRY,
        job_backoff_ms: DEFAULT_JOB_BACKOFF_MS,
        datadog_auth: datadog.auth,
        datadog_site: datadog.site,
        datadog_tools: datadog.tools,
        llm: LlmConfig {
            provider: llm_provider,
        },
        judge_llm,
        web_search_llm,
        github,
        esa,
        jira,
        memory,
        language: file_config.conversation.language,
        additional_system_prompt: optional_trimmed(
            file_config.conversation.additional_system_prompt.as_deref(),
        ),
        otlp_tracing,
        objectives,
        work_state,
    })
}

fn validate_version(version: u32) -> Result<(), ConfigError> {
    if version == SUPPORTED_CONFIG_VERSION {
        return Ok(());
    }

    Err(ConfigError::UnsupportedVersion { found: version })
}

struct ResolvedSlackConfig {
    connection_mode: SlackConnectionMode,
    signing_secret: Option<SecretString>,
}

fn resolve_slack_connection_mode(
    slack: &SlackFileConfig,
    env: &dyn EnvironmentReader,
) -> Result<ResolvedSlackConfig, ConfigError> {
    if slack.socket_mode {
        let app_token = read_required_secret(
            env,
            &slack.socket.app_token_env,
            "channel.slack.socket.app_token_env",
        )?;
        if !app_token.expose().starts_with("xapp-") {
            return Err(ConfigError::InvalidValue {
                field: "channel.slack.socket.app_token_env".to_string(),
                message: "must resolve to a Slack App-Level Token starting with `xapp-`"
                    .to_string(),
            });
        }

        Ok(ResolvedSlackConfig {
            connection_mode: SlackConnectionMode::SocketMode { app_token },
            signing_secret: None,
        })
    } else {
        let signing_secret = read_required_secret(
            env,
            &slack.http.signing_secret_env,
            "channel.slack.http.signing_secret_env",
        )?;

        Ok(ResolvedSlackConfig {
            connection_mode: SlackConnectionMode::Http,
            signing_secret: Some(signing_secret),
        })
    }
}

fn resolve_slack_authorization(
    authorization: Option<&SlackAuthorizationFileConfig>,
) -> Option<SlackAuthorizationConfig> {
    // `[channel.slack.authorization]` only carries actor conditions; channel conditions live in
    // `[[channel.slack.channels]]`.
    let actors = authorization?.actors.as_ref();
    let user_ids = actors.and_then(|a| a.user_ids.clone());
    let user_group_ids = actors.and_then(|a| a.user_group_ids.clone());
    let allow_bot = actors.is_some_and(|a| a.allow_bot);

    Some(SlackAuthorizationConfig {
        actors: if user_ids.is_some() || user_group_ids.is_some() || allow_bot {
            Some(SlackAuthorizationActors {
                user_ids,
                user_group_ids,
                allow_bot,
            })
        } else {
            None
        },
    })
}

fn resolve_slack_channels(
    channels: &[SlackChannelFileConfig],
) -> Result<Vec<SlackChannelConfig>, ConfigError> {
    channels
        .iter()
        .enumerate()
        .map(|(index, channel)| {
            let field = format!("channel.slack.channels[{index}]");
            if !channel.mention && !channel.auto_response {
                return Err(ConfigError::InvalidValue {
                    field,
                    message: "entry disables both `mention` and `auto_response`; remove it or enable at least one".to_string(),
                });
            }
            Ok(SlackChannelConfig {
                names: channel
                    .names
                    .iter()
                    .cloned()
                    .map(SlackChannelNamePattern::new)
                    .collect(),
                mention: channel.mention,
                auto_response: channel.auto_response,
                auto_response_policy: channel.auto_response_policy.clone(),
            })
        })
        .collect()
}

/// Resolve the lead/sub-agent provider pair. Also returns the lead backend id
/// and the config field that named it, so callers that fall back to the lead
/// backend (e.g. web search) can attribute errors to the right field.
fn resolve_llm_provider<'a>(
    ai: &'a AiFileConfig,
    env: &dyn EnvironmentReader,
) -> Result<(LlmProviderConfig, &'a str, &'static str), ConfigError> {
    let (lead_id, lead_field) = select_backend_id(
        ai.lead_backend.as_deref(),
        &ai.default_backend,
        "ai.lead_backend",
    );
    let (sub_id, sub_field) = select_backend_id(
        ai.sub_agent_backend.as_deref(),
        &ai.default_backend,
        "ai.sub_agent_backend",
    );

    let lead_backend = lookup_backend(ai, lead_id, lead_field)?;
    let sub_backend = lookup_backend(ai, sub_id, sub_field)?;

    let lead_provider = backend_provider_name(lead_backend);
    let sub_provider = backend_provider_name(sub_backend);
    if lead_provider != sub_provider {
        return Err(ConfigError::InvalidValue {
            field: sub_field.to_string(),
            message: format!(
                "backend `{sub_id}` uses provider `{sub_provider}`, but the lead backend `{lead_id}` uses provider `{lead_provider}`; the lead and sub-agent must share the same provider"
            ),
        });
    }

    let sub_agent_model = backend_model(sub_backend).to_string();
    let backend_field_prefix = format!("ai.backends.{lead_id}");

    let provider = match lead_backend {
        AiBackendFileConfig::OpenAi {
            model,
            api_key_env,
            reasoning_effort,
        } => resolve_openai_backend(ResolveOpenAiBackendInput {
            model,
            sub_agent_model,
            api_key_env: api_key_env.as_deref(),
            reasoning_effort: reasoning_effort.as_deref(),
            env,
            prefix: &backend_field_prefix,
        }),
        AiBackendFileConfig::Anthropic { model, api_key_env } => {
            Ok(LlmProviderConfig::Anthropic(AnthropicLlmConfig {
                api_key: resolve_anthropic_api_key(
                    env,
                    api_key_env.as_deref(),
                    &backend_field_prefix,
                )?,
                model: model.to_string(),
                sub_agent_model,
            }))
        }
        AiBackendFileConfig::Bedrock {
            model_id,
            aws_profile,
            aws_region,
            aws_assume_role_arn,
        } => {
            let sub_agent_aws = bedrock_backend_aws_config(sub_backend).unwrap_or_default();
            Ok(LlmProviderConfig::Bedrock(BedrockLlmConfig {
                model_id: model_id.to_string(),
                sub_agent_model_id: sub_agent_model,
                aws: BedrockAwsConfig {
                    profile: optional_trimmed(aws_profile.as_deref()),
                    region: optional_trimmed(aws_region.as_deref()),
                    assume_role_arn: optional_trimmed(aws_assume_role_arn.as_deref()),
                },
                sub_agent_aws,
            }))
        }
        AiBackendFileConfig::BedrockMantle {
            model_id,
            aws_region,
            api_key_env,
            aws_profile,
            aws_assume_role_arn,
        } => {
            let AiBackendFileConfig::BedrockMantle {
                aws_region: sub_aws_region,
                api_key_env: sub_api_key_env,
                aws_profile: sub_aws_profile,
                aws_assume_role_arn: sub_aws_assume_role_arn,
                ..
            } = sub_backend
            else {
                unreachable!(
                    "sub-agent backend provider already verified to match the lead backend's provider"
                )
            };

            Ok(LlmProviderConfig::BedrockMantle(BedrockMantleLlmConfig {
                model_id: model_id.to_string(),
                sub_agent_model_id: sub_agent_model,
                region: aws_region.to_string(),
                auth: resolve_bedrock_mantle_auth(
                    api_key_env.as_deref(),
                    aws_profile.as_deref(),
                    aws_assume_role_arn.as_deref(),
                    env,
                    &backend_field_prefix,
                )?,
                sub_agent_region: sub_aws_region.to_string(),
                sub_agent_auth: resolve_bedrock_mantle_auth(
                    sub_api_key_env.as_deref(),
                    sub_aws_profile.as_deref(),
                    sub_aws_assume_role_arn.as_deref(),
                    env,
                    &format!("ai.backends.{sub_id}"),
                )?,
            }))
        }
        AiBackendFileConfig::VertexAi {
            project_id,
            location,
            model_id,
        } => Ok(LlmProviderConfig::VertexAi(VertexAiLlmConfig {
            project_id: project_id.to_string(),
            location: location.to_string(),
            model_id: model_id.to_string(),
            sub_agent_model_id: sub_agent_model,
        })),
    }?;

    Ok((provider, lead_id, lead_field))
}

/// Resolves the `search_web` backend, falling back to the lead backend when
/// `ai.web_search_backend` is unset. The one exception: falling back to a lead that is an
/// openai/xai-family `bedrock_mantle` backend resolves to `Ok(None)` instead of an error, since
/// that lead already searches the web natively (see `bedrock_mantle_backend`) — an explicit
/// `ai.web_search_backend` override still has to name a supported provider.
fn resolve_web_search_llm_provider(
    ai: &AiFileConfig,
    lead_id: &str,
    lead_field: &'static str,
    env: &dyn EnvironmentReader,
) -> Result<Option<WebSearchProviderConfig>, ConfigError> {
    let falls_back_to_lead = ai.web_search_backend.is_none();
    let (web_search_id, web_search_field) = match ai.web_search_backend.as_deref() {
        Some(id) => (id, "ai.web_search_backend"),
        None => (lead_id, lead_field),
    };
    let web_search_backend = lookup_backend(ai, web_search_id, web_search_field)?;
    let prefix = format!("ai.backends.{web_search_id}");

    match web_search_backend {
        AiBackendFileConfig::OpenAi { api_key_env, .. } => {
            Ok(Some(WebSearchProviderConfig::OpenAi {
                api_key: resolve_openai_api_key(env, api_key_env.as_deref(), &prefix)?,
            }))
        }
        AiBackendFileConfig::Anthropic { model, api_key_env } => {
            Ok(Some(WebSearchProviderConfig::Anthropic {
                api_key: resolve_anthropic_api_key(env, api_key_env.as_deref(), &prefix)?,
                model: model.to_string(),
            }))
        }
        AiBackendFileConfig::BedrockMantle { model_id, .. }
            if falls_back_to_lead
                && matches!(
                    BedrockMantleModelFamily::from_model_id(model_id),
                    Ok(BedrockMantleModelFamily::OpenAiCompatible)
                ) =>
        {
            Ok(None)
        }
        AiBackendFileConfig::Bedrock { .. }
        | AiBackendFileConfig::BedrockMantle { .. }
        | AiBackendFileConfig::VertexAi { .. } => Err(ConfigError::InvalidValue {
            field: web_search_field.to_string(),
            message: format!(
                "backend `{web_search_id}` uses provider `{}`, but web search only supports `openai` and `anthropic`; point `ai.web_search_backend` at an openai or anthropic backend",
                backend_provider_name(web_search_backend)
            ),
        }),
    }
}

/// Resolve the backend used by the auto-response judge. The judge is a
/// single-shot call independent of the lead/sub-agent pair, so it may use a
/// different provider than the task runner and carries no sub-agent model.
fn resolve_judge_llm_provider(
    ai: &AiFileConfig,
    env: &dyn EnvironmentReader,
) -> Result<JudgeProviderConfig, ConfigError> {
    let (judge_id, judge_field) = select_backend_id(
        ai.judge_backend.as_deref(),
        &ai.default_backend,
        "ai.judge_backend",
    );
    let judge_backend = lookup_backend(ai, judge_id, judge_field)?;
    let prefix = format!("ai.backends.{judge_id}");

    match judge_backend {
        AiBackendFileConfig::OpenAi {
            model, api_key_env, ..
        } => Ok(JudgeProviderConfig::OpenAi {
            api_key: resolve_openai_api_key(env, api_key_env.as_deref(), &prefix)?,
            model: model.to_string(),
        }),
        AiBackendFileConfig::Anthropic { model, api_key_env } => {
            Ok(JudgeProviderConfig::Anthropic {
                api_key: resolve_anthropic_api_key(env, api_key_env.as_deref(), &prefix)?,
                model: model.to_string(),
            })
        }
        AiBackendFileConfig::Bedrock {
            model_id,
            aws_profile,
            aws_region,
            aws_assume_role_arn,
        } => Ok(JudgeProviderConfig::Bedrock {
            model_id: model_id.to_string(),
            aws: BedrockAwsConfig {
                profile: optional_trimmed(aws_profile.as_deref()),
                region: optional_trimmed(aws_region.as_deref()),
                assume_role_arn: optional_trimmed(aws_assume_role_arn.as_deref()),
            },
        }),
        AiBackendFileConfig::BedrockMantle {
            model_id,
            aws_region,
            api_key_env,
            aws_profile,
            aws_assume_role_arn,
        } => Ok(JudgeProviderConfig::BedrockMantle {
            model_id: model_id.to_string(),
            region: aws_region.to_string(),
            auth: resolve_bedrock_mantle_auth(
                api_key_env.as_deref(),
                aws_profile.as_deref(),
                aws_assume_role_arn.as_deref(),
                env,
                &prefix,
            )?,
        }),
        AiBackendFileConfig::VertexAi {
            project_id,
            location,
            model_id,
        } => Ok(JudgeProviderConfig::VertexAi {
            project_id: project_id.to_string(),
            location: location.to_string(),
            model_id: model_id.to_string(),
        }),
    }
}

/// Read an OpenAI backend's API key, falling back to the default env var.
fn resolve_openai_api_key(
    env: &dyn EnvironmentReader,
    api_key_env: Option<&str>,
    prefix: &str,
) -> Result<SecretString, ConfigError> {
    read_required_secret(
        env,
        api_key_env.unwrap_or(DEFAULT_OPENAI_API_KEY_ENV),
        &format!("{prefix}.api_key_env"),
    )
}

/// Read an Anthropic backend's API key, falling back to the default env var.
fn resolve_anthropic_api_key(
    env: &dyn EnvironmentReader,
    api_key_env: Option<&str>,
    prefix: &str,
) -> Result<SecretString, ConfigError> {
    read_required_secret(
        env,
        api_key_env.unwrap_or(DEFAULT_ANTHROPIC_API_KEY_ENV),
        &format!("{prefix}.api_key_env"),
    )
}

/// Pick the backend id for an agent role, falling back to `default_backend`.
///
/// Returns the resolved id alongside the config field that named it, so error
/// messages point at the field the operator actually set.
fn select_backend_id<'a>(
    override_id: Option<&'a str>,
    default_backend: &'a str,
    override_field: &'static str,
) -> (&'a str, &'static str) {
    match override_id {
        Some(id) => (id, override_field),
        None => (default_backend, "ai.default_backend"),
    }
}

fn lookup_backend<'a>(
    ai: &'a AiFileConfig,
    backend_id: &str,
    field: &str,
) -> Result<&'a AiBackendFileConfig, ConfigError> {
    ai.backends
        .get(backend_id)
        .ok_or_else(|| ConfigError::InvalidValue {
            field: field.to_string(),
            message: format!(
                "references unknown backend `{backend_id}`; expected one of [{}]",
                ai.backends.keys().cloned().collect::<Vec<_>>().join(", ")
            ),
        })
}

fn backend_provider_name(backend: &AiBackendFileConfig) -> &'static str {
    match backend {
        AiBackendFileConfig::OpenAi { .. } => "openai",
        AiBackendFileConfig::Anthropic { .. } => "anthropic",
        AiBackendFileConfig::Bedrock { .. } => "bedrock",
        AiBackendFileConfig::BedrockMantle { .. } => "bedrock_mantle",
        AiBackendFileConfig::VertexAi { .. } => "vertexai",
    }
}

fn backend_model(backend: &AiBackendFileConfig) -> &str {
    match backend {
        AiBackendFileConfig::OpenAi { model, .. }
        | AiBackendFileConfig::Anthropic { model, .. } => model,
        AiBackendFileConfig::Bedrock { model_id, .. }
        | AiBackendFileConfig::BedrockMantle { model_id, .. }
        | AiBackendFileConfig::VertexAi { model_id, .. } => model_id,
    }
}

/// Resolve a Bedrock Mantle backend's auth: an `api_key_env` selects bearer-token auth, and
/// omitting it selects IAM-role auth (SigV4-signed with `aws_profile`/`aws_assume_role_arn`).
/// The two are mutually exclusive since Bedrock Mantle has no default AWS credential chain to
/// fall back to the way plain Bedrock does.
fn resolve_bedrock_mantle_auth(
    api_key_env: Option<&str>,
    aws_profile: Option<&str>,
    aws_assume_role_arn: Option<&str>,
    env: &dyn EnvironmentReader,
    prefix: &str,
) -> Result<BedrockMantleAuthConfig, ConfigError> {
    match api_key_env {
        Some(api_key_env) => {
            if aws_profile.is_some() || aws_assume_role_arn.is_some() {
                return Err(ConfigError::InvalidValue {
                    field: format!("{prefix}.api_key_env"),
                    message: "cannot be combined with `aws_profile` or `aws_assume_role_arn`; a bedrock_mantle backend authenticates with either an API key or an IAM role, not both".to_string(),
                });
            }

            Ok(BedrockMantleAuthConfig::ApiKey(read_required_secret(
                env,
                api_key_env,
                &format!("{prefix}.api_key_env"),
            )?))
        }
        None => Ok(BedrockMantleAuthConfig::IamRole {
            profile: optional_trimmed(aws_profile),
            assume_role_arn: optional_trimmed(aws_assume_role_arn),
        }),
    }
}

fn bedrock_backend_aws_config(backend: &AiBackendFileConfig) -> Option<BedrockAwsConfig> {
    match backend {
        AiBackendFileConfig::Bedrock {
            aws_profile,
            aws_region,
            aws_assume_role_arn,
            ..
        } => Some(BedrockAwsConfig {
            profile: optional_trimmed(aws_profile.as_deref()),
            region: optional_trimmed(aws_region.as_deref()),
            assume_role_arn: optional_trimmed(aws_assume_role_arn.as_deref()),
        }),
        _ => None,
    }
}

struct ResolveOpenAiBackendInput<'a> {
    model: &'a str,
    sub_agent_model: String,
    api_key_env: Option<&'a str>,
    reasoning_effort: Option<&'a str>,
    env: &'a dyn EnvironmentReader,
    prefix: &'a str,
}

fn resolve_openai_backend(
    input: ResolveOpenAiBackendInput<'_>,
) -> Result<LlmProviderConfig, ConfigError> {
    let reasoning_effort = input
        .reasoning_effort
        .unwrap_or(DEFAULT_OPENAI_REASONING_EFFORT);

    Ok(LlmProviderConfig::OpenAi(OpenAiLlmConfig {
        api_key: resolve_openai_api_key(input.env, input.api_key_env, input.prefix)?,
        model: input.model.to_string(),
        sub_agent_model: input.sub_agent_model,
        reasoning_effort: reasoning_effort.to_string(),
    }))
}

fn resolve_github_config(
    file_config: &FileConfig,
    env: &dyn EnvironmentReader,
) -> Result<GitHubConfig, ConfigError> {
    let github = &file_config.connector.github;
    let credentials = resolve_github_connection(
        &GitHubConnectionReference {
            connections: &github.connection,
            selected: github.mcp_connection.as_deref(),
            selector_field: "connector.github.mcp_connection",
        },
        env,
    )?;
    Ok(GitHubConfig {
        url: github.mcp_url.clone(),
        app_id: credentials.app_id,
        private_key: credentials.private_key,
        installation_id: credentials.installation_id,
        scope_org: github.search_scope_org.clone(),
    })
}

struct ResolvedDatadog {
    site: String,
    auth: DatadogAuthConfig,
    tools: ToolSelection,
}

/// Datadog is always on: with no `[connector.datadog.connection.<name>]` and no `mcp_connection`, an
/// connection with every default is used.
fn resolve_datadog_config(
    file_config: &FileConfig,
    env: &dyn EnvironmentReader,
) -> Result<ResolvedDatadog, ConfigError> {
    let datadog = &file_config.connector.datadog;
    let implicit_connection;
    let (name, connection) = if datadog.connection.is_empty() && datadog.mcp_connection.is_none() {
        implicit_connection = DatadogConnectionFileConfig::default();
        ("default", &implicit_connection)
    } else {
        select_named(&NamedSelection {
            instances: &datadog.connection,
            selected: datadog.mcp_connection.as_deref(),
            selector_field: "connector.datadog.mcp_connection",
            kind: "Datadog connection",
            table: "[connector.datadog.connection.<name>]",
        })?
    };
    Ok(ResolvedDatadog {
        site: connection.site.clone(),
        auth: resolve_datadog_auth(name, connection, env)?,
        tools: ToolSelection {
            tools: datadog.tools.as_deref().map(tool_name_patterns),
            disallowed_tools: tool_name_patterns(&datadog.disallowed_tools),
        },
    })
}

fn tool_name_patterns(values: &[String]) -> Vec<ToolNamePattern> {
    values.iter().cloned().map(ToolNamePattern::new).collect()
}

fn resolve_datadog_auth(
    name: &str,
    connection: &DatadogConnectionFileConfig,
    env: &dyn EnvironmentReader,
) -> Result<DatadogAuthConfig, ConfigError> {
    let prefix = format!("connector.datadog.connection.{name}");
    let Some(federation) = connection.workload_identity_federation.as_ref() else {
        return Ok(DatadogAuthConfig::ApiKeys {
            api_key: read_required_secret(
                env,
                connection
                    .api_key_env
                    .as_deref()
                    .unwrap_or(DEFAULT_DATADOG_API_KEY_ENV),
                &format!("{prefix}.api_key_env"),
            )?,
            app_key: read_required_secret(
                env,
                connection
                    .app_key_env
                    .as_deref()
                    .unwrap_or(DEFAULT_DATADOG_APP_KEY_ENV),
                &format!("{prefix}.app_key_env"),
            )?,
        });
    };

    if connection.api_key_env.is_some() || connection.app_key_env.is_some() {
        return Err(ConfigError::InvalidValue {
            field: format!("{prefix}.workload_identity_federation"),
            message: "cannot be combined with `api_key_env` or `app_key_env`".to_string(),
        });
    }

    Ok(DatadogAuthConfig::WorkloadIdentityFederation {
        org_uuid: federation.org_uuid.clone(),
        aws: BedrockAwsConfig {
            profile: federation.aws_profile.clone(),
            region: federation.aws_region.clone(),
            assume_role_arn: federation.aws_assume_role_arn.clone(),
        },
    })
}

fn resolve_esa_config(
    file_config: &FileConfig,
    env: &dyn EnvironmentReader,
) -> Result<Option<EsaConfig>, ConfigError> {
    let Some(esa) = file_config.connector.esa.as_ref() else {
        return Ok(None);
    };
    if esa.connection.is_empty() && esa.agent_connection.is_none() {
        return Ok(None);
    }

    let (name, connection) = select_named(&NamedSelection {
        instances: &esa.connection,
        selected: esa.agent_connection.as_deref(),
        selector_field: "connector.esa.agent_connection",
        kind: "esa connection",
        table: "[connector.esa.connection.<name>]",
    })?;
    Ok(Some(EsaConfig {
        team_name: connection.team_name.clone(),
        access_token: read_required_secret(
            env,
            &connection.access_token_env,
            &format!("connector.esa.connection.{name}.access_token_env"),
        )?,
    }))
}

fn resolve_jira_config(
    file_config: &FileConfig,
    env: &dyn EnvironmentReader,
) -> Result<Option<JiraConfig>, ConfigError> {
    let Some(jira) = file_config.connector.jira.as_ref() else {
        return Ok(None);
    };
    if jira.connection.is_empty() && jira.mcp_connection.is_none() {
        return Ok(None);
    }

    let (name, connection) = select_named(&NamedSelection {
        instances: &jira.connection,
        selected: jira.mcp_connection.as_deref(),
        selector_field: "connector.jira.mcp_connection",
        kind: "Jira connection",
        table: "[connector.jira.connection.<name>]",
    })?;
    Ok(Some(JiraConfig {
        site: connection.site.clone(),
        service_account_api_token: read_required_secret(
            env,
            &connection.service_account_api_token_env,
            &format!("connector.jira.connection.{name}.service_account_api_token_env"),
        )?,
    }))
}

const DEFAULT_MEMORY_CAP: u32 = 15;

fn resolve_memory_config(file_config: &FileConfig) -> Option<SlackCanvasMemoryConfig> {
    file_config
        .memory
        .slack
        .as_ref()
        .map(|slack| SlackCanvasMemoryConfig {
            canvas_id: slack.canvas_id.clone(),
            cap: slack.cap.unwrap_or(DEFAULT_MEMORY_CAP),
        })
}

fn resolve_otlp_tracing_config(file_config: &FileConfig) -> Option<OtlpTracingConfig> {
    file_config
        .tracing
        .otlp
        .as_ref()
        .map(|otlp| OtlpTracingConfig {
            endpoint: otlp.endpoint.clone(),
            service_name: otlp
                .service_name
                .clone()
                .unwrap_or_else(|| DEFAULT_OTEL_SERVICE_NAME.to_string()),
        })
}

fn optional_trimmed(value: Option<&str>) -> Option<String> {
    value
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(ToString::to_string)
}

#[cfg(test)]
mod tests {
    use reili_core::tool_selection::{ToolNamePattern, ToolSelection};
    use std::collections::HashMap;
    use std::io::{Error, ErrorKind};
    use std::path::{Path, PathBuf};

    use super::{
        ConfigFileAccess, ConfigLoadOptions, ConfigSource, load_app_config_with,
        resolve_app_config, select_config_source,
    };
    use crate::config::ConfigError;
    use crate::config::env::EnvironmentReader;
    use crate::config::file::parse_file_config;
    use crate::config::model::{
        AppConfig, BedrockAwsConfig, DatadogAuthConfig, JudgeProviderConfig, LlmProviderConfig,
        SlackConnectionMode, WebSearchProviderConfig, WorkStateConfig,
    };

    const TEST_PATH: &str = "/test/reili.toml";

    #[derive(Default)]
    struct FixedEnvironment {
        values: HashMap<String, String>,
    }

    impl FixedEnvironment {
        fn with_overrides(overrides: &[(&str, &str)]) -> Self {
            let mut values = HashMap::from([
                ("SLACK_BOT_TOKEN".to_string(), "xoxb-test".to_string()),
                ("SLACK_APP_TOKEN".to_string(), "xapp-test-token".to_string()),
                (
                    "SLACK_SIGNING_SECRET".to_string(),
                    "signing-secret".to_string(),
                ),
                ("DATADOG_API_KEY".to_string(), "dd-api-key".to_string()),
                ("DATADOG_APP_KEY".to_string(), "dd-app-key".to_string()),
                (
                    "LLM_OPENAI_API_KEY".to_string(),
                    "openai-api-key".to_string(),
                ),
                (
                    "LLM_ANTHROPIC_API_KEY".to_string(),
                    "anthropic-api-key".to_string(),
                ),
                (
                    "GITHUB_APP_PRIVATE_KEY".to_string(),
                    "-----BEGIN RSA PRIVATE KEY-----\\nabc\\n-----END RSA PRIVATE KEY-----"
                        .to_string(),
                ),
                (
                    "ESA_ACCESS_TOKEN".to_string(),
                    "esa-access-token".to_string(),
                ),
                (
                    "JIRA_SERVICE_ACCOUNT_API_TOKEN".to_string(),
                    "jira-service-connection-token".to_string(),
                ),
            ]);

            for (key, value) in overrides {
                values.insert((*key).to_string(), (*value).to_string());
            }

            Self { values }
        }
    }

    impl EnvironmentReader for FixedEnvironment {
        fn get(&self, name: &str) -> Option<String> {
            self.values.get(name).cloned()
        }
    }

    struct FakeConfigFileAccess {
        current_dir: PathBuf,
        files: HashMap<PathBuf, Result<String, ErrorKind>>,
    }

    impl FakeConfigFileAccess {
        fn new(current_dir: &str) -> Self {
            Self {
                current_dir: PathBuf::from(current_dir),
                files: HashMap::new(),
            }
        }

        fn with_file(mut self, path: &str, contents: &str) -> Self {
            self.files
                .insert(PathBuf::from(path), Ok(contents.to_string()));
            self
        }
    }

    impl ConfigFileAccess for FakeConfigFileAccess {
        fn current_dir(&self) -> Result<PathBuf, Error> {
            Ok(self.current_dir.clone())
        }

        fn read_to_string(&self, path: &Path) -> Result<String, Error> {
            match self.files.get(path) {
                Some(Ok(contents)) => Ok(contents.clone()),
                Some(Err(kind)) => Err(Error::from(*kind)),
                None => Err(Error::from(ErrorKind::NotFound)),
            }
        }
    }

    #[test]
    fn uses_explicit_config_path_when_present() {
        let access = FakeConfigFileAccess::new("/workspace")
            .with_file("/custom/reili.toml", &valid_openai_config());

        let source = select_config_source(
            &ConfigLoadOptions {
                explicit_path: Some(PathBuf::from("/custom/reili.toml")),
            },
            &access,
        )
        .expect("select source");

        assert_eq!(
            source,
            ConfigSource::ExplicitPath(PathBuf::from("/custom/reili.toml"))
        );
    }

    #[test]
    fn returns_error_if_explicit_config_is_missing() {
        let env = FixedEnvironment::with_overrides(&[]);
        let access = FakeConfigFileAccess::new("/workspace");

        let error = load_app_config_with(
            &ConfigLoadOptions {
                explicit_path: Some(PathBuf::from("/missing/reili.toml")),
            },
            &env,
            &access,
        )
        .expect_err("missing explicit config should fail");

        match error {
            ConfigError::ReadFile { path, source } => {
                assert_eq!(path, PathBuf::from("/missing/reili.toml"));
                assert_eq!(source.kind(), ErrorKind::NotFound);
            }
            other => panic!("expected read-file error, got {other}"),
        }
    }

    #[test]
    fn uses_current_dir_config_when_path_is_not_explicit() {
        let access = FakeConfigFileAccess::new("/workspace")
            .with_file("/workspace/reili.toml", &valid_openai_config());

        let source =
            select_config_source(&ConfigLoadOptions::default(), &access).expect("select source");

        assert_eq!(
            source,
            ConfigSource::CurrentDir(PathBuf::from("/workspace/reili.toml"))
        );
    }

    #[test]
    fn returns_error_if_current_dir_config_is_missing() {
        let env = FixedEnvironment::with_overrides(&[]);
        let access = FakeConfigFileAccess::new("/workspace");

        let error = load_app_config_with(&ConfigLoadOptions::default(), &env, &access)
            .expect_err("missing current-dir config should fail");

        match error {
            ConfigError::ReadFile { path, source } => {
                assert_eq!(path, PathBuf::from("/workspace/reili.toml"));
                assert_eq!(source.kind(), ErrorKind::NotFound);
            }
            other => panic!("expected read-file error, got {other}"),
        }
    }

    #[test]
    fn resolves_memory_config_when_absent_to_none() {
        let env = FixedEnvironment::with_overrides(&[]);
        let file_config = parse_runtime_config(&valid_openai_config());

        let config = resolve_app_config(file_config, &env).expect("resolve config");

        assert!(config.memory.is_none());
    }

    #[test]
    fn resolves_memory_slack_canvas_with_cap_default() {
        let env = FixedEnvironment::with_overrides(&[]);
        let toml = format!(
            "{}\n[memory.slack]\ncanvas_id = \"F0CANVAS\"\n",
            valid_openai_config()
        );
        let file_config = parse_runtime_config(&toml);

        let memory = resolve_app_config(file_config, &env)
            .expect("resolve config")
            .memory
            .expect("memory config present");

        assert_eq!(memory.canvas_id, "F0CANVAS");
        assert_eq!(memory.cap, 15);
    }

    #[test]
    fn resolves_memory_slack_canvas_cap_override() {
        let env = FixedEnvironment::with_overrides(&[]);
        let toml = format!(
            "{}\n[memory.slack]\ncanvas_id = \"F0CANVAS\"\ncap = 3\n",
            valid_openai_config()
        );
        let file_config = parse_runtime_config(&toml);

        let memory = resolve_app_config(file_config, &env)
            .expect("resolve config")
            .memory
            .expect("memory config present");

        assert_eq!(memory.cap, 3);
    }

    #[test]
    fn resolves_otlp_tracing_config_when_absent_to_none() {
        let env = FixedEnvironment::with_overrides(&[]);
        let file_config = parse_runtime_config(&valid_openai_config());

        let config = resolve_app_config(file_config, &env).expect("resolve config");

        assert!(config.otlp_tracing.is_none());
    }

    #[test]
    fn resolves_otlp_tracing_service_name_default() {
        let env = FixedEnvironment::with_overrides(&[]);
        let toml = format!(
            "{}\n[tracing.otlp]\nendpoint = \"http://localhost:4317\"\n",
            valid_openai_config()
        );
        let file_config = parse_runtime_config(&toml);

        let otlp_tracing = resolve_app_config(file_config, &env)
            .expect("resolve config")
            .otlp_tracing
            .expect("otlp tracing config present");

        assert_eq!(otlp_tracing.endpoint, "http://localhost:4317");
        assert_eq!(otlp_tracing.service_name, "reili");
    }

    #[test]
    fn resolves_otlp_tracing_service_name_override() {
        let env = FixedEnvironment::with_overrides(&[]);
        let toml = format!(
            "{}\n[tracing.otlp]\nendpoint = \"http://localhost:4317\"\nservice_name = \"reili-staging\"\n",
            valid_openai_config()
        );
        let file_config = parse_runtime_config(&toml);

        let otlp_tracing = resolve_app_config(file_config, &env)
            .expect("resolve config")
            .otlp_tracing
            .expect("otlp tracing config present");

        assert_eq!(otlp_tracing.service_name, "reili-staging");
    }

    #[test]
    fn resolves_openai_backend_from_toml_and_env() {
        let env = FixedEnvironment::with_overrides(&[]);
        let file_config = parse_runtime_config(&valid_openai_config());

        let config = resolve_app_config(file_config, &env).expect("resolve config");

        match config.llm.provider {
            LlmProviderConfig::OpenAi(provider) => {
                assert_eq!(provider.api_key.expose(), "openai-api-key");
                assert_eq!(provider.model, "gpt-5.3-codex");
                assert_eq!(provider.reasoning_effort, "medium");
            }
            _ => panic!("expected openai provider"),
        }
    }

    #[test]
    fn resolves_openai_reasoning_effort_from_toml() {
        let env = FixedEnvironment::with_overrides(&[]);
        let file_config = parse_runtime_config(&valid_openai_config().replace(
            "model = \"gpt-5.3-codex\"\n",
            "model = \"gpt-5.3-codex\"\nreasoning_effort = \"high\"\n",
        ));

        let config = resolve_app_config(file_config, &env).expect("resolve config");

        match config.llm.provider {
            LlmProviderConfig::OpenAi(provider) => {
                assert_eq!(provider.reasoning_effort, "high");
            }
            _ => panic!("expected openai provider"),
        }
    }

    #[test]
    fn passes_openai_reasoning_effort_through_without_validation() {
        let env = FixedEnvironment::with_overrides(&[]);
        let file_config = parse_runtime_config(&valid_openai_config().replace(
            "model = \"gpt-5.3-codex\"\n",
            "model = \"gpt-5.3-codex\"\nreasoning_effort = \"max\"\n",
        ));

        let config = resolve_app_config(file_config, &env).expect("resolve config");

        match config.llm.provider {
            LlmProviderConfig::OpenAi(provider) => {
                assert_eq!(provider.reasoning_effort, "max");
            }
            _ => panic!("expected openai provider"),
        }
    }

    #[test]
    fn resolves_additional_system_prompt_when_present() {
        let env = FixedEnvironment::with_overrides(&[]);
        let file_config = parse_runtime_config(&valid_openai_config().replace(
            "language = \"English\"\n",
            "language = \"English\"\nadditional_system_prompt = \"  Prefer runbook links first.\\nState uncertainty explicitly.  \"\n",
        ));

        let config = resolve_app_config(file_config, &env).expect("resolve config");

        assert_eq!(
            config.additional_system_prompt.as_deref(),
            Some("Prefer runbook links first.\nState uncertainty explicitly.")
        );
    }

    #[test]
    fn ignores_blank_additional_system_prompt() {
        let env = FixedEnvironment::with_overrides(&[]);
        let file_config = parse_runtime_config(&valid_openai_config().replace(
            "language = \"English\"\n",
            "language = \"English\"\nadditional_system_prompt = \"   \"\n",
        ));

        let config = resolve_app_config(file_config, &env).expect("resolve config");

        assert_eq!(config.additional_system_prompt, None);
    }

    #[test]
    fn accepts_legacy_additional_system_prompt_instructions_alias() {
        let env = FixedEnvironment::with_overrides(&[]);
        let file_config = parse_runtime_config(&valid_openai_config().replace(
            "language = \"English\"\n",
            "language = \"English\"\nadditional_system_prompt_instructions = \"Prefer runbook links first.\"\n",
        ));

        let config = resolve_app_config(file_config, &env).expect("resolve config");

        assert_eq!(
            config.additional_system_prompt.as_deref(),
            Some("Prefer runbook links first.")
        );
    }

    #[test]
    fn accepts_legacy_system_prompt_instructions_alias() {
        let env = FixedEnvironment::with_overrides(&[]);
        let file_config = parse_runtime_config(&valid_openai_config().replace(
            "language = \"English\"\n",
            "language = \"English\"\nsystem_prompt_instructions = \"Prefer runbook links first.\"\n",
        ));

        let config = resolve_app_config(file_config, &env).expect("resolve config");

        assert_eq!(
            config.additional_system_prompt.as_deref(),
            Some("Prefer runbook links first.")
        );
    }

    #[test]
    fn rejects_unsupported_inactive_backend_provider_at_parse_time() {
        let toml = valid_openai_config().replace(
            "[connector.datadog.connection.default]\n",
            r#"[ai.backends.unused]
provider = "unsupported-provider"

[connector.datadog.connection.default]
"#,
        );

        let error = parse_file_config(Path::new(TEST_PATH), &toml)
            .expect_err("unsupported provider should fail at parse time");

        match error {
            ConfigError::ParseToml { message, .. } => {
                assert!(message.contains("unsupported-provider"), "{message}");
            }
            other => panic!("expected parse error, got {other}"),
        }
    }

    #[test]
    fn resolves_anthropic_backend_from_toml_and_env() {
        let env = FixedEnvironment::with_overrides(&[]);
        let file_config = parse_runtime_config(&valid_anthropic_config());

        let config = resolve_app_config(file_config, &env).expect("resolve config");

        match config.llm.provider {
            LlmProviderConfig::Anthropic(provider) => {
                assert_eq!(provider.api_key.expose(), "anthropic-api-key");
                assert_eq!(provider.model, "claude-sonnet-4-6");
            }
            _ => panic!("expected anthropic provider"),
        }
    }

    #[test]
    fn resolves_unlisted_anthropic_model_from_toml() {
        let env = FixedEnvironment::with_overrides(&[]);
        let file_config = parse_runtime_config(&valid_anthropic_config().replace(
            "model = \"claude-sonnet-4-6\"",
            "model = \"claude-future-model\"",
        ));

        let config = resolve_app_config(file_config, &env).expect("resolve config");

        match config.llm.provider {
            LlmProviderConfig::Anthropic(provider) => {
                assert_eq!(provider.model, "claude-future-model");
            }
            _ => panic!("expected anthropic provider"),
        }
    }

    #[test]
    fn resolves_bedrock_backend_with_optional_profile_and_region() {
        let env = FixedEnvironment::with_overrides(&[]);
        let file_config = parse_runtime_config(&valid_bedrock_config());

        let config = resolve_app_config(file_config, &env).expect("resolve config");

        match config.llm.provider {
            LlmProviderConfig::Bedrock(provider) => {
                assert_eq!(
                    provider.model_id,
                    "anthropic.claude-3-7-sonnet-20250219-v1:0"
                );
                assert_eq!(provider.aws.profile.as_deref(), Some("prod-sso"));
                assert_eq!(provider.aws.region.as_deref(), Some("ap-northeast-1"));
                assert_eq!(provider.sub_agent_aws.profile.as_deref(), Some("prod-sso"));
                assert_eq!(
                    provider.sub_agent_aws.region.as_deref(),
                    Some("ap-northeast-1")
                );
                assert_eq!(provider.aws.assume_role_arn, None);
                assert_eq!(provider.sub_agent_aws.assume_role_arn, None);
            }
            _ => panic!("expected bedrock provider"),
        }
    }

    #[test]
    fn resolves_bedrock_backend_aws_assume_role_arn_per_role() {
        let env = FixedEnvironment::with_overrides(&[]);
        let file_config = parse_runtime_config(&valid_bedrock_config_with_distinct_backends());

        let config = resolve_app_config(file_config, &env).expect("resolve config");

        match config.llm.provider {
            LlmProviderConfig::Bedrock(provider) => {
                assert_eq!(
                    provider.aws.assume_role_arn.as_deref(),
                    Some("arn:aws:iam::111111111111:role/ReiliLead")
                );
                assert_eq!(
                    provider.sub_agent_aws.assume_role_arn.as_deref(),
                    Some("arn:aws:iam::222222222222:role/ReiliSubAgent")
                );
            }
            _ => panic!("expected bedrock provider"),
        }
    }

    #[test]
    fn trims_bedrock_backend_aws_assume_role_arn_and_treats_blank_as_unset() {
        let env = FixedEnvironment::with_overrides(&[]);
        let file_config = parse_runtime_config(
            &valid_bedrock_config_with_distinct_backends()
                .replace(
                    "aws_assume_role_arn = \"arn:aws:iam::222222222222:role/ReiliSubAgent\"",
                    "aws_assume_role_arn = \"   \"",
                )
                .replace(
                    "aws_assume_role_arn = \"arn:aws:iam::111111111111:role/ReiliLead\"",
                    "aws_assume_role_arn = \"  arn:aws:iam::111111111111:role/ReiliLead  \"",
                ),
        );

        let config = resolve_app_config(file_config, &env).expect("resolve config");

        match config.llm.provider {
            LlmProviderConfig::Bedrock(provider) => {
                assert_eq!(
                    provider.aws.assume_role_arn.as_deref(),
                    Some("arn:aws:iam::111111111111:role/ReiliLead")
                );
                assert_eq!(provider.sub_agent_aws.assume_role_arn, None);
            }
            _ => panic!("expected bedrock provider"),
        }
    }

    #[test]
    fn resolves_sub_agent_backends_own_aws_profile_and_region_independently_of_lead() {
        let env = FixedEnvironment::with_overrides(&[]);
        let file_config = parse_runtime_config(&valid_bedrock_config_with_distinct_backends());

        let config = resolve_app_config(file_config, &env).expect("resolve config");

        match config.llm.provider {
            LlmProviderConfig::Bedrock(provider) => {
                assert_eq!(provider.model_id, "us.anthropic.claude-sonnet-5");
                assert_eq!(provider.sub_agent_model_id, "moonshotai.kimi-k2.5");
                assert_eq!(
                    provider.aws.profile.as_deref(),
                    Some("reiwa5.stg.AdministratorAccess")
                );
                assert_eq!(provider.aws.region.as_deref(), Some("us-east-1"));
                assert_eq!(
                    provider.sub_agent_aws.profile.as_deref(),
                    Some("reiwa5.stg.AdministratorAccess")
                );
                assert_eq!(
                    provider.sub_agent_aws.region.as_deref(),
                    Some("ap-northeast-1")
                );
            }
            _ => panic!("expected bedrock provider"),
        }
    }

    #[test]
    fn resolves_bedrock_mantle_backend_api_key_and_iam_role_per_role() {
        let env =
            FixedEnvironment::with_overrides(&[("LLM_BEDROCK_MANTLE_API_KEY", "mantle-api-key")]);
        let file_config =
            parse_runtime_config(&valid_bedrock_mantle_config_with_distinct_backends());

        let config = resolve_app_config(file_config, &env).expect("resolve config");

        match config.llm.provider {
            LlmProviderConfig::BedrockMantle(provider) => {
                assert_eq!(provider.model_id, "openai.gpt-5.6-sol");
                assert_eq!(provider.region, "us-east-1");
                match provider.auth {
                    crate::config::model::BedrockMantleAuthConfig::ApiKey(api_key) => {
                        assert_eq!(api_key.expose(), "mantle-api-key");
                    }
                    other => panic!("expected api key auth, got {other:?}"),
                }

                assert_eq!(provider.sub_agent_model_id, "openai.gpt-5.6-terra");
                assert_eq!(provider.sub_agent_region, "ap-northeast-1");
                match provider.sub_agent_auth {
                    crate::config::model::BedrockMantleAuthConfig::IamRole {
                        profile,
                        assume_role_arn,
                    } => {
                        assert_eq!(profile.as_deref(), Some("prod-sso"));
                        assert_eq!(
                            assume_role_arn.as_deref(),
                            Some("arn:aws:iam::111111111111:role/ReiliMantle")
                        );
                    }
                    other => panic!("expected iam role auth, got {other:?}"),
                }
            }
            other => panic!("expected bedrock_mantle provider, got {other:?}"),
        }
    }

    #[test]
    fn rejects_bedrock_mantle_backend_combining_api_key_and_iam_role() {
        let env =
            FixedEnvironment::with_overrides(&[("LLM_BEDROCK_MANTLE_API_KEY", "mantle-api-key")]);
        let file_config = parse_runtime_config(
            &valid_bedrock_mantle_config_with_distinct_backends().replace(
                "aws_region = \"us-east-1\"\napi_key_env = \"LLM_BEDROCK_MANTLE_API_KEY\"",
                "aws_region = \"us-east-1\"\napi_key_env = \"LLM_BEDROCK_MANTLE_API_KEY\"\naws_assume_role_arn = \"arn:aws:iam::333333333333:role/ReiliMantleLead\"",
            ),
        );

        let error = resolve_app_config(file_config, &env)
            .expect_err("api key combined with iam role should fail");

        match error {
            ConfigError::InvalidValue { field, message } => {
                assert_eq!(field, "ai.backends.mantle_api_key.api_key_env");
                assert!(
                    message.contains("either an API key or an IAM role"),
                    "{message}"
                );
            }
            other => panic!("expected invalid-value error, got {other}"),
        }
    }

    #[test]
    fn resolves_no_web_search_provider_when_lead_is_openai_family_bedrock_mantle() {
        let env =
            FixedEnvironment::with_overrides(&[("LLM_BEDROCK_MANTLE_API_KEY", "mantle-api-key")]);
        let file_config = parse_runtime_config(
            &valid_bedrock_mantle_config_with_distinct_backends()
                .replace("web_search_backend = \"web_search\"\n", ""),
        );

        let config = resolve_app_config(file_config, &env).expect("resolve config");

        assert_eq!(config.web_search_llm, None);
    }

    #[test]
    fn rejects_anthropic_family_bedrock_mantle_as_web_search_backend() {
        let env =
            FixedEnvironment::with_overrides(&[("LLM_BEDROCK_MANTLE_API_KEY", "mantle-api-key")]);
        let file_config = parse_runtime_config(
            &valid_bedrock_mantle_config_with_distinct_backends()
                .replace("web_search_backend = \"web_search\"\n", "")
                .replace(
                    "model_id = \"openai.gpt-5.6-sol\"",
                    "model_id = \"anthropic.claude-mythos-5\"",
                ),
        );

        let error =
            resolve_app_config(file_config, &env).expect_err("unsupported web search provider");

        match error {
            ConfigError::InvalidValue { field, message } => {
                assert_eq!(field, "ai.lead_backend");
                assert!(message.contains("provider `bedrock_mantle`"), "{message}");
            }
            other => panic!("expected invalid-value error, got {other}"),
        }
    }

    #[test]
    fn rejects_explicit_openai_family_bedrock_mantle_as_web_search_backend() {
        let env =
            FixedEnvironment::with_overrides(&[("LLM_BEDROCK_MANTLE_API_KEY", "mantle-api-key")]);
        let file_config = parse_runtime_config(
            &valid_bedrock_mantle_config_with_distinct_backends().replace(
                "web_search_backend = \"web_search\"",
                "web_search_backend = \"mantle_api_key\"",
            ),
        );

        let error =
            resolve_app_config(file_config, &env).expect_err("unsupported web search provider");

        match error {
            ConfigError::InvalidValue { field, message } => {
                assert_eq!(field, "ai.web_search_backend");
                assert!(message.contains("provider `bedrock_mantle`"), "{message}");
            }
            other => panic!("expected invalid-value error, got {other}"),
        }
    }

    #[test]
    fn resolves_judge_backend_for_bedrock_mantle() {
        let env =
            FixedEnvironment::with_overrides(&[("LLM_BEDROCK_MANTLE_API_KEY", "mantle-api-key")]);
        let file_config = parse_runtime_config(
            &valid_bedrock_mantle_config_with_distinct_backends()
                .replace(
                    "[ai]\n",
                    r#"[[channel.slack.channels]]
names = ["alerts-*"]
auto_response = true
auto_response_policy = "React to incidents."

[ai]
"#,
                )
                .replace(
                    "sub_agent_backend = \"mantle_iam\"",
                    "sub_agent_backend = \"mantle_iam\"\njudge_backend = \"mantle_iam\"",
                ),
        );

        let config = resolve_app_config(file_config, &env).expect("resolve config");

        match config.judge_llm.expect("judge llm config") {
            JudgeProviderConfig::BedrockMantle {
                model_id,
                region,
                auth,
            } => {
                assert_eq!(model_id, "openai.gpt-5.6-terra");
                assert_eq!(region, "ap-northeast-1");
                match auth {
                    crate::config::model::BedrockMantleAuthConfig::IamRole { profile, .. } => {
                        assert_eq!(profile.as_deref(), Some("prod-sso"));
                    }
                    other => panic!("expected iam role auth, got {other:?}"),
                }
            }
            other => panic!("expected bedrock_mantle judge provider, got {other:?}"),
        }
    }

    #[test]
    fn resolves_vertex_ai_backend_without_secret_lookup() {
        let env = FixedEnvironment::with_overrides(&[]);
        let file_config = parse_runtime_config(&valid_vertex_ai_config());

        let config = resolve_app_config(file_config, &env).expect("resolve config");

        match config.llm.provider {
            LlmProviderConfig::VertexAi(provider) => {
                assert_eq!(provider.project_id, "example-project");
                assert_eq!(provider.location, "global");
                assert_eq!(provider.model_id, "gemini-2.5-pro");
            }
            _ => panic!("expected vertex ai provider"),
        }
    }

    #[test]
    fn requires_slack_app_token_only_in_socket_mode() {
        let env = FixedEnvironment::with_overrides(&[]);
        let file_config = parse_runtime_config(&valid_http_config());

        let config = resolve_app_config(file_config, &env).expect("resolve config");

        assert_eq!(config.slack_connection_mode, SlackConnectionMode::Http);
        assert_eq!(
            config
                .slack_signing_secret
                .as_ref()
                .expect("http signing secret")
                .expose(),
            "signing-secret"
        );
    }

    #[test]
    fn requires_slack_signing_secret_only_in_http_mode() {
        let env = FixedEnvironment::with_overrides(&[
            ("SLACK_APP_TOKEN", "xapp-test-token"),
            ("SLACK_SIGNING_SECRET", ""),
        ]);
        let file_config = parse_runtime_config(&valid_openai_config());

        let config = resolve_app_config(file_config, &env).expect("resolve config");

        match config.slack_connection_mode {
            SlackConnectionMode::SocketMode { app_token } => {
                assert_eq!(app_token.expose(), "xapp-test-token");
            }
            SlackConnectionMode::Http => panic!("expected socket mode"),
        }
        assert!(config.slack_signing_secret.is_none());
    }

    #[test]
    fn preserves_github_private_key_newline_normalization() {
        let env = FixedEnvironment::with_overrides(&[]);
        let file_config = parse_runtime_config(&valid_openai_config());

        let config = resolve_app_config(file_config, &env).expect("resolve config");

        assert_eq!(
            config.github.private_key.expose(),
            "-----BEGIN RSA PRIVATE KEY-----\nabc\n-----END RSA PRIVATE KEY-----"
        );
    }

    fn with_connector_tables(tables: &str) -> String {
        valid_openai_config().replace("[ai]\n", &format!("{tables}\n[ai]\n"))
    }

    fn datadog_api_keys(config: &AppConfig) -> (&str, &str) {
        match &config.datadog_auth {
            DatadogAuthConfig::ApiKeys { api_key, app_key } => (api_key.expose(), app_key.expose()),
            DatadogAuthConfig::WorkloadIdentityFederation { .. } => {
                panic!("expected Datadog API key auth")
            }
        }
    }

    const DEFAULT_DATADOG_CONNECTION: &str = "[connector.datadog.connection.default]\nsite = \"datadoghq.com\"\napi_key_env = \"DATADOG_API_KEY\"\napp_key_env = \"DATADOG_APP_KEY\"\n\n";

    #[test]
    fn datadog_workload_identity_federation_needs_no_api_keys() {
        let env =
            FixedEnvironment::with_overrides(&[("DATADOG_API_KEY", ""), ("DATADOG_APP_KEY", "")]);
        let toml = valid_openai_config().replace(
            DEFAULT_DATADOG_CONNECTION,
            "[connector.datadog.connection.default]\nsite = \"ap1.datadoghq.com\"\n\n[connector.datadog.connection.default.workload_identity_federation]\norg_uuid = \"12345678-1234-1234-1234-123456789012\"\naws_region = \"ap-northeast-1\"\naws_assume_role_arn = \"arn:aws:iam::111111111111:role/Reili\"\n\n",
        );

        let config = resolve_app_config(parse_runtime_config(&toml), &env).expect("resolve");

        assert_eq!(config.datadog_site, "ap1.datadoghq.com");
        assert_eq!(
            config.datadog_auth,
            DatadogAuthConfig::WorkloadIdentityFederation {
                org_uuid: "12345678-1234-1234-1234-123456789012".to_string(),
                aws: BedrockAwsConfig {
                    profile: None,
                    region: Some("ap-northeast-1".to_string()),
                    assume_role_arn: Some("arn:aws:iam::111111111111:role/Reili".to_string()),
                },
            }
        );
    }

    #[test]
    fn rejects_datadog_workload_identity_federation_combined_with_api_keys() {
        let env = FixedEnvironment::with_overrides(&[]);
        let toml = valid_openai_config().replace(
            DEFAULT_DATADOG_CONNECTION,
            &format!("{DEFAULT_DATADOG_CONNECTION}[connector.datadog.connection.default.workload_identity_federation]\norg_uuid = \"12345678-1234-1234-1234-123456789012\"\n\n"),
        );

        let error = resolve_app_config(parse_runtime_config(&toml), &env)
            .expect_err("keys and federation together must fail");

        match error {
            ConfigError::InvalidValue { field, message } => {
                assert_eq!(
                    field,
                    "connector.datadog.connection.default.workload_identity_federation"
                );
                assert!(message.contains("api_key_env"), "{message}");
            }
            other => panic!("unexpected error: {other:?}"),
        }
    }

    const TWO_DATADOG_CONNECTIONS: &str = r#"[connector.datadog]
mcp_connection = "reader"

[connector.datadog.connection.reader]
site = "ap1.datadoghq.com"
api_key_env = "DATADOG_READER_API_KEY"
app_key_env = "DATADOG_READER_APP_KEY"

[connector.datadog.connection.other]
site = "datadoghq.eu"
api_key_env = "DATADOG_OTHER_API_KEY"
app_key_env = "DATADOG_OTHER_APP_KEY"
"#;

    #[test]
    fn datadog_connector_uses_the_connection_named_by_mcp_connection() {
        let toml = valid_openai_config().replace(
            "[connector.datadog.connection.default]\nsite = \"datadoghq.com\"\napi_key_env = \"DATADOG_API_KEY\"\napp_key_env = \"DATADOG_APP_KEY\"\n\n",
            "",
        );
        let toml = toml.replace("[ai]\n", &format!("{TWO_DATADOG_CONNECTIONS}\n[ai]\n"));
        let env = FixedEnvironment::with_overrides(&[
            ("DATADOG_READER_API_KEY", "reader-api"),
            ("DATADOG_READER_APP_KEY", "reader-app"),
        ]);

        let config = resolve_app_config(parse_runtime_config(&toml), &env)
            .expect("the other connection's keys are never read without a selector");

        assert_eq!(config.datadog_site, "ap1.datadoghq.com");
        assert_eq!(datadog_api_keys(&config), ("reader-api", "reader-app"));
    }

    #[test]
    fn requires_naming_the_mcp_connection_when_several_datadog_connections_are_defined() {
        let toml = valid_openai_config()
            .replace(
                "[connector.datadog.connection.default]\nsite = \"datadoghq.com\"\napi_key_env = \"DATADOG_API_KEY\"\napp_key_env = \"DATADOG_APP_KEY\"\n\n",
                "",
            )
            .replace(
                "[ai]\n",
                &format!("{}\n[ai]\n", TWO_DATADOG_CONNECTIONS.replace("mcp_connection = \"reader\"\n", "")),
            );
        let env = FixedEnvironment::with_overrides(&[]);

        let error = resolve_app_config(parse_runtime_config(&toml), &env)
            .expect_err("ambiguous datadog connection must fail");

        let message = error.to_string();
        assert!(
            message.contains("connector.datadog.mcp_connection"),
            "{message}"
        );
        assert!(message.contains("`other`, `reader`"), "{message}");
    }

    #[test]
    fn rejects_a_datadog_mcp_connection_that_is_not_defined() {
        let toml = valid_openai_config().replace(
            "[ai]\n",
            "[connector.datadog]\nmcp_connection = \"reader\"\n\n[ai]\n",
        );
        let env = FixedEnvironment::with_overrides(&[]);

        let error = resolve_app_config(parse_runtime_config(&toml), &env)
            .expect_err("unknown datadog connection must fail");

        assert!(
            error
                .to_string()
                .contains("unknown Datadog connection `reader`"),
            "{error}"
        );
    }

    #[test]
    fn datadog_defaults_apply_without_any_connection_table() {
        let env = FixedEnvironment::with_overrides(&[]);
        let toml = valid_openai_config().replace(
            "[connector.datadog.connection.default]\nsite = \"datadoghq.com\"\napi_key_env = \"DATADOG_API_KEY\"\napp_key_env = \"DATADOG_APP_KEY\"\n\n",
            "[connector.datadog]\n\n",
        );

        let config = resolve_app_config(parse_runtime_config(&toml), &env).expect("resolve");

        assert_eq!(config.datadog_site, "datadoghq.com");
        assert_eq!(datadog_api_keys(&config), ("dd-api-key", "dd-app-key"));
    }

    #[test]
    fn datadog_tools_keep_the_built_in_set_when_omitted() {
        let env = FixedEnvironment::with_overrides(&[]);

        let config = resolve_app_config(parse_runtime_config(&valid_openai_config()), &env)
            .expect("resolve");

        assert_eq!(config.datadog_tools, ToolSelection::default());
    }

    #[test]
    fn resolves_datadog_tools_and_disallowed_tools() {
        let env = FixedEnvironment::with_overrides(&[]);
        let toml = with_connector_tables(
            "[connector.datadog]\ntools = [\"search_datadog_*\", \"get_datadog_trace\"]\ndisallowed_tools = [\"*_security_*\"]\n",
        );

        let config = resolve_app_config(parse_runtime_config(&toml), &env).expect("resolve");

        let pattern = |value: &str| ToolNamePattern::new(value.to_string());
        assert_eq!(
            config.datadog_tools,
            ToolSelection {
                tools: Some(vec![
                    pattern("search_datadog_*"),
                    pattern("get_datadog_trace")
                ]),
                disallowed_tools: vec![pattern("*_security_*")],
            }
        );
    }

    #[test]
    fn reports_the_datadog_connection_in_a_missing_env_field() {
        let env = FixedEnvironment::with_overrides(&[("DATADOG_APP_KEY", "")]);
        let toml = valid_openai_config().replace(
            "[connector.datadog.connection.default]\nsite = \"datadoghq.com\"\napi_key_env = \"DATADOG_API_KEY\"\napp_key_env = \"DATADOG_APP_KEY\"\n\n",
            "",
        );

        let error = resolve_app_config(parse_runtime_config(&toml), &env)
            .expect_err("missing datadog app key must fail");

        match error {
            ConfigError::MissingRequiredEnv { env, field } => {
                assert_eq!(env, "DATADOG_APP_KEY");
                assert_eq!(field, "connector.datadog.connection.default.app_key_env");
            }
            other => panic!("expected missing-env error, got {other}"),
        }
    }

    const TWO_ESA_CONNECTIONS: &str = r#"[connector.esa]
agent_connection = "docs"

[connector.esa.connection.docs]
team_name = "docs"
access_token_env = "ESA_DOCS_ACCESS_TOKEN"

[connector.esa.connection.wiki]
team_name = "wiki"
access_token_env = "ESA_WIKI_ACCESS_TOKEN"
"#;

    #[test]
    fn esa_connector_uses_the_connection_named_by_agent_connection() {
        let env = FixedEnvironment::with_overrides(&[("ESA_DOCS_ACCESS_TOKEN", "docs-token")]);

        let config = resolve_app_config(
            parse_runtime_config(&with_connector_tables(TWO_ESA_CONNECTIONS)),
            &env,
        )
        .expect("the wiki connection's token is never read without a selector");

        let esa = config.esa.expect("esa config");
        assert_eq!(esa.team_name, "docs");
        assert_eq!(esa.access_token.expose(), "docs-token");
    }

    #[test]
    fn requires_naming_the_agent_connection_when_several_esa_connections_are_defined() {
        let toml = with_connector_tables(
            &TWO_ESA_CONNECTIONS.replace("agent_connection = \"docs\"\n", ""),
        );

        let error = resolve_app_config(
            parse_runtime_config(&toml),
            &FixedEnvironment::with_overrides(&[]),
        )
        .expect_err("ambiguous esa connection must fail");

        let message = error.to_string();
        assert!(
            message.contains("connector.esa.agent_connection"),
            "{message}"
        );
        assert!(message.contains("`docs`, `wiki`"), "{message}");
    }

    #[test]
    fn omits_esa_connector_when_no_connection_is_defined() {
        let env = FixedEnvironment::with_overrides(&[("ESA_ACCESS_TOKEN", "")]);

        let config = resolve_app_config(
            parse_runtime_config(&with_connector_tables("[connector.esa]\n")),
            &env,
        )
        .expect("resolve config");

        assert!(config.esa.is_none());
    }

    #[test]
    fn resolves_optional_esa_connector_when_configured() {
        let env = FixedEnvironment::with_overrides(&[]);
        let file_config = parse_runtime_config(&valid_openai_config().replace(
            "[ai]\n",
            r#"[connector.esa.connection.default]
team_name = "docs"
access_token_env = "ESA_ACCESS_TOKEN"

[ai]
"#,
        ));

        let config = resolve_app_config(file_config, &env).expect("resolve config");
        let esa = config.esa.expect("esa config");

        assert_eq!(esa.team_name, "docs");
        assert_eq!(esa.access_token.expose(), "esa-access-token");
    }

    #[test]
    fn omits_esa_connector_when_not_configured() {
        let env = FixedEnvironment::with_overrides(&[("ESA_ACCESS_TOKEN", "")]);
        let file_config = parse_runtime_config(&valid_openai_config());

        let config = resolve_app_config(file_config, &env).expect("resolve config");

        assert!(config.esa.is_none());
    }

    #[test]
    fn defaults_esa_access_token_env_when_omitted() {
        let env = FixedEnvironment::with_overrides(&[]);
        let file_config = parse_runtime_config(&valid_openai_config().replace(
            "[ai]\n",
            r#"[connector.esa.connection.default]
team_name = "docs"

[ai]
"#,
        ));

        let config = resolve_app_config(file_config, &env).expect("resolve config");

        assert_eq!(
            config.esa.expect("esa config").access_token.expose(),
            "esa-access-token"
        );
    }

    #[test]
    fn rejects_esa_connector_with_missing_access_token_env() {
        let env = FixedEnvironment::with_overrides(&[("ESA_ACCESS_TOKEN", "")]);
        let file_config = parse_runtime_config(&valid_openai_config().replace(
            "[ai]\n",
            r#"[connector.esa.connection.default]
team_name = "docs"

[ai]
"#,
        ));

        let error = resolve_app_config(file_config, &env)
            .expect_err("missing esa access token should fail");

        match error {
            ConfigError::MissingRequiredEnv { env, field } => {
                assert_eq!(env, "ESA_ACCESS_TOKEN");
                assert_eq!(field, "connector.esa.connection.default.access_token_env");
            }
            other => panic!("expected missing-env error, got {other}"),
        }
    }

    fn with_jira_connections(connections: &str) -> String {
        valid_openai_config().replace("[ai]\n", &format!("{connections}\n[ai]\n"))
    }

    const TWO_JIRA_CONNECTIONS: &str = r#"[connector.jira]
mcp_connection = "reader"

[connector.jira.connection.reader]
site = "acme.atlassian.net"
service_account_api_token_env = "JIRA_READER_API_TOKEN"

[connector.jira.connection.work_state]
site = "work.atlassian.net"
service_account_api_token_env = "JIRA_WORK_STATE_API_TOKEN"
"#;

    #[test]
    fn jira_connector_uses_the_connection_named_by_mcp_connection() {
        let env = FixedEnvironment::with_overrides(&[("JIRA_READER_API_TOKEN", "reader-token")]);
        let file_config = parse_runtime_config(&with_jira_connections(TWO_JIRA_CONNECTIONS));

        let config = resolve_app_config(file_config, &env)
            .expect("the work_state connection's token is never read without a selector");

        let jira = config.jira.expect("jira config");
        assert_eq!(jira.site, "acme.atlassian.net");
        assert_eq!(jira.service_account_api_token.expose(), "reader-token");
    }

    #[test]
    fn requires_naming_the_mcp_connection_when_several_jira_connections_are_defined() {
        let env = FixedEnvironment::with_overrides(&[]);
        let toml = with_jira_connections(TWO_JIRA_CONNECTIONS)
            .replace("mcp_connection = \"reader\"\n", "");

        let error = resolve_app_config(parse_runtime_config(&toml), &env)
            .expect_err("ambiguous jira connection must fail");

        let message = error.to_string();
        assert!(
            message.contains("connector.jira.mcp_connection"),
            "{message}"
        );
        assert!(message.contains("`reader`, `work_state`"), "{message}");
    }

    #[test]
    fn rejects_an_mcp_connection_that_is_not_defined() {
        let env = FixedEnvironment::with_overrides(&[]);
        let toml =
            with_jira_connections(TWO_JIRA_CONNECTIONS).replace("\"reader\"\n\n", "\"writer\"\n\n");

        let error = resolve_app_config(parse_runtime_config(&toml), &env)
            .expect_err("unknown jira connection must fail");

        let message = error.to_string();
        assert!(
            message.contains("unknown Jira connection `writer`"),
            "{message}"
        );
    }

    #[test]
    fn omits_jira_connector_when_no_connection_is_defined() {
        let env = FixedEnvironment::with_overrides(&[("JIRA_SERVICE_ACCOUNT_API_TOKEN", "")]);
        let file_config = parse_runtime_config(&with_jira_connections("[connector.jira]\n"));

        let config = resolve_app_config(file_config, &env).expect("resolve config");

        assert!(config.jira.is_none());
    }

    #[test]
    fn resolves_optional_jira_connector_when_configured() {
        let env = FixedEnvironment::with_overrides(&[]);
        let file_config = parse_runtime_config(&valid_openai_config().replace(
            "[ai]\n",
            r#"[connector.jira.connection.default]
site = "acme.atlassian.net"
service_account_api_token_env = "JIRA_SERVICE_ACCOUNT_API_TOKEN"

[ai]
"#,
        ));

        let config = resolve_app_config(file_config, &env).expect("resolve config");
        let jira = config.jira.expect("jira config");

        assert_eq!(jira.site, "acme.atlassian.net");
        assert_eq!(
            jira.service_account_api_token.expose(),
            "jira-service-connection-token"
        );
    }

    #[test]
    fn omits_jira_connector_when_not_configured() {
        let env = FixedEnvironment::with_overrides(&[("JIRA_SERVICE_ACCOUNT_API_TOKEN", "")]);
        let file_config = parse_runtime_config(&valid_openai_config());

        let config = resolve_app_config(file_config, &env).expect("resolve config");

        assert!(config.jira.is_none());
    }

    #[test]
    fn defaults_jira_service_account_api_token_env_when_omitted() {
        let env = FixedEnvironment::with_overrides(&[]);
        let file_config = parse_runtime_config(&valid_openai_config().replace(
            "[ai]\n",
            r#"[connector.jira.connection.default]
site = "acme.atlassian.net"

[ai]
"#,
        ));

        let config = resolve_app_config(file_config, &env).expect("resolve config");

        assert_eq!(
            config
                .jira
                .expect("jira config")
                .service_account_api_token
                .expose(),
            "jira-service-connection-token"
        );
    }

    #[test]
    fn rejects_jira_connector_with_missing_service_account_api_token_env() {
        let env = FixedEnvironment::with_overrides(&[("JIRA_SERVICE_ACCOUNT_API_TOKEN", "")]);
        let file_config = parse_runtime_config(&valid_openai_config().replace(
            "[ai]\n",
            r#"[connector.jira.connection.default]
site = "acme.atlassian.net"

[ai]
"#,
        ));

        let error = resolve_app_config(file_config, &env)
            .expect_err("missing jira service account api token should fail");

        match error {
            ConfigError::MissingRequiredEnv { env, field } => {
                assert_eq!(env, "JIRA_SERVICE_ACCOUNT_API_TOKEN");
                assert_eq!(
                    field,
                    "connector.jira.connection.default.service_account_api_token_env"
                );
            }
            other => panic!("expected missing-env error, got {other}"),
        }
    }

    #[test]
    fn defaults_server_port_at_parse_time_when_omitted() {
        let env = FixedEnvironment::with_overrides(&[]);
        let file_config =
            parse_runtime_config(&valid_openai_config().replace("[server]\nport = 3000\n\n", ""));

        assert_eq!(file_config.server.port, 3000);

        let config = resolve_app_config(file_config, &env).expect("resolve config");

        assert_eq!(config.port, 3000);
    }

    #[test]
    fn defaults_socket_mode_to_true_when_omitted() {
        let env = FixedEnvironment::with_overrides(&[]);
        let file_config = parse_file_config(
            Path::new(TEST_PATH),
            r#"
version = 1

[server]
port = 3000

[conversation]
language = "English"

[channel.slack]

[ai]
default_backend = "primary"

[ai.backends.primary]
provider = "openai"
model = "gpt-5.3-codex"
api_key_env = "LLM_OPENAI_API_KEY"

[connector.datadog.connection.default]
site = "datadoghq.com"
api_key_env = "DATADOG_API_KEY"
app_key_env = "DATADOG_APP_KEY"

[connector.github]
mcp_url = "https://api.githubcopilot.com/mcp/"
search_scope_org = "example-org"

[connector.github.connection.default]
app_id = "12345"
installation_id = "67890"
private_key_env = "GITHUB_APP_PRIVATE_KEY"
"#,
        )
        .expect("parse runtime config");

        let config = resolve_app_config(file_config, &env).expect("resolve config");

        match config.slack_connection_mode {
            SlackConnectionMode::SocketMode { app_token } => {
                assert_eq!(app_token.expose(), "xapp-test-token");
            }
            SlackConnectionMode::Http => panic!("expected socket mode"),
        }
        assert!(config.slack_signing_secret.is_none());
    }

    #[test]
    fn defaults_env_reference_fields_when_omitted() {
        let env = FixedEnvironment::with_overrides(&[]);
        let file_config = parse_runtime_config(
            &valid_openai_config()
                .replace("[channel.slack.auth]\nbot_token_env = \"SLACK_BOT_TOKEN\"\n\n", "")
                .replace("[channel.slack.socket]\napp_token_env = \"SLACK_APP_TOKEN\"\n\n", "")
                .replacen("api_key_env = \"LLM_OPENAI_API_KEY\"\n", "", 1)
                .replace(
                    "[connector.datadog.connection.default]\nsite = \"datadoghq.com\"\napi_key_env = \"DATADOG_API_KEY\"\napp_key_env = \"DATADOG_APP_KEY\"\n\n",
                    "",
                )
                .replace("site = \"datadoghq.com\"\n", "")
                .replace("mcp_url = \"https://api.githubcopilot.com/mcp/\"\n", "")
                .replace("private_key_env = \"GITHUB_APP_PRIVATE_KEY\"\n", ""),
        );

        let config = resolve_app_config(file_config, &env).expect("resolve config");

        assert_eq!(config.slack_bot_token.expose(), "xoxb-test");
        match &config.slack_connection_mode {
            SlackConnectionMode::SocketMode { app_token } => {
                assert_eq!(app_token.expose(), "xapp-test-token");
            }
            SlackConnectionMode::Http => panic!("expected socket mode"),
        }
        assert_eq!(datadog_api_keys(&config), ("dd-api-key", "dd-app-key"));
        assert_eq!(config.datadog_site, "datadoghq.com");
        assert_eq!(config.github.url, "https://api.githubcopilot.com/mcp/");
        assert_eq!(
            config.github.private_key.expose(),
            "-----BEGIN RSA PRIVATE KEY-----\nabc\n-----END RSA PRIVATE KEY-----"
        );

        match config.llm.provider {
            LlmProviderConfig::OpenAi(provider) => {
                assert_eq!(provider.api_key.expose(), "openai-api-key");
            }
            _ => panic!("expected openai provider"),
        }
    }

    #[test]
    fn defaults_http_signing_secret_env_when_section_is_omitted() {
        let env = FixedEnvironment::with_overrides(&[]);
        let file_config = parse_runtime_config(&valid_http_config().replace(
            "[channel.slack.http]\nsigning_secret_env = \"SLACK_SIGNING_SECRET\"\n\n",
            "",
        ));

        let config = resolve_app_config(file_config, &env).expect("resolve config");

        assert_eq!(config.slack_connection_mode, SlackConnectionMode::Http);
        assert_eq!(
            config
                .slack_signing_secret
                .as_ref()
                .expect("http signing secret")
                .expose(),
            "signing-secret"
        );
    }

    #[test]
    fn resolves_slack_actor_authorization_from_toml_without_normalization() {
        let env = FixedEnvironment::with_overrides(&[]);
        let file_config = parse_runtime_config(&valid_openai_config().replace(
            "[ai]\n",
            r#"[channel.slack.authorization.actors]
user_ids = ["u001", "W002", "U001"]
user_group_ids = ["s001", "S001"]
allow_bot = true

[ai]
"#,
        ));

        let config = resolve_app_config(file_config, &env).expect("resolve config");
        let actors = config
            .slack_authorization
            .expect("slack authorization config")
            .actors
            .expect("actor authorization");

        assert_eq!(
            actors.user_ids,
            Some(vec![
                "u001".to_string(),
                "W002".to_string(),
                "U001".to_string()
            ])
        );
        assert_eq!(
            actors.user_group_ids,
            Some(vec!["s001".to_string(), "S001".to_string()])
        );
        assert!(actors.allow_bot);
    }

    #[test]
    fn preserves_empty_slack_authorization_arrays_as_configured_conditions() {
        let env = FixedEnvironment::with_overrides(&[]);
        let file_config = parse_runtime_config(&valid_openai_config().replace(
            "[ai]\n",
            r#"[channel.slack.authorization.actors]
user_ids = []

[ai]
"#,
        ));

        let config = resolve_app_config(file_config, &env).expect("resolve config");
        let actors = config
            .slack_authorization
            .expect("slack authorization config")
            .actors
            .expect("actor authorization");

        assert_eq!(actors.user_ids, Some(Vec::new()));
        assert_eq!(actors.user_group_ids, None);
        assert!(!actors.allow_bot);
    }

    #[test]
    fn resolves_slack_authorization_allow_bot_without_user_allowlists() {
        let env = FixedEnvironment::with_overrides(&[]);
        let file_config = parse_runtime_config(&valid_openai_config().replace(
            "[ai]\n",
            r#"[channel.slack.authorization.actors]
allow_bot = true

[ai]
"#,
        ));

        let config = resolve_app_config(file_config, &env).expect("resolve config");
        let actors = config
            .slack_authorization
            .expect("slack authorization config")
            .actors
            .expect("actor authorization");

        assert_eq!(actors.user_ids, None);
        assert_eq!(actors.user_group_ids, None);
        assert!(actors.allow_bot);
    }

    #[test]
    fn resolves_slack_channels_table_without_normalization() {
        let env = FixedEnvironment::with_overrides(&[]);
        let file_config = parse_runtime_config(&valid_openai_config().replace(
            "[ai]\n",
            r#"[[channel.slack.channels]]
names = [" Alerts-PROD ", "alerts-*"]
auto_response = true
auto_response_policy = "React to incidents."

[[channel.slack.channels]]
names = ["team-sre"]

[[channel.slack.channels]]
names = ["aws-health"]
mention = false
auto_response = true
auto_response_policy = "React to AWS health notices."

[ai]
"#,
        ));

        let config = resolve_app_config(file_config, &env).expect("resolve config");

        assert_eq!(config.slack_channels.len(), 3);
        let first = &config.slack_channels[0];
        assert_eq!(
            first
                .names
                .iter()
                .map(|pattern| pattern.as_str().to_string())
                .collect::<Vec<_>>(),
            vec![" Alerts-PROD ".to_string(), "alerts-*".to_string()]
        );
        assert!(first.mention);
        assert!(first.auto_response);
        assert_eq!(
            first.auto_response_policy.as_deref(),
            Some("React to incidents.")
        );

        let mention_patterns = config
            .mention_channel_patterns()
            .iter()
            .map(|pattern| pattern.as_str().to_string())
            .collect::<Vec<_>>();
        assert_eq!(
            mention_patterns,
            vec![" Alerts-PROD ", "alerts-*", "team-sre"]
        );

        let auto_response_policies = config
            .auto_response_channels()
            .map(|channel| channel.auto_response_policy.clone())
            .collect::<Vec<_>>();
        assert_eq!(
            auto_response_policies,
            vec![
                Some("React to incidents.".to_string()),
                Some("React to AWS health notices.".to_string())
            ]
        );
    }

    #[test]
    fn resolves_auto_response_channel_without_policy() {
        let env = FixedEnvironment::with_overrides(&[]);
        let file_config = parse_runtime_config(&valid_openai_config().replace(
            "[ai]\n",
            r#"[[channel.slack.channels]]
names = ["alerts-*"]
auto_response = true

[ai]
"#,
        ));

        let config = resolve_app_config(file_config, &env).expect("resolve config");
        let channel = config
            .auto_response_channels()
            .next()
            .expect("auto-response channel");

        assert_eq!(channel.auto_response_policy, None);
        assert!(config.judge_llm.is_some());
    }

    #[test]
    fn rejects_channel_entry_with_mention_and_auto_response_disabled() {
        let env = FixedEnvironment::with_overrides(&[]);
        let file_config = parse_runtime_config(&valid_openai_config().replace(
            "[ai]\n",
            r#"[[channel.slack.channels]]
names = ["team-sre"]

[[channel.slack.channels]]
names = ["alerts-*"]
mention = false
auto_response = false

[ai]
"#,
        ));

        let error =
            resolve_app_config(file_config, &env).expect_err("meaningless entry should fail");

        match error {
            ConfigError::InvalidValue { field, message } => {
                assert_eq!(field, "channel.slack.channels[1]");
                assert!(message.contains("mention"), "{message}");
            }
            other => panic!("expected invalid-value error, got {other}"),
        }
    }

    #[test]
    fn omits_judge_llm_when_no_auto_response_channels_are_configured() {
        let env = FixedEnvironment::with_overrides(&[]);
        let file_config = parse_runtime_config(&valid_openai_config().replace(
            "[ai]\n",
            r#"[[channel.slack.channels]]
names = ["team-sre"]

[ai]
"#,
        ));

        let config = resolve_app_config(file_config, &env).expect("resolve config");

        assert!(config.judge_llm.is_none());
    }

    #[test]
    fn defaults_judge_backend_to_default_backend() {
        let env = FixedEnvironment::with_overrides(&[]);
        let file_config = parse_runtime_config(&valid_openai_config().replace(
            "[ai]\n",
            r#"[[channel.slack.channels]]
names = ["alerts-*"]
auto_response = true
auto_response_policy = "React to incidents."

[ai]
"#,
        ));

        let config = resolve_app_config(file_config, &env).expect("resolve config");

        match config.judge_llm.expect("judge llm config") {
            JudgeProviderConfig::OpenAi { model, api_key } => {
                assert_eq!(model, "gpt-5.3-codex");
                assert_eq!(api_key.expose(), "openai-api-key");
            }
            other => panic!("expected openai judge provider, got {other:?}"),
        }
    }

    #[test]
    fn resolves_judge_backend_with_provider_different_from_lead() {
        let env = FixedEnvironment::with_overrides(&[]);
        let file_config = parse_runtime_config(
            &valid_openai_config()
                .replace(
                    "[ai]\n",
                    r#"[[channel.slack.channels]]
names = ["alerts-*"]
auto_response = true
auto_response_policy = "React to incidents."

[ai]
"#,
                )
                .replace(
                    "default_backend = \"primary\"",
                    "default_backend = \"primary\"\njudge_backend = \"fast\"",
                ),
        );

        let config = resolve_app_config(file_config, &env).expect("resolve config");

        match config.llm.provider {
            LlmProviderConfig::OpenAi(_) => {}
            other => panic!("expected openai lead provider, got {other:?}"),
        }
        match config.judge_llm.expect("judge llm config") {
            JudgeProviderConfig::Anthropic { model, api_key } => {
                assert_eq!(model, "claude-haiku-4-5");
                assert_eq!(api_key.expose(), "anthropic-api-key");
            }
            other => panic!("expected anthropic judge provider, got {other:?}"),
        }
    }

    #[test]
    fn resolves_judge_backend_aws_assume_role_arn_for_bedrock() {
        let env = FixedEnvironment::with_overrides(&[]);
        let file_config = parse_runtime_config(
            &valid_bedrock_config_with_distinct_backends()
                .replace(
                    "[ai]\n",
                    r#"[[channel.slack.channels]]
names = ["alerts-*"]
auto_response = true
auto_response_policy = "React to incidents."

[ai]
"#,
                )
                .replace(
                    "lead_backend = \"bedrock_claude\"",
                    "lead_backend = \"bedrock_claude\"\njudge_backend = \"bedrock_kimi\"",
                ),
        );

        let config = resolve_app_config(file_config, &env).expect("resolve config");

        match config.judge_llm.expect("judge llm config") {
            JudgeProviderConfig::Bedrock { model_id, aws } => {
                assert_eq!(model_id, "moonshotai.kimi-k2.5");
                assert_eq!(
                    aws.assume_role_arn.as_deref(),
                    Some("arn:aws:iam::222222222222:role/ReiliSubAgent")
                );
                assert_eq!(
                    aws.profile.as_deref(),
                    Some("reiwa5.stg.AdministratorAccess")
                );
            }
            other => panic!("expected bedrock judge provider, got {other:?}"),
        }
    }

    #[test]
    fn rejects_unknown_judge_backend() {
        let env = FixedEnvironment::with_overrides(&[]);
        let file_config = parse_runtime_config(
            &valid_openai_config()
                .replace(
                    "[ai]\n",
                    r#"[[channel.slack.channels]]
names = ["alerts-*"]
auto_response = true
auto_response_policy = "React to incidents."

[ai]
"#,
                )
                .replace(
                    "default_backend = \"primary\"",
                    "default_backend = \"primary\"\njudge_backend = \"missing\"",
                ),
        );

        let error = resolve_app_config(file_config, &env).expect_err("invalid judge backend");

        match error {
            ConfigError::InvalidValue { field, message } => {
                assert_eq!(field, "ai.judge_backend");
                assert!(message.contains("unknown backend `missing`"), "{message}");
            }
            other => panic!("expected invalid-value error, got {other}"),
        }
    }

    #[test]
    fn keeps_slack_authorization_actor_ids_without_format_validation() {
        let env = FixedEnvironment::with_overrides(&[]);
        let file_config = parse_runtime_config(&valid_openai_config().replace(
            "[ai]\n",
            r#"[channel.slack.authorization.actors]
user_ids = ["S001"]
user_group_ids = ["U001"]

[ai]
"#,
        ));

        let config = resolve_app_config(file_config, &env).expect("resolve config");
        let actors = config
            .slack_authorization
            .expect("slack authorization config")
            .actors
            .expect("actor authorization");

        assert_eq!(actors.user_ids, Some(vec!["S001".to_string()]));
        assert_eq!(actors.user_group_ids, Some(vec!["U001".to_string()]));
        assert!(!actors.allow_bot);
    }

    #[test]
    fn defaults_anthropic_api_key_env_when_omitted() {
        let env = FixedEnvironment::with_overrides(&[]);
        let file_config = parse_runtime_config(
            &valid_anthropic_config().replace("api_key_env = \"LLM_ANTHROPIC_API_KEY\"\n", ""),
        );

        let config = resolve_app_config(file_config, &env).expect("resolve config");

        match config.llm.provider {
            LlmProviderConfig::Anthropic(provider) => {
                assert_eq!(provider.api_key.expose(), "anthropic-api-key");
            }
            _ => panic!("expected anthropic provider"),
        }
    }

    #[test]
    fn rejects_unsupported_version() {
        let env = FixedEnvironment::with_overrides(&[]);
        let file_config =
            parse_runtime_config(&valid_openai_config().replace("version = 1", "version = 2"));

        let error = resolve_app_config(file_config, &env).expect_err("unsupported version");

        match error {
            ConfigError::UnsupportedVersion { found } => assert_eq!(found, 2),
            other => panic!("expected unsupported-version error, got {other}"),
        }
    }

    #[test]
    fn rejects_unknown_default_backend() {
        let env = FixedEnvironment::with_overrides(&[]);
        let file_config = parse_runtime_config(&valid_openai_config().replace(
            "default_backend = \"primary\"",
            "default_backend = \"missing\"",
        ));

        let error = resolve_app_config(file_config, &env).expect_err("invalid backend");

        match error {
            ConfigError::InvalidValue { field, message } => {
                assert_eq!(field, "ai.default_backend");
                assert!(message.contains("unknown backend `missing`"));
            }
            other => panic!("expected invalid-value error, got {other}"),
        }
    }

    #[test]
    fn defaults_sub_agent_model_to_lead_model_when_overrides_omitted() {
        let env = FixedEnvironment::with_overrides(&[]);
        let file_config = parse_runtime_config(&valid_openai_config());

        let config = resolve_app_config(file_config, &env).expect("resolve config");

        match config.llm.provider {
            LlmProviderConfig::OpenAi(provider) => {
                assert_eq!(provider.model, "gpt-5.3-codex");
                assert_eq!(provider.sub_agent_model, "gpt-5.3-codex");
            }
            _ => panic!("expected openai provider"),
        }
    }

    #[test]
    fn resolves_distinct_lead_and_sub_agent_models_within_same_provider() {
        let env = FixedEnvironment::with_overrides(&[]);
        let file_config = parse_runtime_config(
            &valid_openai_config()
                .replace(
                    r#"[ai.backends.fast]
provider = "anthropic"
model = "claude-haiku-4-5"
api_key_env = "LLM_ANTHROPIC_API_KEY"
"#,
                    r#"[ai.backends.fast]
provider = "openai"
model = "gpt-5.3-mini"
api_key_env = "LLM_OPENAI_API_KEY"
"#,
                )
                .replace(
                    "default_backend = \"primary\"",
                    "default_backend = \"primary\"\nlead_backend = \"primary\"\nsub_agent_backend = \"fast\"",
                ),
        );

        let config = resolve_app_config(file_config, &env).expect("resolve config");

        match config.llm.provider {
            LlmProviderConfig::OpenAi(provider) => {
                assert_eq!(provider.model, "gpt-5.3-codex");
                assert_eq!(provider.sub_agent_model, "gpt-5.3-mini");
            }
            _ => panic!("expected openai provider"),
        }
    }

    #[test]
    fn rejects_lead_and_sub_agent_backends_with_different_providers() {
        let env = FixedEnvironment::with_overrides(&[]);
        let file_config = parse_runtime_config(&valid_openai_config().replace(
            "default_backend = \"primary\"",
            "default_backend = \"primary\"\nlead_backend = \"primary\"\nsub_agent_backend = \"fast\"",
        ));

        let error = resolve_app_config(file_config, &env).expect_err("provider mismatch");

        match error {
            ConfigError::InvalidValue { field, message } => {
                assert_eq!(field, "ai.sub_agent_backend");
                assert!(message.contains("provider `anthropic`"), "{message}");
                assert!(message.contains("provider `openai`"), "{message}");
            }
            other => panic!("expected invalid-value error, got {other}"),
        }
    }

    #[test]
    fn rejects_unknown_sub_agent_backend() {
        let env = FixedEnvironment::with_overrides(&[]);
        let file_config = parse_runtime_config(&valid_openai_config().replace(
            "default_backend = \"primary\"",
            "default_backend = \"primary\"\nsub_agent_backend = \"missing\"",
        ));

        let error = resolve_app_config(file_config, &env).expect_err("invalid sub-agent backend");

        match error {
            ConfigError::InvalidValue { field, message } => {
                assert_eq!(field, "ai.sub_agent_backend");
                assert!(message.contains("unknown backend `missing`"), "{message}");
            }
            other => panic!("expected invalid-value error, got {other}"),
        }
    }

    #[test]
    fn defaults_web_search_backend_to_lead_backend_when_omitted() {
        let env = FixedEnvironment::with_overrides(&[]);
        let file_config = parse_runtime_config(&valid_openai_config());

        let config = resolve_app_config(file_config, &env).expect("resolve config");

        match config.web_search_llm.expect("web search provider") {
            WebSearchProviderConfig::OpenAi { api_key } => {
                assert_eq!(api_key.expose(), "openai-api-key");
            }
            other => panic!("expected openai web search provider, got {other:?}"),
        }
    }

    #[test]
    fn resolves_web_search_backend_with_provider_different_from_lead() {
        let env = FixedEnvironment::with_overrides(&[]);
        let file_config = parse_runtime_config(&valid_openai_config().replace(
            "default_backend = \"primary\"",
            "default_backend = \"primary\"\nweb_search_backend = \"fast\"",
        ));

        let config = resolve_app_config(file_config, &env).expect("resolve config");

        match config.llm.provider {
            LlmProviderConfig::OpenAi(_) => {}
            other => panic!("expected openai lead provider, got {other:?}"),
        }
        match config.web_search_llm.expect("web search provider") {
            WebSearchProviderConfig::Anthropic { model, api_key } => {
                assert_eq!(model, "claude-haiku-4-5");
                assert_eq!(api_key.expose(), "anthropic-api-key");
            }
            other => panic!("expected anthropic web search provider, got {other:?}"),
        }
    }

    #[test]
    fn rejects_unknown_web_search_backend() {
        let env = FixedEnvironment::with_overrides(&[]);
        let file_config = parse_runtime_config(&valid_openai_config().replace(
            "default_backend = \"primary\"",
            "default_backend = \"primary\"\nweb_search_backend = \"missing\"",
        ));

        let error = resolve_app_config(file_config, &env).expect_err("invalid web search backend");

        match error {
            ConfigError::InvalidValue { field, message } => {
                assert_eq!(field, "ai.web_search_backend");
                assert!(message.contains("unknown backend `missing`"), "{message}");
            }
            other => panic!("expected invalid-value error, got {other}"),
        }
    }

    #[test]
    fn rejects_explicit_web_search_backend_using_unsupported_provider() {
        let env = FixedEnvironment::with_overrides(&[]);
        let file_config = parse_runtime_config(
            &valid_openai_config()
                .replace(
                    "[ai.backends.fast]\nprovider = \"anthropic\"",
                    "[ai.backends.fast]\nprovider = \"bedrock\"\nmodel_id = \"anthropic.claude-3-7-sonnet-20250219-v1:0\"",
                )
                .replace(
                    "model = \"claude-haiku-4-5\"\napi_key_env = \"LLM_ANTHROPIC_API_KEY\"\n",
                    "",
                )
                .replace(
                    "default_backend = \"primary\"",
                    "default_backend = \"primary\"\nweb_search_backend = \"fast\"",
                ),
        );

        let error =
            resolve_app_config(file_config, &env).expect_err("unsupported web search provider");

        match error {
            ConfigError::InvalidValue { field, message } => {
                assert_eq!(field, "ai.web_search_backend");
                assert!(message.contains("provider `bedrock`"), "{message}");
                assert!(
                    message.contains("only supports `openai` and `anthropic`"),
                    "{message}"
                );
            }
            other => panic!("expected invalid-value error, got {other}"),
        }
    }

    #[test]
    fn rejects_web_search_fallback_to_lead_backend_using_unsupported_provider() {
        let env = FixedEnvironment::with_overrides(&[]);
        let file_config = parse_runtime_config(
            &valid_bedrock_config().replace("web_search_backend = \"web_search\"\n", ""),
        );

        let error =
            resolve_app_config(file_config, &env).expect_err("unsupported web search provider");

        match error {
            ConfigError::InvalidValue { field, message } => {
                assert_eq!(field, "ai.default_backend");
                assert!(message.contains("provider `bedrock`"), "{message}");
                assert!(message.contains("ai.web_search_backend"), "{message}");
            }
            other => panic!("expected invalid-value error, got {other}"),
        }
    }

    fn parse_runtime_config(toml: &str) -> crate::config::file::FileConfig {
        parse_file_config(Path::new(TEST_PATH), toml).expect("parse runtime config")
    }

    fn valid_openai_config() -> String {
        r#"
version = 1

[server]
port = 3000

[conversation]
language = "English"

[channel.slack]
socket_mode = true

[channel.slack.auth]
bot_token_env = "SLACK_BOT_TOKEN"

[channel.slack.socket]
app_token_env = "SLACK_APP_TOKEN"

[channel.slack.http]
signing_secret_env = "SLACK_SIGNING_SECRET"

[ai]
default_backend = "primary"

[ai.backends.primary]
provider = "openai"
model = "gpt-5.3-codex"
api_key_env = "LLM_OPENAI_API_KEY"

[ai.backends.fast]
provider = "anthropic"
model = "claude-haiku-4-5"
api_key_env = "LLM_ANTHROPIC_API_KEY"

[connector.datadog.connection.default]
site = "datadoghq.com"
api_key_env = "DATADOG_API_KEY"
app_key_env = "DATADOG_APP_KEY"

[connector.github]
mcp_url = "https://api.githubcopilot.com/mcp/"
search_scope_org = "example-org"

[connector.github.connection.default]
app_id = "12345"
installation_id = "67890"
private_key_env = "GITHUB_APP_PRIVATE_KEY"
"#
        .to_string()
    }

    fn valid_http_config() -> String {
        valid_openai_config().replace("socket_mode = true", "socket_mode = false")
    }

    fn valid_anthropic_config() -> String {
        valid_openai_config()
            .replace(
                "default_backend = \"primary\"",
                "default_backend = \"fast\"",
            )
            .replace(
                "model = \"claude-haiku-4-5\"",
                "model = \"claude-sonnet-4-6\"",
            )
    }

    fn base_config_with_ai_block(ai_block: &str) -> String {
        format!(
            r#"
version = 1

[server]
port = 3000

[conversation]
language = "English"

[channel.slack]
socket_mode = true

[channel.slack.auth]
bot_token_env = "SLACK_BOT_TOKEN"

[channel.slack.socket]
app_token_env = "SLACK_APP_TOKEN"

{ai_block}
[connector.datadog.connection.default]
site = "datadoghq.com"
api_key_env = "DATADOG_API_KEY"
app_key_env = "DATADOG_APP_KEY"

[connector.github]
mcp_url = "https://api.githubcopilot.com/mcp/"
search_scope_org = "example-org"

[connector.github.connection.default]
app_id = "12345"
installation_id = "67890"
private_key_env = "GITHUB_APP_PRIVATE_KEY"
"#
        )
    }

    fn valid_bedrock_config() -> String {
        base_config_with_ai_block(
            r#"[ai]
default_backend = "bedrock"
web_search_backend = "web_search"

[ai.backends.bedrock]
provider = "bedrock"
model_id = "anthropic.claude-3-7-sonnet-20250219-v1:0"
aws_profile = "prod-sso"
aws_region = "ap-northeast-1"

[ai.backends.web_search]
provider = "openai"
model = "gpt-5.4"
api_key_env = "LLM_OPENAI_API_KEY"

"#,
        )
    }

    fn valid_bedrock_config_with_distinct_backends() -> String {
        base_config_with_ai_block(
            r#"[ai]
default_backend = "bedrock_kimi"
lead_backend = "bedrock_claude"
sub_agent_backend = "bedrock_kimi"
web_search_backend = "web_search"

[ai.backends.bedrock_claude]
provider = "bedrock"
model_id = "us.anthropic.claude-sonnet-5"
aws_region = "us-east-1"
aws_profile = "reiwa5.stg.AdministratorAccess"
aws_assume_role_arn = "arn:aws:iam::111111111111:role/ReiliLead"

[ai.backends.bedrock_kimi]
provider = "bedrock"
model_id = "moonshotai.kimi-k2.5"
aws_region = "ap-northeast-1"
aws_profile = "reiwa5.stg.AdministratorAccess"
aws_assume_role_arn = "arn:aws:iam::222222222222:role/ReiliSubAgent"

[ai.backends.web_search]
provider = "openai"
model = "gpt-5.4"
api_key_env = "LLM_OPENAI_API_KEY"

"#,
        )
    }

    fn valid_bedrock_mantle_config_with_distinct_backends() -> String {
        base_config_with_ai_block(
            r#"[ai]
default_backend = "mantle_iam"
lead_backend = "mantle_api_key"
sub_agent_backend = "mantle_iam"
web_search_backend = "web_search"

[ai.backends.mantle_api_key]
provider = "bedrock_mantle"
model_id = "openai.gpt-5.6-sol"
aws_region = "us-east-1"
api_key_env = "LLM_BEDROCK_MANTLE_API_KEY"

[ai.backends.mantle_iam]
provider = "bedrock_mantle"
model_id = "openai.gpt-5.6-terra"
aws_region = "ap-northeast-1"
aws_profile = "prod-sso"
aws_assume_role_arn = "arn:aws:iam::111111111111:role/ReiliMantle"

[ai.backends.web_search]
provider = "openai"
model = "gpt-5.4"
api_key_env = "LLM_OPENAI_API_KEY"

"#,
        )
    }

    fn valid_vertex_ai_config() -> String {
        base_config_with_ai_block(
            r#"[ai]
default_backend = "vertex"
web_search_backend = "web_search"

[ai.backends.vertex]
provider = "vertexai"
project_id = "example-project"
location = "global"
model_id = "gemini-2.5-pro"

[ai.backends.web_search]
provider = "openai"
model = "gpt-5.4"
api_key_env = "LLM_OPENAI_API_KEY"

"#,
        )
    }

    const OBJECTIVE_TOML: &str = r#"
[work_state.github]
repository = "example-org/reili-work"

[[objectives]]
id = "checkout-reliability"
description = """
Continuously improve checkout service reliability.
"""
schedule = "0 */6 * * *"
timezone = "Asia/Tokyo"
report_channel = "C0123456789"
enabled = true

[objectives.budget]
max_cycle_minutes = 20
max_llm_tokens_per_cycle = 400000
"#;

    #[test]
    fn resolves_objectives_work_state_and_autonomy() {
        let env = FixedEnvironment::with_overrides(&[]);
        let toml = format!("{}\n{OBJECTIVE_TOML}", valid_openai_config());

        let config = resolve_app_config(parse_runtime_config(&toml), &env).expect("resolve");

        assert_eq!(config.objectives.len(), 1);
        let objective = &config.objectives[0];
        assert_eq!(objective.id.as_str(), "checkout-reliability");
        assert_eq!(objective.budget.max_cycle_duration_secs, 1_200);
        assert_eq!(objective.budget.max_llm_tokens_per_cycle, 400_000);
        let Some(WorkStateConfig::GitHub(work_state)) = config.work_state else {
            panic!("expected the GitHub work state backend");
        };
        assert_eq!(work_state.repository.to_string(), "example-org/reili-work");
        assert_eq!(work_state.app_id, "12345", "defaults to the connector App");
        assert!(work_state.private_key.expose().contains('\n'));
    }

    #[test]
    fn rejects_a_malformed_work_state_repository() {
        let env = FixedEnvironment::with_overrides(&[]);
        let toml = format!(
            "{}\n{}",
            valid_openai_config(),
            OBJECTIVE_TOML.replace("example-org/reili-work", "reili-work")
        );

        let error = resolve_app_config(parse_runtime_config(&toml), &env).expect_err("malformed");

        assert!(error.to_string().contains("work_state.github.repository"));
    }

    #[test]
    fn objectives_require_a_work_state_repository() {
        let env = FixedEnvironment::with_overrides(&[]);
        let toml = format!(
            "{}\n{}",
            valid_openai_config(),
            OBJECTIVE_TOML.replace(
                "[work_state.github]\nrepository = \"example-org/reili-work\"\n",
                ""
            )
        );

        let error = resolve_app_config(parse_runtime_config(&toml), &env).expect_err("missing");

        assert!(error.to_string().contains("work_state.github"));
    }

    fn with_separate_work_state_connection(toml: &str) -> String {
        toml.replace(
            "search_scope_org = \"example-org\"\n",
            "search_scope_org = \"example-org\"\nmcp_connection = \"reader\"\n",
        )
        .replace(
            "[connector.github.connection.default]",
            "[connector.github.connection.reader]",
        ) + r#"
[connector.github.connection.work_state]
app_id = "99999"
installation_id = "4242"
private_key_env = "WORK_STATE_APP_PRIVATE_KEY"
"#
    }

    fn work_state_environment() -> FixedEnvironment {
        FixedEnvironment::with_overrides(&[("WORK_STATE_APP_PRIVATE_KEY", "work-state-key")])
    }

    #[test]
    fn work_state_authenticates_with_its_own_named_github_connection() {
        let toml = with_separate_work_state_connection(&format!(
            "{}\n{}",
            valid_openai_config(),
            OBJECTIVE_TOML.replace(
                "repository = \"example-org/reili-work\"\n",
                "repository = \"example-org/reili-work\"\nconnection = \"work_state\"\n"
            )
        ));

        let config = resolve_app_config(parse_runtime_config(&toml), &work_state_environment())
            .expect("resolve");

        assert_eq!(config.github.app_id, "12345");
        assert_eq!(config.github.installation_id, 67890);
        assert!(config.github.private_key.expose().contains("BEGIN RSA"));
        let Some(WorkStateConfig::GitHub(work_state)) = config.work_state else {
            panic!("expected the GitHub work state backend");
        };
        assert_eq!(work_state.app_id, "99999");
        assert_eq!(work_state.installation_id, 4242);
        assert_eq!(work_state.private_key.expose(), "work-state-key");
    }

    #[test]
    fn work_state_defaults_to_the_only_github_connection() {
        let toml = format!("{}\n{OBJECTIVE_TOML}", valid_openai_config());

        let config = resolve_app_config(
            parse_runtime_config(&toml),
            &FixedEnvironment::with_overrides(&[]),
        )
        .expect("resolve");

        let Some(WorkStateConfig::GitHub(work_state)) = config.work_state else {
            panic!("expected the GitHub work state backend");
        };
        assert_eq!(work_state.app_id, config.github.app_id);
        assert_eq!(
            work_state.private_key.expose(),
            config.github.private_key.expose()
        );
    }

    #[test]
    fn rejects_a_config_without_any_github_connection() {
        let toml = valid_openai_config().replace(
            "[connector.github.connection.default]\napp_id = \"12345\"\ninstallation_id = \"67890\"\nprivate_key_env = \"GITHUB_APP_PRIVATE_KEY\"\n",
            "",
        );

        let error = resolve_app_config(
            parse_runtime_config(&toml),
            &FixedEnvironment::with_overrides(&[]),
        )
        .expect_err("a GitHub connection is required");

        let message = error.to_string();
        assert!(
            message.contains("connector.github.mcp_connection"),
            "{message}"
        );
        assert!(
            message.contains(
                "no GitHub connection is defined in [connector.github.connection.<name>]"
            ),
            "{message}"
        );
    }

    #[test]
    fn requires_naming_the_mcp_connection_when_several_github_connections_are_defined() {
        let toml = with_separate_work_state_connection(&valid_openai_config())
            .replace("mcp_connection = \"reader\"\n", "");

        let error = resolve_app_config(parse_runtime_config(&toml), &work_state_environment())
            .expect_err("ambiguous mcp connection must fail");

        let message = error.to_string();
        assert!(
            message.contains("connector.github.mcp_connection"),
            "{message}"
        );
        assert!(message.contains("`reader`, `work_state`"), "{message}");
    }

    #[test]
    fn requires_naming_the_work_state_connection_when_several_github_connections_are_defined() {
        let toml = with_separate_work_state_connection(&format!(
            "{}\n{OBJECTIVE_TOML}",
            valid_openai_config()
        ));

        let error = resolve_app_config(parse_runtime_config(&toml), &work_state_environment())
            .expect_err("ambiguous work state connection must fail");

        assert!(
            error.to_string().contains("work_state.github.connection"),
            "{error}"
        );
    }

    #[test]
    fn rejects_a_work_state_connection_that_is_not_defined() {
        let toml = format!(
            "{}\n{}",
            valid_openai_config(),
            OBJECTIVE_TOML.replace(
                "repository = \"example-org/reili-work\"\n",
                "repository = \"example-org/reili-work\"\nconnection = \"writer\"\n"
            )
        );

        let error = resolve_app_config(
            parse_runtime_config(&toml),
            &FixedEnvironment::with_overrides(&[]),
        )
        .expect_err("unknown work state connection must fail");

        let message = error.to_string();
        assert!(
            message.contains("work_state.github.connection"),
            "{message}"
        );
        assert!(
            message.contains("unknown GitHub connection `writer`"),
            "{message}"
        );
    }

    #[test]
    fn does_not_read_the_private_key_of_an_unselected_github_connection() {
        let toml = with_separate_work_state_connection(&valid_openai_config());

        let config = resolve_app_config(
            parse_runtime_config(&toml),
            &FixedEnvironment::with_overrides(&[]),
        )
        .expect("work_state connection's private key is never read without objectives");

        assert_eq!(config.github.app_id, "12345");
    }

    #[test]
    fn rejects_invalid_objective_definitions() {
        let env = FixedEnvironment::with_overrides(&[]);
        for (from, to, needle) in [
            ("0 */6 * * *", "0 */6 * *", "schedule"),
            ("Asia/Tokyo", "Asia/Nowhere", "timezone"),
            ("C0123456789", "alerts", "report_channel"),
            ("checkout-reliability", "Checkout Reliability", "id"),
        ] {
            let toml = format!(
                "{}\n{}",
                valid_openai_config(),
                OBJECTIVE_TOML.replacen(from, to, 1)
            );

            let error = resolve_app_config(parse_runtime_config(&toml), &env)
                .expect_err("invalid objective must fail");

            assert!(error.to_string().contains(needle), "{needle}: {error}");
        }
    }

    #[test]
    fn rejects_duplicate_objective_ids() {
        let env = FixedEnvironment::with_overrides(&[]);
        let duplicate = OBJECTIVE_TOML
            .split("[[objectives]]")
            .nth(1)
            .map(|objective| format!("[[objectives]]{objective}"))
            .expect("objective block");
        let toml = format!("{}\n{OBJECTIVE_TOML}\n{duplicate}", valid_openai_config());

        let error = resolve_app_config(parse_runtime_config(&toml), &env).expect_err("duplicate");

        assert!(error.to_string().contains("duplicate objective id"));
    }
    fn objective_block(id: &str, extra: &str) -> String {
        let block = OBJECTIVE_TOML
            .split("[[objectives]]")
            .nth(1)
            .expect("objective block")
            .replace("checkout-reliability", id)
            .replace("enabled = true\n", &format!("enabled = true\n{extra}"));
        format!("[[objectives]]{block}")
    }

    fn resolve_with_objectives(blocks: &[String]) -> Result<AppConfig, ConfigError> {
        let work_state = OBJECTIVE_TOML
            .split("[[objectives]]")
            .next()
            .expect("work state block");
        let toml = format!(
            "{}\n{work_state}\n{}",
            valid_openai_config(),
            blocks.join("\n")
        );
        resolve_app_config(
            parse_runtime_config(&toml),
            &FixedEnvironment::with_overrides(&[]),
        )
    }

    fn unlinked_work_takers(config: &AppConfig) -> Vec<&str> {
        config
            .objectives
            .iter()
            .filter(|objective| objective.takes_unlinked_work)
            .map(|objective| objective.id.as_str())
            .collect()
    }

    #[test]
    fn the_only_enabled_objective_is_the_default() {
        let single = resolve_with_objectives(&[objective_block("checkout", "")]).expect("single");
        let one_enabled = resolve_with_objectives(&[
            objective_block("checkout", ""),
            objective_block("billing", "").replace("enabled = true", "enabled = false"),
        ])
        .expect("one enabled");
        let two_enabled = resolve_with_objectives(&[
            objective_block("checkout", ""),
            objective_block("billing", ""),
        ])
        .expect("two enabled");

        assert_eq!(unlinked_work_takers(&single), vec!["checkout"]);
        assert_eq!(unlinked_work_takers(&one_enabled), vec!["checkout"]);
        assert!(
            unlinked_work_takers(&two_enabled).is_empty(),
            "no default is chosen among several enabled objectives"
        );
    }

    #[test]
    fn an_explicit_default_takes_unlinked_work() {
        let config = resolve_with_objectives(&[
            objective_block("checkout", ""),
            objective_block("billing", "default = true\n"),
        ])
        .expect("explicit default");

        assert_eq!(unlinked_work_takers(&config), vec!["billing"]);
    }

    #[test]
    fn rejects_invalid_default_objectives() {
        let two_defaults = resolve_with_objectives(&[
            objective_block("checkout", "default = true\n"),
            objective_block("billing", "default = true\n"),
        ])
        .expect_err("two defaults");
        let disabled_default =
            resolve_with_objectives(&[objective_block("checkout", "default = true\n")
                .replace("enabled = true", "enabled = false")])
            .expect_err("disabled default");

        assert!(two_defaults.to_string().contains("only one objective"));
        assert!(disabled_default.to_string().contains("must be enabled"));
    }
}
