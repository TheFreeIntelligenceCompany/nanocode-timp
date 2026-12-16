use super::*;

#[inline(never)]
pub(super) fn start_with_issuer<'a>(
    auth_file: PathBuf,
    issuer: &'a str,
    paste_fallback: bool,
) -> OpenAiAuthFuture<'a, Result<ChatGptLogin, ChatGptAuthError>> {
    Box::pin(async move {
        let (listener, port) = match bind_callback().await {
            Ok(listener) => {
                let port = listener
                    .local_addr()
                    .map_err(|_| ChatGptAuthError::CallbackUnavailable)?
                    .port();
                (Some(listener), port)
            }
            Err(ChatGptAuthError::CallbackUnavailable) if paste_fallback => {
                (None, DEFAULT_CALLBACK_PORT)
            }
            Err(error) => return Err(error),
        };
        let redirect_uri = format!("http://localhost:{port}{CALLBACK_PATH}");
        let state = random_urlsafe()?;
        let code_verifier = random_urlsafe()?;
        let code_challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(code_verifier.as_bytes()));
        let authorization_url = authorize_url(issuer, &redirect_uri, &state, &code_challenge)?;

        Ok(ChatGptLogin {
            issuer: issuer.to_owned(),
            authorization_url,
            redirect_uri,
            state,
            code_verifier,
            auth_file,
            listener,
            client: auth_client()?,
        })
    })
}

#[inline(never)]
pub(super) fn complete<'a>(
    this: ChatGptLogin,
    pasted: OpenAiAuthFuture<'a, Option<String>>,
) -> OpenAiAuthFuture<'a, Result<ChatGptAuthStatus, ChatGptAuthError>> {
    Box::pin(async move {
        let callback = timeout(LOGIN_TIMEOUT, async {
            nanocode_sync::select! {
                callback = receive_browser_callback(this.listener.as_ref()) => callback.map(Callback::Browser),
                Some(url) = pasted => Ok(Callback::Pasted(url)),
            }
        })
        .await
        .map_err(|_| ChatGptAuthError::CallbackTimeout)??;
        match callback {
            Callback::Browser(callback) => complete_browser(&this, callback).await,
            Callback::Pasted(url) => {
                let callback = parse_pasted_callback(&url, &this.redirect_uri)?;
                this.complete_callback(&callback).await
            }
        }
    })
}

async fn receive_browser_callback(
    listener: Option<&TcpListener>,
) -> Result<OAuthCallback, ChatGptAuthError> {
    match listener {
        Some(listener) => receive_callback(listener).await,
        None => std::future::pending().await,
    }
}

enum Callback {
    Browser(OAuthCallback),
    Pasted(String),
}

async fn complete_browser(
    login: &ChatGptLogin,
    callback: OAuthCallback,
) -> Result<ChatGptAuthStatus, ChatGptAuthError> {
    let result = match Url::parse(&format!("http://localhost{}", callback.target)) {
        Ok(url) => login.complete_callback(&url).await,
        Err(error) => Err(ChatGptAuthError::LoginRejected(error.to_string())),
    };
    let reply = callback.reply(result.is_ok()).await;
    match (result, reply) {
        (Ok(status), Ok(())) => Ok(status),
        (Err(error), _) | (Ok(_), Err(error)) => Err(error),
    }
}

fn parse_pasted_callback(pasted: &str, redirect_uri: &str) -> Result<Url, ChatGptAuthError> {
    let callback = Url::parse(pasted).map_err(|error| {
        ChatGptAuthError::LoginRejected(format!("invalid callback URL: {error}"))
    })?;
    let mut redirect = callback.clone();
    redirect.set_query(None);
    if redirect.as_str() != redirect_uri {
        return Err(ChatGptAuthError::LoginRejected(
            "the callback URL does not match this ChatGPT sign-in".into(),
        ));
    }
    Ok(callback)
}
