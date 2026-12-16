use std::time::Duration;

use nanocode_backend_codex::client::transport::ResponsesError;
use serde_json::json;

use crate::{executor::Clock, host};

pub(super) fn verify(seed: u64) -> Result<(), String> {
    const RETRY_AFTER_SECS: u64 = 58;
    let error = json!({
        "type": "rate_limit_error",
        "code": "turn_rate_limit_exceeded",
        "message": "Codex is at capacity, please try again later"
    });
    let headers = json!({"Retry-After": RETRY_AFTER_SECS.to_string()});
    let events = [
        json!({"type": "error", "status": 429, "headers": headers, "error": error}),
        json!({
            "type": "response.failed", "headers": headers, "response": {"error": error}
        }),
    ];
    host::entered(seed, &Clock::new(), || {
        for event in events {
            let responses_error = ResponsesError::api_event(event.to_string());
            let advice = responses_error.retry_advice();
            let class = advice.as_ref().map(|advice| advice.class);
            if class != Some("api_rate_limit") {
                return Err(format!(
                    "Codex turn rate limit has class {class:?}: {event}"
                ));
            }
            let delay = advice.and_then(|advice| advice.server_delay);
            let remaining = delay.map(|delay| delay.remaining_delay());
            if remaining != Some(Duration::from_secs(RETRY_AFTER_SECS)) {
                return Err(format!(
                    "Codex turn rate limit has retry delay {remaining:?}: {event}"
                ));
            }
        }
        Ok(())
    })
}
