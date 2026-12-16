use std::{
    collections::BTreeMap,
    io,
    net::Ipv4Addr,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use nanocode_credential_pool::{UNHINTED_COOLDOWN, is_account_name};
use nanocode_executor::{TcpListener, TcpStream};
use nanocode_http::types::header::HeaderMap;
use nanocode_io::{AsyncReadExt as _, AsyncWriteExt as _};
use nanocode_platform::Revisioned;
use nanocode_sync::Atom;
use serde::{Deserialize, Serialize};

use crate::{
    ClaudeAuthFuture, ClaudeAuthPool, ClaudeAuthProvider, ClaudeAuthUnavailable,
    subscription::{
        ClaudeLoginMode, ClaudeSubscription, ClaudeSubscriptionCommit, ClaudeSubscriptionConfig,
        ClaudeSubscriptionError, ClaudeSubscriptionHost, ClaudeSubscriptionHostError,
        ClaudeSubscriptionHttpRequest, ClaudeSubscriptionHttpResponse, ClaudeSubscriptionStatus,
        ClaudeSubscriptionStoreValue, now,
    },
};

mod login;

const FILE: &str = "claude.json";
const KEY: &str = "claude";
const ACCOUNT_PREFIX: &str = "claude/";
const CALLBACK_PATH: &str = "/callback";
const MAX_CALLBACK_BYTES: usize = 16 * 1024;
const SIGNED_IN: &str = "<!doctype html><title>nanocode</title><p>Signed in to Claude. You can close this tab and return to nanocode.</p>";
const FAILED: &str = "<!doctype html><title>nanocode</title><p>Claude sign-in failed. Return to nanocode for details.</p>";

#[derive(Default, Deserialize, Serialize)]
struct Entry {
    revision: u64,
    payload: Option<String>,
}

struct HomeHost {
    path: PathBuf,
    http: nanocode_http::Client,
}

impl HomeHost {
    fn read(path: &Path) -> io::Result<BTreeMap<String, Entry>> {
        Self::parse(Revisioned::new(path).read()?.bytes.as_deref())
    }

    fn parse(bytes: Option<&[u8]>) -> io::Result<BTreeMap<String, Entry>> {
        bytes.map_or_else(
            || Ok(BTreeMap::new()),
            |bytes| serde_json::from_slice(bytes).map_err(io::Error::other),
        )
    }

    fn swap(
        path: &Path,
        key: &str,
        expected: u64,
        payload: &str,
    ) -> io::Result<ClaudeSubscriptionCommit> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        Revisioned::new(path).update(|bytes| {
            let mut entries = Self::parse(bytes)?;
            let current = entries.get(key).map_or(0, |entry| entry.revision);
            if current != expected {
                return Ok((None, ClaudeSubscriptionCommit::Conflict(current)));
            }
            let revision = expected.saturating_add(1);
            entries.insert(
                key.to_owned(),
                Entry {
                    revision,
                    payload: Some(payload.to_owned()),
                },
            );
            let bytes = serde_json::to_vec(&entries).map_err(io::Error::other)?;
            Ok((Some(bytes), ClaudeSubscriptionCommit::Committed(revision)))
        })
    }
}

impl ClaudeSubscriptionHost for HomeHost {
    fn load<'a>(
        &'a self,
        key: &'a str,
    ) -> ClaudeAuthFuture<'a, Result<ClaudeSubscriptionStoreValue, ClaudeSubscriptionHostError>>
    {
        let path = self.path.clone();
        Box::pin(async move {
            let mut entries = nanocode_platform::spawn_blocking(move || Self::read(&path))
                .await
                .map_err(|_| ClaudeSubscriptionHostError)?
                .map_err(|_| ClaudeSubscriptionHostError)?;
            Ok(entries
                .remove(key)
                .map_or_else(ClaudeSubscriptionStoreValue::default, |entry| {
                    ClaudeSubscriptionStoreValue {
                        revision: entry.revision,
                        payload: entry.payload,
                    }
                }))
        })
    }

    fn compare_and_swap<'a>(
        &'a self,
        key: &'a str,
        expected_revision: u64,
        payload: &'a str,
    ) -> ClaudeAuthFuture<'a, Result<ClaudeSubscriptionCommit, ClaudeSubscriptionHostError>> {
        let (path, key, payload) = (self.path.clone(), key.to_owned(), payload.to_owned());
        Box::pin(async move {
            nanocode_platform::spawn_blocking(move || {
                Self::swap(&path, &key, expected_revision, &payload)
            })
            .await
            .map_err(|_| ClaudeSubscriptionHostError)?
            .map_err(|_| ClaudeSubscriptionHostError)
        })
    }

    fn request(
        &self,
        request: ClaudeSubscriptionHttpRequest,
    ) -> ClaudeAuthFuture<'_, Result<ClaudeSubscriptionHttpResponse, ClaudeSubscriptionHostError>>
    {
        Box::pin(async move {
            let method = nanocode_http::Method::from_bytes(request.method().as_bytes())
                .map_err(|_| ClaudeSubscriptionHostError)?;
            let mut builder = self
                .http
                .request(method, request.url())
                .headers(request.headers().clone())
                .timeout(Duration::from_millis(request.timeout_millis()));
            if !request.body().is_empty() {
                builder = builder
                    .header(nanocode_http::header::CONTENT_TYPE, request.content_type())
                    .body(request.body().to_owned());
            }
            let response = builder
                .send()
                .await
                .map(nanocode_http::decode_flate_response)
                .map_err(|_| ClaudeSubscriptionHostError)?;
            let status = response.status().as_u16();
            let body = response
                .bytes()
                .await
                .map_err(|_| ClaudeSubscriptionHostError)?;
            if body.len() > request.max_response_bytes() {
                return Err(ClaudeSubscriptionHostError);
            }
            Ok(ClaudeSubscriptionHttpResponse {
                status,
                body: String::from_utf8_lossy(&body).into_owned(),
            })
        })
    }
}

impl HomeHost {
    fn home() -> Result<Arc<Self>, ClaudeSubscriptionError> {
        let home =
            nanocode_home::AgentHome::from_env().map_err(|_| ClaudeSubscriptionError::Host)?;
        nanocode_tls::install_default_rustls_crypto_provider();
        Ok(Arc::new(Self {
            path: home.nanocode_home().join(FILE),
            http: nanocode_http::client(),
        }))
    }

    fn signed_in_keys(path: &Path, known: Option<u64>) -> io::Result<Option<(u64, Vec<String>)>> {
        let revisioned = Revisioned::new(path);
        if known == Some(revisioned.current()?) {
            return Ok(None);
        }
        let revision = revisioned.read()?;
        let keys = Self::parse(revision.bytes.as_deref())?
            .into_iter()
            .filter(|(key, entry)| {
                entry.payload.is_some() && (key == KEY || key.starts_with(ACCOUNT_PREFIX))
            })
            .map(|(key, _)| key)
            .collect();
        Ok(Some((revision.number, keys)))
    }

    fn subscription(
        self: &Arc<Self>,
        key: String,
    ) -> Result<ClaudeSubscription, ClaudeSubscriptionError> {
        ClaudeSubscription::new(
            Arc::clone(self) as Arc<dyn ClaudeSubscriptionHost>,
            key,
            ClaudeSubscriptionConfig::default(),
        )
    }
}

impl ClaudeSubscription {
    pub fn home() -> Result<Self, ClaudeSubscriptionError> {
        HomeHost::home()?.subscription(KEY.to_owned())
    }

    pub fn home_account(name: &str) -> Result<Self, ClaudeSubscriptionError> {
        if !is_account_name(name) {
            return Err(ClaudeSubscriptionError::Invalid);
        }
        HomeHost::home()?.subscription(format!("{ACCOUNT_PREFIX}{name}"))
    }
}

pub struct ClaudeHomeLogin {
    subscription: ClaudeSubscription,
    callback: Option<LoopbackCallback>,
    authorization_url: String,
    expires_at: u64,
}

struct LoopbackCallback {
    listener: TcpListener,
    origin: String,
}

impl ClaudeHomeLogin {
    pub async fn start() -> Result<Self, ClaudeSubscriptionError> {
        login::start(ClaudeSubscription::home()?, false).await
    }

    pub async fn start_with_paste_fallback() -> Result<Self, ClaudeSubscriptionError> {
        login::start(ClaudeSubscription::home()?, true).await
    }

    pub async fn start_account_with_paste_fallback(
        name: &str,
    ) -> Result<Self, ClaudeSubscriptionError> {
        login::start(ClaudeSubscription::home_account(name)?, true).await
    }

    pub fn requires_paste(&self) -> bool {
        self.callback.is_none()
    }

    #[must_use]
    pub fn authorization_url(&self) -> &str {
        &self.authorization_url
    }

    pub async fn complete(self) -> Result<ClaudeSubscriptionStatus, ClaudeSubscriptionError> {
        if self.requires_paste() {
            return Err(ClaudeSubscriptionError::Host);
        }
        self.complete_with_paste(std::future::pending()).await
    }

    pub async fn complete_with_paste(
        self,
        pasted: impl std::future::Future<Output = Option<String>> + Send,
    ) -> Result<ClaudeSubscriptionStatus, ClaudeSubscriptionError> {
        login::complete(self, Box::pin(pasted)).await
    }
}

async fn callback(listener: &TcpListener) -> io::Result<(TcpStream, String)> {
    loop {
        let (mut stream, _) = listener.accept().await?;
        let mut request = Vec::new();
        let mut buffer = [0; 2048];
        while !request.windows(4).any(|window| window == b"\r\n\r\n")
            && request.len() < MAX_CALLBACK_BYTES
        {
            let read = stream.read(&mut buffer).await?;
            if read == 0 {
                break;
            }
            request.extend_from_slice(&buffer[..read]);
        }
        let target = String::from_utf8_lossy(&request)
            .lines()
            .next()
            .and_then(|line| line.strip_prefix("GET "))
            .and_then(|rest| rest.split(' ').next())
            .unwrap_or_default()
            .to_owned();
        if target.split('?').next() == Some(CALLBACK_PATH) {
            return Ok((stream, target));
        }
        reply(&mut stream, 404, "").await;
    }
}

async fn reply(stream: &mut TcpStream, status: u16, body: &str) {
    let reason = if status == 200 { "OK" } else { "Not Found" };
    let response = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    drop(stream.write_all(response.as_bytes()).await);
    drop(stream.shutdown().await);
}

struct HomeAccount(ClaudeSubscription);

impl ClaudeAuthProvider for HomeAccount {
    fn headers(&self) -> ClaudeAuthFuture<'_, Result<HeaderMap, ClaudeAuthUnavailable>> {
        Box::pin(async move {
            self.0
                .ready_headers()
                .await
                .unwrap_or(Err(ClaudeSubscriptionError::LoginRequired))
                .map_err(|error| ClaudeAuthUnavailable::new(error.to_string()))
        })
    }

    fn recover_unauthorized<'a>(
        &'a self,
        rejected: &'a HeaderMap,
    ) -> ClaudeAuthFuture<'a, Result<bool, ClaudeAuthUnavailable>> {
        self.0.recover_unauthorized(rejected)
    }
}

struct HomeMembers {
    keys: Vec<String>,
    subscriptions: Vec<ClaudeSubscription>,
    pool: ClaudeAuthPool,
}

impl HomeMembers {
    fn new(host: &Arc<HomeHost>, keys: Vec<String>) -> Result<Self, ClaudeAuthUnavailable> {
        let subscriptions = keys
            .iter()
            .map(|key| {
                host.subscription(key.clone())
                    .map_err(|error| ClaudeAuthUnavailable::new(format!("{key}: {error}")))
            })
            .collect::<Result<Vec<_>, _>>()?;
        let members = subscriptions
            .iter()
            .map(|subscription| {
                Arc::new(HomeAccount(subscription.clone())) as Arc<dyn ClaudeAuthProvider>
            })
            .collect();
        Ok(Self {
            keys,
            subscriptions,
            pool: ClaudeAuthPool::new(members, UNHINTED_COOLDOWN)?,
        })
    }

    async fn signed_in(&self) -> bool {
        for subscription in &self.subscriptions {
            if matches!(
                subscription.status().await,
                Ok(ClaudeSubscriptionStatus::Authenticated { .. })
            ) {
                return true;
            }
        }
        false
    }

    fn issued(&self, rejected: &HeaderMap) -> bool {
        self.pool.member_of(rejected).is_some()
    }
}

#[derive(Default)]
struct HomeAccounts {
    revision: Option<u64>,
    members: Option<Arc<HomeMembers>>,
}

pub(crate) struct HomeFirst {
    home: Option<Arc<HomeHost>>,
    accounts: Atom<HomeAccounts>,
    fallback: Arc<dyn ClaudeAuthProvider>,
}

impl HomeFirst {
    pub(crate) fn new(fallback: Arc<dyn ClaudeAuthProvider>) -> Self {
        Self {
            home: HomeHost::home().ok(),
            accounts: Atom::default(),
            fallback,
        }
    }

    async fn members(&self) -> Result<Option<Arc<HomeMembers>>, ClaudeAuthUnavailable> {
        let current = self.accounts.get();
        let Some(host) = &self.home else {
            return Ok(None);
        };
        let (path, known) = (host.path.clone(), current.revision);
        let scanned =
            nanocode_platform::spawn_blocking(move || HomeHost::signed_in_keys(&path, known))
                .await
                .map_err(|error| ClaudeAuthUnavailable::new(error.to_string()))?
                .map_err(|error| {
                    ClaudeAuthUnavailable::new(format!(
                        "{} is unreadable: {error}",
                        host.path.display()
                    ))
                })?;
        let Some((revision, keys)) = scanned else {
            return Ok(current.members.clone());
        };
        let members = match &current.members {
            _ if keys.is_empty() => None,
            Some(members) if members.keys == keys => Some(Arc::clone(members)),
            _ => Some(Arc::new(HomeMembers::new(host, keys)?)),
        };
        self.accounts.set(HomeAccounts {
            revision: Some(revision),
            members: members.clone(),
        });
        Ok(members)
    }

    fn known(&self) -> Option<Arc<HomeMembers>> {
        self.accounts.get().members.clone()
    }
}

impl ClaudeAuthProvider for HomeFirst {
    fn headers(&self) -> ClaudeAuthFuture<'_, Result<HeaderMap, ClaudeAuthUnavailable>> {
        Box::pin(async move {
            if let Some(members) = self.members().await? {
                match members.pool.headers().await {
                    Ok(headers) => return Ok(headers),
                    Err(error) if members.signed_in().await => return Err(error),
                    Err(_) => {}
                }
            }
            self.fallback.headers().await.map_err(|error| {
                ClaudeAuthUnavailable::new(format!(
                    "{}; sign in with /login claude or set ANTHROPIC_API_KEY",
                    error.reason()
                ))
            })
        })
    }

    fn recover_unauthorized<'a>(
        &'a self,
        rejected: &'a HeaderMap,
    ) -> ClaudeAuthFuture<'a, Result<bool, ClaudeAuthUnavailable>> {
        Box::pin(async move {
            match self.known() {
                Some(members) if members.issued(rejected) => {
                    members.pool.recover_unauthorized(rejected).await
                }
                _ => self.fallback.recover_unauthorized(rejected).await,
            }
        })
    }

    fn recover_throttled<'a>(
        &'a self,
        rejected: &'a HeaderMap,
        response: &'a HeaderMap,
    ) -> ClaudeAuthFuture<'a, Result<bool, ClaudeAuthUnavailable>> {
        Box::pin(async move {
            match self.known() {
                Some(members) if members.issued(rejected) => {
                    members.pool.recover_throttled(rejected, response).await
                }
                _ => self.fallback.recover_throttled(rejected, response).await,
            }
        })
    }
}
