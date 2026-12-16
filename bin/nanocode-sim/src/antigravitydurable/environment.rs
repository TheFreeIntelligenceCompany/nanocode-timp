use nanocode_code_mode::{ToolContext, ToolInput};
use nanocode_process_contracts::{
    ExecCommand, ExecCommandResult, ProcessFuture, SessionEnvironment, ShellExecutor, WriteStdin,
};

use super::*;

const CALLING: &str = "calling-session";
const ROOT: &str = "root-session";
const RUN_COMMAND: &str = "run_command";

#[derive(Default)]
struct Recorder(Atom<Vec<Option<SessionEnvironment>>>);

impl ShellExecutor for Recorder {
    fn execute<'a>(
        &'a self,
        command: ExecCommand,
        _workspace: &'a std::path::Path,
    ) -> ProcessFuture<'a, ExecCommandResult> {
        Box::pin(async move {
            self.0.update(|seen| seen.push(command.session.clone()));
            ExecCommandResult {
                error: None,
                chunk_id: None,
                wall_time_seconds: 0.0,
                exit_code: Some(0),
                session_id: None,
                original_token_count: None,
                output: String::new(),
                time_left_seconds: None,
            }
        })
    }

    fn write_stdin(&self, request: WriteStdin) -> ProcessFuture<'_, ExecCommandResult> {
        NoShell.write_stdin(request)
    }

    fn terminate_all(&self) -> ProcessFuture<'_, ()> {
        NoShell.terminate_all()
    }
}

async fn run(shell: Arc<Recorder>) -> Result<(), String> {
    let tools = nanocode::antigravity::host_tools(
        std::env::temp_dir(),
        std::env::temp_dir().join("nanocode-sim-antigravity"),
        Arc::new(NoFiles),
        Arc::clone(&shell) as Arc<dyn ShellExecutor>,
    )
    .map_err(|error| error.to_string())?;
    let tool = tools
        .registered_tools()
        .find(|tool| tool.definition().name() == RUN_COMMAND)
        .ok_or("the hand tools lack run_command")?;
    let input = serde_json::value::to_raw_value(
        &json!({"CommandLine": "true", "toolSummary": "environment", "WaitMsBeforeAsync": 500}),
    )
    .map_err(|error| error.to_string())?;
    let context = ToolContext::new("", CALLING, "environment", &[], usize::MAX)
        .with_root_session_id(Some(ROOT));
    tool.execute(ToolInput::Function(input), context)
        .await
        .map_err(|error| error.to_string())?;
    Ok(())
}

pub(super) fn simulate(seed: u64) -> Vec<String> {
    let clock = Clock::new();
    crate::host::enter(seed, &clock);
    let shell = Arc::new(Recorder::default());
    let (ended, result) = epoch(
        seed,
        &clock,
        "antigravity hand environment",
        run(Arc::clone(&shell)),
    );
    match (ended, result) {
        (Ended::Finished, Some(Ok(()))) => {}
        (Ended::Finished, Some(Err(error))) => return vec![error],
        (ended, _) => return vec![format!("the hand environment run ended {ended:?}")],
    }
    let expected = vec![Some(SessionEnvironment::new(CALLING, ROOT))];
    let seen = shell.0.get();
    match *seen == expected {
        true => Vec::new(),
        false => vec![format!(
            "antigravity_environment_dropped: run_command from session {CALLING} of root {ROOT} on a shared hand reached its shell with {seen:?}, not {expected:?}"
        )],
    }
}
