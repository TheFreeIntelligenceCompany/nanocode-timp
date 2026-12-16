use crate::{LogQueryError, sim};
use nanocode_durability_core::{SqlDialect, StoreFuture};
use serde::{Deserialize, Serialize};
use std::time::Duration;

const DEFAULT_STATEMENT_TIMEOUT_MS: u64 = 5_000;
const DEFAULT_LOCK_TIMEOUT_MS: u64 = 500;
const DEFAULT_IDLE_IN_TX_TIMEOUT_MS: u64 = 5_000;
const DEFAULT_WORK_MEM_KB: u32 = 16_384;
const DEFAULT_MAX_ROWS: u32 = 200;
const DEFAULT_MAX_BYTES: u32 = 131_072;
const IDENTIFIER_MAX_LEN: usize = 63;

const ALLOWED_LEADS: [&str; 5] = ["SELECT", "WITH", "VALUES", "TABLE", "EXPLAIN"];
const FORBIDDEN_KEYWORDS: [&str; 26] = [
    "INSERT",
    "UPDATE",
    "DELETE",
    "MERGE",
    "CREATE",
    "ALTER",
    "DROP",
    "TRUNCATE",
    "GRANT",
    "REVOKE",
    "COPY",
    "CALL",
    "DO",
    "SET",
    "RESET",
    "LOCK",
    "VACUUM",
    "CLUSTER",
    "REINDEX",
    "LISTEN",
    "NOTIFY",
    "PREPARE",
    "EXECUTE",
    "DEALLOCATE",
    "BEGIN",
    "COMMIT",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct QueryBounds {
    pub statement_timeout: Duration,
    pub lock_timeout: Duration,
    pub idle_in_transaction: Duration,
    pub work_mem_kb: Option<u32>,
    pub max_rows: u32,
    pub max_bytes: u32,
}

impl Default for QueryBounds {
    fn default() -> Self {
        Self {
            statement_timeout: Duration::from_millis(DEFAULT_STATEMENT_TIMEOUT_MS),
            lock_timeout: Duration::from_millis(DEFAULT_LOCK_TIMEOUT_MS),
            idle_in_transaction: Duration::from_millis(DEFAULT_IDLE_IN_TX_TIMEOUT_MS),
            work_mem_kb: Some(DEFAULT_WORK_MEM_KB),
            max_rows: DEFAULT_MAX_ROWS,
            max_bytes: DEFAULT_MAX_BYTES,
        }
    }
}

impl QueryBounds {
    pub fn validate(&self) -> Result<(), LogQueryError> {
        if self.statement_timeout.as_millis() == 0 {
            return Err(LogQueryError::InvalidSetup(
                "statement_timeout must be at least 1 ms".to_owned(),
            ));
        }
        if self.lock_timeout.as_millis() == 0 {
            return Err(LogQueryError::InvalidSetup(
                "lock_timeout must be at least 1 ms".to_owned(),
            ));
        }
        if self.idle_in_transaction.as_millis() == 0 {
            return Err(LogQueryError::InvalidSetup(
                "idle_in_transaction must be at least 1 ms".to_owned(),
            ));
        }
        if self.max_rows == 0 {
            return Err(LogQueryError::InvalidSetup(
                "max_rows must be at least 1".to_owned(),
            ));
        }
        if self.max_bytes == 0 {
            return Err(LogQueryError::InvalidSetup(
                "max_bytes must be at least 1".to_owned(),
            ));
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SessionSetup {
    pub role: Option<String>,
    pub search_path: Vec<String>,
    pub settings: Vec<(String, String)>,
}

impl SessionSetup {
    #[must_use]
    pub fn with_role(mut self, role: impl Into<String>) -> Self {
        self.role = Some(role.into());
        self
    }

    #[must_use]
    pub fn with_search_path(mut self, schemas: impl IntoIterator<Item = String>) -> Self {
        self.search_path = schemas.into_iter().collect();
        self
    }

    #[must_use]
    pub fn with_setting(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.settings.push((key.into(), value.into()));
        self
    }

    pub fn validate(&self) -> Result<(), LogQueryError> {
        if let Some(role) = &self.role {
            validate_identifier(role)?;
        }
        for schema in &self.search_path {
            validate_identifier(schema)?;
        }
        for (key, value) in &self.settings {
            validate_setting_key(key)?;
            if value.contains('\0') {
                return Err(LogQueryError::InvalidSetup(
                    "session setting value contains NUL byte".to_owned(),
                ));
            }
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct QueryContext<'a> {
    pub session_id: &'a str,
    pub root_session_id: Option<&'a str>,
    pub turn_id: Option<&'a str>,
    pub host_context: Option<&'a str>,
}

pub trait ReadPolicy: Send + Sync {
    fn session(&self, context: &QueryContext<'_>) -> Result<SessionSetup, LogQueryError>;
}

#[derive(Clone, Copy, Debug, Default)]
pub struct AllowAll;

impl ReadPolicy for AllowAll {
    fn session(&self, _context: &QueryContext<'_>) -> Result<SessionSetup, LogQueryError> {
        Ok(SessionSetup::default())
    }
}

#[derive(Clone, Debug)]
pub struct StaticSetup {
    setup: SessionSetup,
}

impl StaticSetup {
    pub fn new(setup: SessionSetup) -> Result<Self, LogQueryError> {
        setup.validate()?;
        Ok(Self { setup })
    }
}

impl ReadPolicy for StaticSetup {
    fn session(&self, _context: &QueryContext<'_>) -> Result<SessionSetup, LogQueryError> {
        Ok(self.setup.clone())
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TenantContext {
    pub role: Option<String>,
    pub search_path: Vec<String>,
    pub tenant: Option<String>,
    pub actor: Option<String>,
    pub exclude_kinds: Vec<String>,
    pub extra_settings: Vec<(String, String)>,
}

impl TenantContext {
    pub fn into_setup(self) -> Result<SessionSetup, LogQueryError> {
        let mut setup = SessionSetup {
            role: self.role,
            search_path: self.search_path,
            settings: Vec::new(),
        };
        if let Some(tenant) = self.tenant {
            setup.settings.push(("nanocode.tenant".to_owned(), tenant));
        }
        if let Some(actor) = self.actor {
            setup.settings.push(("nanocode.actor".to_owned(), actor));
        }
        if !self.exclude_kinds.is_empty() && !sim::mutated(sim::Mutation::SkipExclusion) {
            setup.settings.push((
                "nanocode.exclude_kinds".to_owned(),
                self.exclude_kinds.join(","),
            ));
        }
        setup.settings.extend(self.extra_settings);
        setup.validate()?;
        Ok(setup)
    }
}

pub struct TenantPolicy<F> {
    resolve: F,
}

impl<F> TenantPolicy<F>
where
    F: Fn(&QueryContext<'_>) -> Result<TenantContext, LogQueryError> + Send + Sync,
{
    #[must_use]
    pub const fn new(resolve: F) -> Self {
        Self { resolve }
    }
}

impl<F> ReadPolicy for TenantPolicy<F>
where
    F: Fn(&QueryContext<'_>) -> Result<TenantContext, LogQueryError> + Send + Sync,
{
    fn session(&self, context: &QueryContext<'_>) -> Result<SessionSetup, LogQueryError> {
        let mut tenant = (self.resolve)(context)?;
        if !context.session_id.is_empty() {
            tenant.extra_settings.push((
                "nanocode.current_scope".to_owned(),
                context.session_id.to_owned(),
            ));
        }
        tenant.into_setup()
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueryResult {
    pub columns: Vec<String>,
    pub rows: Vec<Vec<Option<String>>>,
    pub truncated: bool,
}

pub trait ReadOnlySql: Send + Sync {
    fn dialect(&self) -> SqlDialect;

    fn query<'a>(
        &'a self,
        setup: &'a SessionSetup,
        bounds: QueryBounds,
        sql: &'a str,
        params: &'a [&'a str],
    ) -> StoreFuture<'a, Result<QueryResult, LogQueryError>>;
}

pub fn validate_identifier(ident: &str) -> Result<(), LogQueryError> {
    if ident.is_empty() || ident.len() > IDENTIFIER_MAX_LEN {
        return Err(LogQueryError::InvalidSetup(format!(
            "identifier length out of range: {ident:?}"
        )));
    }
    let mut chars = ident.chars();
    let Some(first) = chars.next() else {
        return Err(LogQueryError::InvalidSetup("empty identifier".to_owned()));
    };
    if !(first.is_ascii_alphabetic() || first == '_') {
        return Err(LogQueryError::InvalidSetup(format!(
            "identifier must start with ascii letter or underscore: {ident:?}"
        )));
    }
    if !chars.all(|ch| ch.is_ascii_alphanumeric() || ch == '_') {
        return Err(LogQueryError::InvalidSetup(format!(
            "identifier contains invalid character: {ident:?}"
        )));
    }
    Ok(())
}

pub fn quote_identifier(ident: &str) -> Result<String, LogQueryError> {
    validate_identifier(ident)?;
    Ok(format!("\"{ident}\""))
}

fn validate_setting_key(key: &str) -> Result<(), LogQueryError> {
    if key.is_empty() || key.len() > IDENTIFIER_MAX_LEN * 2 {
        return Err(LogQueryError::InvalidSetup(format!(
            "setting key length out of range: {key:?}"
        )));
    }
    for segment in key.split('.') {
        validate_identifier(segment)?;
    }
    Ok(())
}

struct ScannedToken {
    text: String,
    quoted: bool,
}

pub fn validate_readonly_sql(sql: &str) -> Result<(), LogQueryError> {
    if sim::mutated(sim::Mutation::AllowWrite) {
        return Ok(());
    }
    if sql.contains('\0') {
        return Err(LogQueryError::Rejected("sql contains NUL byte".to_owned()));
    }
    let tokens = scan_tokens(sql)?;
    let Some(first) = tokens.first() else {
        return Err(LogQueryError::Rejected("empty sql statement".to_owned()));
    };
    let lead = first.text.to_ascii_uppercase();
    if first.quoted || !ALLOWED_LEADS.contains(&lead.as_str()) {
        return Err(LogQueryError::Rejected(format!(
            "statement must start with SELECT, WITH, VALUES, TABLE, or EXPLAIN, got {lead}"
        )));
    }
    if lead == "EXPLAIN" && explain_has_analyze(&tokens) {
        return Err(LogQueryError::Rejected(
            "EXPLAIN ANALYZE is not allowed in read-only query mode".to_owned(),
        ));
    }
    for token in &tokens {
        if token.text.eq_ignore_ascii_case("set_config") {
            return Err(LogQueryError::Rejected(
                "set_config is not allowed in read-only queries".to_owned(),
            ));
        }
        if token.quoted {
            continue;
        }
        let upper = token.text.to_ascii_uppercase();
        if FORBIDDEN_KEYWORDS.contains(&upper.as_str()) {
            return Err(LogQueryError::Rejected(format!(
                "keyword {upper} is not allowed in read-only queries"
            )));
        }
    }
    Ok(())
}

fn explain_has_analyze(tokens: &[ScannedToken]) -> bool {
    for token in tokens.iter().skip(1) {
        if !token.quoted
            && (token.text.eq_ignore_ascii_case("SELECT")
                || token.text.eq_ignore_ascii_case("WITH")
                || token.text.eq_ignore_ascii_case("VALUES")
                || token.text.eq_ignore_ascii_case("TABLE"))
        {
            break;
        }
        if token.text.eq_ignore_ascii_case("ANALYZE") || token.text.eq_ignore_ascii_case("ANALYSE")
        {
            return true;
        }
    }
    false
}

fn scan_tokens(sql: &str) -> Result<Vec<ScannedToken>, LogQueryError> {
    let bytes = sql.as_bytes();
    let mut index = 0usize;
    let mut tokens = Vec::new();
    let mut saw_semicolon = false;
    while let Some(&byte) = bytes.get(index) {
        if byte.is_ascii_whitespace() {
            index += 1;
            continue;
        }
        if byte == b'-' && bytes.get(index + 1) == Some(&b'-') {
            index = skip_line_comment(bytes, index + 2);
            continue;
        }
        if byte == b'/' && bytes.get(index + 1) == Some(&b'*') {
            index = skip_block_comment(bytes, index + 2)?;
            continue;
        }
        if saw_semicolon {
            return Err(LogQueryError::Rejected(
                "multiple sql statements are not allowed".to_owned(),
            ));
        }
        if byte == b';' {
            saw_semicolon = true;
            index += 1;
            continue;
        }
        if (byte == b'e' || byte == b'E') && bytes.get(index + 1) == Some(&b'\'') {
            index = skip_escape_string(bytes, index + 1)?;
            continue;
        }
        if byte == b'\'' {
            index = skip_quoted(bytes, index, b'\'')?;
            continue;
        }
        if byte == b'"' {
            let (ident, next) = read_quoted_ident(bytes, index)?;
            tokens.push(ScannedToken {
                text: ident,
                quoted: true,
            });
            index = next;
            continue;
        }
        if byte == b'$'
            && let Some(next) = skip_dollar_quoted(bytes, index)?
        {
            index = next;
            continue;
        }
        if byte.is_ascii_alphabetic() || byte == b'_' {
            let (tok, next) = read_bare_ident(sql, bytes, index);
            if let Some(tok) = tok {
                tokens.push(tok);
            }
            index = next;
            continue;
        }
        index += 1;
    }
    Ok(tokens)
}

fn read_bare_ident(sql: &str, bytes: &[u8], start: usize) -> (Option<ScannedToken>, usize) {
    let mut index = start;
    while let Some(&ch) = bytes.get(index) {
        if ch.is_ascii_alphanumeric() || ch == b'_' {
            index += 1;
        } else {
            break;
        }
    }
    let tok = sql.get(start..index).map(|word| ScannedToken {
        text: word.to_owned(),
        quoted: false,
    });
    (tok, index)
}

fn skip_line_comment(bytes: &[u8], mut index: usize) -> usize {
    while let Some(&byte) = bytes.get(index) {
        index += 1;
        if byte == b'\n' {
            break;
        }
    }
    index
}

fn skip_block_comment(bytes: &[u8], mut index: usize) -> Result<usize, LogQueryError> {
    let mut depth = 1u32;
    while let Some(&byte) = bytes.get(index) {
        if byte == b'/' && bytes.get(index + 1) == Some(&b'*') {
            depth += 1;
            index += 2;
        } else if byte == b'*' && bytes.get(index + 1) == Some(&b'/') {
            depth -= 1;
            index += 2;
            if depth == 0 {
                return Ok(index);
            }
        } else {
            index += 1;
        }
    }
    Err(LogQueryError::Rejected(
        "unterminated block comment".to_owned(),
    ))
}

fn skip_quoted(bytes: &[u8], start: usize, quote: u8) -> Result<usize, LogQueryError> {
    let mut index = start + 1;
    while let Some(&byte) = bytes.get(index) {
        if byte == quote {
            if bytes.get(index + 1) == Some(&quote) {
                index += 2;
                continue;
            }
            return Ok(index + 1);
        }
        index += 1;
    }
    Err(LogQueryError::Rejected(
        "unterminated quoted literal".to_owned(),
    ))
}

fn skip_escape_string(bytes: &[u8], start: usize) -> Result<usize, LogQueryError> {
    let mut index = start + 1;
    while let Some(&byte) = bytes.get(index) {
        if byte == b'\\' && bytes.get(index + 1).is_some() {
            index += 2;
            continue;
        }
        if byte == b'\'' {
            if bytes.get(index + 1) == Some(&b'\'') {
                index += 2;
                continue;
            }
            return Ok(index + 1);
        }
        index += 1;
    }
    Err(LogQueryError::Rejected(
        "unterminated quoted literal".to_owned(),
    ))
}

fn read_quoted_ident(bytes: &[u8], start: usize) -> Result<(String, usize), LogQueryError> {
    let mut index = start + 1;
    let mut ident = String::new();
    while let Some(&byte) = bytes.get(index) {
        if byte == b'"' {
            if bytes.get(index + 1) == Some(&b'"') {
                ident.push('"');
                index += 2;
                continue;
            }
            return Ok((ident, index + 1));
        }
        ident.push(char::from(byte));
        index += 1;
    }
    Err(LogQueryError::Rejected(
        "unterminated quoted literal".to_owned(),
    ))
}

fn skip_dollar_quoted(bytes: &[u8], start: usize) -> Result<Option<usize>, LogQueryError> {
    let mut end = start + 1;
    while let Some(&byte) = bytes.get(end) {
        if byte == b'$' {
            let tag = bytes
                .get(start..=end)
                .ok_or_else(|| LogQueryError::Rejected("invalid dollar-quoted tag".to_owned()))?;
            let mut cursor = end + 1;
            while cursor + tag.len() <= bytes.len() {
                if bytes.get(cursor..cursor + tag.len()) == Some(tag) {
                    return Ok(Some(cursor + tag.len()));
                }
                cursor += 1;
            }
            return Err(LogQueryError::Rejected(
                "unterminated dollar-quoted literal".to_owned(),
            ));
        }
        if byte.is_ascii_alphanumeric() || byte == b'_' {
            end += 1;
        } else {
            return Ok(None);
        }
    }
    Ok(None)
}
