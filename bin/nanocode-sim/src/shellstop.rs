use std::{
    io::{self, Write},
    path::Path,
    process::ExitCode,
    sync::Arc,
    time::Duration,
};

use nanocode_home::shell::{self, Shell};
use nanocode_platform::TemporaryFile;
use nanocode_process::ShellSessions;
use nanocode_process_contracts::ExecCommand;

const OWNER: &str = "owner";

async fn start(sessions: &ShellSessions, workdir: &Path, script: &str) -> io::Result<i64> {
    let result = sessions
        .execute(
            ExecCommand::new(
                script.to_owned(),
                None,
                None,
                Some(false),
                false,
                Some(250),
                None,
            )
            .from_caller(OWNER),
            workdir,
        )
        .await;
    result.session_id.ok_or_else(|| {
        io::Error::other(format!(
            "expected a yielded shell session, got exit {:?} and error {:?}",
            result.exit_code, result.error
        ))
    })
}

async fn stop(sessions: &ShellSessions, id: i64, caller: &str, legacy: bool) -> bool {
    let caller = Some(caller.to_owned());
    if legacy {
        sessions.terminate(id, caller).await;
        true
    } else {
        sessions.terminate_with_outcome(id, caller).await
    }
}

async fn check(legacy: bool) -> io::Result<bool> {
    let gate = TemporaryFile::new()?.into_temporary_path();
    std::fs::remove_file(gate.path())?;
    let workdir = std::env::temp_dir();
    let sessions = ShellSessions::with_environment(Arc::new(vec![(
        "SHELL_STOP_GATE".into(),
        gate.path().as_os_str().to_owned(),
    )]))
    .per_caller();

    let ended = start(
        &sessions,
        &workdir,
        "while [[ ! -e \"$SHELL_STOP_GATE\" ]]; do /bin/sleep .01; done; exit 137",
    )
    .await?;
    std::fs::write(gate.path(), [])?;
    sessions.quiet().await;
    if stop(&sessions, ended, OWNER, legacy).await {
        return Ok(false);
    }

    let live = start(&sessions, &workdir, "exec /bin/sleep 60").await?;
    if stop(&sessions, live, "other", legacy).await {
        return Err(io::Error::other("credited a stop by a different caller"));
    }
    let (a, b) = nanocode_sync::future::join(
        stop(&sessions, live, OWNER, legacy),
        stop(&sessions, live, OWNER, legacy),
    )
    .await;
    if a == b || !sessions.running().is_empty() {
        return Err(io::Error::other(
            "expected exactly one stop of the live session",
        ));
    }
    Ok(true)
}

pub fn run(args: &[String]) -> ExitCode {
    let legacy = args
        .windows(2)
        .any(|pair| pair == ["--mutation", "credit_attempt"]);
    let result = (|| {
        shell::choose(Shell::psh("/bin/bash".into(), Vec::new()))
            .map_err(|_| io::Error::other("the command shell is already set"))?;
        let runtime = nanocode_executor::Runtime::new()?;
        runtime
            .block_on(async {
                nanocode_platform::timeout(Duration::from_secs(10), check(legacy)).await
            })
            .map_err(io::Error::other)?
    })();
    match result {
        Ok(true) if !legacy => {
            let _ = writeln!(io::stdout(), "RESULT scenario=shell_stop passed=1 failed=0");
            ExitCode::SUCCESS
        }
        Ok(false) if legacy => {
            let _ = writeln!(io::stdout(), "MUTATION credit_attempt caught by 1 seeds");
            ExitCode::SUCCESS
        }
        Ok(correct) => {
            let error = if correct {
                "the canary did not credit a stop attempt"
            } else {
                "credited a command that exited naturally"
            };
            let _ = writeln!(io::stderr(), "FAIL shell_stop: {error}");
            ExitCode::FAILURE
        }
        Err(error) => {
            let _ = writeln!(io::stderr(), "FAIL shell_stop: {error}");
            ExitCode::FAILURE
        }
    }
}
