use std::{sync::Arc, time::Duration};

use nanocode_credential_pool::{Credential, CredentialFuture, Pool};

use super::{OpenAiAuth, OpenAiAuthError, OpenAiAuthFuture, OpenAiAuthSnapshot, OpenAiAuthSource};

struct Member(OpenAiAuth);

impl Credential for Member {
    type Issued = OpenAiAuthSnapshot;
    type Error = OpenAiAuthError;

    fn issue(&self) -> CredentialFuture<'_, Result<OpenAiAuthSnapshot, OpenAiAuthError>> {
        self.0.source.snapshot()
    }

    fn fingerprint(issued: &OpenAiAuthSnapshot) -> Result<&[u8], OpenAiAuthError> {
        if issued.sends_bearer() {
            Ok(issued.bearer().as_bytes())
        } else {
            Err(OpenAiAuthError::Unavailable(Arc::from(
                "a pooled credential issued no bearer",
            )))
        }
    }

    fn recover_unauthorized<'a>(
        &'a self,
        rejected: &'a OpenAiAuthSnapshot,
    ) -> CredentialFuture<'a, Result<bool, OpenAiAuthError>> {
        Box::pin(async move { self.0.recover_unauthorized(rejected).await.map(|()| true) })
    }
}

pub(super) struct OpenAiAuthPool(Pool<Member>);

impl OpenAiAuthPool {
    pub(super) fn new(
        members: Vec<OpenAiAuth>,
        cooldown: Duration,
    ) -> Result<Self, OpenAiAuthError> {
        Pool::new(members.into_iter().map(Member).collect(), cooldown)
            .map(Self)
            .map_err(|error| OpenAiAuthError::Unavailable(Arc::from(error.to_string())))
    }
}

impl OpenAiAuthSource for OpenAiAuthPool {
    fn validate(&self) -> Result<(), OpenAiAuthError> {
        let mut first = None;
        for member in self.0.members() {
            match member.0.validate() {
                Ok(()) => return Ok(()),
                Err(error) => {
                    first.get_or_insert(error);
                }
            }
        }
        first.map_or(Ok(()), Err)
    }

    fn snapshot(&self) -> OpenAiAuthFuture<'_, Result<OpenAiAuthSnapshot, OpenAiAuthError>> {
        Box::pin(async move {
            self.0
                .issue()
                .await
                .map_err(|error| OpenAiAuthError::Unavailable(Arc::from(error.to_string())))
        })
    }

    fn recover_unauthorized(
        &self,
        rejected: &OpenAiAuthSnapshot,
    ) -> OpenAiAuthFuture<'_, Result<(), OpenAiAuthError>> {
        let rejected = rejected.clone();
        Box::pin(async move {
            if self.0.recover_unauthorized(&rejected).await? {
                Ok(())
            } else {
                Err(OpenAiAuthError::LoginRequired(Arc::from(
                    "no pooled credential can replace the rejected one",
                )))
            }
        })
    }

    fn recover_throttled(
        &self,
        rejected: &OpenAiAuthSnapshot,
        wait: Option<Duration>,
    ) -> OpenAiAuthFuture<'_, Result<bool, OpenAiAuthError>> {
        let rotated = self.0.throttled(rejected, wait);
        Box::pin(std::future::ready(Ok(rotated)))
    }
}
