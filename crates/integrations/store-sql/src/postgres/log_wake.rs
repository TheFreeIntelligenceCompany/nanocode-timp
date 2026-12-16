//! The wake half of the partitioned log on Postgres: one LISTEN connection per node on
//! nanocode_log, whose payloads ("scope:head") every commit sends after it lands, in its own
//! unsynced transaction, so a notification arrives only for a committed append. A writer that
//! dies between the two loses that wake, so watchers also re-read on a timer. After every
//! (re)connect the listener calls caught_up first, so watchers re-read what they missed.

use crate::postgres::{PgConnection, PgError, PgOptions};

pub const CHANNEL: &str = "nanocode_log";
pub const MCP_EVENTS_CHANNEL: &str = "nc_events";

/// Splits a nanocode_log payload into its scope and head seq.
#[must_use]
pub fn parse(payload: &str) -> Option<(&str, u64)> {
    let (scope, head) = payload.rsplit_once(':')?;
    Some((scope, head.parse().ok()?))
}

#[must_use]
pub fn parse_mcp_event(payload: &str) -> Option<(u64, &str, &str, &str)> {
    let mut parts = payload.splitn(4, ':');
    let seq = parts.next()?.parse().ok()?;
    let kind = parts.next()?;
    let server = parts.next()?;
    let name = parts.next()?;
    Some((seq, kind, server, name))
}

async fn listen_on(
    channel: &str,
    options: &PgOptions,
    caught_up: &(dyn Fn() + Sync),
    on_payload: &(dyn Fn(&str) + Sync),
) -> PgError {
    let mut connection = match PgConnection::connect(options).await {
        Ok(connection) => connection,
        Err(error) => return error,
    };
    if let Err(error) = connection.listen(channel).await {
        return error;
    }
    caught_up();
    loop {
        match connection.notification().await {
            Ok(notification) => {
                on_payload(&notification.payload);
            }
            Err(error) => return error,
        }
    }
}

pub async fn listen_mcp_events(
    options: &PgOptions,
    caught_up: &(dyn Fn() + Sync),
    notify: &(dyn Fn(u64, &str, &str, &str) + Sync),
) -> PgError {
    listen_on(MCP_EVENTS_CHANNEL, options, caught_up, &|payload| {
        if let Some((seq, kind, server, name)) = parse_mcp_event(payload) {
            notify(seq, kind, server, name);
        }
    })
    .await
}

/// Listens until the connection fails: rings every committed head. Call it in a loop that sleeps
/// between reconnects; each call starts with caught_up().
pub async fn listen(
    options: &PgOptions,
    caught_up: &(dyn Fn() + Sync),
    ring: &(dyn Fn(&str, u64) + Sync),
) -> PgError {
    listen_on(CHANNEL, options, caught_up, &|payload| {
        if let Some((scope, head)) = parse(payload) {
            ring(scope, head);
        }
    })
    .await
}
