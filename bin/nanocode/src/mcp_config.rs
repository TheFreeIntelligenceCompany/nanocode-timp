use std::{collections::BTreeMap, path::Path};

use nanocode::tools::mcp::McpServer;
use serde::Deserialize;
use serde_json::Value;

use crate::host::ModelClients;

pub const FILE: &str = "mcp.json";

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct Config {
    mcp_servers: BTreeMap<String, Value>,
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "lowercase", deny_unknown_fields)]
enum Server {
    Stdio {
        command: String,
        #[serde(default)]
        args: Vec<String>,
        #[serde(default)]
        env: BTreeMap<String, String>,
        cwd: Option<String>,
    },
    Http {
        url: String,
        #[serde(default)]
        headers: BTreeMap<String, String>,
    },
}

pub fn apply(clients: ModelClients, home: &Path) -> Result<ModelClients, String> {
    let path = home.join(FILE);
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(clients),
        Err(error) => return Err(format!("{}: {error}", path.display())),
    };
    let config: Config =
        serde_json::from_str(&text).map_err(|error| format!("{}: {error}", path.display()))?;
    config
        .mcp_servers
        .into_iter()
        .try_fold(clients, |clients, (name, mut entry)| {
            if let Value::Object(fields) = &mut entry
                && !fields.contains_key("type")
            {
                fields.insert("type".to_owned(), Value::from("stdio"));
            }
            let server = serde_json::from_value::<Server>(entry)
                .map_err(|error| format!("{}: server {name}: {error}", path.display()))?;
            Ok(clients.mcp_server(name, server.build()))
        })
}

impl Server {
    fn build(self) -> McpServer {
        match self {
            Self::Stdio {
                command,
                args,
                env,
                cwd,
            } => {
                let server = env.into_iter().fold(
                    McpServer::stdio(command).args(args),
                    |server, (name, value)| server.env(name, value),
                );
                match cwd {
                    Some(cwd) => server.cwd(cwd),
                    None => server,
                }
            }
            Self::Http { url, headers } => headers
                .into_iter()
                .fold(McpServer::http(url), |server, (name, value)| {
                    server.header(name, value)
                }),
        }
    }
}
