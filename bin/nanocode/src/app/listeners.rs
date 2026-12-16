use std::{
    io,
    path::{Path, PathBuf},
    time::Duration,
};

use nanocode::{Nanocode, RunnerServer, RunnerServerConfig, code_mode::attachment::RemoteMode};
use nanocode_sync::mpsc::{UnboundedSender, unbounded_channel};
use nanocode_tui::transcript::NoticeLevel;
use serde::{Deserialize, Serialize};

use super::AppEvent;
use crate::host::Result;

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Listener {
    address: String,
    token: String,
    replace: bool,
    call_timeout: Option<Duration>,
}

impl Listener {
    fn of(server: &RunnerServer) -> Self {
        Self {
            address: server.address().to_owned(),
            token: server.token().to_owned(),
            replace: server.mode() == RemoteMode::Replace,
            call_timeout: server.call_timeout(),
        }
    }

    fn config(&self, session: &str) -> RunnerServerConfig {
        let mut config = RunnerServerConfig::listen(self.address.clone())
            .token(self.token.clone())
            .session(session);
        if self.replace {
            config = config.replace();
        }
        if let Some(timeout) = self.call_timeout {
            config = config.call_timeout(timeout);
        }
        config
    }
}

pub(crate) fn of_session(servers: &[RunnerServer], session: &str) -> Vec<Listener> {
    servers
        .iter()
        .filter(|server| server.session() == Some(session))
        .map(Listener::of)
        .collect()
}

pub(crate) fn path(home: &Path, session: &str) -> PathBuf {
    home.join("sessions").join(format!("{session}.listeners"))
}

pub(crate) fn writer(tx: UnboundedSender<AppEvent>) -> UnboundedSender<(PathBuf, Vec<Listener>)> {
    let (writes, mut pending) = unbounded_channel::<(PathBuf, Vec<Listener>)>();
    nanocode_platform::spawn_task(async move {
        while let Some((path, listeners)) = pending.recv().await {
            if let Err(error) = save(&path, &listeners).await
                && tx
                    .send(AppEvent::Notice(
                        NoticeLevel::Error,
                        format!(
                            "could not save runner listeners to {}: {error}",
                            path.display()
                        ),
                    ))
                    .is_err()
            {
                break;
            }
        }
    });
    writes
}

async fn save(path: &Path, listeners: &[Listener]) -> Result<()> {
    use nanocode_io::AsyncWriteExt;
    if listeners.is_empty() {
        return match nanocode_executor::fs::remove_file(path).await {
            Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error.into()),
            _ => Ok(()),
        };
    }
    let bytes = serde_json::to_vec(listeners)?;
    let mut options = nanocode_executor::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    options.mode(0o600);
    let mut file = options.open(path).await?;
    file.write_all(&bytes).await?;
    file.sync_all().await?;
    Ok(())
}

pub(crate) async fn restore(runtime: Nanocode, home: PathBuf, session: String) -> AppEvent {
    let path = path(&home, &session);
    let saved = match nanocode_executor::fs::read(&path).await {
        Ok(bytes) => {
            serde_json::from_slice::<Vec<Listener>>(&bytes).map_err(|error| error.to_string())
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(error) => Err(error.to_string()),
    };
    let saved = match saved {
        Ok(saved) => saved,
        Err(error) => {
            return AppEvent::ListenersRestored {
                session,
                saved: Vec::new(),
                opened: Vec::new(),
                failures: vec![format!("could not read {}: {error}", path.display())],
            };
        }
    };
    let mut opened = Vec::new();
    let mut failures = Vec::new();
    for listener in &saved {
        if runtime
            .runner_servers()
            .iter()
            .any(|server| server.address() == listener.address)
        {
            continue;
        }
        match runtime.listen_for_runners(listener.config(&session)).await {
            Ok(server) => opened.push(server),
            Err(error) => failures.push(format!("{}: {error}", listener.address)),
        }
    }
    AppEvent::ListenersRestored {
        session,
        saved,
        opened,
        failures,
    }
}
