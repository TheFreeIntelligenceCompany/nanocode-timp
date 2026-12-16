use std::{sync::Arc, time::Duration};

use nanocode_credential_pool::{Credential, CredentialFuture, Pool};
use nanocode_http::types::header::{AUTHORIZATION, HeaderMap, HeaderValue};

use crate::{ClaudeAuthFuture, ClaudeAuthProvider, ClaudeAuthUnavailable};

const UNIFIED_RESET: &str = "anthropic-ratelimit-unified-reset";

pub(crate) fn credential(headers: &HeaderMap) -> Option<&HeaderValue> {
    headers
        .get(AUTHORIZATION)
        .or_else(|| headers.get("x-api-key"))
        .filter(|value| !value.is_empty())
}

pub(crate) fn throttle_wait(response: &HeaderMap) -> Option<Duration> {
    let reset = response
        .get(UNIFIED_RESET)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.trim().parse::<u64>().ok())
        .and_then(|seconds| {
            (nanocode_platform::UNIX_EPOCH + Duration::from_secs(seconds))
                .duration_since(nanocode_platform::system_time())
                .ok()
        })
        .filter(|wait| !wait.is_zero());
    crate::retry_after(response).max(reset)
}

struct Member(Arc<dyn ClaudeAuthProvider>);

impl Credential for Member {
    type Issued = HeaderMap;
    type Error = ClaudeAuthUnavailable;

    fn issue(&self) -> CredentialFuture<'_, Result<HeaderMap, ClaudeAuthUnavailable>> {
        self.0.headers()
    }

    fn fingerprint(issued: &HeaderMap) -> Result<&[u8], ClaudeAuthUnavailable> {
        credential(issued)
            .map(HeaderValue::as_bytes)
            .ok_or_else(|| {
                ClaudeAuthUnavailable::new("a pooled credential issued no credential header")
            })
    }

    fn recover_unauthorized<'a>(
        &'a self,
        rejected: &'a HeaderMap,
    ) -> CredentialFuture<'a, Result<bool, ClaudeAuthUnavailable>> {
        self.0.recover_unauthorized(rejected)
    }
}

pub struct ClaudeAuthPool(Pool<Member>);

impl ClaudeAuthPool {
    pub fn new(
        members: Vec<Arc<dyn ClaudeAuthProvider>>,
        cooldown: Duration,
    ) -> Result<Self, ClaudeAuthUnavailable> {
        Pool::new(members.into_iter().map(Member).collect(), cooldown)
            .map(Self)
            .map_err(|error| ClaudeAuthUnavailable::new(error.to_string()))
    }

    #[must_use]
    pub fn member_of(&self, issued: &HeaderMap) -> Option<usize> {
        self.0.member_of(issued)
    }

    #[must_use]
    pub fn active(&self) -> usize {
        self.0.active()
    }

    #[must_use]
    pub fn order(&self) -> Vec<usize> {
        self.0.order()
    }
}

impl ClaudeAuthProvider for ClaudeAuthPool {
    fn headers(&self) -> ClaudeAuthFuture<'_, Result<HeaderMap, ClaudeAuthUnavailable>> {
        Box::pin(async move {
            self.0
                .issue()
                .await
                .map_err(|error| ClaudeAuthUnavailable::new(error.to_string()))
        })
    }

    fn recover_unauthorized<'a>(
        &'a self,
        rejected: &'a HeaderMap,
    ) -> ClaudeAuthFuture<'a, Result<bool, ClaudeAuthUnavailable>> {
        Box::pin(self.0.recover_unauthorized(rejected))
    }

    fn recover_throttled<'a>(
        &'a self,
        rejected: &'a HeaderMap,
        response: &'a HeaderMap,
    ) -> ClaudeAuthFuture<'a, Result<bool, ClaudeAuthUnavailable>> {
        let rotated = self.0.throttled(rejected, throttle_wait(response));
        Box::pin(async move { Ok(rotated) })
    }
}
