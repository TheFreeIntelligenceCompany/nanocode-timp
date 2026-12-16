use crate::LogCatchUp;
use nanocode_log_query::{
    AllowAll, LogQueryError, MemoryLogIndex, QueryBounds, QueryContext, QueryResult, ReadOnlySql,
    ReadPolicy, validate_readonly_sql,
};
use nanocode_tool_host::{
    Failure, FunctionTool, Tool, ToolContext, ToolSource, ToolsBuilder, TypedHandler,
};
use nanocode_tools::{JsonSchema, schema_for};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::sync::Arc;

const QUERY_DESCRIPTION: &str = "\
Run a read-only SQL query against visible turn logs (enforcing tenant isolation, scope exclusions, row/byte limits, and statement timeout).\n\
Tables:\n\
- nanocode_log_scopes(scope, tenant, kind, excluded, updated_at_ms)\n\
- nanocode_log_sessions(scope, parent_scope, title, harness, model, turn_count, event_count, first_at_ms, updated_at_ms)\n\
- nanocode_log_turns(scope, turn_id, seq, status, outcome, actor, prompt, response, started_at_ms, ended_at_ms)\n\
- nanocode_log_events(scope, seq, ordinal, turn_id, kind, tool, call_id, status, text, payload, at_ms)\n\
Full-text search (GIN-indexed on Postgres; supports \"exact phrase\", OR, -exclude):\n\
- SELECT scope, turn_id, seq, kind, tool, snippet, at_ms, rank FROM nanocode_log_search_events('query', '', '', 20)\n\
- SELECT scope, turn_id, seq, status, outcome, actor, prompt, snippet, started_at_ms, rank FROM nanocode_log_search_turns('query', '', 20)\n\
Exact substring search (when pg_trgm is enabled):\n\
- SELECT scope, turn_id, seq, kind, tool, snippet, at_ms FROM nanocode_log_grep_events('substring', '', '', 20)\n\
Tips: batch independent queries with Promise.all in Code Mode, search/narrow with FTS before fetching full event text, and prefer keyset pagination (WHERE seq >  ORDER BY seq LIMIT 50) over large OFFSET.";

#[derive(Clone)]
pub struct LogQueryTools {
    sql: Arc<dyn ReadOnlySql>,
    policy: Arc<dyn ReadPolicy>,
    bounds: QueryBounds,
    catch_up: Option<Arc<dyn LogCatchUp>>,
}

impl LogQueryTools {
    #[must_use]
    pub fn new(sql: Arc<dyn ReadOnlySql>, policy: Arc<dyn ReadPolicy>) -> Self {
        Self {
            sql,
            policy,
            bounds: QueryBounds::default(),
            catch_up: None,
        }
    }

    #[must_use]
    pub fn allow_all(sql: Arc<dyn ReadOnlySql>) -> Self {
        Self::new(sql, Arc::new(AllowAll))
    }

    #[must_use]
    pub fn memory(index: MemoryLogIndex) -> Self {
        let sql: Arc<dyn ReadOnlySql> = Arc::new(index);
        Self {
            sql,
            policy: Arc::new(AllowAll),
            bounds: QueryBounds::default(),
            catch_up: None,
        }
    }

    #[must_use]
    pub fn with_policy(mut self, policy: Arc<dyn ReadPolicy>) -> Self {
        self.policy = policy;
        self
    }

    #[must_use]
    pub const fn with_bounds(mut self, bounds: QueryBounds) -> Self {
        self.bounds = bounds;
        self
    }

    #[must_use]
    pub fn with_catch_up(mut self, catch_up: Arc<dyn LogCatchUp>) -> Self {
        self.catch_up = Some(catch_up);
        self
    }

    #[must_use]
    pub fn into_tool(self) -> FunctionTool {
        let shared = Arc::new(self);
        FunctionTool::typed("log_query", QUERY_DESCRIPTION, QueryHandler(shared))
            .output_schema(schema_for::<QueryOutput>())
            .parallel_tool_calls(true)
    }

    #[must_use]
    pub fn into_tools(self) -> Vec<Arc<dyn Tool>> {
        vec![Arc::new(self.into_tool()) as Arc<dyn Tool>]
    }
}

impl ToolSource for LogQueryTools {
    fn install(self, builder: ToolsBuilder) -> ToolsBuilder {
        builder.tool(self.into_tool())
    }
}

#[derive(Debug)]
enum ToolCallError {
    Decode(serde_json::Error),
    Query(LogQueryError),
}

impl From<serde_json::Error> for ToolCallError {
    fn from(error: serde_json::Error) -> Self {
        Self::Decode(error)
    }
}

impl From<LogQueryError> for ToolCallError {
    fn from(error: LogQueryError) -> Self {
        Self::Query(error)
    }
}

fn map_failure(error: ToolCallError) -> Failure {
    match error {
        ToolCallError::Decode(error) => Failure::Error(format!("invalid arguments: {error}")),
        ToolCallError::Query(error) => Failure::Error(error.to_string()),
    }
}

const fn query_context<'a>(context: &ToolContext<'a>) -> QueryContext<'a> {
    QueryContext {
        session_id: context.session_id(),
        root_session_id: Some(context.root_session_id()),
        turn_id: context.turn_id(),
        host_context: context.host_context(),
    }
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct QueryArgs {
    sql: String,
    #[serde(default)]
    params: Vec<String>,
    #[serde(default)]
    max_rows: Option<u32>,
    #[serde(default)]
    timeout_ms: Option<u64>,
}

struct QueryHandler(Arc<LogQueryTools>);

impl TypedHandler<QueryArgs, ToolCallError> for QueryHandler {
    async fn call(
        &self,
        args: QueryArgs,
        context: ToolContext<'_>,
    ) -> Result<Value, ToolCallError> {
        validate_readonly_sql(&args.sql)?;
        if let Some(catch_up) = &self.0.catch_up {
            catch_up.catch_up(None).await?;
        }
        let qctx = query_context(&context);
        let setup = self.0.policy.session(&qctx)?;
        let mut bounds = self.0.bounds;
        if let Some(max_rows) = args.max_rows {
            bounds.max_rows = max_rows.clamp(1, self.0.bounds.max_rows);
        }
        if let Some(timeout_ms) = args.timeout_ms {
            let cap_ms =
                u64::try_from(self.0.bounds.statement_timeout.as_millis()).unwrap_or(u64::MAX);
            bounds.statement_timeout =
                std::time::Duration::from_millis(timeout_ms.clamp(10, cap_ms));
        }
        let params: Vec<&str> = args.params.iter().map(String::as_str).collect();
        let result = self.0.sql.query(&setup, bounds, &args.sql, &params).await?;
        Ok(serde_json::to_value(QueryOutput::from_result(&result))?)
    }

    fn failed(&self, error: ToolCallError) -> Failure {
        map_failure(error)
    }
}

#[derive(Serialize, JsonSchema)]
struct QueryOutput {
    columns: Vec<String>,
    rows: Vec<Vec<Option<String>>>,
    row_count: usize,
    truncated: bool,
}

impl QueryOutput {
    fn from_result(result: &QueryResult) -> Self {
        Self {
            columns: result.columns.clone(),
            rows: result.rows.clone(),
            row_count: result.rows.len(),
            truncated: result.truncated,
        }
    }
}
