use crate::{LogQueryError, QueryBounds, QueryResult, SessionSetup, validate_readonly_sql};
use nanocode_durability_core::StoreFuture;
use nanocode_platform::{MaybeSend, MaybeSync};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LogTable {
    Scopes,
    Sessions,
    Turns,
    Events,
}

const SCOPES: &[&str] = &["scope", "tenant", "kind", "excluded", "updated_at_ms"];
const SESSIONS: &[&str] = &[
    "scope",
    "tenant",
    "kind",
    "excluded",
    "parent_scope",
    "title",
    "harness",
    "model",
    "turn_count",
    "event_count",
    "first_at_ms",
    "updated_at_ms",
];
const TURNS: &[&str] = &[
    "scope",
    "turn_id",
    "tenant",
    "seq",
    "status",
    "outcome",
    "actor",
    "prompt",
    "response",
    "started_at_ms",
    "ended_at_ms",
];
const EVENTS: &[&str] = &[
    "scope", "seq", "ordinal", "tenant", "turn_id", "kind", "tool", "call_id", "status", "text",
    "payload", "at_ms",
];

impl LogTable {
    #[must_use]
    pub const fn columns(self) -> &'static [&'static str] {
        match self {
            Self::Scopes => SCOPES,
            Self::Sessions => SESSIONS,
            Self::Turns => TURNS,
            Self::Events => EVENTS,
        }
    }

    const fn texts(self) -> &'static [&'static str] {
        match self {
            Self::Turns => &["prompt", "response"],
            Self::Events => &["text"],
            Self::Scopes | Self::Sessions => &[],
        }
    }

    const fn payloads(self) -> &'static [&'static str] {
        match self {
            Self::Events => &["payload"],
            Self::Scopes | Self::Sessions | Self::Turns => &[],
        }
    }

    fn named(name: &str) -> Option<Self> {
        match name {
            "nanocode_log_scopes" => Some(Self::Scopes),
            "nanocode_log_sessions" => Some(Self::Sessions),
            "nanocode_log_turns" => Some(Self::Turns),
            "nanocode_log_events" => Some(Self::Events),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Scan {
    pub table: LogTable,
    pub text: bool,
    pub payload: bool,
    pub scope: Option<String>,
    pub kind: Option<String>,
    pub tool: Option<String>,
    pub seq_after: Option<u64>,
    pub seq_max: Option<u64>,
    pub needle: Option<String>,
}

impl Scan {
    #[must_use]
    pub const fn for_table(table: LogTable, text: bool, payload: bool) -> Self {
        Self {
            table,
            text,
            payload,
            scope: None,
            kind: None,
            tool: None,
            seq_after: None,
            seq_max: None,
            needle: None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reach {
    Whole,
    Leading,
    Newest(usize),
}

pub trait RowSink: MaybeSend {
    fn row(&mut self, cells: &[Option<&str>]) -> bool;

    fn reach(&self) -> Reach {
        Reach::Whole
    }

    fn matched(&self) -> usize {
        0
    }
}

pub trait LogSource: MaybeSend + MaybeSync {
    fn scan<'a>(
        &'a self,
        setup: &'a SessionSetup,
        scan: Scan,
        sink: &'a mut dyn RowSink,
    ) -> StoreFuture<'a, Result<(), LogQueryError>>;

    fn count_hint<'a>(
        &'a self,
        _setup: &'a SessionSetup,
        _scan: &'a Scan,
    ) -> StoreFuture<'a, Result<Option<usize>, LogQueryError>> {
        Box::pin(async { Ok(None) })
    }
}

pub struct Visibility<'a> {
    tenant: Option<&'a str>,
    kinds: Vec<&'a str>,
}

impl<'a> Visibility<'a> {
    #[must_use]
    pub fn of(setup: &'a SessionSetup) -> Self {
        Self {
            tenant: setting_value(setup, "nanocode.tenant"),
            kinds: setting_value(setup, "nanocode.exclude_kinds")
                .map(|raw| raw.split(',').filter(|kind| !kind.is_empty()).collect())
                .unwrap_or_default(),
        }
    }

    #[must_use]
    pub fn allows(&self, tenant: &str, kind: &str, excluded: bool) -> bool {
        !excluded
            && self
                .tenant
                .is_none_or(|wanted| wanted.is_empty() || tenant == wanted)
            && !self.kinds.contains(&kind)
    }
}

pub(crate) fn setting_value<'a>(setup: &'a SessionSetup, key: &str) -> Option<&'a str> {
    setup
        .settings
        .iter()
        .rev()
        .find(|(name, _)| name == key)
        .map(|(_, value)| value.as_str())
}

#[must_use]
pub const fn contains_ignore_ascii_case(haystack: &str, needle_lower: &str) -> bool {
    find_ignore_ascii_case(haystack, needle_lower).is_some()
}

pub(crate) const fn find_ignore_ascii_case(haystack: &str, needle_lower: &str) -> Option<usize> {
    let n = needle_lower.as_bytes();
    if n.is_empty() {
        return Some(0);
    }
    let h = haystack.as_bytes();
    if n.len() > h.len() {
        return None;
    }
    let first = n[0];
    let first_upper = first.to_ascii_uppercase();
    let end = h.len() - n.len();
    let mut i = 0;
    while i <= end {
        let b = h[i];
        if b == first || b == first_upper {
            let mut matched = true;
            let mut j = 1;
            while j < n.len() {
                if h[i + j].to_ascii_lowercase() != n[j] {
                    matched = false;
                    break;
                }
                j += 1;
            }
            if matched {
                return Some(i);
            }
        }
        i += 1;
    }
    None
}

pub(crate) const fn count_ignore_ascii_case(haystack: &str, needle_lower: &str, max: usize) -> usize {
    let n = needle_lower.as_bytes();
    if n.is_empty() || max == 0 {
        return 0;
    }
    let h = haystack.as_bytes();
    if n.len() > h.len() {
        return 0;
    }
    let first = n[0];
    let first_upper = first.to_ascii_uppercase();
    let end = h.len() - n.len();
    let mut count = 0;
    let mut i = 0;
    while i <= end {
        let b = h[i];
        if b == first || b == first_upper {
            let mut matched = true;
            let mut j = 1;
            while j < n.len() {
                if h[i + j].to_ascii_lowercase() != n[j] {
                    matched = false;
                    break;
                }
                j += 1;
            }
            if matched {
                count += 1;
                if count >= max {
                    return count;
                }
                i += n.len();
                continue;
            }
        }
        i += 1;
    }
    count
}

fn pushdown_scan(table: LogTable, text: bool, payload: bool, predicates: &[Predicate]) -> (Scan, bool, bool) {
    let mut scan = Scan::for_table(table, text, payload);
    let mut count_covered = matches!(table, LogTable::Turns | LogTable::Events);
    let mut impossible = false;
    for pred in predicates {
        if pred.column.eq_ignore_ascii_case("scope") && matches!(pred.op, PredicateOp::Eq) {
            if let Some(existing) = &scan.scope {
                if existing != &pred.value {
                    impossible = true;
                }
            } else {
                scan.scope = Some(pred.value.clone());
            }
            continue;
        }
        if table == LogTable::Events
            && pred.column.eq_ignore_ascii_case("kind")
            && matches!(pred.op, PredicateOp::Eq)
        {
            if let Some(existing) = &scan.kind {
                if existing != &pred.value {
                    impossible = true;
                }
            } else {
                scan.kind = Some(pred.value.clone());
            }
            continue;
        }
        count_covered = false;
        if table == LogTable::Events
            && pred.column.eq_ignore_ascii_case("tool")
            && matches!(pred.op, PredicateOp::Eq)
        {
            if let Some(existing) = &scan.tool {
                if existing != &pred.value {
                    impossible = true;
                }
            } else {
                scan.tool = Some(pred.value.clone());
            }
            if !pred.value.is_empty() {
                if let Some(existing) = &scan.kind {
                    if existing != "tool_call" {
                        impossible = true;
                    }
                } else {
                    scan.kind = Some("tool_call".to_owned());
                }
            }
            continue;
        }
        if matches!(table, LogTable::Events | LogTable::Turns)
            && pred.column.eq_ignore_ascii_case("seq")
            && let Ok(val) = pred.value.parse::<i64>()
        {
            match pred.op {
                PredicateOp::Gt if val >= 0 => {
                    let after = val as u64;
                    scan.seq_after = Some(scan.seq_after.map_or(after, |prev| prev.max(after)));
                }
                PredicateOp::Ge if val > 0 => {
                    let after = (val as u64).saturating_sub(1);
                    scan.seq_after = Some(scan.seq_after.map_or(after, |prev| prev.max(after)));
                }
                PredicateOp::Eq if val > 0 => {
                    let v = val as u64;
                    let after = v.saturating_sub(1);
                    scan.seq_after = Some(scan.seq_after.map_or(after, |prev| prev.max(after)));
                    scan.seq_max = Some(scan.seq_max.map_or(v, |prev| prev.min(v)));
                }
                PredicateOp::Lt => {
                    if val <= 0 {
                        impossible = true;
                    } else {
                        let max = (val as u64).saturating_sub(1);
                        scan.seq_max = Some(scan.seq_max.map_or(max, |prev| prev.min(max)));
                    }
                }
                PredicateOp::Le => {
                    if val < 0 {
                        impossible = true;
                    } else {
                        let max = val as u64;
                        scan.seq_max = Some(scan.seq_max.map_or(max, |prev| prev.min(max)));
                    }
                }
                _ => {}
            }
            continue;
        }
        if table == LogTable::Events
            && pred.column.eq_ignore_ascii_case("text")
            && matches!(pred.op, PredicateOp::Like)
            && scan.needle.is_none()
        {
            let inner = pred.value.trim_matches('%');
            if !inner.is_empty() && !inner.contains('%') && !inner.contains('_') {
                scan.needle = Some(inner.to_ascii_lowercase());
            }
        }
    }
    if let (Some(after), Some(max)) = (scan.seq_after, scan.seq_max)
        && after >= max
    {
        impossible = true;
    }
    (scan, count_covered, impossible)
}

pub async fn select(
    source: &dyn LogSource,
    setup: &SessionSetup,
    bounds: QueryBounds,
    sql: &str,
    params: &[&str],
) -> Result<QueryResult, LogQueryError> {
    setup.validate()?;
    bounds.validate()?;
    validate_readonly_sql(sql)?;
    let parsed = parse_simple_select(sql)?;
    let predicates = match &parsed.where_clause {
        Some(clause) => parse_predicates(clause, params)?,
        None => Vec::new(),
    };
    if let Some((name, args)) = parse_table_function(&parsed.table, params)? {
        let (columns, rows) = function(source, setup, &name, &args).await?;
        let mut selecting = Selecting::new(columns, &parsed, &predicates, bounds)?;
        for row in &rows {
            let cells: Vec<Option<&str>> = row.iter().map(Option::as_deref).collect();
            if !selecting.row(&cells) {
                break;
            }
        }
        return Ok(selecting.finish());
    }
    let table = LogTable::named(&parsed.table).ok_or_else(|| {
        LogQueryError::Rejected(format!("unknown table in memory engine: {}", parsed.table))
    })?;
    let text = parsed.mentions(table.texts(), &predicates);
    let payload = parsed.mentions(table.payloads(), &predicates);
    let (scan, count_covered, impossible) = pushdown_scan(table, text, payload, &predicates);
    let mut selecting = Selecting::new(table.columns(), &parsed, &predicates, bounds)?;
    if impossible {
        return Ok(selecting.finish());
    }
    if parsed.count_only
        && count_covered
        && let Some(count) = source.count_hint(setup, &scan).await?
    {
        return Ok(QueryResult {
            columns: vec!["count".to_owned()],
            rows: vec![vec![Some(count.to_string())]],
            truncated: false,
        });
    }
    source.scan(setup, scan, &mut selecting).await?;
    Ok(selecting.finish())
}

type Owned = Vec<Option<String>>;

struct Selecting {
    predicates: Vec<(Option<usize>, PredicateOp, String)>,
    names: Vec<String>,
    indices: Vec<usize>,
    order: Option<(usize, bool)>,
    newest: bool,
    count_only: bool,
    cap: usize,
    max_bytes: usize,
    matched: usize,
    bytes: usize,
    full: bool,
    rows: Vec<(Option<String>, usize, Owned)>,
}

impl Selecting {
    fn new(
        columns: &[&str],
        parsed: &ParsedSelect,
        predicates: &[Predicate],
        bounds: QueryBounds,
    ) -> Result<Self, LogQueryError> {
        let position = |name: &str| columns.iter().position(|col| col.eq_ignore_ascii_case(name));
        let (names, indices) = if parsed.count_only {
            (Vec::new(), Vec::new())
        } else {
            select_projection(columns, &parsed.columns)?
        };
        let max_rows = usize::try_from(bounds.max_rows).unwrap_or(usize::MAX);
        Ok(Self {
            predicates: predicates
                .iter()
                .map(|pred| {
                    let val = if matches!(pred.op, PredicateOp::Like) {
                        pred.value.to_ascii_lowercase()
                    } else {
                        pred.value.clone()
                    };
                    (position(&pred.column), pred.op, val)
                })
                .collect(),
            names,
            indices,
            order: parsed
                .order_by
                .as_ref()
                .and_then(|(col, desc)| Some((position(col)?, *desc))),
            newest: parsed
                .order_by
                .as_ref()
                .is_some_and(|(col, desc)| *desc && col.eq_ignore_ascii_case("seq"))
                && position("seq").is_some(),
            count_only: parsed.count_only,
            cap: parsed.limit.map_or(max_rows, |limit| limit.min(max_rows)),
            max_bytes: usize::try_from(bounds.max_bytes).unwrap_or(usize::MAX),
            matched: 0,
            bytes: 0,
            full: false,
            rows: Vec::new(),
        })
    }

    fn trim(&mut self) {
        if let Some((_, desc)) = self.order {
            self.rows.sort_by(|left, right| {
                let ordering = compare_values(
                    left.0.as_deref().unwrap_or_default(),
                    right.0.as_deref().unwrap_or_default(),
                )
                .then(if crate::sim::mutated(crate::sim::Mutation::TiesUnordered) {
                    std::cmp::Ordering::Equal
                } else {
                    left.1.cmp(&right.1)
                });
                if desc { ordering.reverse() } else { ordering }
            });
        }
        self.rows.truncate(self.cap);
    }

    fn finish(mut self) -> QueryResult {
        if self.count_only {
            return QueryResult {
                columns: vec!["count".to_owned()],
                rows: vec![vec![Some(self.matched.to_string())]],
                truncated: false,
            };
        }
        self.trim();
        let mut truncated = self.full || self.matched > self.rows.len();
        let mut rows = Vec::with_capacity(self.rows.len());
        let mut total = 0usize;
        for (_, _, row) in self.rows {
            let bytes: usize = row.iter().map(|cell| cell.as_ref().map_or(4, String::len)).sum();
            if !rows.is_empty() && total.saturating_add(bytes) > self.max_bytes {
                truncated = true;
                break;
            }
            total = total.saturating_add(bytes);
            rows.push(row);
        }
        QueryResult {
            columns: self.names,
            rows,
            truncated,
        }
    }
}

impl RowSink for Selecting {
    fn reach(&self) -> Reach {
        match self.order {
            _ if self.count_only => Reach::Whole,
            None => Reach::Leading,
            Some(_) if self.newest => Reach::Newest(self.cap),
            Some(_) => Reach::Whole,
        }
    }

    fn matched(&self) -> usize {
        self.matched
    }

    fn row(&mut self, cells: &[Option<&str>]) -> bool {
        for (index, op, value) in &self.predicates {
            let Some(index) = index else {
                return true;
            };
            let cell = cells.get(*index).copied().flatten().unwrap_or_default();
            if !matches_value(*op, cell, value) {
                return true;
            }
        }
        self.matched += 1;
        if self.count_only {
            return true;
        }
        match self.order {
            None => {
                if self.rows.len() >= self.cap {
                    return false;
                }
                let projected: Owned = self
                    .indices
                    .iter()
                    .map(|&index| cells.get(index).copied().flatten().map(str::to_owned))
                    .collect();
                let bytes: usize = projected
                    .iter()
                    .map(|cell| cell.as_ref().map_or(4, String::len))
                    .sum();
                if !self.rows.is_empty() && self.bytes.saturating_add(bytes) > self.max_bytes {
                    self.full = true;
                    return false;
                }
                self.bytes = self.bytes.saturating_add(bytes);
                self.rows.push((None, self.matched, projected));
            }
            Some((index, _)) => {
                if self.cap == 0 {
                    return true;
                }
                let projected: Owned = self
                    .indices
                    .iter()
                    .map(|&index| cells.get(index).copied().flatten().map(str::to_owned))
                    .collect();
                let key = cells.get(index).copied().flatten().map(str::to_owned);
                self.rows.push((key, self.matched, projected));
                if self.rows.len() > self.cap.saturating_mul(2) {
                    self.trim();
                }
            }
        }
        true
    }
}

const SEARCH_EVENTS: &[&str] = &[
    "scope", "turn_id", "seq", "kind", "tool", "snippet", "at_ms", "rank",
];
const SEARCH_TURNS: &[&str] = &[
    "scope",
    "turn_id",
    "seq",
    "status",
    "outcome",
    "actor",
    "prompt",
    "snippet",
    "started_at_ms",
    "rank",
];
const GREP_EVENTS: &[&str] = &["scope", "turn_id", "seq", "kind", "tool", "snippet", "at_ms"];

struct Ranked<F> {
    cap: usize,
    rank: F,
    kept: Vec<(f32, i64, Owned)>,
}

impl<F> Ranked<F> {
    fn trim(&mut self) {
        self.kept.sort_by(|left, right| {
            right
                .0
                .total_cmp(&left.0)
                .then_with(|| right.1.cmp(&left.1))
        });
        self.kept.truncate(self.cap);
    }
}

impl<F: FnMut(&[Option<&str>]) -> Option<(f32, i64, Owned)> + MaybeSend> RowSink for Ranked<F> {
    fn row(&mut self, cells: &[Option<&str>]) -> bool {
        if let Some(entry) = (self.rank)(cells) {
            self.kept.push(entry);
            if self.kept.len() > self.cap.saturating_mul(2) {
                self.trim();
            }
        }
        true
    }
}

fn cell<'c>(cells: &[Option<&'c str>], index: usize) -> &'c str {
    cells.get(index).copied().flatten().unwrap_or_default()
}

fn owned(cells: &[Option<&str>], index: usize) -> Option<String> {
    cells.get(index).copied().flatten().map(str::to_owned)
}

fn function_cap(args: &[String], at: usize) -> usize {
    args.get(at)
        .and_then(|val| val.parse::<usize>().ok())
        .unwrap_or(20)
        .clamp(1, 500)
}

async fn function(
    source: &dyn LogSource,
    setup: &SessionSetup,
    name: &str,
    args: &[String],
) -> Result<(&'static [&'static str], Vec<Owned>), LogQueryError> {
    let arg = |at: usize| args.get(at).map_or("", String::as_str);
    if name.eq_ignore_ascii_case("nanocode_log_search_events") {
        let parsed = parse_websearch_query(arg(0));
        let (scope_filter, tool_filter) = (arg(1), arg(2));
        let mut ranked = Ranked {
            cap: function_cap(args, 3),
            kept: Vec::new(),
            rank: |cells: &[Option<&str>]| {
                let (scope, tool, kind, text) =
                    (cell(cells, 0), cell(cells, 6), cell(cells, 5), cell(cells, 9));
                if (!scope_filter.is_empty() && scope != scope_filter)
                    || (!tool_filter.is_empty() && tool != tool_filter)
                {
                    return None;
                }
                let score = score_weighted_parts(&parsed, &[tool, kind], &[text], &[]);
                if score <= 0.0 {
                    return None;
                }
                let at = cell(cells, 11).parse::<i64>().unwrap_or(0);
                Some((
                    score,
                    at,
                    vec![
                        owned(cells, 0),
                        owned(cells, 4),
                        owned(cells, 1),
                        owned(cells, 5),
                        owned(cells, 6),
                        Some(make_snippet(text, &parsed.highlights)),
                        owned(cells, 11),
                        Some(format!("{score:.3}")),
                    ],
                ))
            },
        };
        let mut scan = Scan::for_table(LogTable::Events, true, false);
        if !scope_filter.is_empty() {
            scan.scope = Some(scope_filter.to_owned());
        }
        if !tool_filter.is_empty() {
            scan.tool = Some(tool_filter.to_owned());
            scan.kind = Some("tool_call".to_owned());
        }
        source.scan(setup, scan, &mut ranked).await?;
        ranked.trim();
        return Ok((SEARCH_EVENTS, ranked.kept.into_iter().map(|entry| entry.2).collect()));
    }
    if name.eq_ignore_ascii_case("nanocode_log_search_turns") {
        let parsed = parse_websearch_query(arg(0));
        let scope_filter = arg(1);
        let mut ranked = Ranked {
            cap: function_cap(args, 2),
            kept: Vec::new(),
            rank: |cells: &[Option<&str>]| {
                let scope = cell(cells, 0);
                if !scope_filter.is_empty() && scope != scope_filter {
                    return None;
                }
                let (prompt, response) = (cell(cells, 7), cell(cells, 8));
                let (actor, status, outcome) = (cell(cells, 6), cell(cells, 4), cell(cells, 5));
                let score =
                    score_weighted_parts(&parsed, &[prompt], &[response], &[actor, status, outcome]);
                if score <= 0.0 {
                    return None;
                }
                let body = if response.is_empty() { prompt } else { response };
                let at = cell(cells, 9).parse::<i64>().unwrap_or(0);
                Some((
                    score,
                    at,
                    vec![
                        owned(cells, 0),
                        owned(cells, 1),
                        owned(cells, 3),
                        owned(cells, 4),
                        owned(cells, 5),
                        owned(cells, 6),
                        owned(cells, 7),
                        Some(make_snippet(body, &parsed.highlights)),
                        owned(cells, 9),
                        Some(format!("{score:.3}")),
                    ],
                ))
            },
        };
        let mut scan = Scan::for_table(LogTable::Turns, true, false);
        if !scope_filter.is_empty() {
            scan.scope = Some(scope_filter.to_owned());
        }
        source.scan(setup, scan, &mut ranked).await?;
        ranked.trim();
        return Ok((SEARCH_TURNS, ranked.kept.into_iter().map(|entry| entry.2).collect()));
    }
    if name.eq_ignore_ascii_case("nanocode_log_grep_events") {
        let needle = arg(0).to_ascii_lowercase();
        if needle.is_empty() {
            return Ok((GREP_EVENTS, Vec::new()));
        }
        let needles = [needle.clone()];
        let (scope_filter, tool_filter) = (arg(1), arg(2));
        let mut ranked = Ranked {
            cap: function_cap(args, 3),
            kept: Vec::new(),
            rank: |cells: &[Option<&str>]| {
                let (scope, tool, text) = (cell(cells, 0), cell(cells, 6), cell(cells, 9));
                if (!scope_filter.is_empty() && scope != scope_filter)
                    || (!tool_filter.is_empty() && tool != tool_filter)
                    || !contains_ignore_ascii_case(text, needle.as_str())
                {
                    return None;
                }
                let at = cell(cells, 11).parse::<i64>().unwrap_or(0);
                Some((
                    0.0,
                    at,
                    vec![
                        owned(cells, 0),
                        owned(cells, 4),
                        owned(cells, 1),
                        owned(cells, 5),
                        owned(cells, 6),
                        Some(make_snippet(text, &needles)),
                        owned(cells, 11),
                    ],
                ))
            },
        };
        let mut scan = Scan::for_table(LogTable::Events, true, false);
        if !scope_filter.is_empty() {
            scan.scope = Some(scope_filter.to_owned());
        }
        if !tool_filter.is_empty() {
            scan.tool = Some(tool_filter.to_owned());
            scan.kind = Some("tool_call".to_owned());
        }
        scan.needle = Some(needle.clone());
        source.scan(setup, scan, &mut ranked).await?;
        ranked.trim();
        return Ok((GREP_EVENTS, ranked.kept.into_iter().map(|entry| entry.2).collect()));
    }
    Err(LogQueryError::Rejected(format!(
        "unsupported table function in memory engine: {name}"
    )))
}

impl ParsedSelect {
    fn mentions(&self, cols: &[&str], predicates: &[Predicate]) -> bool {
        if cols.is_empty() {
            return false;
        }
        let named = |name: &str| cols.iter().any(|col| col.eq_ignore_ascii_case(name));
        let projected = !self.count_only
            && self.columns.iter().any(|item| {
                let base = item.split_whitespace().next().unwrap_or_default();
                base == "*" || named(base)
            });
        projected
            || predicates.iter().any(|pred| named(&pred.column))
            || self.order_by.as_ref().is_some_and(|(col, _)| named(col))
    }
}

fn matches_value(op: PredicateOp, cell: &str, value: &str) -> bool {
    match op {
        PredicateOp::Eq => cell == value,
        PredicateOp::Ne => cell != value,
        PredicateOp::Gt => compare_values(cell, value).is_gt(),
        PredicateOp::Ge => compare_values(cell, value).is_ge(),
        PredicateOp::Lt => compare_values(cell, value).is_lt(),
        PredicateOp::Le => compare_values(cell, value).is_le(),
        PredicateOp::Like => like_match_ignore_ascii_case(cell, value),
    }
}

pub(crate) struct ParsedQuery {
    phrases: Vec<String>,
    groups: Vec<Vec<String>>,
    excludes: Vec<String>,
    highlights: Vec<String>,
    has_space_term: bool,
}

pub(crate) fn parse_websearch_query(query: &str) -> ParsedQuery {
    let mut phrases = Vec::new();
    let mut groups: Vec<Vec<String>> = Vec::new();
    let mut excludes = Vec::new();
    let mut highlights = Vec::new();
    let mut chars = query.chars().peekable();
    let mut pending_or = false;
    while let Some(&ch) = chars.peek() {
        if ch.is_whitespace() {
            let _ = chars.next();
            continue;
        }
        let negated = ch == '-';
        if negated {
            let _ = chars.next();
            if chars.peek().is_none_or(|next| next.is_whitespace()) {
                continue;
            }
        }
        if chars.peek() == Some(&'"') {
            let _ = chars.next();
            let phrase = read_quoted_phrase(&mut chars);
            push_query_piece(
                phrase,
                negated,
                true,
                &mut pending_or,
                &mut phrases,
                &mut groups,
                &mut excludes,
                &mut highlights,
            );
            continue;
        }
        let token = read_plain_token(&mut chars);
        if !negated && token == "OR" && !groups.is_empty() {
            pending_or = true;
            continue;
        }
        push_query_piece(
            token.to_ascii_lowercase(),
            negated,
            false,
            &mut pending_or,
            &mut phrases,
            &mut groups,
            &mut excludes,
            &mut highlights,
        );
    }
    let has_space_term = phrases.iter().any(|s| s.contains(' '))
        || excludes.iter().any(|s| s.contains(' '))
        || groups
            .iter()
            .any(|g| g.iter().any(|s| s.contains(' ')));
    ParsedQuery {
        phrases,
        groups,
        excludes,
        highlights,
        has_space_term,
    }
}

pub(crate) fn read_quoted_phrase(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) -> String {
    let mut phrase = String::new();
    for next in chars.by_ref() {
        if next == '"' {
            break;
        }
        phrase.push(next);
    }
    phrase.trim().to_ascii_lowercase()
}

pub(crate) fn read_plain_token(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) -> String {
    let mut token = String::new();
    while let Some(&next) = chars.peek() {
        if next.is_whitespace() || next == '"' {
            break;
        }
        token.push(next);
        let _ = chars.next();
    }
    token
        .trim_matches(|ch: char| !ch.is_alphanumeric() && ch != '_')
        .to_owned()
}

#[expect(
    clippy::too_many_arguments,
    reason = "websearch parser accumulator state"
)]
pub(crate) fn push_query_piece(
    piece: String,
    negated: bool,
    is_phrase: bool,
    pending_or: &mut bool,
    phrases: &mut Vec<String>,
    groups: &mut Vec<Vec<String>>,
    excludes: &mut Vec<String>,
    highlights: &mut Vec<String>,
) {
    if piece.is_empty() {
        *pending_or = false;
        return;
    }
    if negated {
        excludes.push(piece);
        *pending_or = false;
        return;
    }
    highlights.push(piece.clone());
    if is_phrase {
        if *pending_or && let Some(last) = groups.last_mut() {
            last.push(piece);
        } else {
            phrases.push(piece);
        }
    } else if *pending_or && let Some(last) = groups.last_mut() {
        last.push(piece);
    } else {
        groups.push(vec![piece]);
    }
    *pending_or = false;
}

fn parts_contain(parts: &[&str], needle_lower: &str, joined_needed: bool) -> bool {
    if parts.len() == 1 {
        return contains_ignore_ascii_case(parts[0], needle_lower);
    }
    if !joined_needed {
        return parts
            .iter()
            .any(|part| contains_ignore_ascii_case(part, needle_lower));
    }
    let joined = parts.join(" ");
    contains_ignore_ascii_case(&joined, needle_lower)
}

fn parts_count(parts: &[&str], needle_lower: &str, joined_needed: bool) -> usize {
    if parts.len() == 1 {
        return count_ignore_ascii_case(parts[0], needle_lower, 4);
    }
    if !joined_needed {
        let mut total = 0;
        for part in parts {
            total += count_ignore_ascii_case(part, needle_lower, 4 - total);
            if total >= 4 {
                return 4;
            }
        }
        return total;
    }
    let joined = parts.join(" ");
    count_ignore_ascii_case(&joined, needle_lower, 4)
}

pub(crate) fn score_weighted_parts(
    parsed: &ParsedQuery,
    primary: &[&str],
    secondary: &[&str],
    tertiary: &[&str],
) -> f32 {
    if parsed.phrases.is_empty() && parsed.groups.is_empty() {
        return 0.0;
    }
    let join = parsed.has_space_term;
    for banned in &parsed.excludes {
        if parts_contain(primary, banned.as_str(), join)
            || parts_contain(secondary, banned.as_str(), join)
            || parts_contain(tertiary, banned.as_str(), join)
        {
            return 0.0;
        }
    }
    let mut total = 0.0f32;
    for phrase in &parsed.phrases {
        let hit = term_weight_parts(phrase, primary, secondary, tertiary, join);
        if hit <= 0.0 {
            return 0.0;
        }
        total += hit;
    }
    for group in &parsed.groups {
        let mut best = 0.0f32;
        for term in group {
            best = best.max(term_weight_parts(term, primary, secondary, tertiary, join));
        }
        if best <= 0.0 {
            return 0.0;
        }
        total += best;
    }
    total
}

fn term_weight_parts(
    term: &str,
    primary: &[&str],
    secondary: &[&str],
    tertiary: &[&str],
    join: bool,
) -> f32 {
    let mut score = 0.0f32;
    let p_count = parts_count(primary, term, join);
    let s_count = parts_count(secondary, term, join);
    let t_count = parts_count(tertiary, term, join);
    if p_count > 0 {
        score += 2.0 + 0.25 * (p_count.saturating_sub(1) as f32);
    }
    if s_count > 0 {
        score += 1.0 + 0.25 * (s_count.saturating_sub(1) as f32);
    }
    if t_count > 0 {
        score += 0.5 + 0.1 * (t_count.saturating_sub(1) as f32);
    }
    score
}

pub(crate) fn make_snippet(text: &str, needles: &[String]) -> String {
    const WINDOW_CHARS: usize = 240;
    let chars: Vec<(usize, char)> = text.char_indices().collect();
    if chars.len() <= WINDOW_CHARS {
        return text.to_owned();
    }
    let mut match_byte: Option<usize> = None;
    for needle in needles {
        if !needle.is_empty()
            && let Some(pos) = find_ignore_ascii_case(text, needle.as_str())
        {
            match_byte = Some(match_byte.map_or(pos, |best| best.min(pos)));
        }
    }
    let anchor_char = match_byte
        .map(|byte| chars.partition_point(|&(idx, _)| idx < byte))
        .unwrap_or(0);
    let start_char = anchor_char.saturating_sub(60);
    let end_char = (start_char + WINDOW_CHARS).min(chars.len());
    let start_byte = chars.get(start_char).map_or(0, |&(idx, _)| idx);
    let end_byte = chars.get(end_char).map_or(text.len(), |&(idx, _)| idx);
    let slice = text.get(start_byte..end_byte).unwrap_or(text);
    let mut out = String::with_capacity(slice.len() + 6);
    if start_char > 0 {
        out.push_str("...");
    }
    out.push_str(slice);
    if end_char < chars.len() {
        out.push_str("...");
    }
    out
}

pub(crate) struct ParsedSelect {
    columns: Vec<String>,
    table: String,
    where_clause: Option<String>,
    order_by: Option<(String, bool)>,
    limit: Option<usize>,
    count_only: bool,
}

pub(crate) fn parse_table_function(
    source: &str,
    params: &[&str],
) -> Result<Option<(String, Vec<String>)>, LogQueryError> {
    let Some(open) = source.find('(') else {
        return Ok(None);
    };
    let close = source
        .rfind(')')
        .ok_or_else(|| LogQueryError::Rejected("unclosed table function call".to_owned()))?;
    let name = source.get(..open).unwrap_or_default().trim().to_owned();
    let inner = source.get(open + 1..close).unwrap_or_default();
    let mut args = Vec::new();
    let mut current = String::new();
    let mut in_single = false;
    let mut chars = inner.chars().peekable();
    while let Some(ch) = chars.next() {
        if in_single {
            if ch == '\'' {
                if chars.peek() == Some(&'\'') {
                    let _ = chars.next();
                    current.push('\'');
                } else {
                    in_single = false;
                }
            } else {
                current.push(ch);
            }
            continue;
        }
        match ch {
            '\'' => in_single = true,
            ',' => {
                args.push(resolve_fn_arg(&current, params)?);
                current.clear();
            }
            _ => current.push(ch),
        }
    }
    if !current.trim().is_empty() || !args.is_empty() {
        args.push(resolve_fn_arg(&current, params)?);
    }
    Ok(Some((name, args)))
}

pub(crate) fn resolve_fn_arg(raw: &str, params: &[&str]) -> Result<String, LogQueryError> {
    let trimmed = raw.trim();
    let base = trimmed.split("::").next().unwrap_or(trimmed).trim();
    if let Some(rest) = base.strip_prefix('$').or_else(|| base.strip_prefix('?'))
        && let Ok(index) = rest.parse::<usize>()
        && index >= 1
    {
        return params
            .get(index - 1)
            .map(|value| (*value).to_owned())
            .ok_or_else(|| LogQueryError::Rejected(format!("missing parameter {base}")));
    }
    Ok(base.to_owned())
}

pub(crate) fn parse_simple_select(sql: &str) -> Result<ParsedSelect, LogQueryError> {
    let cleaned = sql.trim().trim_end_matches(';').trim();
    let upper = cleaned.to_ascii_uppercase();
    let Some(after_select) = upper.strip_prefix("SELECT") else {
        return Err(LogQueryError::Rejected(
            "memory engine supports SELECT statements only".to_owned(),
        ));
    };
    let select_len = "SELECT".len();
    let from_pos = find_keyword(after_select, "FROM")
        .ok_or_else(|| LogQueryError::Rejected("SELECT statement missing FROM".to_owned()))?;
    let cols_raw = cleaned
        .get(select_len..select_len + from_pos)
        .unwrap_or_default()
        .trim();
    let rest_start = select_len + from_pos + "FROM".len();
    let rest = cleaned.get(rest_start..).unwrap_or_default().trim();
    let rest_upper = rest.to_ascii_uppercase();

    let where_pos = find_keyword(&rest_upper, "WHERE");
    let order_pos = find_keyword(&rest_upper, "ORDER BY");
    let limit_pos = find_keyword(&rest_upper, "LIMIT");

    let table_end = [where_pos, order_pos, limit_pos]
        .into_iter()
        .flatten()
        .min()
        .unwrap_or(rest.len());
    let table_raw = rest.get(..table_end).unwrap_or_default().trim();
    let table = if table_raw.contains('(') {
        table_raw.to_owned()
    } else {
        table_raw
            .split_whitespace()
            .next()
            .unwrap_or_default()
            .to_ascii_lowercase()
    };

    let where_clause = where_pos.map(|pos| {
        let end = [order_pos, limit_pos]
            .into_iter()
            .flatten()
            .filter(|&other| other > pos)
            .min()
            .unwrap_or(rest.len());
        rest.get(pos + "WHERE".len()..end)
            .unwrap_or_default()
            .trim()
            .to_owned()
    });

    let order_by = order_pos.and_then(|pos| {
        let end = limit_pos.filter(|&other| other > pos).unwrap_or(rest.len());
        let clause = rest
            .get(pos + "ORDER BY".len()..end)
            .unwrap_or_default()
            .trim();
        let mut parts = clause.split_whitespace();
        let col = parts.next()?.trim_end_matches(',').to_owned();
        let desc = parts
            .next()
            .is_some_and(|dir| dir.eq_ignore_ascii_case("DESC"));
        Some((col, desc))
    });

    let limit = limit_pos
        .and_then(|pos| rest.get(pos + "LIMIT".len()..))
        .and_then(|tail| tail.split_whitespace().next())
        .and_then(|num| num.parse::<usize>().ok());

    let count_only = cols_raw.eq_ignore_ascii_case("COUNT(*)")
        || cols_raw.to_ascii_uppercase().starts_with("COUNT(*) ");
    let columns = cols_raw
        .split(',')
        .map(|part| part.trim().to_owned())
        .filter(|part| !part.is_empty())
        .collect();

    Ok(ParsedSelect {
        columns,
        table,
        where_clause,
        order_by,
        limit,
        count_only,
    })
}

pub(crate) fn find_keyword(upper: &str, keyword: &str) -> Option<usize> {
    let bytes = upper.as_bytes();
    let target = keyword.as_bytes();
    let mut index = 0usize;
    let mut in_single = false;
    let mut depth = 0usize;
    while index + target.len() <= bytes.len() {
        if bytes.get(index) == Some(&b'\'') {
            in_single = !in_single;
            index += 1;
            continue;
        }
        if !in_single {
            if bytes.get(index) == Some(&b'(') {
                depth = depth.saturating_add(1);
                index += 1;
                continue;
            }
            if bytes.get(index) == Some(&b')') {
                depth = depth.saturating_sub(1);
                index += 1;
                continue;
            }
        }
        if !in_single && depth == 0 && bytes.get(index..index + target.len()) == Some(target) {
            let before_ok = index == 0
                || bytes
                    .get(index - 1)
                    .is_some_and(|ch| !ch.is_ascii_alphanumeric() && *ch != b'_');
            let after_ok = index + target.len() == bytes.len()
                || bytes
                    .get(index + target.len())
                    .is_some_and(|ch| !ch.is_ascii_alphanumeric() && *ch != b'_');
            if before_ok && after_ok {
                return Some(index);
            }
        }
        index += 1;
    }
    None
}

#[derive(Clone, Copy)]
pub(crate) enum PredicateOp {
    Eq,
    Ne,
    Ge,
    Le,
    Gt,
    Lt,
    Like,
}

pub(crate) struct Predicate {
    column: String,
    op: PredicateOp,
    value: String,
}

pub(crate) fn parse_predicates(clause: &str, params: &[&str]) -> Result<Vec<Predicate>, LogQueryError> {
    let mut predicates = Vec::new();
    for raw in split_and(clause) {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        let (col, op, rhs) = split_predicate(trimmed)?;
        let value = resolve_value(rhs, params)?;
        predicates.push(Predicate {
            column: col.to_owned(),
            op,
            value,
        });
    }
    Ok(predicates)
}

pub(crate) fn split_and(clause: &str) -> Vec<&str> {
    let upper = clause.to_ascii_uppercase();
    let mut parts = Vec::new();
    let mut start = 0usize;
    while let Some(offset) = upper
        .get(start..)
        .and_then(|tail| find_keyword(tail, "AND"))
    {
        let cut = start + offset;
        if let Some(piece) = clause.get(start..cut) {
            parts.push(piece);
        }
        start = cut + "AND".len();
    }
    if let Some(tail) = clause.get(start..) {
        parts.push(tail);
    }
    parts
}

pub(crate) fn split_predicate(expr: &str) -> Result<(&str, PredicateOp, &str), LogQueryError> {
    let upper = expr.to_ascii_uppercase();
    if let Some(pos) = find_keyword(&upper, "ILIKE").or_else(|| find_keyword(&upper, "LIKE")) {
        let kw_len = if upper.get(pos..pos + 5) == Some("ILIKE") {
            5
        } else {
            4
        };
        let col = expr.get(..pos).unwrap_or_default().trim();
        let rhs = expr.get(pos + kw_len..).unwrap_or_default().trim();
        return Ok((col, PredicateOp::Like, rhs));
    }
    for (symbol, op) in [
        (">=", PredicateOp::Ge),
        ("<=", PredicateOp::Le),
        ("<>", PredicateOp::Ne),
        ("!=", PredicateOp::Ne),
        ("=", PredicateOp::Eq),
        (">", PredicateOp::Gt),
        ("<", PredicateOp::Lt),
    ] {
        if let Some((col, rhs)) = expr.split_once(symbol) {
            return Ok((col.trim(), op, rhs.trim()));
        }
    }
    Err(LogQueryError::Rejected(format!(
        "unsupported WHERE predicate in memory engine: {expr}"
    )))
}

pub(crate) fn resolve_value(rhs: &str, params: &[&str]) -> Result<String, LogQueryError> {
    if let Some(stripped) = rhs
        .strip_prefix('\'')
        .and_then(|rest| rest.strip_suffix('\''))
    {
        return Ok(stripped.replace("''", "'"));
    }
    if let Some(num) = rhs.strip_prefix('?').or_else(|| rhs.strip_prefix('$'))
        && let Ok(index) = num.parse::<usize>()
        && index > 0
        && let Some(&param) = params.get(index - 1)
    {
        return Ok(param.to_owned());
    }
    Ok(rhs.to_owned())
}

pub(crate) fn compare_values(left: &str, right: &str) -> std::cmp::Ordering {
    if let (Ok(l), Ok(r)) = (left.parse::<i64>(), right.parse::<i64>()) {
        return l.cmp(&r);
    }
    if let (Ok(l), Ok(r)) = (left.parse::<f64>(), right.parse::<f64>()) {
        return l.total_cmp(&r);
    }
    left.cmp(right)
}

fn like_match_ignore_ascii_case(text: &str, pattern_lower: &str) -> bool {
    let inner = pattern_lower.trim_matches('%');
    if pattern_lower.starts_with('%') && pattern_lower.ends_with('%') {
        contains_ignore_ascii_case(text, inner)
    } else if pattern_lower.starts_with('%') {
        text.len() >= inner.len()
            && text
                .get(text.len() - inner.len()..)
                .is_some_and(|tail| tail.eq_ignore_ascii_case(inner))
    } else if pattern_lower.ends_with('%') {
        text.len() >= inner.len()
            && text
                .get(..inner.len())
                .is_some_and(|head| head.eq_ignore_ascii_case(inner))
    } else {
        text.eq_ignore_ascii_case(pattern_lower)
    }
}

pub(crate) fn select_projection(
    all_columns: &[&str],
    requested: &[String],
) -> Result<(Vec<String>, Vec<usize>), LogQueryError> {
    if requested.len() == 1 && requested.first().map(String::as_str) == Some("*") {
        return Ok((
            all_columns.iter().map(|col| (*col).to_owned()).collect(),
            (0..all_columns.len()).collect(),
        ));
    }
    let mut names = Vec::with_capacity(requested.len());
    let mut indices = Vec::with_capacity(requested.len());
    for item in requested {
        let base = item.split_whitespace().next().unwrap_or_default();
        let idx = all_columns
            .iter()
            .position(|col| col.eq_ignore_ascii_case(base))
            .ok_or_else(|| LogQueryError::Rejected(format!("unknown column: {base}")))?;
        names.push(base.to_owned());
        indices.push(idx);
    }
    Ok((names, indices))
}
