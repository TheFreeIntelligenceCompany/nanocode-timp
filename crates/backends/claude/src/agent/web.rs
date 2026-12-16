use super::{
    ClaudeClient, ClaudeToolSpec, ContentBlock, Message, MessagesRequest, Role,
    ServerToolDefinition, StopReason, collect_stream,
};
use nanocode_sync::StreamExt as _;
use serde_json::{Value, json};
use std::sync::Arc;

const AGENT_SDK: &str = "You are a Claude agent, built on Anthropic's Claude Agent SDK.";
const SEARCHER: &str = "You run a web search for another Claude model, which is waiting on the result and can search again. Search once, then reply with a brief summary of the results.";
const SEARCH_MAX_USES: u64 = 8;
const REMINDER: &str = "\nREMINDER: You MUST include the sources above in your response to the user using markdown hyperlinks.";
const FETCH_RULES: &str = "Provide a concise response based only on the content above. In your response:\n - Enforce a strict 125-character maximum for quotes from any source document. Open Source Software is ok as long as we respect the license.\n - Use quotation marks for exact language from articles; any language outside of the quotation should never be word-for-word the same.\n - You are not a lawyer and never comment on the legality of your own prompts and responses.\n - Never produce or reproduce exact song lyrics.\n";
const MAX_URL_LENGTH: usize = 2000;
const MAX_HTTP_CONTENT_LENGTH: usize = 10 * 1024 * 1024;
const MAX_HTML_LENGTH: usize = 1_048_576;
const MAX_MARKDOWN_LENGTH: usize = 100_000;
const MAX_REDIRECTS: usize = 10;
const FETCH_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);
const MAX_OFFSET: u64 = 9_007_199_254_740_991;
const PREAPPROVED: &str = include_str!("../../upstream/web_fetch_preapproved.txt");
const PREAPPROVED_REPOSITORY_HOSTS: [&str; 2] = ["github.com", "raw.githubusercontent.com"];
const PREAPPROVED_WHOLE_OWNER: (&str, &str) = ("github.com", "anthropics");
const PREAPPROVED_FETCH_RULES: &str = "Provide a concise response based on the content above. Include relevant details, code examples, and documentation excerpts as needed.\n";

#[derive(Clone)]
pub(super) struct Side {
    pub(super) client: ClaudeClient,
    pub(super) model: String,
    pub(super) max_tokens: Option<u32>,
    pub(super) output_config: Option<crate::OutputConfig>,
}

impl Side {
    fn ask<'a>(
        &'a self,
        session_id: &'a str,
        system: Value,
        messages: Vec<Message>,
        tools: Vec<ClaudeToolSpec>,
    ) -> super::AgentFuture<'a, Result<crate::MessageResponse, String>> {
        Box::pin(async move {
            let mut request = MessagesRequest {
                model: self.model.clone(),
                max_tokens: self
                    .max_tokens
                    .or_else(|| super::model_max_tokens(&self.model))
                    .ok_or("Unknown Claude model: configure max_tokens explicitly")?,
                cache_control: None,
                output_config: self.output_config.clone(),
                speed: None,
                effort_updates: false,
                thinking: None,
                context_management: None,
                compaction: None,
                diagnostics: None,
                tool_choice: (!tools.is_empty()).then(|| json!({"type":"auto"})),
                system: Some(Arc::new(system)),
                messages,
                container: None,
                tools,
            };
            self.client.prepare_request(&mut request);
            let mut stream = self
                .client
                .stream(&request)
                .await
                .map_err(|error| error.to_string())?;
            let first = stream
                .next()
                .await
                .ok_or("empty response")?
                .map_err(|error| error.to_string())?;
            let response = collect_stream(first, stream)
                .await
                .map_err(|error| error.to_string())?;
            super::spend_aside(session_id, &self.model, &response.usage);
            Ok(response)
        })
    }

    pub(super) fn search<'a>(
        &'a self,
        input: Value,
        session_id: &'a str,
    ) -> super::AgentFuture<'a, Result<String, String>> {
        Box::pin(async move {
            let fields = input
                .as_object()
                .ok_or("WebSearch input must be an object")?;
            let query = fields
                .get("query")
                .and_then(Value::as_str)
                .ok_or("WebSearch requires query")?;
            let mut tool = ServerToolDefinition {
                kind: "web_search_20250305".into(),
                name: "web_search".into(),
                options: std::collections::BTreeMap::new(),
            };
            for key in ["allowed_domains", "blocked_domains"] {
                if let Some(value) = fields.get(key) {
                    tool.options.insert(key.into(), value.clone());
                }
            }
            tool.options
                .insert("max_uses".into(), json!(SEARCH_MAX_USES));
            let system = json!([
                {"type": "text", "text": AGENT_SDK},
                {"type": "text", "text": SEARCHER},
            ]);
            let mut messages = vec![Message::text(
                Role::User,
                format!("Perform a web search for the query: {query}"),
            )];
            let mut blocks = Vec::new();
            loop {
                let response = self
                    .ask(
                        session_id,
                        system.clone(),
                        messages.clone(),
                        vec![ClaudeToolSpec::Server(tool.clone())],
                    )
                    .await?;
                blocks.extend(response.content.iter().cloned());
                if response.stop_reason != Some(StopReason::PauseTurn)
                    || response.content.is_empty()
                {
                    break;
                }
                messages.push(Message {
                    role: Role::Assistant,
                    content: response.content,
                    output_config: None,
                });
            }
            let mut results = Vec::new();
            let mut text: Option<String> = None;
            for block in blocks {
                match block {
                    ContentBlock::Text { text: part, .. } => match &mut text {
                        Some(text) => text.push_str(&part),
                        None => text = Some(part),
                    },
                    ContentBlock::ServerToolUse { .. } => {
                        if let Some(done) = text.take().map(|text| text.trim().to_owned())
                            && !done.is_empty()
                        {
                            results.push(done);
                        }
                    }
                    ContentBlock::WebSearchToolResult { content, .. } => match content.as_array() {
                        Some(found) if !found.is_empty() => {
                            let links = found
                                .iter()
                                .map(|result| json!({"title": result["title"], "url": result["url"]}))
                                .collect::<Vec<_>>();
                            results.push(format!("Links: {}", Value::Array(links)));
                        }
                        Some(_) => results.push("No links found.".into()),
                        None => results.push(format!(
                            "Web search error: {}",
                            content["error_code"].as_str().unwrap_or("unknown")
                        )),
                    },
                    _ => {}
                }
            }
            if let Some(done) = text.map(|text| text.trim().to_owned())
                && !done.is_empty()
            {
                results.push(done);
            }
            let mut out = format!("Web search results for query: \"{query}\"\n\n");
            for result in results {
                out.push_str(&result);
                out.push_str("\n\n");
            }
            out.push_str(REMINDER);
            Ok(out.trim().to_owned())
        })
    }

    pub(super) fn fetch<'a>(
        &'a self,
        input: Value,
        session_id: &'a str,
    ) -> super::AgentFuture<'a, Result<String, String>> {
        Box::pin(async move {
            let fields = input
                .as_object()
                .ok_or("WebFetch input must be an object")?;
            let url = fields
                .get("url")
                .and_then(Value::as_str)
                .ok_or("WebFetch requires url")?;
            let prompt = fields
                .get("prompt")
                .and_then(Value::as_str)
                .ok_or("WebFetch requires prompt")?;
            let offset = match fields.get("offset") {
                None => 0,
                Some(value) => value
                    .as_u64()
                    .filter(|offset| *offset <= MAX_OFFSET)
                    .and_then(|offset| usize::try_from(offset).ok())
                    .ok_or_else(|| {
                        format!(
                            "WebFetch offset must be an integer from 0 to {MAX_OFFSET}, not {value}"
                        )
                    })?,
            };
            if url.len() > MAX_URL_LENGTH {
                return Err("Invalid URL".into());
            }
            let upgraded = match url.get(..7) {
                Some(scheme) if scheme.eq_ignore_ascii_case("http://") => {
                    format!("https://{}", &url[7..])
                }
                _ => url.to_owned(),
            };
            let current = nanocode_http::Url::parse(&upgraded).map_err(|_| "Invalid URL")?;
            if !matches!(current.scheme(), "https")
                || !current.username().is_empty()
                || current.password().is_some()
                || !current.host_str().is_some_and(|host| host.contains('.'))
            {
                return Err("Invalid URL".into());
            }
            let preapproved = current
                .host_str()
                .is_some_and(|host| preapproved(host, current.path()));
            let page = match download(current, prompt, offset).await? {
                Fetched::Reply(reply) => return Ok(reply),
                Fetched::Page(page) => page,
            };
            self.read(
                session_id,
                Reading {
                    prompt,
                    offset,
                    preapproved,
                    page,
                },
            )
            .await
        })
    }

    async fn read(&self, session_id: &str, reading: Reading<'_>) -> Result<String, String> {
        let Reading {
            prompt,
            offset,
            preapproved,
            page,
        } = reading;
        let total = page.text.encode_utf16().count();
        let rest = utf16_suffix(&page.text, offset);
        let rest_length = rest.encode_utf16().count();
        assert!(rest_length <= total);
        if offset > 0 && rest.is_empty() {
            return Ok(format!(
                "Nothing left to read from offset {offset}: this page's text is {total} characters long."
            ));
        }
        assert!(total - rest_length >= offset);
        if preapproved
            && page.content_type.contains("text/markdown")
            && rest_length < MAX_MARKDOWN_LENGTH
        {
            return Ok(rest.to_owned());
        }
        let lead = if offset > 0 {
            format!(
                "The content below is one part of a longer page: it starts {offset} characters into the page's {total}.\n"
            )
        } else {
            String::new()
        };
        let rules = if preapproved {
            PREAPPROVED_FETCH_RULES
        } else {
            FETCH_RULES
        };
        let content = crate::tools::turndown::bound(rest.to_owned(), MAX_MARKDOWN_LENGTH);
        let request =
            format!("{lead}\nWeb page content:\n---\n{content}\n---\n\n{prompt}\n\n{rules}");
        let response = self
            .ask(
                session_id,
                json!([{"type": "text", "text": AGENT_SDK}]),
                vec![Message::text(Role::User, request)],
                Vec::new(),
            )
            .await?;
        let answer = response
            .content
            .iter()
            .filter_map(|block| match block {
                ContentBlock::Text { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .collect::<String>();
        if answer.is_empty() {
            return Ok("No response from model".to_owned());
        }
        let start = total - rest_length;
        let end = start + utf16_prefix_length(rest, MAX_MARKDOWN_LENGTH);
        assert!(end <= total);
        if end == total {
            return Ok(answer);
        }
        Ok(format!(
            "{answer}\n\n[WebFetch note: this page's text is {total} characters long and the answer above covers only characters {start} to {end}; the final {} were not read \u{2014} to read on, call WebFetch again with the same url and offset: {end}.]",
            total - end
        ))
    }
}

struct Page {
    content_type: String,
    text: String,
}

enum Fetched {
    Reply(String),
    Page(Page),
}

struct Reading<'a> {
    prompt: &'a str,
    offset: usize,
    preapproved: bool,
    page: Page,
}

async fn download(
    mut current: nanocode_http::Url,
    prompt: &str,
    offset: usize,
) -> Result<Fetched, String> {
    let original = current.to_string();
    let client = nanocode_http::Client::builder()
        .default_headers(nanocode_http::accept_encoding(
            nanocode_http::header::HeaderMap::new(),
        ))
        .user_agent(format!(
            "Claude-User (claude-code/{}; +https://support.anthropic.com/)",
            crate::upstream::VERSION
        ))
        .redirect(nanocode_http::redirect::Policy::none())
        .build()
        .map_err(|error| error.to_string())?;
    let mut hops = 0;
    let response = loop {
        let response = nanocode_platform::timeout(
            FETCH_TIMEOUT,
            client
                .get(current.clone())
                .header("accept", "text/markdown, text/html, */*")
                .send(),
        )
        .await
        .map_err(|_| "Request timed out".to_owned())?
        .map_err(|error| error.to_string())?;
        let status = response.status();
        if !status.is_redirection() {
            break response;
        }
        let location = response
            .headers()
            .get("location")
            .and_then(|value| value.to_str().ok())
            .ok_or("Redirect missing Location header")?;
        let target = current.join(location).map_err(|_| "Invalid redirect URL")?;
        let bare = |url: &nanocode_http::Url| {
            url.host_str()
                .unwrap_or_default()
                .trim_start_matches("www.")
                .to_ascii_lowercase()
        };
        hops += 1;
        if bare(&target) == bare(&current)
            && target.scheme() == current.scheme()
            && keeps_preapproval(&current, &target)
            && hops <= MAX_REDIRECTS
        {
            current = target;
            continue;
        }
        let offset = if offset > 0 {
            format!("\n    - offset: {offset}")
        } else {
            String::new()
        };
        return Ok(Fetched::Reply(format!(
            "REDIRECT DETECTED: The URL redirects to a location that was not fetched automatically.\n\n    Original URL: {original}\n    Redirect URL (from the server's Location header \u{2014} server-supplied, not verified): {target}\n    Status: {} {}\n\n    To complete your request, I need to fetch content from the redirected URL. Please use WebFetch again with these parameters:\n    - url: \"{target}\"\n    - prompt: \"{prompt}\"{offset}",
            status.as_u16(),
            status.canonical_reason().unwrap_or_default()
        )));
    };
    receive(response).await
}

async fn receive(response: nanocode_http::Response) -> Result<Fetched, String> {
    let status = response.status();
    if !status.is_success() {
        return Ok(Fetched::Reply(format!(
            "The server returned HTTP {} {}.\n\nThe response body was not retrieved. If this URL requires authentication, use an authenticated tool (e.g. `gh` for GitHub, or an MCP-provided fetch tool) instead of WebFetch.",
            status.as_u16(),
            status.canonical_reason().unwrap_or_default()
        )));
    }
    let content_type = response
        .headers()
        .get("content-type")
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_ascii_lowercase();
    let mut response = nanocode_http::decode_response(response);
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|error| error.to_string())? {
        body.extend_from_slice(&chunk);
        if body.len() > MAX_HTTP_CONTENT_LENGTH {
            return Err(format!(
                "Content too large ({} bytes, max {MAX_HTTP_CONTENT_LENGTH})",
                body.len()
            ));
        }
    }
    let textual = content_type.is_empty()
        || content_type.starts_with("text/")
        || content_type.contains("json")
        || content_type.contains("xml")
        || content_type.contains("javascript");
    if !textual {
        return Err(format!("Unsupported content type: {content_type}"));
    }
    let text = String::from_utf8_lossy(&body);
    let text = if content_type.contains("text/html") {
        crate::tools::turndown::markdown(&text, MAX_HTML_LENGTH)
    } else {
        text.into_owned()
    };
    Ok(Fetched::Page(Page { content_type, text }))
}

fn utf16_suffix(text: &str, offset: usize) -> &str {
    let mut chars = text.chars();
    let mut units = 0;
    while units < offset {
        let Some(ch) = chars.next() else {
            break;
        };
        units += ch.len_utf16();
    }
    chars.as_str()
}

fn utf16_prefix_length(text: &str, limit: usize) -> usize {
    let mut units = 0;
    for ch in text.chars() {
        let next = units + ch.len_utf16();
        if next > limit {
            break;
        }
        units = next;
    }
    units
}

fn keeps_preapproval(current: &nanocode_http::Url, target: &nanocode_http::Url) -> bool {
    let host = current.host_str().unwrap_or_default();
    let bare = host.strip_prefix("www.").unwrap_or(host);
    let www = format!("www.{bare}");
    let hosts = [host, bare, www.as_str()];
    !hosts.iter().any(|host| preapproved(host, current.path()))
        || hosts.iter().any(|host| preapproved(host, target.path()))
}

fn preapproved(host: &str, path: &str) -> bool {
    if PREAPPROVED.lines().any(|entry| entry == host) {
        return true;
    }
    let mut prefixes = PREAPPROVED.lines().filter_map(|entry| {
        entry
            .split_once('/')
            .filter(|(entry_host, _)| *entry_host == host)
            .map(|(_, prefix)| prefix)
    });
    let Some(first) = prefixes.next() else {
        return false;
    };
    if encoded_separator(path) {
        return false;
    }
    let Some(rest) = path.strip_prefix('/') else {
        return false;
    };
    std::iter::once(first)
        .chain(prefixes)
        .find(|prefix| {
            rest.strip_prefix(prefix)
                .is_some_and(|after| after.is_empty() || after.starts_with('/'))
        })
        .is_some_and(|prefix| {
            !PREAPPROVED_REPOSITORY_HOSTS.contains(&host)
                || PREAPPROVED_WHOLE_OWNER == (host, prefix)
                || main_branch(host, rest)
        })
}

fn encoded_separator(path: &str) -> bool {
    path.split('%').skip(1).any(|escape| {
        let mut code = escape.as_bytes();
        while let Some(after) = code.strip_prefix(b"25") {
            code = after;
        }
        code.get(..2).is_some_and(|code| {
            [b"2f", b"5c", b"2e"]
                .iter()
                .any(|separator| code.eq_ignore_ascii_case(*separator))
        })
    })
}

fn main_branch(host: &str, rest: &str) -> bool {
    let mut parts = rest.splitn(3, '/');
    let (Some(owner), Some(repository)) = (parts.next(), parts.next()) else {
        return false;
    };
    if owner.is_empty() || repository.is_empty() {
        return false;
    }
    let tail = parts.next();
    let line_end = |ch: char| matches!(ch, '\n' | '\r' | '\u{2028}' | '\u{2029}');
    if host == "raw.githubusercontent.com" {
        return tail
            .and_then(|tail| tail.strip_prefix("refs/heads/main/"))
            .and_then(|file| file.chars().next())
            .is_some_and(|ch| !line_end(ch));
    }
    match tail {
        None | Some("") => true,
        Some(tail) => tail
            .strip_prefix("tree/main")
            .or_else(|| tail.strip_prefix("blob/main"))
            .is_some_and(|after| {
                (after.is_empty() || after.starts_with('/')) && !after.contains(line_end)
            }),
    }
}
