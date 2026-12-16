use std::sync::Arc;

use nanocode::{
    backend::Prompt,
    session_host::{LogEntry, SessionLog, Submission},
};
use nanocode_code_mode::code_mode::{
    CELL_JOURNAL_VERSION, CellJournalHeader, CellJournalSink, CellJournalUpdate, JournalEntry,
};
use nanocode_durability_core::{Sql, SqlStatement, StoreError};
use nanocode_gatelog::{GateStore, Session, SqlGates};
use nanocode_gates::cells::GateCells;
use nanocode_turnlog::{Extension, LogHost, SqlLog};
use serde_json::value::RawValue;

use super::{SCOPE, SlogMutation};
use crate::{rng::Rng, writeset::Lite};

fn failed(error: StoreError) -> String {
    error.to_string()
}

async fn execute(sql: &Lite, query: &'static str) -> Result<(), String> {
    sql.transaction(
        "slog_io",
        &[SqlStatement {
            sql: query,
            params: vec![],
        }],
    )
    .await
    .map_err(failed)?;
    Ok(())
}

pub(super) async fn check(seed: u64, mutation: SlogMutation) -> Result<(), String> {
    let mut rng = Rng::derive(seed, "slog_io");
    let prefix = "x".repeat(rng.range(32_768, 204_801) as usize);
    let steps = rng.range(3, 12);
    let crash = rng.range(1, steps);
    let sql = Lite::open()?;
    let migrated = SessionLog::migrate(&*sql).await.map_err(failed)?;
    let log = SessionLog::new(sql.clone(), SCOPE, &migrated);
    log.submit(&Submission {
        request_id: SCOPE.into(),
        prompt: Prompt::new(prefix.clone()),
        metadata: RawValue::from_string("{}".into()).map_err(|e| e.to_string())?,
        hand: None,
    })
    .await
    .map_err(failed)?;
    log.start(SCOPE).await.map_err(failed)?;
    execute(&sql, "CREATE TRIGGER keep_prompt BEFORE UPDATE OF tail ON log_turns BEGIN SELECT RAISE(ABORT, 'progress rewrote prompt'); END").await?;
    for seq in 0..steps {
        let entry = LogEntry {
            request_id: Some(SCOPE.into()),
            event: RawValue::from_string(format!(r#"{{"progress":{seq}}}"#))
                .map_err(|e| e.to_string())?,
        };
        log.append(&[entry]).await.map_err(failed)?;
        log.flush().await.map_err(failed)?;
    }
    drop(log);
    let reopened = SessionLog::new(sql.clone(), SCOPE, &migrated);
    let page = reopened.page(0, steps as usize + 2).await.map_err(failed)?;
    if page.events.len() != steps as usize + 2
        || !page.events.windows(2).all(|w| w[0].seq < w[1].seq)
    {
        return Err("progress lost or reordered after reopening".into());
    }

    let log = SqlLog::new(sql.clone(), &SqlLog::migrate(&*sql).await.map_err(failed)?);
    log.append(SCOPE, &[(1, prefix.clone())])
        .await
        .map_err(failed)?;
    execute(&sql, "CREATE TRIGGER keep_row BEFORE UPDATE OF body ON nanocode_log BEGIN SELECT RAISE(ABORT, 'extended a sealed SQL row'); END").await?;
    if mutation == SlogMutation::RewritesSqlRow {
        execute(&sql, "UPDATE nanocode_log SET body = body || 'delta'").await?;
    }
    let extension = log.extend(
        SCOPE,
        Extension {
            row: 1,
            seq: 2,
            cut: 0,
            tail: "delta",
        },
    );
    if let Some(write) = extension {
        write.await.map_err(failed)?;
    } else {
        log.append(SCOPE, &[(2, "delta".into())])
            .await
            .map_err(failed)?;
    }
    let rows = log.load(SCOPE).await.map_err(failed)?;
    if rows != [(1, prefix.clone()), (2, "delta".into())] {
        return Err("SQLite did not preserve the original turn row".into());
    }

    let gates = Arc::new(SqlGates::sole(sql.clone()).await.map_err(failed)?);
    let open = || GateCells::new_sync(gates.clone());
    let update = |seq: u64| CellJournalUpdate {
        session_id: SCOPE.into(),
        cell_id: seed,
        seq,
        header: (seq == 0).then(|| CellJournalHeader {
            version: CELL_JOURNAL_VERSION,
            origin_call_id: "origin".into(),
            script: "1".into(),
            tools: Arc::from([]),
            stored: Default::default(),
            started_at_ms: None,
            prelude: false,
            yield_time_ms: 0,
            max_output_tokens: None,
        }),
        entries_from: seq as usize,
        entries: vec![JournalEntry::Result {
            id: seq,
            success: true,
            encoded: if seq == 0 {
                prefix.clone()
            } else {
                format!("{seq:08}")
            },
        }],
        calls: vec![],
        observer_call_id: None,
        observer_yield_ms: None,
        observer_since_ms: None,
        content_returned: 0,
        finished: false,
    };
    let parts = nanocode_turnlog::parted::PartedLog::new(
        Arc::new(nanocode_turnlog::parted::SqlParts::new(sql.clone())),
        std::num::NonZeroU32::MIN,
    );
    if parts
        .extend(
            SCOPE,
            Extension {
                row: 1,
                seq: 2,
                cut: 0,
                tail: "delta",
            },
        )
        .is_some()
    {
        return Err("partitioned SQLite offered a row rewrite".into());
    }
    let mut cells = open();
    cells.save(update(0)).await?;
    execute(&sql, "CREATE TRIGGER keep_journal BEFORE INSERT ON mws_template WHEN instr(NEW.body, CAST('xxxxxxxxxxxxxxxx' AS BLOB)) > 0 BEGIN SELECT RAISE(ABORT, 'rewrote journal prefix'); END").await?;
    for seq in 1..=steps {
        if seq == crash {
            execute(&sql, "CREATE TRIGGER stop_head BEFORE UPDATE ON mws_template BEGIN SELECT RAISE(ABORT, 'crash before journal head'); END").await?;
            if cells.save(update(seq)).await.is_ok() {
                return Err("failed journal publication reported success".into());
            }
            execute(&sql, "DROP TRIGGER stop_head").await?;
            cells = open();
            verify(&cells, seq, &prefix).await?;
        }
        if mutation == SlogMutation::RewritesJournal {
            nanocode_gates::sim::mutate(nanocode_gates::sim::Mutation::CellPrefixRewritten);
        }
        let saved = cells.save(update(seq)).await;
        nanocode_gates::sim::mutate(nanocode_gates::sim::Mutation::None);
        saved?;
    }
    let reader = GateCells::new_sync(gates.clone());
    verify(&reader, steps + 1, &prefix).await?;
    reader.forget(SCOPE, seed).await;
    if !open().load(SCOPE).await?.is_empty() {
        return Err("forgotten journal reappeared".into());
    }
    execute(&sql, "DROP TRIGGER keep_journal").await?;
    execute(&sql, "DELETE FROM mws_template").await?;
    for version in [1, 2] {
        let mut old = vec![version];
        serde_json::to_writer(
            &mut old,
            &serde_json::json!({"cells": { (seed.to_string()): [update(0)] }}),
        )
        .map_err(|error| error.to_string())?;
        let session = Session::new(SCOPE);
        gates.put_cells(&session, &old).await.map_err(failed)?;
        if open().load(SCOPE).await.is_ok()
            || open().save(update(0)).await.is_ok()
            || gates.cells(&session).await.map_err(failed)?.as_ref() != Some(&old)
        {
            return Err(format!("accepted or overwrote a version {version} journal"));
        }
    }
    execute(&sql, "DELETE FROM mws_template").await?;
    open().save(update(0)).await?;
    open().save(update(1)).await?;
    verify(&open(), 2, &prefix).await?;
    execute(&sql, "UPDATE mws_template SET body = replace(CAST(body AS TEXT), 'xxxxxxxxxxxxxxxx', 'yyyyyyyyyyyyyyyy') WHERE instr(body, CAST('xxxxxxxxxxxxxxxx' AS BLOB)) > 0").await?;
    if open().load(SCOPE).await.is_ok() {
        return Err("recovered a corrupt journal".into());
    }
    Ok(())
}

async fn verify(cells: &GateCells, count: u64, prefix: &str) -> Result<(), String> {
    let journals = cells.load(SCOPE).await?;
    let [journal] = journals.as_slice() else {
        return Err("expected one recovered cell".into());
    };
    if journal.script != "1" || journal.origin_call_id != "origin" {
        return Err("journal header changed after reopening".into());
    }
    if journal.entries.len() != count as usize {
        return Err("wrong number of journal entries after reopening".into());
    }
    for (i, entry) in journal.entries.iter().enumerate() {
        let JournalEntry::Result {
            id,
            encoded,
            success: true,
        } = entry
        else {
            return Err("unexpected journal entry".into());
        };
        if *id != i as u64
            || (if i == 0 {
                encoded != prefix
            } else {
                *encoded != format!("{i:08}")
            })
        {
            return Err("journal contents changed after reopening".into());
        }
    }
    Ok(())
}
