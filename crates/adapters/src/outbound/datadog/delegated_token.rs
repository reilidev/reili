//! Datadog Workload Identity Federation. The exchange is not documented, so the wire format follows
//! `auth/aws/provider.go` in `datadog-api-client-go`.

use std::collections::BTreeMap;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use aws_credential_types::provider::{ProvideCredentials, SharedCredentialsProvider};
use aws_sigv4::http_request::{SignableBody, SignableRequest, SigningSettings, sign};
use aws_sigv4::sign::v4;
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use reili_core::error::PortError;
use reqwest::header::{AUTHORIZATION, CONTENT_LENGTH, CONTENT_TYPE, HeaderMap, HeaderValue};
use serde_json::Value;
use tokio::sync::Mutex;

use crate::outbound::agents::{BedrockAwsConfig, load_aws_sdk_config};
use crate::outbound::mcp_streamable_http::McpHttpClientAuth;

const GET_CALLER_IDENTITY_BODY: &str = "Action=GetCallerIdentity&Version=2011-06-15";
const DEFAULT_STS_REGION: &str = "us-east-1";
const DEFAULT_TOKEN_LIFETIME: Duration = Duration::from_secs(15 * 60);
const REFRESH_SKEW: Duration = Duration::from_secs(60);

/// Exchanges the workload's AWS identity for a delegated token and refreshes it before it expires.
pub(crate) struct DatadogDelegatedTokenAuth {
    exchange_client: reqwest::Client,
    token_url: String,
    org_uuid: String,
    region: String,
    credentials_provider: SharedCredentialsProvider,
    cached: Mutex<Option<(reqwest::Client, SystemTime)>>,
}

impl DatadogDelegatedTokenAuth {
    pub(crate) async fn new(
        token_url: String,
        org_uuid: String,
        aws: &BedrockAwsConfig,
    ) -> Result<Self, PortError> {
        let sdk_config = load_aws_sdk_config(aws).await;
        // A redirect must never forward the signed proof to another host.
        let exchange_client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|error| auth_error(&error))?;

        Ok(Self {
            exchange_client,
            token_url,
            org_uuid,
            region: sdk_config.region().map_or_else(
                || DEFAULT_STS_REGION.to_string(),
                |region| region.to_string(),
            ),
            credentials_provider: sdk_config
                .credentials_provider()
                .ok_or_else(|| auth_error(&"no AWS credentials provider"))?,
            cached: Mutex::new(None),
        })
    }

    async fn exchange(&self) -> Result<(HeaderValue, SystemTime), PortError> {
        let response = self
            .exchange_client
            .post(&self.token_url)
            .header(
                AUTHORIZATION,
                format!("Delegated {}", self.sign_proof().await?),
            )
            .header(CONTENT_TYPE, "application/json")
            .header(CONTENT_LENGTH, "0")
            .send()
            .await
            .map_err(|error| {
                PortError::connection_failed(format!(
                    "Datadog delegated token request failed: {error}"
                ))
            })?;
        let status = response.status();
        if !status.is_success() {
            return Err(PortError::http_status(
                status.as_u16(),
                format!("Datadog delegated token request failed: status={status}"),
            ));
        }

        let invalid_response =
            || PortError::invalid_response("Invalid Datadog delegated token response");
        let body: Value = response.json().await.map_err(|_| invalid_response())?;
        let token = body
            .pointer("/data/attributes/access_token")
            .and_then(Value::as_str)
            .ok_or_else(invalid_response)?;
        let mut bearer =
            HeaderValue::from_str(&format!("Bearer {token}")).map_err(|_| invalid_response())?;
        bearer.set_sensitive(true);
        let expires_at = body
            .pointer("/data/attributes/expires")
            .and_then(Value::as_str)
            .and_then(|expires| expires.parse().ok())
            .map_or_else(
                || SystemTime::now() + DEFAULT_TOKEN_LIFETIME,
                |expires| UNIX_EPOCH + Duration::from_secs(expires),
            );

        Ok((bearer, expires_at))
    }

    /// An STS `GetCallerIdentity` request that Datadog replays to verify the AWS identity. Signing
    /// `x-ddog-org-id` binds it to one Datadog organization.
    async fn sign_proof(&self) -> Result<String, PortError> {
        let identity = self
            .credentials_provider
            .provide_credentials()
            .await
            .map_err(|error| auth_error(&error))?
            .into();
        let host = format!("sts.{}.amazonaws.com", self.region);
        let url = format!("https://{host}");
        let content_length = GET_CALLER_IDENTITY_BODY.len().to_string();
        let request_headers = [
            (
                "content-type",
                "application/x-www-form-urlencoded; charset=utf-8",
            ),
            ("content-length", content_length.as_str()),
            ("host", host.as_str()),
            ("user-agent", "reili"),
            ("x-ddog-org-id", self.org_uuid.as_str()),
        ];

        let signing_params = v4::SigningParams::builder()
            .identity(&identity)
            .region(&self.region)
            .name("sts")
            .time(SystemTime::now())
            .settings(SigningSettings::default())
            .build()
            .map_err(|error| auth_error(&error))?
            .into();
        let request = SignableRequest::new(
            "POST",
            format!("{url}/"),
            request_headers.into_iter(),
            SignableBody::Bytes(GET_CALLER_IDENTITY_BODY.as_bytes()),
        )
        .map_err(|error| auth_error(&error))?;
        let (signature, _) = sign(request, &signing_params)
            .map_err(|error| auth_error(&error))?
            .into_parts();

        let headers: BTreeMap<String, [&str; 1]> = request_headers
            .into_iter()
            .chain(signature.headers())
            .map(|(name, value)| (canonical_header_name(name), [value]))
            .collect();
        let headers = serde_json::to_vec(&headers).map_err(|error| auth_error(&error))?;

        Ok(format!(
            "{}|{}|POST|{}",
            BASE64.encode(GET_CALLER_IDENTITY_BODY),
            BASE64.encode(headers),
            BASE64.encode(url),
        ))
    }
}

#[async_trait]
impl McpHttpClientAuth for DatadogDelegatedTokenAuth {
    async fn http_client(&self) -> Result<reqwest::Client, PortError> {
        let mut cached = self.cached.lock().await;
        if let Some((client, expires_at)) = cached.as_ref()
            && SystemTime::now() + REFRESH_SKEW < *expires_at
        {
            return Ok(client.clone());
        }

        let (bearer, expires_at) = self.exchange().await?;
        let client = reqwest::Client::builder()
            .default_headers(HeaderMap::from_iter([(AUTHORIZATION, bearer)]))
            .build()
            .map_err(|error| auth_error(&error))?;
        *cached = Some((client.clone(), expires_at));

        Ok(client)
    }
}

fn auth_error(error: &dyn std::fmt::Display) -> PortError {
    PortError::new(format!(
        "Datadog Workload Identity Federation failed: {error}"
    ))
}

/// Datadog's clients send the proof's headers in Go's canonical casing (`X-Amz-Date`).
fn canonical_header_name(name: &str) -> String {
    name.split('-')
        .map(|part| {
            let (first, rest) = part.split_at(part.len().min(1));
            first.to_ascii_uppercase() + rest
        })
        .collect::<Vec<_>>()
        .join("-")
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    use aws_credential_types::Credentials;
    use aws_credential_types::provider::SharedCredentialsProvider;
    use base64::Engine;
    use base64::engine::general_purpose::STANDARD as BASE64;
    use serde_json::json;
    use tokio::sync::Mutex;
    use wiremock::matchers::{header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::DatadogDelegatedTokenAuth;
    use crate::outbound::mcp_streamable_http::McpHttpClientAuth;

    fn auth_for(server: &MockServer) -> DatadogDelegatedTokenAuth {
        DatadogDelegatedTokenAuth {
            exchange_client: reqwest::Client::new(),
            token_url: format!("{}/token", server.uri()),
            org_uuid: "org-uuid".to_string(),
            region: "ap-northeast-1".to_string(),
            credentials_provider: SharedCredentialsProvider::new(Credentials::new(
                "AKIDEXAMPLE",
                "secret",
                Some("session".to_string()),
                None,
                "test",
            )),
            cached: Mutex::new(None),
        }
    }

    #[tokio::test]
    async fn proof_is_a_signed_get_caller_identity_request_bound_to_the_org() {
        let server = MockServer::start().await;
        let proof = auth_for(&server).sign_proof().await.expect("sign proof");

        let parts = proof.split('|').collect::<Vec<_>>();
        let decode = |part: &str| BASE64.decode(part).expect("base64 part");
        assert_eq!(
            decode(parts[0]),
            b"Action=GetCallerIdentity&Version=2011-06-15"
        );
        assert_eq!(parts[2], "POST");
        assert_eq!(
            decode(parts[3]),
            b"https://sts.ap-northeast-1.amazonaws.com"
        );

        let headers: BTreeMap<String, Vec<String>> =
            serde_json::from_slice(&decode(parts[1])).expect("headers json");
        assert_eq!(headers["X-Ddog-Org-Id"], ["org-uuid"]);
        assert_eq!(headers["X-Amz-Security-Token"], ["session"]);
        let authorization = &headers["Authorization"][0];
        assert!(
            authorization.contains("/ap-northeast-1/sts/aws4_request")
                && authorization.contains("x-ddog-org-id"),
            "{authorization}"
        );
    }

    #[tokio::test]
    async fn reuses_the_delegated_token_as_bearer_until_it_expires() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/token"))
            .and(header("content-length", "0"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": { "attributes": { "access_token": "jwt" } }
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(path("/mcp"))
            .and(header("authorization", "Bearer jwt"))
            .respond_with(ResponseTemplate::new(200))
            .expect(2)
            .mount(&server)
            .await;
        let auth = auth_for(&server);

        for _ in 0..2 {
            let client = auth.http_client().await.expect("http client");
            client
                .get(format!("{}/mcp", server.uri()))
                .send()
                .await
                .expect("mcp request");
        }
    }

    #[tokio::test]
    async fn exchanges_again_shortly_before_the_token_expires() {
        let server = MockServer::start().await;
        let expires = (SystemTime::now() + Duration::from_secs(30))
            .duration_since(UNIX_EPOCH)
            .expect("after epoch")
            .as_secs()
            .to_string();
        Mock::given(path("/token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": { "attributes": { "access_token": "jwt", "expires": expires } }
            })))
            .expect(2)
            .mount(&server)
            .await;
        let auth = auth_for(&server);

        auth.http_client().await.expect("first client");
        auth.http_client().await.expect("refreshed client");
    }

    #[tokio::test]
    async fn reports_a_rejected_exchange() {
        let server = MockServer::start().await;
        Mock::given(path("/token"))
            .respond_with(ResponseTemplate::new(403))
            .mount(&server)
            .await;

        let error = auth_for(&server)
            .http_client()
            .await
            .expect_err("403 must fail");

        assert!(error.message.contains("403"), "{}", error.message);
    }
}
