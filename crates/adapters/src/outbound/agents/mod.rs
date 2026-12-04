mod connector;
mod connectors;
mod instructions_support;
mod mcp;
mod runner;
mod task_agent;
mod tool_adapter;
pub mod tools;

pub use crate::outbound::datadog::{DatadogAuth, DatadogMcpToolConfig};
pub use connector::{ConnectorFactory, ConnectorSet};
pub use connectors::{DatadogConnector, EsaConnector, GitHubConnector, JiraConnector};
pub use rig_vertexai::Client as VertexAiGeminiClient;
pub use runner::llm_runner::{LlmBackend, LlmRunner, LlmRunnerInput};
pub use runner::providers::anthropic::{AnthropicBackendInput, anthropic_backend};
pub(crate) use runner::providers::bedrock::create_bedrock_client;
pub(crate) use runner::providers::bedrock::load_sdk_config as load_aws_sdk_config;
pub use runner::providers::bedrock::{BedrockAwsConfig, BedrockBackendInput, bedrock_backend};
pub use runner::providers::bedrock_mantle::{
    BedrockMantleAuth, BedrockMantleBackendInput, BedrockMantleIamRole, BedrockMantleModelFamily,
    bedrock_mantle_backend,
};
pub(crate) use runner::providers::bedrock_mantle::{
    BedrockMantleClient, create_bedrock_mantle_client,
};
pub use runner::providers::openai::{OpenAiBackendInput, openai_backend};
pub use runner::providers::vertex_ai::{VertexAiBackendInput, vertex_ai_backend};
