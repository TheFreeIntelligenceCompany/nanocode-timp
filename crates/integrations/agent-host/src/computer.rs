use std::sync::Arc;

#[cfg(not(target_family = "wasm"))]
type Shared = Vec<Arc<dyn nanocode_tool_contracts::Tool>>;

#[cfg(not(target_family = "wasm"))]
pub(super) struct Cua {
    tools: nanocode_sync::OnceCell<Option<Shared>>,
    unavailable: std::sync::OnceLock<String>,
}

#[cfg(not(target_family = "wasm"))]
pub(super) type Cell = Option<Arc<Cua>>;

#[cfg(not(target_family = "wasm"))]
pub(super) type Computer = crate::ComputerTools;

#[cfg(not(target_family = "wasm"))]
pub(super) fn cell(explicit: Option<Computer>) -> Arc<Cua> {
    Arc::new(Cua {
        tools: match explicit {
            Some(computer) => nanocode_sync::OnceCell::new_with(Some(Some(shared(&computer)))),
            None => nanocode_sync::OnceCell::new(),
        },
        unavailable: std::sync::OnceLock::new(),
    })
}

#[cfg(not(target_family = "wasm"))]
pub(super) async fn connect(cell: Cell) -> Shared {
    let Some(cua) = cell else {
        return Vec::new();
    };
    cua.tools
        .get_or_init(|| async {
            selected(&cua)
                .await
                .map_err(|error| {
                    let _ = cua.unavailable.set(error.to_string());
                })
                .ok()
        })
        .await
        .clone()
        .unwrap_or_default()
}

#[cfg(all(not(target_family = "wasm"), not(feature = "cua")))]
async fn selected(_: &Cua) -> Result<Shared, &'static str> {
    Err("computer use is not built in (nanocode without its `cua` feature)")
}

#[cfg(all(not(target_family = "wasm"), feature = "cua"))]
async fn selected(cua: &Cua) -> Result<Shared, nanocode_tool_contracts::ToolError> {
    use nanocode_trace::Instrument as _;

    if std::env::var("NANOCODE_CUA").as_deref() == Ok("mcp") {
        return mcp();
    }
    let config = crate::ComputerConfig::detect()?;
    if let Some(missing) = config.unavailable() {
        let _ = cua.unavailable.set(missing);
    }
    let computer = crate::ComputerTools::connect(config)
        .instrument(nanocode_trace::info_span!("agent.host.computer.connect"))
        .await?;
    Ok(shared(&computer))
}

#[cfg(all(not(target_family = "wasm"), feature = "cua"))]
fn mcp() -> Result<Shared, nanocode_tool_contracts::ToolError> {
    let line = std::env::var("NANOCODE_CUA_MCP").map_err(|_| {
        "NANOCODE_CUA=mcp needs NANOCODE_CUA_MCP: the command and arguments that start the MCP server"
    })?;
    let mut words = line.split_whitespace().map(str::to_owned);
    let program = words
        .next()
        .ok_or("NANOCODE_CUA_MCP is empty: set it to the command that starts the MCP server")?;
    let arguments: Vec<String> = words.collect();
    let provider = nanocode_computer::Mcp::new(move || {
        let mut command = nanocode_executor::process::Command::new(&program);
        command.args(&arguments);
        command
    });
    let computer = nanocode_computer::Computer::new(nanocode_computer::Provider::mcp(provider));
    Ok(vec![Arc::new(computer)])
}

#[cfg(not(target_family = "wasm"))]
pub(super) fn unavailable(cell: &Cell) -> Option<String> {
    cell.as_ref()?.unavailable.get().cloned()
}

#[cfg(not(target_family = "wasm"))]
fn shared(computer: &Computer) -> Shared {
    #[cfg(not(feature = "cua"))]
    match *computer {}
    #[cfg(feature = "cua")]
    computer
        .tools()
        .map(|tool| Arc::new(tool) as Arc<dyn nanocode_tool_contracts::Tool>)
        .collect()
}

#[cfg(target_family = "wasm")]
pub(super) type Cell = Option<Arc<Computer>>;

#[cfg(target_family = "wasm")]
pub(super) enum Computer {}

#[cfg(target_family = "wasm")]
pub(super) async fn connect(cell: Cell) -> Vec<Arc<dyn nanocode_tool_contracts::Tool>> {
    cell.map_or_else(Vec::new, |computer| match *computer {})
}

#[cfg(target_family = "wasm")]
pub(super) fn unavailable(cell: &Cell) -> Option<String> {
    cell.as_ref().map(|computer| match **computer {})
}
