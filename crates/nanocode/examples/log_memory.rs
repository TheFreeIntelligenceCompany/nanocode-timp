#[cfg(not(target_family = "wasm"))]
type ExampleResult<T> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

#[cfg(not(target_family = "wasm"))]
async fn run() -> ExampleResult<()> {
    use nanocode::{
        Tools,
        code_mode::runtime::ToolRuntime,
        gates::log::{
            AtRisk, Block, Codec, GateStore, InputClass, LiveContext, MemoryGates, Outcome,
            Session, Status, ValueKind, Writer,
        },
        log_query::{
            GateLogProjector, LogQueryTools, MemoryLogIndex, PrefixClassifier, ScopeMeta,
            TenantContext, TenantPolicy,
        },
        tool_contract::{ToolContext, ToolOutputBody},
    };
    use serde_json::json;
    use std::io::Write as _;
    use std::sync::Arc;

    let put_var = |out: &mut Vec<u8>, mut value: u64| {
        while value >= 0x80 {
            out.push(((value as u8) & 0x7f) | 0x80);
            value >>= 7;
        }
        out.push(value as u8);
    };
    let input_frame = |turn_id: &str, actor: &str, prompt: &str| -> Vec<u8> {
        let meta = json!({ "actor": actor }).to_string();
        let val = json!({ "prompt": prompt }).to_string();
        let mut out = Vec::with_capacity(turn_id.len() + meta.len() + val.len() + 16);
        put_var(&mut out, turn_id.len() as u64);
        out.extend_from_slice(turn_id.as_bytes());
        put_var(&mut out, 0);
        put_var(&mut out, 0);
        put_var(&mut out, meta.len() as u64);
        out.extend_from_slice(meta.as_bytes());
        out.extend_from_slice(val.as_bytes());
        out
    };

    let classifier = Arc::new(
        PrefixClassifier::new(ScopeMeta::included("acme", "thread"))
            .exclude_prefix("assistant/", "assistant"),
    );
    let store = Arc::new(MemoryGates::new());
    let index = MemoryLogIndex::new();
    let projector =
        GateLogProjector::memory(Arc::clone(&store), index.clone()).with_classifier(classifier);
    let sample_turns = [
        (
            "thread/deploy-42",
            "t1",
            1_764_700_000_000_u64,
            "Why did the settlement indexer stall on shard 3?",
            "pg_locks showed an unindexed foreign key during backfill; added concurrent index.",
            "exec_command",
            "SELECT * FROM pg_locks WHERE NOT granted",
        ),
        (
            "thread/incident-9",
            "t2",
            1_764_700_060_000_u64,
            "Check memory usage after the zstd buffer change",
            "RSS dropped from 5.5 GB to 4.1 GB with zero OOM kills.",
            "metrics_query",
            "container_memory_rss{app=\"pyramid\"}",
        ),
        (
            "assistant/daily-brief",
            "t3",
            1_764_700_120_000_u64,
            "Private personal calendar and DM summary for chief of staff",
            "Confidential assistant note that must never leak to general agents.",
            "calendar_list",
            "private_events",
        ),
    ];

    for (idx, (scope, turn, at, prompt, answer, tool, tool_arg)) in sample_turns.iter().enumerate()
    {
        let seq = u64::try_from(idx + 1).unwrap_or(1);
        let session = Session::new(*scope);
        let head = store.claim(&session).await?;
        let mut writer = Writer::new(
            session.clone(),
            LiveContext::new(head),
            Codec::Plain,
            AtRisk::STANDARD,
        );
        writer
            .retable(&[(*tool).to_owned()], |_, _, _| Err("unused".to_owned()))
            .map_err(|err| format!("retable: {err:?}"))?;
        writer
            .value(ValueKind::Time, at.to_le_bytes().to_vec())
            .map_err(|err| format!("value: {err:?}"))?;
        writer
            .input(
                InputClass::Prompt,
                u128::from(seq).to_le_bytes(),
                &input_frame(turn, "alice", prompt),
            )
            .map_err(|err| format!("input: {err:?}"))?;
        let _ = writer
            .output(
                seq,
                vec![
                    Block::ToolUse {
                        id: format!("c{seq}"),
                        tool: 0,
                        input: json!({ "text": tool_arg }).to_string().into_bytes(),
                    },
                    Block::Text((*answer).to_owned()),
                ],
                500,
                true,
            )
            .map_err(|err| format!("output: {err:?}"))?;
        writer
            .result(seq, 0, Status::Ok, answer.as_bytes())
            .map_err(|err| format!("result: {err:?}"))?;
        let encoded = writer
            .reply(Outcome::Completed)
            .map_err(|err| format!("reply: {err:?}"))?;
        let head = store
            .append(&session, head, encoded)
            .await
            .map_err(|err| format!("append: {err:?}"))?;
        writer
            .committed(head)
            .map_err(|err| format!("committed: {err:?}"))?;
        writer
            .published()
            .map_err(|err| format!("published: {err:?}"))?;
        projector.project_session_once(scope).await?;
    }

    let policy = Arc::new(TenantPolicy::new(|_ctx| {
        Ok(TenantContext {
            tenant: Some("acme".to_owned()),
            exclude_kinds: vec!["assistant".to_owned()],
            ..TenantContext::default()
        })
    }));
    let log_tools = LogQueryTools::memory(index).with_policy(policy);
    let tools = Tools::builder().without_defaults().add(log_tools).build()?;
    let runtime = ToolRuntime::new_with_tools(std::env::current_dir()?, Vec::new(), &tools);

    let cell = r#"
const [sessions, hits, turnHits, grepHits] = await Promise.all([
  tools.log_query({
    sql: "SELECT COUNT(*) FROM nanocode_log_sessions",
  }),
  tools.log_query({
    sql: "SELECT scope, turn_id, seq, tool, snippet, rank FROM nanocode_log_search_events('\"pg_locks\" -calendar', '', '', 20)",
  }),
  tools.log_query({
    sql: "SELECT scope, turn_id, prompt, snippet, rank FROM nanocode_log_search_turns('settlement OR memory -calendar', '', 20)",
  }),
  tools.log_query({
    sql: "SELECT scope, turn_id, seq, tool, snippet FROM nanocode_log_grep_events('4.1 GB', '', '', 20)",
  }),
]);
let writeBlocked = false;
try {
  await tools.log_query({ sql: "DELETE FROM nanocode_log_turns" });
} catch (err) {
  writeBlocked = String(err).includes("rejected");
}
const matchingScope = hits.rows[0][0];
const transcript = await tools.log_query({
  sql: "SELECT seq, ordinal, kind, tool, text FROM nanocode_log_events WHERE scope = $1 ORDER BY seq ASC LIMIT 50",
  params: [matchingScope],
});
text(JSON.stringify({
  visible_sessions: sessions.rows[0][0],
  search_hits: hits.row_count,
  top_rank: hits.rows[0][5],
  turn_hits: turnHits.row_count,
  grep_hits: grepHits.row_count,
  matching_scope: matchingScope,
  write_blocked: writeBlocked,
  transcript_events: transcript.row_count,
}, null, 2));
"#;

    let result = runtime
        .execute_code(
            cell,
            ToolContext::new("demo-model", "thread/current", "call-1", &[], usize::MAX),
        )
        .await?;
    runtime.control().cancel().await;

    let body = match result.output {
        ToolOutputBody::Text(text) => text,
        ToolOutputBody::Content(items) => format!("{items:?}"),
    };
    let mut stdout = std::io::stdout();
    writeln!(
        stdout,
        "code_mode success={} nested_calls={}",
        result.success,
        result.nested_calls.len()
    )?;
    writeln!(stdout, "{body}")?;
    if !result.success {
        return Err("Code Mode log_memory cell failed".into());
    }
    Ok(())
}

#[cfg(not(target_family = "wasm"))]
fn main() {
    let outcome = nanocode_executor::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(Box::<dyn std::error::Error + Send + Sync>::from)
        .and_then(|runtime| runtime.block_on(run()));
    if let Err(error) = outcome {
        let _ = std::io::Write::write_fmt(&mut std::io::stderr(), format_args!("{error}\n"));
        std::process::exit(1);
    }
}

#[cfg(target_family = "wasm")]
fn main() {}
