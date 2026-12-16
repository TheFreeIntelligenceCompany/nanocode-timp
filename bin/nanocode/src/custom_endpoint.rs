use crate::host::ModelClients;

const ANTHROPIC_BASE_URL: &str = "NANOCODE_ANTHROPIC_BASE_URL";
const BASE_URL: &str = "NANOCODE_OPENAI_BASE_URL";
const MODELS_URL: &str = "NANOCODE_MODELS_URL";
const SAVED_ANTHROPIC_API_KEY: &str = "anthropic-api-key";
const SAVED_OPENAI_API_KEY: &str = "openai-api-key";
const SAVED_OPENAI_BASE_URL: &str = "openai-base-url";
const OPENAI_CREDENTIALS: [&str; 2] = ["NANOCODE_OPENAI_API_KEY", "OPENAI_API_KEY"];
const LIST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);
const ANTHROPIC_CREDENTIALS: [(&str, AnthropicCredential); 4] = [
    ("NANOCODE_ANTHROPIC_API_KEY", AnthropicCredential::ApiKey),
    ("NANOCODE_ANTHROPIC_AUTH_TOKEN", AnthropicCredential::Bearer),
    ("ANTHROPIC_API_KEY", AnthropicCredential::ApiKey),
    ("ANTHROPIC_AUTH_TOKEN", AnthropicCredential::Bearer),
];

enum OpenAiEndpoint {
    Unset,
    Default(String),
    Custom(String),
}

enum AnthropicCredential {
    ApiKey,
    Bearer,
}

fn env(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

pub fn apply(clients: ModelClients, gateway: bool) -> Result<ModelClients, String> {
    let mut clients = anthropic(clients)?;
    let (endpoint, key) = openai(&clients, gateway)?;
    let models_url = env(MODELS_URL).or_else(|| match &endpoint {
        OpenAiEndpoint::Custom(base) => Some(format!("{base}/models")),
        OpenAiEndpoint::Unset | OpenAiEndpoint::Default(_) => None,
    });
    if matches!(endpoint, OpenAiEndpoint::Unset) && models_url.is_none() {
        return Ok(clients);
    }
    nanocode::codex::transport::install_default_rustls_crypto_provider();
    if let Some(url) = models_url {
        let listing = crate::host::Listing::default();
        let filled = std::sync::Arc::clone(&listing);
        let (listed_url, listed_key) = (url.clone(), key.clone());
        std::thread::Builder::new()
            .name("nanocode-models".to_owned())
            .spawn(move || drop(filled.set(list(&listed_url, listed_key.as_ref()))))
            .map_err(|error| format!("failed to start listing models from {url}: {error}"))?;
        clients = clients.listing(url, listing);
    }
    match endpoint {
        OpenAiEndpoint::Unset => {}
        OpenAiEndpoint::Default(value) => {
            if !signed_in_to_chatgpt(key.as_ref().map_or("the saved key", |(name, _)| name))? {
                let auth = nanocode::codex::OpenAiAuth::api_key(value);
                clients = clients.openai(move || nanocode::OpenAi::builder(auth.clone()));
            }
        }
        OpenAiEndpoint::Custom(base) => {
            clients = clients.unlisted_models(nanocode::HarnessFamily::Codex);
            let auth = match key {
                Some((_, key)) => nanocode::codex::OpenAiAuth::api_key(key),
                None => nanocode::codex::OpenAiAuth::gateway_managed(),
            };
            clients = clients.openai(move || {
                nanocode::OpenAi::builder(auth.clone())
                    .api_base_url(base.clone())
                    .transport(nanocode::codex::transport::ResponsesTransport::Https)
            });
        }
    }
    Ok(clients)
}

fn openai(
    clients: &ModelClients,
    gateway: bool,
) -> Result<(OpenAiEndpoint, Option<(String, String)>), String> {
    let key = OPENAI_CREDENTIALS
        .into_iter()
        .find_map(|name| env(name).map(|key| (name.to_owned(), key)));
    if clients.supplies_openai() {
        return Ok((OpenAiEndpoint::Unset, key));
    }
    let base = env(BASE_URL).map(|url| url.trim_end_matches('/').to_owned());
    if gateway {
        return Ok((
            base.map_or(OpenAiEndpoint::Unset, OpenAiEndpoint::Custom),
            key,
        ));
    }
    let home = nanocode_home::AgentHome::from_env().map_err(|error| error.to_string())?;
    let key_path = home.nanocode_home().join(SAVED_OPENAI_API_KEY);
    let base_path = home.nanocode_home().join(SAVED_OPENAI_BASE_URL);
    let (base, key) = match (base, key) {
        (base, Some((name, value))) => {
            nanocode_http::types::header::HeaderValue::from_str(&value)
                .map_err(|error| format!("{name}: {error}"))?;
            let remembered = remember(&key_path, &value).and_then(|()| match &base {
                Some(base) => remember(&base_path, base),
                None => forget(&base_path),
            });
            if let Err(error) = remembered {
                eprintln!(
                    "nanocode: could not save {name} to {}: {error}",
                    home.nanocode_home().display()
                );
            }
            (base, Some((name, value)))
        }
        (Some(base), None) => (Some(base), None),
        (None, None) => match saved(&key_path)? {
            Some(value) => (
                saved(&base_path)?,
                Some((key_path.display().to_string(), value)),
            ),
            None => (None, None),
        },
    };
    Ok(match (base, key) {
        (Some(base), key) => (OpenAiEndpoint::Custom(base), key),
        (None, Some((name, value))) => {
            (OpenAiEndpoint::Default(value.clone()), Some((name, value)))
        }
        (None, None) => (OpenAiEndpoint::Unset, None),
    })
}

fn signed_in_to_chatgpt(key: &str) -> Result<bool, String> {
    let path = nanocode::codex::auth::chatgpt_auth_file().map_err(|error| error.to_string())?;
    if !path
        .try_exists()
        .map_err(|error| format!("{}: {error}", path.display()))?
    {
        return Ok(false);
    }
    match nanocode::codex::auth::load_chatgpt_auth(&path) {
        Ok(_) => Ok(true),
        Err(error) => {
            eprintln!(
                "nanocode: the ChatGPT sign-in in {} is unusable ({error}); using {key}",
                path.display()
            );
            Ok(false)
        }
    }
}

fn anthropic(clients: ModelClients) -> Result<ModelClients, String> {
    if clients.supplies_claude() {
        return Ok(clients);
    }
    if crate::vertex_claude::enabled() {
        let vertex = crate::vertex_claude::VertexClaude::from_env()?;
        let url = vertex.messages_url();
        let clients = clients.unlisted_models(nanocode::HarnessFamily::Claude);
        let http = nanocode::claude::ClaudeClient::http_client();
        return Ok(clients.claude(move || {
            nanocode::claude::ClaudeClient::with_auth_headers(
                http.clone(),
                url.clone(),
                nanocode_http::types::header::HeaderMap::new(),
            )
            .with_http_layer(vertex.clone())
        }));
    }
    let Some(base) = env(ANTHROPIC_BASE_URL) else {
        return behind_login(clients);
    };
    let Some((name, credential, value)) = ANTHROPIC_CREDENTIALS
        .iter()
        .find_map(|(name, credential)| env(name).map(|value| (*name, credential, value)))
    else {
        return Err(format!(
            "{ANTHROPIC_BASE_URL} needs NANOCODE_ANTHROPIC_API_KEY, NANOCODE_ANTHROPIC_AUTH_TOKEN, ANTHROPIC_API_KEY or ANTHROPIC_AUTH_TOKEN"
        ));
    };
    let clients = clients.unlisted_models(nanocode::HarnessFamily::Claude);
    let url = format!("{}/messages", base.trim_end_matches('/'));
    nanocode::codex::transport::install_default_rustls_crypto_provider();
    let http = nanocode::claude::ClaudeClient::http_client();
    match credential {
        AnthropicCredential::ApiKey => Ok(clients.claude(move || {
            nanocode::claude::ClaudeClient::new(http.clone(), url.clone(), value.clone())
        })),
        AnthropicCredential::Bearer => {
            let mut headers = nanocode_http::types::header::HeaderMap::new();
            let mut value =
                nanocode_http::types::header::HeaderValue::from_str(&format!("Bearer {value}"))
                    .map_err(|error| format!("{name}: {error}"))?;
            value.set_sensitive(true);
            headers.insert(nanocode_http::types::header::AUTHORIZATION, value);
            Ok(clients.claude(move || {
                nanocode::claude::ClaudeClient::with_auth_headers(
                    http.clone(),
                    url.clone(),
                    headers.clone(),
                )
            }))
        }
    }
}

fn behind_login(clients: ModelClients) -> Result<ModelClients, String> {
    let home = nanocode_home::AgentHome::from_env().map_err(|error| error.to_string())?;
    let path = home.nanocode_home().join(SAVED_ANTHROPIC_API_KEY);
    let (name, key) = match ANTHROPIC_CREDENTIALS
        .iter()
        .filter(|(_, credential)| matches!(credential, AnthropicCredential::ApiKey))
        .find_map(|(name, _)| env(name).map(|key| (*name, key)))
    {
        Some((name, key)) => {
            nanocode_http::types::header::HeaderValue::from_str(&key)
                .map_err(|error| format!("{name}: {error}"))?;
            if let Err(error) = remember(&path, &key) {
                eprintln!(
                    "nanocode: could not save {name} to {}: {error}",
                    path.display()
                );
            }
            (name.to_owned(), key)
        }
        None => match saved(&path)? {
            Some(key) => (path.display().to_string(), key),
            None => return Ok(clients),
        },
    };
    nanocode_http::types::header::HeaderValue::from_str(&key)
        .map_err(|error| format!("{name}: {error}"))?;
    Ok(clients.claude(move || {
        nanocode::claude::ClaudeClient::subscription_or_key(&key)
            .expect("the Anthropic API key was checked when the clients were built")
    }))
}

pub(crate) fn saved(path: &std::path::Path) -> Result<Option<String>, String> {
    use std::io::Read as _;
    if !path
        .try_exists()
        .map_err(|error| format!("{}: {error}", path.display()))?
    {
        return Ok(None);
    }
    let mut key = String::new();
    #[cfg(unix)]
    let mut file = nanocode_home::private::open(path).map_err(|error| error.to_string())?;
    #[cfg(not(unix))]
    let mut file =
        std::fs::File::open(path).map_err(|error| format!("{}: {error}", path.display()))?;
    file.read_to_string(&mut key)
        .map_err(|error| format!("{}: {error}", path.display()))?;
    let key = key.trim();
    if key.is_empty() {
        return Err(format!("{} is empty; delete it", path.display()));
    }
    Ok(Some(key.to_owned()))
}

fn forget(path: &std::path::Path) -> Result<(), String> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(format!("{}: {error}", path.display())),
    }
}

pub(crate) fn remember(path: &std::path::Path, key: &str) -> Result<(), String> {
    if saved(path).ok().flatten().as_deref() == Some(key) {
        return Ok(());
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
    }
    #[cfg(unix)]
    return nanocode_home::private::replace(path, key.as_bytes())
        .map_err(|error| error.to_string());
    #[cfg(not(unix))]
    std::fs::write(path, key).map_err(|error| format!("{}: {error}", path.display()))
}

fn list(url: &str, key: Option<&(String, String)>) -> Result<crate::host::Listed, String> {
    let ids = fetch_models(url, key)?;
    if ids.is_empty() {
        return Err(format!("{url} listed no models"));
    }
    Ok(crate::host::Listed {
        models: ids
            .iter()
            .map(|(id, _)| nanocode::Model::Custom(nanocode::CustomModel::new(id)))
            .collect(),
        windows: ids
            .iter()
            .filter_map(|(id, window)| {
                match (
                    id.parse::<nanocode::Model>(),
                    id.parse::<nanocode::ClaudeModel>(),
                ) {
                    (Ok(model), Err(_)) if model.is_custom() => {
                        window.map(|tokens| (model, tokens))
                    }
                    _ => None,
                }
            })
            .collect(),
    })
}

fn fetch_models(
    url: &str,
    key: Option<&(String, String)>,
) -> Result<Vec<(String, Option<u64>)>, String> {
    #[derive(serde::Deserialize)]
    struct List {
        data: Vec<Entry>,
    }
    #[derive(serde::Deserialize)]
    struct Entry {
        id: String,
        context_window: Option<u64>,
    }
    let runtime = nanocode_executor::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| error.to_string())?;
    runtime.block_on(async {
        let mut request = nanocode_http::client().get(url).timeout(LIST_TIMEOUT);
        if let Some((_, key)) = key {
            request = request.bearer_auth(key);
        }
        let response = request
            .send()
            .await
            .map(nanocode_http::decode_flate_response)
            .map_err(|error| {
                format!(
                    "failed to list models from {url}: {}",
                    nanocode_http::error_detail(&error)
                )
            })?;
        let status = response.status();
        if matches!(
            status,
            nanocode_http::StatusCode::UNAUTHORIZED
                | nanocode_http::StatusCode::FORBIDDEN
        ) {
            return Err(match key {
                Some((name, _)) => format!(
                    "{url} refused the key in {name} (HTTP {status}); set a valid key or unset {BASE_URL}"
                ),
                None => format!(
                    "{url} needs a key (HTTP {status}); set NANOCODE_OPENAI_API_KEY or OPENAI_API_KEY"
                ),
            });
        }
        if !status.is_success() {
            return Err(format!("failed to list models from {url}: HTTP {status}"));
        }
        let list: List = response
            .json()
            .await
            .map_err(|error| format!("{url} did not return an OpenAI model list: {error}"))?;
        let mut ids = Vec::new();
        for entry in list.data {
            let id = entry.id.trim();
            if !id.is_empty() && !ids.iter().any(|(known, _): &(String, _)| known == id) {
                ids.push((id.to_owned(), entry.context_window));
            }
        }
        Ok(ids)
    })
}
