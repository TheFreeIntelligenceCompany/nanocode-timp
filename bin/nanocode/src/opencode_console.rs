use std::{path::PathBuf, sync::Arc, time::Duration};

use nanocode::{
    codex::{
        OpenAiAuth, OpenAiAuthError, OpenAiAuthMode, OpenAiAuthSnapshot,
        auth::{OpenAiAuthFuture, OpenAiAuthSource},
    },
    http::{self as layer, BoxFuture, Layer, Next},
};
use nanocode_sync::{Atom, SingleFlight};
use serde_json::{Value, json};

const CONSOLE: &str = "https://opencode.ai/console";
const CLIENT_ID: &str = "nanocode";
const SAVED: &str = "opencode-login.json";
const TIMEOUT: Duration = Duration::from_secs(30);
const REFRESH_AHEAD: Duration = Duration::from_secs(300);
const SLOW_DOWN: Duration = Duration::from_secs(5);

#[derive(Clone, serde::Serialize, serde::Deserialize)]
struct Tokens {
    access: String,
    refresh: String,
    expires_ms: u64,
}

impl Tokens {
    fn parse(payload: &Value) -> Result<Self, String> {
        let text = |name: &str| {
            payload[name]
                .as_str()
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_owned)
                .ok_or_else(|| format!("OpenCode Console returned no {name}; sign in again with nanocode login opencode"))
        };
        let lifetime = payload["expires_in"]
            .as_u64()
            .filter(|seconds| *seconds > 0)
            .ok_or("OpenCode Console returned no token lifetime; sign in again with nanocode login opencode")?;
        Ok(Self {
            access: text("access_token")?,
            refresh: text("refresh_token")?,
            expires_ms: nanocode_platform::unix_millis() + lifetime * 1_000,
        })
    }

    fn fresh(&self) -> bool {
        self.expires_ms.saturating_sub(nanocode_platform::unix_millis()) > u64::try_from(REFRESH_AHEAD.as_millis()).unwrap_or(u64::MAX)
    }
}

fn path() -> Result<PathBuf, String> {
    Ok(nanocode_home::AgentHome::from_env()
        .map_err(|error| error.to_string())?
        .nanocode_home()
        .join(SAVED))
}

fn read(path: &std::path::Path) -> Result<Option<Tokens>, String> {
    crate::custom_endpoint::saved(path)?
        .map(|text| {
            serde_json::from_str(&text).map_err(|error| {
                format!("{}: {error}; sign in again with nanocode login opencode", path.display())
            })
        })
        .transpose()
}

fn write(path: &std::path::Path, tokens: &Tokens) -> Result<(), String> {
    let text = serde_json::to_string(tokens).map_err(|error| error.to_string())?;
    crate::custom_endpoint::remember(path, &text)
}

async fn post(endpoint: &str, fields: Value) -> Result<Result<Value, String>, String> {
    let mut body = json!({ "client_id": CLIENT_ID });
    if let (Some(body), Value::Object(fields)) = (body.as_object_mut(), fields) {
        body.extend(fields);
    }
    let url = format!("{CONSOLE}/auth/device/{endpoint}");
    let response = nanocode_http::client()
        .post(&url)
        .timeout(TIMEOUT)
        .header("accept", "application/json")
        .header("content-type", "application/json")
        .header("user-agent", concat!("nanocode/", env!("CARGO_PKG_VERSION")))
        .body(body.to_string())
        .send()
        .await
        .map(nanocode_http::decode_flate_response)
        .map_err(|error| format!("{url}: {}", nanocode_http::error_detail(&error)))?;
    let status = response.status();
    let payload: Value = response
        .json()
        .await
        .map_err(|_| format!("{url} answered HTTP {status} without JSON"))?;
    if status.is_success() {
        return Ok(Ok(payload));
    }
    match payload["error"].as_str() {
        Some(code) => Ok(Err(code.to_owned())),
        None => Err(format!("{url} answered HTTP {status}")),
    }
}

pub(crate) struct DeviceLogin {
    device_code: String,
    user_code: String,
    url: String,
    interval: Duration,
    expires_ms: u64,
}

impl DeviceLogin {
    pub(crate) async fn start() -> Result<Self, String> {
        let payload = post("code", json!({ "supports_org_scope": true }))
            .await?
            .map_err(|code| format!("OpenCode Console refused to start sign-in: {code}"))?;
        let text = |name: &str| {
            payload[name]
                .as_str()
                .filter(|value| !value.is_empty())
                .map(str::to_owned)
                .ok_or_else(|| format!("OpenCode Console's device answer has no {name}"))
        };
        let link = text("verification_uri_complete").or_else(|_| text("verification_uri"))?;
        let url = nanocode_http::Url::parse("https://opencode.ai/")
            .and_then(|base| base.join(&link))
            .map_err(|error| format!("OpenCode Console's verification link {link:?}: {error}"))?;
        if url.origin().ascii_serialization() != "https://opencode.ai" {
            return Err(format!(
                "OpenCode Console's verification link {url} is not on opencode.ai"
            ));
        }
        let lifetime = payload["expires_in"]
            .as_u64()
            .ok_or("OpenCode Console's device answer has no expires_in")?;
        Ok(Self {
            device_code: text("device_code")?,
            user_code: text("user_code")?,
            url: url.to_string(),
            interval: Duration::from_secs(
                payload["interval"]
                    .as_u64()
                    .ok_or("OpenCode Console's device answer has no interval")?,
            ),
            expires_ms: nanocode_platform::unix_millis() + lifetime * 1_000,
        })
    }

    pub(crate) fn url(&self) -> &str {
        &self.url
    }

    pub(crate) fn user_code(&self) -> &str {
        &self.user_code
    }

    pub(crate) async fn complete(mut self) -> Result<PathBuf, String> {
        let path = path()?;
        loop {
            if nanocode_platform::unix_millis() >= self.expires_ms {
                return Err("the OpenCode sign-in code expired; run nanocode login opencode again".to_owned());
            }
            nanocode_platform::sleep(self.interval).await;
            match post(
                "token",
                json!({
                    "grant_type": "urn:ietf:params:oauth:grant-type:device_code",
                    "device_code": self.device_code,
                }),
            )
            .await?
            {
                Ok(payload) => {
                    let tokens = Tokens::parse(&payload)?;
                    write(&path, &tokens)?;
                    return Ok(path);
                }
                Err(code) if code == "authorization_pending" => {}
                Err(code) if code == "slow_down" => self.interval += SLOW_DOWN,
                Err(code) if code == "access_denied" => {
                    return Err("the OpenCode sign-in was denied in the browser".to_owned());
                }
                Err(code) if code == "expired_token" => {
                    return Err("the OpenCode sign-in code expired; run nanocode login opencode again".to_owned());
                }
                Err(code) => return Err(format!("OpenCode Console refused the sign-in: {code}")),
            }
        }
    }
}

pub(crate) struct Console {
    path: PathBuf,
    tokens: Atom<Tokens>,
    flight: SingleFlight<Result<Arc<str>, String>>,
}

impl Console {
    pub(crate) fn saved() -> Result<Option<Arc<Self>>, String> {
        let path = path()?;
        Ok(read(&path)?.map(|tokens| {
            Arc::new(Self {
                path,
                tokens: Atom::new(tokens),
                flight: SingleFlight::default(),
            })
        }))
    }

    pub(crate) async fn access(&self) -> Result<Arc<str>, String> {
        let tokens = self.tokens.get();
        if tokens.fresh() {
            return Ok(Arc::from(tokens.access.as_str()));
        }
        self.refresh(&tokens.refresh).await
    }

    async fn refresh(&self, stale: &str) -> Result<Arc<str>, String> {
        self.flight
            .run(|| async {
                let current = self.tokens.get();
                if current.refresh != stale && current.fresh() {
                    return Ok(Arc::from(current.access.as_str()));
                }
                let path = self.path.clone();
                let saved = nanocode_platform::spawn_blocking(move || read(&path))
                    .await
                    .map_err(|error| error.to_string())??;
                if let Some(saved) = saved.filter(|saved| saved.refresh != stale && saved.fresh()) {
                    let access = Arc::from(saved.access.as_str());
                    self.tokens.set(saved);
                    return Ok(access);
                }
                let payload = post(
                    "token",
                    json!({ "grant_type": "refresh_token", "refresh_token": stale }),
                )
                .await?
                .map_err(|code| {
                    format!("OpenCode Console refused to refresh the sign-in ({code}); run nanocode login opencode again")
                })?;
                let tokens = Tokens::parse(&payload)?;
                let (path, saved) = (self.path.clone(), tokens.clone());
                nanocode_platform::spawn_blocking(move || write(&path, &saved))
                    .await
                    .map_err(|error| error.to_string())??;
                let access = Arc::from(tokens.access.as_str());
                self.tokens.set(tokens);
                Ok(access)
            })
            .await
    }

    async fn rejected(&self, bearer: &str) -> Result<(), String> {
        let tokens = self.tokens.get();
        if tokens.access != bearer {
            return Ok(());
        }
        self.refresh(&tokens.refresh).await.map(drop)
    }

    pub(crate) fn openai_auth(self: &Arc<Self>) -> OpenAiAuth {
        OpenAiAuth::managed_api_key(Arc::new(ConsoleAuth(Arc::clone(self))))
    }

    pub(crate) fn bearer_layer(self: &Arc<Self>) -> ConsoleBearer {
        ConsoleBearer(Arc::clone(self))
    }
}

struct ConsoleAuth(Arc<Console>);

impl OpenAiAuthSource for ConsoleAuth {
    fn validate(&self) -> Result<(), OpenAiAuthError> {
        Ok(())
    }

    fn snapshot(&self) -> OpenAiAuthFuture<'_, Result<OpenAiAuthSnapshot, OpenAiAuthError>> {
        Box::pin(async move {
            let access = self
                .0
                .access()
                .await
                .map_err(|error| OpenAiAuthError::LoginRequired(Arc::from(error)))?;
            Ok(OpenAiAuthSnapshot::new(
                OpenAiAuthMode::ApiKey,
                access,
                None::<Arc<str>>,
                false,
                0,
            ))
        })
    }

    fn recover_unauthorized(
        &self,
        rejected: &OpenAiAuthSnapshot,
    ) -> OpenAiAuthFuture<'_, Result<(), OpenAiAuthError>> {
        let bearer = rejected.bearer().to_owned();
        Box::pin(async move {
            self.0
                .rejected(&bearer)
                .await
                .map_err(|error| OpenAiAuthError::Refresh(Arc::from(error)))
        })
    }
}

#[derive(Clone)]
pub(crate) struct ConsoleBearer(Arc<Console>);

impl Layer for ConsoleBearer {
    fn send<'a>(
        &'a self,
        mut request: layer::Request,
        next: Next<'a>,
    ) -> BoxFuture<'a, Result<layer::Response, layer::Error>> {
        Box::pin(async move {
            let access = self
                .0
                .access()
                .await
                .map_err(|error| layer::Error::new(error).unsent(true))?;
            let mut value = nanocode_http::types::header::HeaderValue::from_str(&format!(
                "Bearer {access}"
            ))
            .map_err(|error| layer::Error::new(error.to_string()).unsent(true))?;
            value.set_sensitive(true);
            request
                .headers
                .insert(nanocode_http::types::header::AUTHORIZATION, value);
            next.send(request).await
        })
    }
}
