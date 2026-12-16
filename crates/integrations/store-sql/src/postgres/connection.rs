use crate::postgres::{
    DatabaseError, PgBounds, PgError, PgOptions,
    scram::{self, Scram},
    stream::Stream,
    wire::{self, Body, Inbox, tag},
};
use nanocode_durability_core::{
    Settle, SqlParam, SqlQuery, SqlRow, SqlSink, SqlStatement, StoreError,
};
use nanocode_sync::SwapOption;
use rustls::ClientConfig;
use std::{
    collections::{HashMap, VecDeque},
    fmt::Write as _,
    time::Duration,
};

const STATEMENTS_CACHED_MAX: usize = 100;
const STATEMENT_PREFIX: &str = "nanocode_";
const AUTHENTICATION_OK: i32 = 0;
const AUTHENTICATION_CLEARTEXT: i32 = 3;
const AUTHENTICATION_MD5: i32 = 5;
const AUTHENTICATION_SASL: i32 = 10;
const AUTHENTICATION_SASL_CONTINUE: i32 = 11;
const AUTHENTICATION_SASL_FINAL: i32 = 12;
const IDLE: u8 = b'I';
const BEGIN: &str = "BEGIN";
const BEGIN_READ_ONLY: &str = "BEGIN TRANSACTION READ ONLY";
const SET_WORK_MEM: &str = "SELECT set_config('work_mem', $1::text, true)";
const READONLY_PLANNER: &str = "SELECT set_config('jit', 'off', true), set_config('random_page_cost', '1.1', true), set_config('cursor_tuple_fraction', '0.001', true)";
const UNSYNCED: &str = "SET LOCAL synchronous_commit = off";
const COMMIT: &str = "COMMIT";
const ROLLBACK: &str = "ROLLBACK";
const BOUND_LOCAL: &str = "SELECT set_config('statement_timeout', $1, true), set_config('lock_timeout', $2, true), set_config('idle_in_transaction_session_timeout', $3, true)";
pub(super) const BOUND_SESSION: &str = "SELECT set_config('statement_timeout', $1, false), set_config('lock_timeout', $2, false), set_config('idle_in_transaction_session_timeout', $3, false)";

#[derive(Default)]
pub(super) struct Reuse {
    pub(super) tls: SwapOption<ClientConfig>,
    salted: SwapOption<scram::Salted>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    Ready,
    Busy,
    Broken,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Notification {
    pub process_id: u32,
    pub channel: String,
    pub payload: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PgCancel {
    process_id: u32,
    secret: Vec<u8>,
}

const INLINE_OIDS: usize = 12;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum Oids {
    Inline { len: u8, oids: [u32; INLINE_OIDS] },
    Heap(Box<[u32]>),
}

impl Oids {
    fn of(params: &[SqlParam<'_>]) -> Self {
        if params.len() <= INLINE_OIDS {
            let mut oids = [0_u32; INLINE_OIDS];
            for (slot, param) in oids.iter_mut().zip(params) {
                *slot = wire::oid(param);
            }
            Self::Inline {
                len: params.len() as u8,
                oids,
            }
        } else {
            Self::Heap(params.iter().map(wire::oid).collect())
        }
    }

    fn as_slice(&self) -> &[u32] {
        match self {
            Self::Inline { len, oids } => &oids[..usize::from(*len)],
            Self::Heap(oids) => oids,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum Signature {
    Text(usize),
    Typed(Oids),
}

type StatementKey = (&'static str, Signature);

#[derive(Clone, Copy)]
enum Bound<'p> {
    Text(&'p [&'p str]),
    Typed(&'p [SqlParam<'p>]),
}

enum Work<'s, 'k> {
    Collect(&'s [SqlStatement<'s>]),
    Stream(&'s [SqlQuery<'s>], &'k mut dyn SqlSink),
}

impl Work<'_, '_> {
    const fn len(&self) -> usize {
        match self {
            Self::Collect(statements) => statements.len(),
            Self::Stream(statements, _) => statements.len(),
        }
    }
}

enum Received {
    Message(u8, std::ops::Range<usize>),
    Row(Vec<Option<Vec<u8>>>),
}

enum Rows<'k> {
    Collect,
    Stream {
        sink: &'k mut dyn SqlSink,
        first: usize,
        statements: usize,
    },
}

pub struct PgConnection {
    stream: Stream,
    inbox: Inbox,
    out: Vec<u8>,
    statements: HashMap<StatementKey, usize>,
    name: String,
    notifications: VecDeque<Notification>,
    process_id: u32,
    secret: Vec<u8>,
    phase: Phase,
    bounds: Option<PgBounds>,
}

struct Answer {
    results: Vec<Vec<SqlRow>>,
    completed: usize,
    error: Option<DatabaseError>,
    refused: Option<StoreError>,
    status: u8,
}

impl PgConnection {
    pub async fn connect(options: &PgOptions) -> Result<Self, PgError> {
        Self::connect_reusing(options, &Reuse::default(), None).await
    }

    pub(super) async fn connect_reusing(
        options: &PgOptions,
        reuse: &Reuse,
        initial_bounds: Option<PgBounds>,
    ) -> Result<Self, PgError> {
        let stream = Stream::connect(options, &reuse.tls).await?;
        let mut connection = Self {
            stream,
            inbox: Inbox::new(),
            out: Vec::with_capacity(wire::READ_BUFFER_BYTES),
            statements: HashMap::new(),
            name: String::new(),
            notifications: VecDeque::new(),
            process_id: 0,
            secret: Vec::new(),
            phase: Phase::Busy,
            bounds: None,
        };
        connection.start(options, reuse, initial_bounds).await?;
        connection.phase = Phase::Ready;
        Ok(connection)
    }

    #[must_use]
    pub const fn process_id(&self) -> u32 {
        self.process_id
    }

    #[must_use]
    pub fn cancel_key(&self) -> PgCancel {
        PgCancel {
            process_id: self.process_id,
            secret: self.secret.clone(),
        }
    }

    #[must_use]
    pub fn is_ready(&self) -> bool {
        self.phase == Phase::Ready
    }

    pub(super) const fn clear_bounds(&mut self) {
        self.bounds = None;
    }

    async fn start(
        &mut self,
        options: &PgOptions,
        reuse: &Reuse,
        initial_bounds: Option<PgBounds>,
    ) -> Result<(), PgError> {
        let mut parameters = options.startup()?;
        let bound_values = initial_bounds
            .filter(|_| {
                !options.settings.iter().any(|(name, _)| {
                    matches!(
                        name.as_str(),
                        "statement_timeout"
                            | "lock_timeout"
                            | "idle_in_transaction_session_timeout"
                    )
                })
            })
            .map(|bounds| (bounds, bounds.settings()));
        if let Some((_, settings)) = &bound_values {
            parameters.push(("statement_timeout", settings[0].as_str()));
            parameters.push(("lock_timeout", settings[1].as_str()));
            parameters.push(("idle_in_transaction_session_timeout", settings[2].as_str()));
        }
        self.out.clear();
        wire::startup(&mut self.out, &parameters)?;
        self.flush().await?;
        self.authenticate(options, reuse).await?;
        loop {
            let (code, range) = self.receive().await?;
            let mut body = self.inbox.body(range);
            match code {
                tag::BACKEND_KEY => {
                    self.process_id = body.i32()?.cast_unsigned();
                    self.secret = body.rest().to_vec();
                }
                tag::PARAMETER_STATUS | tag::NOTICE => {}
                tag::ERROR => return Err(PgError::Database(body.error()?)),
                tag::READY => {
                    if let Some((bounds, _)) = bound_values {
                        self.bounds = Some(bounds);
                    }
                    return Ok(());
                }
                code => return Err(unexpected(code, "starting a session")),
            }
        }
    }

    async fn authenticate(&mut self, options: &PgOptions, reuse: &Reuse) -> Result<(), PgError> {
        let password = || {
            options.password.as_deref().ok_or_else(|| {
                PgError::Authentication(
                    "the server asks for a password and none was given".to_owned(),
                )
            })
        };
        let (kind, mechanisms) = self.challenge().await?;
        match kind {
            AUTHENTICATION_OK => return Ok(()),
            AUTHENTICATION_CLEARTEXT => {
                self.out.clear();
                wire::password(&mut self.out, password()?)?;
                self.flush().await?;
            }
            AUTHENTICATION_SASL => {
                if !mechanisms
                    .iter()
                    .any(|mechanism| mechanism == scram::MECHANISM)
                {
                    return Err(PgError::Authentication(format!(
                        "the server offers {mechanisms:?}, and this driver speaks only {}",
                        scram::MECHANISM
                    )));
                }
                self.scram(password()?, &reuse.salted).await?;
            }
            AUTHENTICATION_MD5 => {
                return Err(PgError::Authentication(
                    "the server asks for an md5 password; this driver speaks scram-sha-256"
                        .to_owned(),
                ));
            }
            kind => {
                return Err(PgError::Authentication(format!(
                    "the server asks for authentication method {kind}, which this driver does not speak"
                )));
            }
        }
        match self.challenge().await? {
            (AUTHENTICATION_OK, _) => Ok(()),
            (kind, _) => Err(unexpected_authentication(kind)),
        }
    }

    async fn scram(
        &mut self,
        password: &str,
        reused: &SwapOption<scram::Salted>,
    ) -> Result<(), PgError> {
        let (scram, first) = Scram::start()?;
        self.out.clear();
        wire::sasl_initial(&mut self.out, scram::MECHANISM, first.as_bytes())?;
        self.flush().await?;
        let server_first = self.sasl(AUTHENTICATION_SASL_CONTINUE).await?;
        let proof = scram.prove(password, &server_first, reused)?;
        self.out.clear();
        wire::sasl_response(&mut self.out, proof.message.as_bytes());
        self.flush().await?;
        let server_final = self.sasl(AUTHENTICATION_SASL_FINAL).await?;
        proof.verify(&server_final)
    }

    async fn sasl(&mut self, expected: i32) -> Result<Vec<u8>, PgError> {
        let (code, range) = self.receive_skipping_notices().await?;
        let mut body = self.inbox.body(range);
        match code {
            tag::AUTHENTICATION => {
                let kind = body.i32()?;
                if kind != expected {
                    return Err(unexpected_authentication(kind));
                }
                Ok(body.rest().to_vec())
            }
            tag::ERROR => Err(PgError::Database(body.error()?)),
            code => Err(unexpected(code, "authenticating")),
        }
    }

    async fn challenge(&mut self) -> Result<(i32, Vec<String>), PgError> {
        let (code, range) = self.receive_skipping_notices().await?;
        let mut body = self.inbox.body(range);
        match code {
            tag::AUTHENTICATION => {
                let kind = body.i32()?;
                let mut mechanisms = Vec::new();
                if kind == AUTHENTICATION_SASL {
                    loop {
                        let mechanism = body.cstr()?;
                        if mechanism.is_empty() {
                            break;
                        }
                        mechanisms.push(mechanism.to_owned());
                    }
                }
                Ok((kind, mechanisms))
            }
            tag::ERROR => Err(PgError::Database(body.error()?)),
            code => Err(unexpected(code, "authenticating")),
        }
    }

    pub async fn transaction(
        &mut self,
        settle: Settle,
        statements: &[SqlStatement<'_>],
    ) -> Result<Vec<Vec<SqlRow>>, PgError> {
        let answer = self
            .settled(settle, None, Work::Collect(statements))
            .await?;
        Ok(answer.results)
    }

    pub async fn bounded(
        &mut self,
        settle: Settle,
        bounds: PgBounds,
        statements: &[SqlStatement<'_>],
    ) -> Result<Vec<Vec<SqlRow>>, PgError> {
        let answer = self
            .settled(settle, Some(bounds), Work::Collect(statements))
            .await?;
        Ok(answer.results)
    }

    pub(super) async fn streamed(
        &mut self,
        settle: Settle,
        bounds: PgBounds,
        statements: &[SqlQuery<'_>],
        sink: &mut dyn SqlSink,
    ) -> Result<Result<(), StoreError>, PgError> {
        let answer = self
            .settled(settle, Some(bounds), Work::Stream(statements, sink))
            .await?;
        Ok(answer.refused.map_or(Ok(()), Err))
    }

    pub(super) async fn stream_run(
        &mut self,
        statements: &[SqlQuery<'_>],
        sink: &mut dyn SqlSink,
    ) -> Result<Result<(), StoreError>, PgError> {
        let answer = self
            .pipeline(&[], Work::Stream(statements, sink), &[])
            .await?;
        match answer.error {
            Some(error) => Err(PgError::Database(error)),
            None => Ok(answer.refused.map_or(Ok(()), Err)),
        }
    }

    async fn settled(
        &mut self,
        settle: Settle,
        bounds: Option<PgBounds>,
        work: Work<'_, '_>,
    ) -> Result<Answer, PgError> {
        let need_bounds = bounds.is_some() && self.bounds != bounds;
        let settings = need_bounds
            .then(|| bounds.map(PgBounds::settings))
            .flatten();
        let implicit = matches!(settle, Settle::Durable) && work.len() == 1 && bounds.is_some();
        let local_bounds = need_bounds && !implicit && self.bounds.is_some();
        let mut begin_storage = [bare(""), bare(""), bare(""), bare("")];
        let mut begin_len = 0;
        if let Some(settings) = &settings
            && !local_bounds
        {
            begin_storage[begin_len] = SqlStatement {
                sql: BOUND_SESSION,
                params: settings.iter().map(String::as_str).collect(),
            };
            begin_len += 1;
        }
        let after: &[&'static str] = if implicit {
            &[]
        } else {
            begin_storage[begin_len] = bare(BEGIN);
            begin_len += 1;
            if let Some(settings) = &settings
                && local_bounds
            {
                begin_storage[begin_len] = SqlStatement {
                    sql: BOUND_LOCAL,
                    params: settings.iter().map(String::as_str).collect(),
                };
                begin_len += 1;
            }
            if matches!(settle, Settle::Ordered) {
                begin_storage[begin_len] = bare(UNSYNCED);
                begin_len += 1;
            }
            &[COMMIT]
        };
        let answer = self
            .pipeline(&begin_storage[..begin_len], work, after)
            .await?;
        if let Some(error) = answer.error {
            if need_bounds && !local_bounds {
                self.bounds = None;
            }
            if answer.status != IDLE {
                self.simple(ROLLBACK).await?;
            }
            return Err(PgError::Database(error));
        }
        if answer.status != IDLE {
            return Err(self.broken(PgError::Protocol(format!(
                "a committed transaction left the session in state {}",
                answer.status as char
            ))));
        }
        if need_bounds && !local_bounds {
            self.bounds = bounds;
        }
        Ok(answer)
    }

    pub async fn run(
        &mut self,
        statements: &[SqlStatement<'_>],
    ) -> Result<Vec<Vec<SqlRow>>, PgError> {
        let answer = self.pipeline(&[], Work::Collect(statements), &[]).await?;
        match answer.error {
            Some(error) => Err(PgError::Database(error)),
            None => Ok(answer.results),
        }
    }

    async fn pipeline(
        &mut self,
        before: &[SqlStatement<'_>],
        work: Work<'_, '_>,
        after: &[&'static str],
    ) -> Result<Answer, PgError> {
        self.enter()?;
        self.out.clear();
        let mut parsed: Vec<StatementKey> = Vec::new();
        let mut parses: Vec<Option<usize>> = Vec::new();
        let (statements, rows) = match work {
            Work::Collect(statements) => {
                let sent = before
                    .iter()
                    .chain(statements)
                    .map(|statement| (statement.sql, Bound::Text(statement.params.as_slice())));
                self.sent(sent, &mut parsed, &mut parses)?;
                (statements.len(), Rows::Collect)
            }
            Work::Stream(statements, sink) => {
                let sent = before
                    .iter()
                    .map(|statement| (statement.sql, Bound::Text(statement.params.as_slice())))
                    .chain(statements.iter().map(|statement| {
                        (statement.sql, Bound::Typed(statement.params.as_slice()))
                    }));
                self.sent(sent, &mut parsed, &mut parses)?;
                let rows = Rows::Stream {
                    sink,
                    first: before.len(),
                    statements: statements.len(),
                };
                (statements.len(), rows)
            }
        };
        let bare: &[&str] = &[];
        let sent = after.iter().map(|&sql| (sql, Bound::Text(bare)));
        self.sent(sent, &mut parsed, &mut parses)?;
        let executes = before.len() + statements + after.len();
        wire::sync(&mut self.out);
        self.flush().await?;
        let mut answer = self.answer(&parsed, &parses, rows).await?;
        if answer.error.is_none() && answer.completed != executes {
            return Err(self.broken(PgError::Protocol(format!(
                "{} results answered {executes} statements",
                answer.completed
            ))));
        }
        if answer.error.is_none() && !answer.results.is_empty() {
            answer.results.truncate(executes - after.len());
            answer.results.drain(..before.len());
        }
        Ok(answer)
    }

    fn sent<'p>(
        &mut self,
        statements: impl Iterator<Item = (&'static str, Bound<'p>)>,
        parsed: &mut Vec<StatementKey>,
        parses: &mut Vec<Option<usize>>,
    ) -> Result<(), PgError> {
        for (sql, bound) in statements {
            if let Err(error) = self.send(sql, bound, parsed, parses) {
                self.phase = Phase::Ready;
                return Err(error);
            }
        }
        Ok(())
    }

    fn send(
        &mut self,
        sql: &'static str,
        bound: Bound<'_>,
        parsed: &mut Vec<StatementKey>,
        parses: &mut Vec<Option<usize>>,
    ) -> Result<(), PgError> {
        let signature = match bound {
            Bound::Text(params) => Signature::Text(params.len()),
            Bound::Typed(params) => Signature::Typed(Oids::of(params)),
        };
        self.prepare((sql, signature), parsed, parses)?;
        match bound {
            Bound::Text(params) => wire::bind(&mut self.out, &self.name, params)?,
            Bound::Typed(params) => wire::bind_typed(&mut self.out, &self.name, params)?,
        }
        wire::execute(&mut self.out);
        Ok(())
    }

    fn prepare(
        &mut self,
        key: StatementKey,
        parsed: &mut Vec<StatementKey>,
        parses: &mut Vec<Option<usize>>,
    ) -> Result<(), PgError> {
        self.name.clear();
        if let Some(&at) = self.statements.get(&key) {
            write!(self.name, "{STATEMENT_PREFIX}{at}").expect("writing to a String succeeds");
            return Ok(());
        }
        if let Some(at) = parsed.iter().position(|parsing| *parsing == key) {
            let at = self.statements.len() + at;
            write!(self.name, "{STATEMENT_PREFIX}{at}").expect("writing to a String succeeds");
            return Ok(());
        }
        let cached = self.statements.len() + parsed.len() < STATEMENTS_CACHED_MAX;
        if cached {
            let at = self.statements.len() + parsed.len();
            write!(self.name, "{STATEMENT_PREFIX}{at}").expect("writing to a String succeeds");
        }
        match &key.1 {
            Signature::Text(parameters) => wire::parse(
                &mut self.out,
                &self.name,
                key.0,
                std::iter::repeat_n(wire::TEXT_OID, *parameters),
            )?,
            Signature::Typed(types) => {
                wire::parse(
                    &mut self.out,
                    &self.name,
                    key.0,
                    types.as_slice().iter().copied(),
                )?;
            }
        }
        if cached {
            parses.push(Some(parsed.len()));
            parsed.push(key);
        } else {
            parses.push(None);
        }
        Ok(())
    }

    async fn answer(
        &mut self,
        parsed: &[StatementKey],
        parses: &[Option<usize>],
        mut target: Rows<'_>,
    ) -> Result<Answer, PgError> {
        let mut answer = Answer {
            results: Vec::new(),
            completed: 0,
            error: None,
            refused: None,
            status: IDLE,
        };
        let mut rows = Vec::new();
        let mut parse_completes = parses.iter();
        let first = self.statements.len();
        loop {
            let (code, range) = match self.receive_or_row().await? {
                Received::Message(code, range) => (code, range),
                Received::Row(columns) => {
                    match &mut target {
                        Rows::Collect => rows.push(
                            columns
                                .into_iter()
                                .map(|column| column.map(String::from_utf8).transpose())
                                .collect::<Result<SqlRow, _>>()
                                .map_err(|_| {
                                    self.broken(PgError::Protocol(
                                        "a text column that is not UTF-8".to_owned(),
                                    ))
                                })?,
                        ),
                        Rows::Stream {
                            sink,
                            first,
                            statements,
                        } => {
                            let Some(at) = answer.completed.checked_sub(*first) else {
                                continue;
                            };
                            if at < *statements && answer.refused.is_none() {
                                let outcome = if columns.len() <= wire::STACK_COLUMNS {
                                    let mut inline: [Option<&[u8]>; wire::STACK_COLUMNS] =
                                        [None; wire::STACK_COLUMNS];
                                    for (slot, column) in inline.iter_mut().zip(&columns) {
                                        *slot = column.as_deref();
                                    }
                                    sink.row(at, &inline[..columns.len()])
                                } else {
                                    let slice =
                                        columns.iter().map(Option::as_deref).collect::<Vec<_>>();
                                    sink.row(at, &slice)
                                };
                                if let Err(error) = outcome {
                                    answer.refused = Some(error);
                                }
                            }
                        }
                    }
                    continue;
                }
            };
            let body = self.inbox.body(range);
            match code {
                tag::PARSE_COMPLETE => {
                    let Some(&parse) = parse_completes.next() else {
                        return Err(self.broken(unexpected(code, "after every parse completed")));
                    };
                    if let Some(at) = parse {
                        let previous = self.statements.insert(parsed[at].clone(), first + at);
                        assert!(
                            previous.is_none(),
                            "a statement is prepared once per connection"
                        );
                    }
                }
                tag::DATA_ROW => match &mut target {
                    Rows::Collect => rows.push(body.row().map_err(|error| self.broken(error))?),
                    Rows::Stream {
                        sink,
                        first,
                        statements,
                    } => {
                        let Some(at) = answer.completed.checked_sub(*first) else {
                            continue;
                        };
                        if at < *statements && answer.refused.is_none() {
                            let outcome = body
                                .visit_columns(|columns| sink.row(at, columns))
                                .map_err(|error| self.broken(error))?;
                            if let Err(error) = outcome {
                                answer.refused = Some(error);
                            }
                        }
                    }
                },
                tag::COMMAND_COMPLETE | tag::EMPTY_QUERY => {
                    answer.completed += 1;
                    if matches!(target, Rows::Collect) {
                        answer.results.push(std::mem::take(&mut rows));
                    }
                }
                tag::ERROR => {
                    let error = body.error().map_err(|error| self.broken(error))?;
                    answer.error.get_or_insert(error);
                }
                tag::READY => {
                    answer.status = body.rest().first().copied().unwrap_or_default();
                    self.phase = Phase::Ready;
                    self.inbox.shrink_if_idle();
                    if self.out.is_empty() && self.out.capacity() > wire::READ_BUFFER_BYTES {
                        self.out = Vec::with_capacity(wire::READ_BUFFER_BYTES);
                    }
                    return Ok(answer);
                }
                tag::NOTIFICATION => {
                    let notification = notification(body).map_err(|error| self.broken(error))?;
                    self.notifications.push_back(notification);
                }
                tag::BIND_COMPLETE
                | tag::CLOSE_COMPLETE
                | tag::NO_DATA
                | tag::NOTICE
                | tag::PARAMETER_STATUS
                | tag::PARAMETER_DESCRIPTION
                | tag::ROW_DESCRIPTION => {}
                code => return Err(self.broken(unexpected(code, "answering a pipeline"))),
            }
        }
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "bounded read-only query protocol parameters"
    )]
    pub(super) async fn query_readonly(
        &mut self,
        setup_sql: &[String],
        settings: &[(String, String)],
        bounds: PgBounds,
        work_mem_kb: Option<u32>,
        max_rows: u32,
        max_bytes: u32,
        sql: &str,
        params: &[&str],
    ) -> Result<nanocode_log_query::QueryResult, PgError> {
        self.enter()?;
        self.out.clear();
        let (parsed, parses) = match self.encode_readonly_pipeline(
            setup_sql,
            settings,
            bounds,
            work_mem_kb,
            max_rows,
            sql,
            params,
        ) {
            Ok(meta) => meta,
            Err(error) => {
                self.phase = Phase::Ready;
                return Err(error);
            }
        };
        self.flush().await?;
        let setup_error = self.read_readonly_setup(&parsed, &parses).await?;
        let (query_outcome, status) = self.read_readonly_result(max_rows, max_bytes).await?;
        self.phase = Phase::Ready;
        if status != IDLE {
            let _ = self.simple(ROLLBACK).await;
        }
        if let Some(error) = setup_error {
            return Err(PgError::Database(error));
        }
        query_outcome.map_err(PgError::Database)
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "bounded read-only query protocol parameters"
    )]
    fn encode_readonly_pipeline(
        &mut self,
        setup_sql: &[String],
        settings: &[(String, String)],
        bounds: PgBounds,
        work_mem_kb: Option<u32>,
        max_rows: u32,
        sql: &str,
        params: &[&str],
    ) -> Result<(Vec<StatementKey>, Vec<Option<usize>>), PgError> {
        let mut parsed = Vec::new();
        let mut parses = Vec::new();
        let bound_values = bounds.settings();
        let bound_refs: Vec<&str> = bound_values.iter().map(String::as_str).collect();
        let work_mem_val = work_mem_kb.map(|kb| format!("{kb}kB"));
        self.send(BEGIN_READ_ONLY, Bound::Text(&[]), &mut parsed, &mut parses)?;
        self.send(
            BOUND_LOCAL,
            Bound::Text(&bound_refs),
            &mut parsed,
            &mut parses,
        )?;
        self.send(READONLY_PLANNER, Bound::Text(&[]), &mut parsed, &mut parses)?;
        if let Some(work_mem) = work_mem_val.as_deref() {
            self.send(
                SET_WORK_MEM,
                Bound::Text(&[work_mem]),
                &mut parsed,
                &mut parses,
            )?;
        }
        for (key, value) in settings {
            let stmt = crate::postgres::readonly::set_local_config_statement(key, value);
            self.send(
                stmt.sql,
                Bound::Text(&stmt.params),
                &mut parsed,
                &mut parses,
            )?;
        }
        for statement in setup_sql {
            wire::parse(&mut self.out, "", statement, std::iter::empty())?;
            parses.push(None);
            wire::bind(&mut self.out, "", &[])?;
            wire::execute(&mut self.out);
        }
        wire::sync(&mut self.out);
        let fetch_limit = i32::try_from(max_rows.saturating_add(1)).unwrap_or(i32::MAX);
        wire::parse(
            &mut self.out,
            "",
            sql,
            std::iter::repeat_n(wire::TEXT_OID, params.len()),
        )?;
        wire::bind(&mut self.out, "", params)?;
        wire::describe_portal(&mut self.out);
        wire::execute_limit(&mut self.out, fetch_limit);
        wire::parse(&mut self.out, "", ROLLBACK, std::iter::empty())?;
        wire::bind(&mut self.out, "", &[])?;
        wire::execute(&mut self.out);
        wire::sync(&mut self.out);
        Ok((parsed, parses))
    }

    async fn read_readonly_setup(
        &mut self,
        parsed: &[StatementKey],
        parses: &[Option<usize>],
    ) -> Result<Option<DatabaseError>, PgError> {
        let mut parse_completes = parses.iter();
        let first = self.statements.len();
        let mut error = None;
        loop {
            let (code, range) = self.receive().await?;
            let body = self.inbox.body(range);
            match code {
                tag::PARSE_COMPLETE => {
                    let Some(&parse) = parse_completes.next() else {
                        return Err(self.broken(unexpected(code, "after every readonly parse")));
                    };
                    if let Some(at) = parse
                        && let Some(key) = parsed.get(at)
                    {
                        let previous = self.statements.insert(key.clone(), first + at);
                        assert!(
                            previous.is_none(),
                            "a statement is prepared once per connection"
                        );
                    }
                }
                tag::ERROR => {
                    let db_error = body.error().map_err(|err| self.broken(err))?;
                    error.get_or_insert(db_error);
                }
                tag::READY => return Ok(error),
                tag::NOTIFICATION => {
                    let item = notification(body).map_err(|err| self.broken(err))?;
                    self.notifications.push_back(item);
                }
                tag::BIND_COMPLETE
                | tag::CLOSE_COMPLETE
                | tag::COMMAND_COMPLETE
                | tag::DATA_ROW
                | tag::EMPTY_QUERY
                | tag::NO_DATA
                | tag::NOTICE
                | tag::PARAMETER_STATUS
                | tag::PARAMETER_DESCRIPTION
                | tag::ROW_DESCRIPTION => {}
                code => return Err(self.broken(unexpected(code, "reading readonly setup"))),
            }
        }
    }

    async fn read_readonly_result(
        &mut self,
        max_rows: u32,
        max_bytes: u32,
    ) -> Result<(Result<nanocode_log_query::QueryResult, DatabaseError>, u8), PgError> {
        let (mut columns, mut rows, mut truncated) = (Vec::new(), Vec::new(), false);
        let (mut total_bytes, mut error) = (0usize, None);
        let row_cap = usize::try_from(max_rows).unwrap_or(usize::MAX);
        let byte_cap = usize::try_from(max_bytes).unwrap_or(usize::MAX);
        loop {
            let (code, range) = self.receive().await?;
            let body = self.inbox.body(range);
            match code {
                tag::ROW_DESCRIPTION => {
                    columns = body.row_description().map_err(|err| self.broken(err))?;
                }
                tag::DATA_ROW => {
                    let row = body.row().map_err(|err| self.broken(err))?;
                    push_bounded_row(
                        row,
                        &mut rows,
                        &mut total_bytes,
                        &mut truncated,
                        row_cap,
                        byte_cap,
                    );
                }
                tag::PORTAL_SUSPENDED => truncated = true,
                tag::ERROR => {
                    let db_error = body.error().map_err(|err| self.broken(err))?;
                    error.get_or_insert(db_error);
                }
                tag::READY => {
                    let status = body.rest().first().copied().unwrap_or_default();
                    let outcome = error.map_or(
                        Ok(nanocode_log_query::QueryResult {
                            columns,
                            rows,
                            truncated,
                        }),
                        Err,
                    );
                    return Ok((outcome, status));
                }
                tag::NOTIFICATION => {
                    let item = notification(body).map_err(|err| self.broken(err))?;
                    self.notifications.push_back(item);
                }
                tag::PARSE_COMPLETE
                | tag::BIND_COMPLETE
                | tag::CLOSE_COMPLETE
                | tag::COMMAND_COMPLETE
                | tag::EMPTY_QUERY
                | tag::NO_DATA
                | tag::NOTICE
                | tag::PARAMETER_STATUS
                | tag::PARAMETER_DESCRIPTION => {}
                code => return Err(self.broken(unexpected(code, "reading a read-only query"))),
            }
        }
    }

    pub async fn simple(&mut self, sql: &str) -> Result<Vec<Vec<SqlRow>>, PgError> {
        self.enter()?;
        self.out.clear();
        if let Err(error) = wire::query(&mut self.out, sql) {
            self.phase = Phase::Ready;
            return Err(error);
        }
        self.flush().await?;
        let answer = self.answer(&[], &[], Rows::Collect).await?;
        match answer.error {
            Some(error) => Err(PgError::Database(error)),
            None => Ok(answer.results),
        }
    }

    pub async fn listen(&mut self, channel: &str) -> Result<(), PgError> {
        self.simple(&format!("LISTEN \"{}\"", channel.replace('"', "\"\"")))
            .await?;
        Ok(())
    }

    pub async fn notification(&mut self) -> Result<Notification, PgError> {
        if let Some(notification) = self.notifications.pop_front() {
            return Ok(notification);
        }
        if self.phase != Phase::Ready {
            return Err(self.broken(PgError::Broken));
        }
        loop {
            let (code, range) = self.receive().await?;
            let body = self.inbox.body(range);
            match code {
                tag::NOTIFICATION => return notification(body).map_err(|error| self.broken(error)),
                tag::NOTICE | tag::PARAMETER_STATUS => {}
                tag::ERROR => {
                    let error = body.error().map_err(|error| self.broken(error))?;
                    return Err(self.broken(PgError::Database(error)));
                }
                code => return Err(self.broken(unexpected(code, "waiting for a notification"))),
            }
        }
    }

    pub async fn close(mut self) -> Result<(), PgError> {
        self.out.clear();
        wire::terminate(&mut self.out);
        self.flush().await
    }

    const fn enter(&mut self) -> Result<(), PgError> {
        match self.phase {
            Phase::Ready => {
                self.phase = Phase::Busy;
                Ok(())
            }
            Phase::Busy | Phase::Broken => Err(self.broken(PgError::Broken)),
        }
    }

    const fn broken(&mut self, error: PgError) -> PgError {
        self.phase = Phase::Broken;
        error
    }

    async fn flush(&mut self) -> Result<(), PgError> {
        if let Err(error) = self.stream.write_all(&self.out).await {
            return Err(self.broken(error.into()));
        }
        if self.out.capacity() > wire::READ_BUFFER_BYTES {
            self.out = Vec::with_capacity(wire::READ_BUFFER_BYTES);
        }
        Ok(())
    }

    /// The next message, or a data row too large for the base read buffer, read column by column
    /// straight from the stream: each large column is read once, into the allocation that keeps
    /// it, and the inbox never grows to hold the row.
    async fn receive_or_row(&mut self) -> Result<Received, PgError> {
        loop {
            match self.inbox.next() {
                Ok(Some((code, range))) => return Ok(Received::Message(code, range)),
                Ok(None) => {}
                Err(error) => return Err(self.broken(error)),
            }
            match self.inbox.large_row() {
                Ok(Some(body)) => return self.large_row(body).await.map(Received::Row),
                Ok(None) => {}
                Err(error) => return Err(self.broken(error)),
            }
            self.fill().await?;
        }
    }

    async fn fill(&mut self) -> Result<(), PgError> {
        match self.stream.read(self.inbox.room()).await {
            Ok(0) => Err(self.broken(PgError::Io(std::io::ErrorKind::UnexpectedEof.into()))),
            Ok(read) => {
                self.inbox.filled(read);
                Ok(())
            }
            Err(error) => Err(self.broken(error.into())),
        }
    }

    async fn held(&mut self, bytes: usize) -> Result<(), PgError> {
        while self.inbox.available() < bytes {
            self.fill().await?;
        }
        Ok(())
    }

    async fn large_row(&mut self, body: usize) -> Result<Vec<Option<Vec<u8>>>, PgError> {
        const COUNT_BYTES: usize = 2;
        const LENGTH_BYTES: usize = 4;
        self.held(wire::HEADER_BYTES).await?;
        let _ = self.inbox.split(wire::HEADER_BYTES);
        self.held(COUNT_BYTES).await?;
        let count = i16::from_be_bytes(
            self.inbox
                .split(COUNT_BYTES)
                .try_into()
                .expect("two count bytes"),
        );
        let count = usize::try_from(count).map_err(|_| {
            self.broken(PgError::Protocol(
                "a data row with a negative column count".to_owned(),
            ))
        })?;
        let mut read = COUNT_BYTES;
        let mut row = Vec::with_capacity(count);
        for _ in 0..count {
            self.held(LENGTH_BYTES).await?;
            let declared = i32::from_be_bytes(
                self.inbox
                    .split(LENGTH_BYTES)
                    .try_into()
                    .expect("four length bytes"),
            );
            read += LENGTH_BYTES;
            if declared == wire::NULL_LENGTH {
                row.push(None);
                continue;
            }
            let bytes = usize::try_from(declared)
                .ok()
                .filter(|bytes| read + bytes <= body)
                .ok_or_else(|| {
                    self.broken(PgError::Protocol(format!(
                        "a column of length {declared} in a row of {body} bytes"
                    )))
                })?;
            // Zeroed pages straight from the allocator, written once by the reads below.
            let mut column = vec![0; bytes];
            let buffered = self.inbox.available().min(bytes);
            column[..buffered].copy_from_slice(self.inbox.split(buffered));
            let mut filled = buffered;
            while filled < bytes {
                match self.stream.read(&mut column[filled..]).await {
                    Ok(0) => {
                        return Err(
                            self.broken(PgError::Io(std::io::ErrorKind::UnexpectedEof.into()))
                        );
                    }
                    Ok(read) => filled += read,
                    Err(error) => return Err(self.broken(error.into())),
                }
            }
            read += bytes;
            row.push(Some(column));
        }
        if read != body {
            return Err(self.broken(PgError::Protocol(format!(
                "a data row of {body} bytes held {read}"
            ))));
        }
        Ok(row)
    }

    async fn receive(&mut self) -> Result<(u8, std::ops::Range<usize>), PgError> {
        loop {
            match self.inbox.next() {
                Ok(Some(message)) => return Ok(message),
                Ok(None) => {}
                Err(error) => return Err(self.broken(error)),
            }
            match self.stream.read(self.inbox.room()).await {
                Ok(0) => {
                    return Err(self.broken(PgError::Io(std::io::ErrorKind::UnexpectedEof.into())));
                }
                Ok(read) => self.inbox.filled(read),
                Err(error) => return Err(self.broken(error.into())),
            }
        }
    }

    async fn receive_skipping_notices(&mut self) -> Result<(u8, std::ops::Range<usize>), PgError> {
        loop {
            let (code, range) = self.receive().await?;
            if code != tag::NOTICE {
                return Ok((code, range));
            }
        }
    }
}

impl PgCancel {
    pub(super) async fn send(
        &self,
        options: &PgOptions,
        reuse: &Reuse,
        wait: Duration,
    ) -> Result<(), PgError> {
        let deadline = nanocode_platform::now() + wait;
        let busy = |_| PgError::Busy;
        let mut stream =
            nanocode_platform::timeout_at(deadline, Stream::connect(options, &reuse.tls))
                .await
                .map_err(busy)??;
        let mut out = Vec::new();
        wire::cancel_request(&mut out, self.process_id, &self.secret);
        nanocode_platform::timeout_at(deadline, stream.write_all(&out))
            .await
            .map_err(busy)??;
        let mut closed = Vec::with_capacity(1);
        while nanocode_platform::timeout_at(deadline, stream.read_buf(&mut closed))
            .await
            .map_err(busy)??
            > 0
        {
            closed.clear();
        }
        Ok(())
    }
}

const fn bare(sql: &'static str) -> SqlStatement<'static> {
    SqlStatement {
        sql,
        params: Vec::new(),
    }
}

fn notification(mut body: Body<'_>) -> Result<Notification, PgError> {
    Ok(Notification {
        process_id: body.i32()?.cast_unsigned(),
        channel: body.cstr()?.to_owned(),
        payload: body.cstr()?.to_owned(),
    })
}

fn unexpected(code: u8, during: &str) -> PgError {
    PgError::Protocol(format!(
        "unexpected message {:?} while {during}",
        code as char
    ))
}

fn unexpected_authentication(kind: i32) -> PgError {
    PgError::Authentication(format!("unexpected authentication message {kind}"))
}

fn push_bounded_row(
    row: SqlRow,
    rows: &mut Vec<SqlRow>,
    total_bytes: &mut usize,
    truncated: &mut bool,
    row_cap: usize,
    byte_cap: usize,
) {
    if rows.len() >= row_cap {
        *truncated = true;
        return;
    }
    let row_bytes: usize = row
        .iter()
        .map(|cell| cell.as_ref().map_or(4, String::len))
        .sum();
    if !rows.is_empty() && total_bytes.saturating_add(row_bytes) > byte_cap {
        *truncated = true;
        return;
    }
    *total_bytes = total_bytes.saturating_add(row_bytes);
    rows.push(row);
}
