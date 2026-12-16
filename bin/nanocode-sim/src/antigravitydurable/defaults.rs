use super::*;

#[derive(Default)]
struct DefaultWire {
    calls: AtomicU64,
    grounded: AtomicBool,
    wrong: Atom<Vec<String>>,
}

struct DefaultSender(Arc<DefaultWire>);

impl DefaultSender {
    fn reply(
        &self,
        request: nanocode_http::layer::Request,
    ) -> Result<nanocode_http::layer::Response, String> {
        let wire = &self.0;
        if request.url.contains(":generateContent") {
            if let Err(error) = check_origin(SESSION, Some(TURN)) {
                wire.wrong.update(|wrong| wrong.push(error.clone()));
            }
            wire.grounded.store(true, Ordering::Release);
            return Ok(model_response(
                vec![json!({"text": "Grounding answer"})],
                false,
            ));
        }
        let body: Value =
            serde_json::from_slice(request.body.as_bytes().ok_or("a streamed request body")?)
                .map_err(|error| error.to_string())?;
        let parts = match wire.calls.fetch_add(1, Ordering::AcqRel) {
            0 => {
                if declared(&body) != ["exec", "wait"] {
                    return Err(format!(
                        "a session given no tools declared {:?}, not exec and wait",
                        declared(&body)
                    ));
                }
                let description = declarations(&body)
                    .find(|declaration| declaration["name"].as_str() == Some("exec"))
                    .and_then(|declaration| declaration["description"].as_str())
                    .unwrap_or_default();
                let missing = nanocode_backend_antigravity_tools::NAMES
                    .iter()
                    .filter(|name| !description.contains(&format!("### `{name}`")))
                    .collect::<Vec<_>>();
                if !missing.is_empty() {
                    return Err(format!(
                        "antigravity_default_tools_missing: a session given no tools lacks {missing:?}"
                    ));
                }
                vec![json!({"functionCall": {"name": "exec", "args": {
                    "code": "await tools.search_web({query: 'Find a simulated result'}); text('searched');"
                }}})]
            }
            _ => vec![json!({"text": DONE})],
        };
        Ok(model_response(parts, true))
    }
}

impl nanocode_http::layer::Sender for DefaultSender {
    fn send(
        &self,
        request: nanocode_http::layer::Request,
    ) -> nanocode_http::layer::BoxFuture<
        '_,
        Result<nanocode_http::layer::Response, nanocode_http::layer::Error>,
    > {
        Box::pin(async move {
            self.reply(request)
                .map_err(nanocode_http::layer::Error::new)
        })
    }
}

async fn run(wire: Arc<DefaultWire>, media: &Media) -> Result<(), String> {
    let (store, _facts) = media.open(Store::Kv).await?;
    let runtime = Nanocode::builder()
        .runner_management(false)
        .thinking(Thinking::Low)
        .workspace(std::env::temp_dir())
        .durability(store)
        .google(harness(Arc::new(DefaultSender(Arc::clone(&wire))), false))
        .for_backend::<Gemini>()
        .model(MODEL)
        .build()
        .map_err(|error| format!("runtime build: {error}"))?;
    let (agent, events) = runtime
        .spawn()
        .session_id(SESSION)
        .build()
        .await
        .map_err(|error| format!("open: {error}"))?;
    drop(events);
    let done = agent
        .prompt(PromptRequest::new(PROMPT).request_id(TURN))
        .await
        .map_err(|error| format!("admit: {error}"))?
        .result()
        .await
        .map_err(|error| format!("turn: {error}"))?;
    if done.final_message != DONE {
        return Err(format!(
            "the default-tools turn ended with {:?}",
            done.final_message
        ));
    }
    if !wire.grounded.load(Ordering::Acquire) {
        return Err("search_web made no grounding request".to_owned());
    }
    Ok(())
}

pub(super) fn simulate(seed: u64) -> (u64, Vec<String>) {
    let clock = Clock::new();
    crate::host::enter(seed, &clock);
    let media = media(seed, &clock);
    let wire = Arc::new(DefaultWire::default());
    let mut wrong = Vec::new();
    match epoch(
        seed,
        &clock,
        "antigravity defaults",
        run(Arc::clone(&wire), &media),
    ) {
        (_, Some(Ok(()))) => {}
        (_, Some(Err(error))) => wrong.push(error),
        (ended, None) => wrong.push(format!(
            "antigravity defaults ended {ended:?} without a result"
        )),
    }
    wrong.extend(wire.wrong.get().iter().cloned());
    (wire.calls.load(Ordering::Acquire), wrong)
}
