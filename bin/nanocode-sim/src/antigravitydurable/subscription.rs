use super::{Auth, Clock, Ended, Endpoint, MODEL, Route, epoch, event_stream};
use nanocode_backend_antigravity_client::{BodyFacts, Client, ContentsBody, RetryPolicy};
use nanocode_http::layer::{self, Response};
use nanocode_http::types::{HeaderMap, StatusCode};
use serde_json::{Value, json};
use std::sync::Arc;

struct ModelSender {
    expected: &'static str,
    subscription: bool,
}

impl layer::Sender for ModelSender {
    fn send(
        &self,
        request: layer::Request,
    ) -> layer::BoxFuture<'_, Result<Response, layer::Error>> {
        Box::pin(async move {
            let body = request.body.collect().await?;
            let body: Value = serde_json::from_slice(&body)
                .map_err(|error| layer::Error::new(error.to_string()))?;
            let model = if self.subscription {
                body["model"].as_str()
            } else {
                request
                    .url
                    .split_once("/models/")
                    .and_then(|(_, path)| path.split_once(':'))
                    .map(|(model, _)| model)
            };
            let (status, payload) = if model == Some(self.expected) {
                let reply = json!({"candidates": [{"finishReason": "STOP"}]});
                let payload = if self.subscription {
                    json!({"response": reply})
                } else {
                    reply
                };
                (StatusCode::OK, payload)
            } else {
                let message = format!("expected model {}, got {model:?}", self.expected);
                (
                    StatusCode::NOT_FOUND,
                    json!({"error": {"message": message}}),
                )
            };
            let (headers, bytes) =
                if status.is_success() && request.url.contains("streamGenerateContent") {
                    (event_stream(), format!("data: {payload}\n\n"))
                } else {
                    (HeaderMap::new(), payload.to_string())
                };
            Ok(Response::new(
                status,
                headers,
                Box::pin(nanocode_sync::stream::once(async move {
                    Ok(bytes.into_bytes())
                })),
            ))
        })
    }
}

async fn check(
    model: &str,
    level: Option<&str>,
    expected: &'static str,
    route: Route,
) -> Vec<String> {
    let subscription = matches!(route, Route::Antigravity { .. });
    let endpoint = Endpoint {
        base_url: "https://gemini.test".to_owned(),
        auth: Auth::None,
        user_agent: route.user_agent().to_owned(),
        route,
        notice: None,
    };
    let client = Client::new(
        endpoint,
        Arc::new(ModelSender {
            expected,
            subscription,
        }),
    )
    .with_retry(RetryPolicy::NONE);
    let tail = level.map_or_else(
        || "]}".to_owned(),
        |level| {
            format!(r#"],"generationConfig":{{"thinkingConfig":{{"thinkingLevel":"{level}"}}}}}}"#)
        },
    );
    let raw = format!(r#"{{"contents":[{tail}"#);
    let body = ContentsBody::new(Arc::new(Vec::new()), None, tail);
    let facts = BodyFacts {
        thinking_level: level.is_some(),
        trajectory: None,
    };
    let generated = client.generate(model, &raw).await;
    let streamed = client
        .stream_contents(model, body, &facts, &mut |_| {})
        .await;
    [("generate", generated), ("stream contents", streamed)]
        .into_iter()
        .filter_map(|(kind, result)| {
            result
                .err()
                .map(|error| format!("subscription model {model} at {level:?} ({kind}): {error}"))
        })
        .collect()
}

async fn run() -> Vec<String> {
    let mut wrong = Vec::new();
    let subscription = Route::Antigravity {
        project: "sim-project".to_owned(),
    };
    for (model, level, expected) in [
        (MODEL, None, "gemini-4-neon-high"),
        (MODEL, Some("LOW"), "gemini-4-neon-low"),
        (MODEL, Some("MEDIUM"), "gemini-4-neon-medium"),
        (MODEL, Some("HIGH"), "gemini-4-neon-high"),
        (MODEL, Some("XHIGH"), "gemini-4-neon-xhigh"),
        ("gemini-4-neon-low", None, "gemini-4-neon-low"),
    ] {
        wrong.extend(check(model, level, expected, subscription.clone()).await);
    }
    wrong.extend(check(MODEL, Some("XHIGH"), MODEL, Route::GeminiApi).await);
    wrong
}

pub(super) fn simulate(seed: u64) -> Vec<String> {
    let clock = Clock::new();
    crate::host::enter(seed, &clock);
    match epoch(seed, &clock, "antigravity subscription models", async {
        Ok(run().await)
    }) {
        (Ended::Finished, Some(Ok(wrong))) => wrong,
        (ended, _) => vec![format!("subscription model checks ended {ended:?}")],
    }
}
