use super::*;

#[inline(never)]
pub(super) fn start(
    subscription: ClaudeSubscription,
    paste_fallback: bool,
) -> ClaudeAuthFuture<'static, Result<ClaudeHomeLogin, ClaudeSubscriptionError>> {
    Box::pin(async move {
        let callback = match TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await {
            Ok(listener) => {
                let port = listener
                    .local_addr()
                    .map_err(|_| ClaudeSubscriptionError::Host)?
                    .port();
                let origin = format!("http://localhost:{port}");
                Some(LoopbackCallback { listener, origin })
            }
            Err(_) if paste_fallback => None,
            Err(_) => return Err(ClaudeSubscriptionError::Host),
        };
        let mode = match &callback {
            Some(callback) => ClaudeLoginMode::Callback {
                redirect_uri: format!("{}{CALLBACK_PATH}", callback.origin),
            },
            None => ClaudeLoginMode::Manual,
        };
        let login = subscription.begin_login(mode).await?;
        Ok(ClaudeHomeLogin {
            subscription,
            callback,
            authorization_url: login.authorization_url,
            expires_at: login.expires_at,
        })
    })
}

#[inline(never)]
pub(super) fn complete<'a>(
    this: ClaudeHomeLogin,
    pasted: ClaudeAuthFuture<'a, Option<String>>,
) -> ClaudeAuthFuture<'a, Result<ClaudeSubscriptionStatus, ClaudeSubscriptionError>> {
    Box::pin(async move {
        let remaining = Duration::from_millis(this.expires_at.saturating_sub(now()));
        let received = nanocode_platform::timeout(remaining, async {
            nanocode_sync::select! {
                callback = receive_browser(this.callback.as_ref()) => callback,
                Some(url) = pasted => Ok(Received::Pasted(url)),
            }
        })
        .await
        .map_err(|_| ClaudeSubscriptionError::LoginRequired)?
        .map_err(|_| ClaudeSubscriptionError::Host)?;
        match received {
            Received::Browser(mut stream, url) => {
                let result = this.subscription.complete_login(&url).await;
                reply(
                    &mut stream,
                    200,
                    if result.is_ok() { SIGNED_IN } else { FAILED },
                )
                .await;
                result
            }
            Received::Pasted(url) => this.subscription.complete_login(&url).await,
        }
    })
}

async fn receive_browser(loopback: Option<&LoopbackCallback>) -> io::Result<Received> {
    let Some(loopback) = loopback else {
        return std::future::pending().await;
    };
    let (stream, target) = callback(&loopback.listener).await?;
    Ok(Received::Browser(
        stream,
        format!("{}{target}", loopback.origin),
    ))
}

enum Received {
    Browser(TcpStream, String),
    Pasted(String),
}
