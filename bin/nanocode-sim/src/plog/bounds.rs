use std::{collections::BTreeMap, sync::Arc, time::Duration};

use nanocode_durability_core::{Sql, SqlDialect, SqlRow, SqlStatement, StoreError, StoreFuture};
use nanocode_partitions::Partition;
use nanocode_sync::{Atom, block_on};
use nanocode_sys::base64::STANDARD_NO_PAD;
use nanocode_turnlog::parted::{Append, PartStore, SqlParts, sim as parted_sim};

use super::PlogMutation;
use crate::rng::Rng;

const LETTERS: &[u8] = b"abcdefghijklmnopqrstuvwxyz";
const SCOPES: u64 = 4;
const APPENDS: std::ops::Range<u64> = 3..12;
const ROWS: std::ops::Range<u64> = 1..4;
const BODY_BYTES: std::ops::Range<u64> = 1..200;
const SNAPSHOT_PPM: u64 = 250_000;
const SNAPSHOT_APPEND: u64 = 2;
const EPOCH: u64 = 1;
const HEAD: &str = "nanocode_log_head";
const LOG: &str = "nanocode_plog";
const WRITES: [&str; 3] = ["INSERT INTO ", "UPDATE ", "DELETE FROM "];

#[derive(Clone, Default)]
struct Trip {
    written: BTreeMap<String, u64>,
    bytes: u64,
    read: u64,
}

#[derive(Clone, Default)]
struct Database {
    rows: BTreeMap<(String, u64), String>,
    version: u64,
    trips: Vec<Trip>,
}

struct Ledgered(Atom<Database>);

fn table(sql: &str) -> Option<String> {
    WRITES.iter().find_map(|verb| {
        let at = sql.find(verb)? + verb.len();
        let name: String = sql[at..]
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
            .collect();
        Some(name)
    })
}

fn invalid(detail: impl std::fmt::Display) -> StoreError {
    StoreError::Backend(format!("bounds host: {detail}"))
}

fn numbers(text: &str) -> Result<Vec<u64>, StoreError> {
    let inner = text
        .strip_prefix('{')
        .and_then(|text| text.strip_suffix('}'))
        .ok_or_else(|| invalid(format!("array {text}")))?;
    inner
        .split(',')
        .filter(|item| !item.is_empty())
        .map(|item| item.parse().map_err(invalid))
        .collect()
}

fn hexes(text: &str) -> Result<Vec<Vec<u8>>, StoreError> {
    let inner = text
        .strip_prefix('{')
        .and_then(|text| text.strip_suffix('}'))
        .ok_or_else(|| invalid(format!("array {text}")))?;
    inner
        .split(',')
        .filter(|item| !item.is_empty())
        .map(|item| {
            let digits = item
                .strip_prefix("\"\\\\x")
                .and_then(|item| item.strip_suffix('"'))
                .ok_or_else(|| invalid(format!("bytea {item}")))?;
            (0..digits.len())
                .step_by(2)
                .map(|at| {
                    digits
                        .get(at..at + 2)
                        .and_then(|pair| u8::from_str_radix(pair, 16).ok())
                        .ok_or_else(|| invalid(format!("hex {digits}")))
                })
                .collect()
        })
        .collect()
}

fn stored(body: &str, data: Option<&str>) -> String {
    match data {
        Some(data) => format!("{}{}", &body[..1], data.trim_end_matches('=')),
        None => body.to_owned(),
    }
}

impl Database {
    fn answer(
        &mut self,
        statement: &SqlStatement<'_>,
        trip: &mut Trip,
    ) -> Result<Vec<SqlRow>, StoreError> {
        let param = |at: usize| {
            statement
                .params
                .get(at)
                .copied()
                .ok_or_else(|| invalid("missing param"))
        };
        if let Some(name) = table(statement.sql) {
            if name == HEAD {
                self.version += 1;
                *trip.written.entry(name).or_default() += 1;
                return Ok(vec![vec![Some(self.version.to_string())]]);
            }
            if name == LOG && statement.sql.contains("unnest($3::bytea[]") {
                let scopes = hexes(param(2)?)?;
                let firsts = numbers(param(3)?)?;
                let apps = numbers(param(4)?)?;
                let seqs = numbers(param(5)?)?;
                let bodies = hexes(param(6)?)?;
                let data = hexes(param(7)?)?;
                let dixes = numbers(param(8)?)?;
                let mut kept = Vec::new();
                for (ord, (scope, first)) in (1..).zip(scopes.into_iter().zip(firsts)) {
                    let scope = String::from_utf8(scope).map_err(invalid)?;
                    if self
                        .rows
                        .range((scope.clone(), first)..)
                        .next()
                        .is_some_and(|((owner, _), _)| *owner == scope)
                    {
                        continue;
                    }
                    for (((_, seq), body), dix) in apps
                        .iter()
                        .zip(&seqs)
                        .zip(&bodies)
                        .zip(&dixes)
                        .filter(|(((app, _), _), _)| **app == ord)
                    {
                        let mut row = String::from_utf8(body.clone()).map_err(invalid)?;
                        if *dix > 0 {
                            let payload = usize::try_from(*dix - 1)
                                .ok()
                                .and_then(|at| data.get(at))
                                .ok_or_else(|| invalid("payload index"))?;
                            row.push_str(&STANDARD_NO_PAD.encode(payload));
                        }
                        trip.bytes += row.len() as u64;
                        *trip.written.entry(name.clone()).or_default() += 1;
                        self.rows.insert((scope.clone(), *seq), row);
                    }
                    kept.push(vec![Some(ord.to_string())]);
                }
                return Ok(kept);
            }
            if name == LOG && statement.sql.contains("jsonb_array_elements") {
                let batch: Vec<(String, Vec<(u64, String, Option<String>)>)> =
                    serde_json::from_str(param(2)?).map_err(invalid)?;
                let mut landed = Vec::new();
                for (scope, rows) in batch {
                    if rows
                        .iter()
                        .any(|(seq, _, _)| self.rows.contains_key(&(scope.clone(), *seq)))
                    {
                        continue;
                    }
                    for (seq, body, data) in rows {
                        let row = stored(&body, data.as_deref());
                        trip.bytes += row.len() as u64;
                        *trip.written.entry(name.clone()).or_default() += 1;
                        self.rows.insert((scope.clone(), seq), row);
                        landed.push(vec![Some(scope.clone()), Some(seq.to_string())]);
                    }
                }
                return Ok(landed);
            }
            *trip.written.entry(name).or_default() += 1;
            return Ok(Vec::new());
        }
        if statement.sql.contains("FROM nanocode_plog WHERE") {
            let scope = param(1)?;
            let (from, to) = if statement.sql.contains("AND snap)") {
                let from = self
                    .rows
                    .iter()
                    .filter(|((owner, _), body)| owner == scope && body.starts_with('s'))
                    .map(|((_, seq), _)| *seq)
                    .max()
                    .unwrap_or(0);
                (from, u64::MAX)
            } else {
                let number =
                    |at: usize| -> Result<u64, StoreError> { param(at)?.parse().map_err(invalid) };
                (number(2)?, number(3)?)
            };
            let rows: Vec<SqlRow> = self
                .rows
                .iter()
                .filter(|((owner, seq), _)| owner == scope && *seq >= from && *seq < to)
                .map(|((_, seq), body)| vec![Some(seq.to_string()), Some(body.clone())])
                .collect();
            trip.read += rows.len() as u64;
            return Ok(rows);
        }
        Ok(vec![vec![Some(EPOCH.to_string())]])
    }
}

impl Sql for Ledgered {
    fn transaction<'a>(
        &'a self,
        _operation: &'static str,
        statements: &'a [SqlStatement<'a>],
    ) -> StoreFuture<'a, Result<Vec<Vec<SqlRow>>, StoreError>> {
        let answer = self.0.modify(|database| {
            let mut next = database.clone();
            let mut trip = Trip::default();
            let results = statements
                .iter()
                .map(|statement| next.answer(statement, &mut trip))
                .collect::<Result<Vec<_>, _>>()?;
            next.trips.push(trip);
            *database = next;
            Ok(results)
        });
        Box::pin(async move { answer })
    }

    fn call_bound(&self) -> Option<Duration> {
        None
    }

    fn dialect(&self) -> SqlDialect {
        SqlDialect::Postgres
    }
}

fn body(rng: &mut Rng, snapshot: bool) -> String {
    let kind = if snapshot { 's' } else { 'e' };
    let bytes = rng.range(BODY_BYTES.start, BODY_BYTES.end);
    std::iter::once(kind)
        .chain((0..bytes).map(|_| char::from(LETTERS[rng.pick(LETTERS.len())])))
        .collect()
}

fn trips_since(host: &Ledgered, before: usize) -> Vec<Trip> {
    host.0.read(|database| database.trips[before..].to_vec())
}

fn trips(host: &Ledgered) -> usize {
    host.0.read(|database| database.trips.len())
}

pub fn check(seed: u64, mutation: PlogMutation) -> Result<(), String> {
    let mut rng = Rng::derive(seed, "plog bounds");
    let host = Arc::new(Ledgered(Atom::new(Database::default())));
    let parts = SqlParts::new(Arc::clone(&host)).with_notify(false);
    parted_sim::mutate(mutation);
    let verdict = exercise(&mut rng, &host, &parts);
    parted_sim::mutate(PlogMutation::None);
    verdict
}

fn exercise(rng: &mut Rng, host: &Ledgered, parts: &SqlParts<Ledgered>) -> Result<(), String> {
    let part = Partition(0);
    for index in 0..SCOPES {
        let scope: Arc<str> = Arc::from(format!("scope-{index}"));
        let mut next = 1;
        for append in 0..rng.range(APPENDS.start, APPENDS.end) {
            let rows: Vec<(u64, String)> = (0..rng.range(ROWS.start, ROWS.end))
                .map(|at| {
                    let snapshot =
                        (append == SNAPSHOT_APPEND && at == 0) || rng.chance(SNAPSHOT_PPM);
                    let seq = next;
                    next += 1;
                    (seq, body(rng, snapshot))
                })
                .collect();
            let given: u64 = rows.iter().map(|(_, body)| body.len() as u64).sum();
            let appended = rows.len() as u64;
            let before = trips(host);
            let batch = [Append {
                scope: Arc::clone(&scope),
                rows,
            }];
            block_on(parts.commit(part, Some(EPOCH), &batch)).map_err(|error| error.to_string())?;
            let made = trips_since(host, before);
            if made.len() != 1 {
                return Err(format!(
                    "an append of {scope} took {} round trips, bound 1",
                    made.len()
                ));
            }
            let trip = &made[0];
            let tables: Vec<&String> = trip.written.keys().collect();
            if trip.written.get(HEAD) != Some(&1)
                || trip.written.get(LOG) != Some(&appended)
                || tables.len() != 2
            {
                return Err(format!(
                    "an append of {appended} rows to {scope} wrote {:?}, bound {{{HEAD}: 1, {LOG}: {appended}}}",
                    trip.written
                ));
            }
            if trip.bytes > given {
                return Err(format!(
                    "an append of {given} body bytes to {scope} wrote {} bytes",
                    trip.bytes
                ));
            }
        }
        let expected = host.0.read(|database| {
            let from = database
                .rows
                .iter()
                .filter(|((owner, _), body)| **owner == *scope && body.starts_with('s'))
                .map(|((_, seq), _)| *seq)
                .max()
                .unwrap_or(0);
            database
                .rows
                .keys()
                .filter(|(owner, seq)| **owner == *scope && *seq >= from)
                .count() as u64
        });
        let before = trips(host);
        let loaded = block_on(parts.load(part, &scope)).map_err(|error| error.to_string())?;
        let made = trips_since(host, before);
        let read: u64 = made.iter().map(|trip| trip.read).sum();
        if made.len() != 1 || read != expected || loaded.len() as u64 != expected {
            return Err(format!(
                "a cold load of {scope} took {} round trips and read {read} rows, bound 1 round trip and the {expected} rows from its latest snapshot",
                made.len()
            ));
        }
    }
    Ok(())
}
