use crate::path::resolve_to_cwd;
use nanocode_process_contracts::FileHost;
use serde_json::Value;
use std::path::Path;

pub async fn run(files: &dyn FileHost, cwd: &Path, args: &Value) -> Result<String, String> {
    let raw_path = args
        .get("path")
        .and_then(Value::as_str)
        .ok_or_else(|| "Missing required parameter: path".to_owned())?;
    let content = args
        .get("content")
        .and_then(Value::as_str)
        .ok_or_else(|| "Missing required parameter: content".to_owned())?;
    let absolute_path = resolve_to_cwd(raw_path, cwd);
    files.write(&absolute_path, content).await?;
    Ok(format!("Successfully wrote to {raw_path}"))
}
