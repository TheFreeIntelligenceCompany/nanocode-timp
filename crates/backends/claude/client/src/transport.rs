pub mod host;

pub use host::{
    HttpBody, HttpError, HttpFuture, HttpRequest, HttpResponse, HttpTransport, SenderTransport,
};
pub use nanocode_http::layer::{self, Layer};

#[cfg(not(target_family = "wasm"))]
pub type HttpClient = nanocode_http::Client;
#[cfg(target_family = "wasm")]
pub use host::HttpClient;

pub(crate) const fn is_transient(error: &HttpError) -> bool {
    matches!(
        error,
        HttpError::Transport {
            retryable: true,
            ..
        } | HttpError::Transport { timeout: true, .. }
    )
}

#[cfg(not(target_family = "wasm"))]
const GZIP_LEVEL: u32 = 2;
#[cfg(not(target_family = "wasm"))]
const GZIP_PADDING_LENGTHS: usize = 257;

#[cfg(not(target_family = "wasm"))]
pub(crate) async fn post(
    client: &HttpClient,
    endpoint: &str,
    mut headers: nanocode_http::types::HeaderMap,
    body: layer::RequestBody,
    gzip: bool,
    anthropic_version: bool,
    layer: Option<&dyn Layer>,
) -> Result<HttpResponse, HttpError> {
    assert!(!gzip || body.as_bytes().is_some());
    headers
        .entry(nanocode_http::types::header::ACCEPT_ENCODING)
        .or_insert(nanocode_http::types::HeaderValue::from_static(
            "gzip, br, deflate, zstd",
        ));
    let span = nanocode_trace::Span::current();
    span.record("request.bytes", body.length());
    let body = if let Some(bytes) = body.as_bytes().filter(|_| gzip) {
        let padded = gzip_padded(bytes)?;
        let encoded =
            nanocode_platform::spawn_blocking(move || nanocode_http::gzip(&padded, GZIP_LEVEL))
                .await
                .map_err(|error| encode_error(&error))?
                .map_err(|error| encode_error(&error))?;
        span.record("request.gzip_bytes", encoded.len());
        headers.insert(
            nanocode_http::types::header::CONTENT_ENCODING,
            nanocode_http::types::HeaderValue::from_static("gzip"),
        );
        nanocode_http::Body::from(encoded)
    } else {
        nanocode_http::Body::from(body)
    };
    if anthropic_version {
        headers.entry("anthropic-version").or_insert(
            nanocode_http::types::HeaderValue::from_static(crate::ANTHROPIC_VERSION),
        );
    }
    headers
        .entry(nanocode_http::types::header::CONTENT_TYPE)
        .or_insert(nanocode_http::types::HeaderValue::from_static(
            "application/json",
        ));
    let request = client
        .post(endpoint)
        .headers(headers)
        .body(body)
        .build()
        .map_err(client_error)?;
    let Some(layer) = layer else {
        return send_client(client, request)
            .await
            .map(HttpResponse::from_layer)
            .map_err(HttpError::from);
    };
    let request = layer::Request {
        method: request.method().clone(),
        url: request.url().to_string(),
        headers: request.headers().clone(),
        body: request
            .body()
            .and_then(nanocode_http::Body::request_body)
            .unwrap_or_default(),
    };
    layer
        .send(request, layer::Next::new(&ClientSender { client }))
        .await
        .map(HttpResponse::from_layer)
        .map_err(HttpError::from)
}

#[cfg(not(target_family = "wasm"))]
async fn send_client(
    client: &HttpClient,
    request: nanocode_http::Request,
) -> Result<layer::Response, layer::Error> {
    use nanocode_sync::TryStreamExt;

    let again = request.try_clone();
    let mut response = match (client.execute(request).await, again) {
        (Err(error), Some(again)) if nanocode_tls::peer_discarded_record(&error) => {
            nanocode_trace::warn!(
                target: "nanocode_claude",
                %error,
                "the peer could not read a record of a Claude Messages request; sending the request again"
            );
            nanocode_trace::Span::current().record("request.resent", true);
            client.execute(again).await
        }
        (sent, _) => sent,
    }
    .map(nanocode_http::decode_response)
    .map_err(|error| layer::Error::from(client_error(error)))?;
    let status = response.status();
    let headers = std::mem::take(response.headers_mut());
    Ok(layer::Response::new(
        status,
        headers,
        Box::pin(
            response
                .bytes_stream()
                .map_ok(Vec::from)
                .map_err(|error| layer::Error::from(client_error(error))),
        ),
    ))
}

#[cfg(not(target_family = "wasm"))]
struct ClientSender<'a> {
    client: &'a HttpClient,
}

#[cfg(not(target_family = "wasm"))]
impl layer::Sender for ClientSender<'_> {
    fn send(
        &self,
        request: layer::Request,
    ) -> layer::BoxFuture<'_, Result<layer::Response, layer::Error>> {
        Box::pin(async move {
            let request = self
                .client
                .request(request.method, request.url)
                .headers(request.headers)
                .body(request.body)
                .build()
                .map_err(|error| layer::Error::from(client_error(error)))?;
            send_client(self.client, request).await
        })
    }
}

#[cfg(not(target_family = "wasm"))]
fn gzip_padded(body: &[u8]) -> Result<Vec<u8>, HttpError> {
    let mut random = [0_u8; 2 + GZIP_PADDING_LENGTHS];
    nanocode_platform::fill_random(&mut random).map_err(|error| encode_error(&error))?;
    let length = usize::from(u16::from_le_bytes([random[0], random[1]])) % GZIP_PADDING_LENGTHS;
    let mut padded = body.to_vec();
    padded.push(b' ');
    padded.extend(
        random[2..2 + length]
            .iter()
            .map(|byte| if byte & 1 == 0 { b' ' } else { b'\t' }),
    );
    Ok(padded)
}

#[cfg(not(target_family = "wasm"))]
fn encode_error(error: &dyn std::error::Error) -> HttpError {
    HttpError::Transport {
        retryable: false,
        timeout: false,
        unsent: true,
        detail: format!("gzip request body: {error}"),
    }
}

#[cfg(not(target_family = "wasm"))]
fn client_error(error: nanocode_http::Error) -> HttpError {
    let mut detail = error.to_string();
    let mut source = std::error::Error::source(&error);
    while let Some(cause) = source {
        detail.push_str(": ");
        detail.push_str(&cause.to_string());
        source = cause.source();
    }
    HttpError::Transport {
        retryable: nanocode_http::retryable(&error),
        timeout: error.is_timeout(),
        unsent: error.is_connect()
            || error.is_builder()
            || nanocode_tls::peer_discarded_record(&error),
        detail,
    }
}

#[cfg(not(target_family = "wasm"))]
pub(crate) async fn preconnect(client: &HttpClient, endpoint: &str) -> Result<(), HttpError> {
    client.preconnect(endpoint).await.map_err(client_error)
}

#[cfg(target_family = "wasm")]
#[expect(
    clippy::unused_async,
    reason = "a WebAssembly host opens its own connections"
)]
pub(crate) async fn preconnect(_client: &HttpClient, _endpoint: &str) -> Result<(), HttpError> {
    Ok(())
}

#[cfg(target_family = "wasm")]
pub(crate) async fn post(
    client: &HttpClient,
    endpoint: &str,
    headers: nanocode_http::types::HeaderMap,
    body: layer::RequestBody,
    gzip: bool,
    anthropic_version: bool,
    layer: Option<&dyn Layer>,
) -> Result<HttpResponse, HttpError> {
    assert!(!gzip);
    post_with(
        client.0.as_ref(),
        endpoint,
        headers,
        body,
        anthropic_version,
        layer,
    )
    .await
}

pub(crate) async fn post_with(
    transport: &dyn HttpTransport,
    endpoint: &str,
    mut headers: nanocode_http::types::HeaderMap,
    body: layer::RequestBody,
    anthropic_version: bool,
    layer: Option<&dyn Layer>,
) -> Result<HttpResponse, HttpError> {
    if anthropic_version {
        headers.entry("anthropic-version").or_insert(
            nanocode_http::types::HeaderValue::from_static(crate::ANTHROPIC_VERSION),
        );
    }
    headers
        .entry(nanocode_http::types::header::CONTENT_TYPE)
        .or_insert(nanocode_http::types::HeaderValue::from_static(
            "application/json",
        ));
    let request = layer::Request {
        method: nanocode_http::types::Method::POST,
        url: endpoint.to_owned(),
        headers,
        body,
    };
    let Some(layer) = layer else {
        return post_idle(transport, request).await;
    };
    layer
        .send(request, layer::Next::new(&TransportSender { transport }))
        .await
        .map(HttpResponse::from_layer)
        .map_err(HttpError::from)
}

async fn post_idle(
    transport: &dyn HttpTransport,
    request: layer::Request,
) -> Result<HttpResponse, HttpError> {
    nanocode_platform::timeout(crate::MESSAGES_HEAD_TIMEOUT, transport.send(request))
        .await
        .map_err(|_| host::stalled(crate::MESSAGES_HEAD_TIMEOUT))?
        .map(|response| response.idle(crate::MESSAGES_STREAM_IDLE_TIMEOUT))
}

struct TransportSender<'a> {
    transport: &'a dyn HttpTransport,
}

impl layer::Sender for TransportSender<'_> {
    fn send(
        &self,
        request: layer::Request,
    ) -> layer::BoxFuture<'_, Result<layer::Response, layer::Error>> {
        Box::pin(async move {
            post_idle(self.transport, request)
                .await
                .map(HttpResponse::into_layer)
                .map_err(layer::Error::from)
        })
    }
}
