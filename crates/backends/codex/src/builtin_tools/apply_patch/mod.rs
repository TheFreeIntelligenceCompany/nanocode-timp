use std::{
    collections::{BTreeSet, HashMap, HashSet},
    path::{Component, Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
};

use nanocode_process_contracts::FileHost;
use nanocode_tools::ToolDefinition;
use serde_json::json;

use super::{StandardTool, Tool, ToolContext, ToolInput, ToolOutput, ToolResult};

mod parser;
mod seek_sequence;
mod streaming_parser;

use parser::{Hunk, UpdateFileChunk, parse_patch};

static LENIENT_MATCHING: AtomicBool = AtomicBool::new(false);

pub fn set_lenient_matching(enabled: bool) {
    LENIENT_MATCHING.store(enabled, Ordering::Relaxed);
}

fn lenient(context: ToolContext<'_>) -> bool {
    context.tool_settings().lenient_patches || LENIENT_MATCHING.load(Ordering::Relaxed)
}

#[cfg(not(target_family = "wasm"))]
pub(crate) struct ApplyPatchHandler {
    workspace: PathBuf,
}

#[cfg(not(target_family = "wasm"))]
impl ApplyPatchHandler {
    pub(crate) const fn new(workspace: PathBuf) -> Self {
        Self { workspace }
    }
}

#[cfg(not(target_family = "wasm"))]
impl Tool for ApplyPatchHandler {
    fn definition(&self) -> ToolDefinition {
        StandardTool::ApplyPatch.definition()
    }

    fn execute<'life0, 'life1, 'async_trait>(
        &'life0 self,
        input: ToolInput,
        context: ToolContext<'life1>,
    ) -> std::pin::Pin<Box<dyn Future<Output = ToolResult> + Send + 'async_trait>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move {
            let output: ToolResult = {
                let input = patch_input(input)?;
                let workspace = self.workspace.clone();
                let lenient = lenient(context);
                Ok(
                    match nanocode_platform::spawn_blocking(move || {
                        apply_in(&input, &workspace, lenient)
                    })
                    .await
                    {
                        Ok(Ok(output)) => {
                            ToolOutput::text(output).with_structured_result(json!({}))
                        }
                        Ok(Err(error)) => {
                            ToolOutput::error(format!("apply_patch verification failed: {error}"))
                        }
                        Err(error) => {
                            ToolOutput::error(format!("apply_patch task failed: {error}"))
                        }
                    },
                )
            };
            output
        })
    }
}

pub(crate) struct HostApplyPatchHandler {
    workspace: PathBuf,
    files: std::sync::Arc<dyn FileHost>,
}

impl HostApplyPatchHandler {
    pub(crate) const fn new(workspace: PathBuf, files: std::sync::Arc<dyn FileHost>) -> Self {
        Self { workspace, files }
    }

    async fn apply(&self, patch: &str, lenient: bool) -> Result<String, String> {
        let hunks = parse(patch)?;
        validate_unique_targets(&hunks, |path| {
            normalize_path(&resolve(&self.workspace, path))
        })?;
        let mut initial_files = HashMap::new();
        for path in required_files_from_hunks(&hunks) {
            let source = resolve(&self.workspace, &path);
            let contents = self
                .files
                .read(&source)
                .await
                .and_then(|contents| contents.ok_or_else(|| "No such file or directory".into()))
                .map_err(|error| {
                    format!(
                        "Failed to read file to update {}: {error}",
                        source.display()
                    )
                })?;
            initial_files.insert(path, contents);
        }
        let plan = plan_hunks(hunks, &initial_files, lenient, |path| {
            normalize_path(&resolve(&self.workspace, path))
        })?;
        for operation in plan.operations() {
            match operation {
                PatchOperation::Write { path, contents } => {
                    let target = resolve(&self.workspace, path);
                    self.files.write(&target, contents).await.map_err(|error| {
                        format!("Failed to write file {}: {error}", target.display())
                    })?;
                }
                PatchOperation::Delete { path } => {
                    let target = resolve(&self.workspace, path);
                    self.files.remove(&target).await.map_err(|error| {
                        format!("Failed to delete file {}: {error}", target.display())
                    })?;
                }
            }
        }
        Ok(plan.summary().to_owned())
    }
}

impl Tool for HostApplyPatchHandler {
    fn definition(&self) -> ToolDefinition {
        StandardTool::ApplyPatch.definition()
    }

    fn execute<'life0, 'life1, 'async_trait>(
        &'life0 self,
        input: ToolInput,
        context: ToolContext<'life1>,
    ) -> nanocode_tools::ToolCallFuture<'async_trait, ToolResult>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move {
            let output: ToolResult = {
                let input = patch_input(input)?;
                Ok(match self.apply(&input, lenient(context)).await {
                    Ok(output) => ToolOutput::text(output).with_structured_result(json!({})),
                    Err(error) => {
                        ToolOutput::error(format!("apply_patch verification failed: {error}"))
                    }
                })
            };
            output
        })
    }
}

pub(crate) enum Patches {
    Host(std::sync::Arc<dyn FileHost>),
    #[cfg(not(target_family = "wasm"))]
    Local,
}

impl Patches {
    pub(crate) async fn apply(
        &self,
        patch: String,
        directory: PathBuf,
        context: ToolContext<'_>,
    ) -> Result<String, String> {
        let lenient = lenient(context);
        match self {
            Self::Host(files) => {
                HostApplyPatchHandler::new(directory, std::sync::Arc::clone(files))
                    .apply(&patch, lenient)
                    .await
                    .map_err(|error| format!("apply_patch verification failed: {error}"))
            }
            #[cfg(not(target_family = "wasm"))]
            Self::Local => {
                match nanocode_platform::spawn_blocking(move || {
                    apply_in(&patch, &directory, lenient)
                })
                .await
                {
                    Ok(Ok(output)) => Ok(output),
                    Ok(Err(error)) => Err(format!("apply_patch verification failed: {error}")),
                    Err(error) => Err(format!("apply_patch task failed: {error}")),
                }
            }
        }
    }
}

#[derive(serde::Deserialize)]
struct FunctionPatch {
    #[serde(alias = "patch")]
    input: String,
}

fn patch_input(input: ToolInput) -> Result<String, nanocode_tools::ToolInputError> {
    match input {
        ToolInput::Freeform(input) => Ok(input),
        ToolInput::Function(_) | ToolInput::SharedFunction(_) => input
            .decode_json::<FunctionPatch>()
            .map(|arguments| arguments.input),
    }
}

pub(crate) fn heredoc(script: &str) -> Result<Option<(String, Option<String>, String)>, String> {
    let Some((patch, directory, rest, quoted)) = parse_heredoc(script) else {
        return Ok(None);
    };
    if !quoted && patch.contains(['$', '\x60', '\\']) {
        return Err("apply_patch heredoc may require shell expansion; quote the delimiter or use the apply_patch tool with the intended literal patch".to_owned());
    }
    Ok(Some((patch, directory, rest)))
}

fn parse_heredoc(script: &str) -> Option<(String, Option<String>, String, bool)> {
    let script = script.trim_start();
    let (directory, invocation) = match cd_prefix(script) {
        Some((directory, rest)) => (Some(directory), rest),
        None => (None, script),
    };
    let redirect = ["apply_patch", "applypatch"]
        .iter()
        .find_map(|name| invocation.strip_prefix(name))?
        .trim_start_matches([' ', '\t'])
        .strip_prefix("<<")?
        .trim_start_matches([' ', '\t']);
    let (strip_tabs, redirect) = match redirect.strip_prefix('-') {
        Some(rest) => (true, rest.trim_start_matches([' ', '\t'])),
        None => (false, redirect),
    };
    let (header, body) = redirect.split_once('\n')?;
    let delimiter = heredoc_delimiter(header.trim_end_matches([' ', '\t']))?;
    let quoted = header.starts_with(['\'', '"']);
    let mut lines = body.split('\n');
    let mut patch = Vec::new();
    loop {
        let line = lines.next()?;
        let candidate = if strip_tabs {
            line.trim_start_matches('\t')
        } else {
            line
        };
        if candidate == delimiter {
            break;
        }
        patch.push(candidate);
    }
    let rest = lines.collect::<Vec<_>>().join("\n").trim().to_owned();
    if rest.starts_with("&&")
        || rest.starts_with("||")
        || rest.starts_with(';')
        || rest.starts_with('|')
    {
        return None;
    }
    Some((
        patch.join("\n").trim_end_matches('\n').to_owned(),
        directory,
        rest,
        quoted,
    ))
}

fn cd_prefix(script: &str) -> Option<(String, &str)> {
    let argument = script.strip_prefix("cd")?;
    let argument = argument
        .strip_prefix([' ', '\t'])?
        .trim_start_matches([' ', '\t']);
    let (directory, rest) = match argument.chars().next()? {
        '\'' => {
            let (directory, rest) = argument[1..].split_once('\'')?;
            (directory, rest)
        }
        '"' => {
            let (directory, rest) = argument[1..].split_once('"')?;
            (!directory.contains(['$', '\x60', '\\'])).then_some((directory, rest))?
        }
        _ => {
            let end = argument
                .find(|character: char| {
                    character.is_whitespace() || "'\"&|;<>()$\x60\\".contains(character)
                })
                .unwrap_or(argument.len());
            argument.split_at(end)
        }
    };
    let rest = rest
        .trim_start_matches([' ', '\t'])
        .strip_prefix("&&")?
        .trim_start_matches([' ', '\t']);
    (!directory.is_empty()).then(|| (directory.to_owned(), rest))
}

fn heredoc_delimiter(header: &str) -> Option<&str> {
    let delimiter = match header.chars().next()? {
        '\'' => header.strip_prefix('\'')?.strip_suffix('\'')?,
        '"' => header.strip_prefix('"')?.strip_suffix('"')?,
        _ => header,
    };
    (!delimiter.is_empty()
        && !delimiter.contains(|character: char| {
            character.is_whitespace() || "'\"&|;<>()".contains(character)
        }))
    .then_some(delimiter)
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PatchOperation {
    Write { path: PathBuf, contents: String },

    Delete { path: PathBuf },
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PatchPlan {
    operations: Vec<PatchOperation>,
    summary: String,
}

impl PatchPlan {
    #[must_use]
    pub fn operations(&self) -> &[PatchOperation] {
        &self.operations
    }

    #[must_use]
    pub fn summary(&self) -> &str {
        &self.summary
    }
}

pub fn required_files(patch: &str) -> Result<Vec<PathBuf>, String> {
    let hunks = parse(patch)?;
    Ok(required_files_from_hunks(&hunks))
}

fn required_files_from_hunks(hunks: &[Hunk]) -> Vec<PathBuf> {
    let mut produced = HashSet::new();
    let mut required = Vec::new();
    let mut retained = HashSet::new();
    for hunk in hunks {
        match hunk {
            Hunk::AddFile { path, .. } => {
                produced.insert(path.clone());
            }
            Hunk::DeleteFile { path } => {
                produced.remove(path);
            }
            Hunk::UpdateFile {
                path, move_path, ..
            } => {
                if !produced.contains(path) && retained.insert(path.clone()) {
                    required.push(path.clone());
                }
                produced.remove(path);
                produced.insert(move_path.as_ref().unwrap_or(path).clone());
            }
        }
    }
    required
}

pub fn plan(patch: &str, initial_files: &HashMap<PathBuf, String>) -> Result<PatchPlan, String> {
    let hunks = parse(patch)?;
    validate_unique_targets(&hunks, normalize_path)?;
    plan_hunks(
        hunks,
        initial_files,
        LENIENT_MATCHING.load(Ordering::Relaxed),
        normalize_path,
    )
}

fn plan_hunks(
    hunks: Vec<Hunk>,
    initial_files: &HashMap<PathBuf, String>,
    lenient: bool,
    resolve_target: impl Fn(&Path) -> PathBuf,
) -> Result<PatchPlan, String> {
    let mut files = initial_files.clone();
    let mut operations = Vec::new();
    let mut added = Vec::new();
    let mut modified = Vec::new();
    let mut deleted = Vec::<PathBuf>::new();

    for hunk in hunks {
        match hunk {
            Hunk::AddFile { path, contents } => {
                files.insert(path.clone(), contents.clone());
                if let Some(index) = deleted
                    .iter()
                    .position(|deleted| resolve_target(deleted) == resolve_target(&path))
                {
                    deleted.remove(index);
                    operations.retain(|operation| {
                        !matches!(operation, PatchOperation::Delete { path: deleted } if resolve_target(deleted) == resolve_target(&path))
                    });
                    modified.push(path.clone());
                } else {
                    added.push(path.clone());
                }
                operations.push(PatchOperation::Write { path, contents });
            }
            Hunk::DeleteFile { path } => {
                files.remove(&path);
                operations.push(PatchOperation::Delete { path: path.clone() });
                deleted.push(path);
            }
            Hunk::UpdateFile {
                path,
                move_path,
                chunks,
            } => {
                let original = files
                    .get(&path)
                    .ok_or_else(|| format!("Failed to read file to update {}", path.display()))?;
                let updated = apply_chunks(original, &chunks, &path, lenient)?;
                if let Some(destination) = move_path {
                    files.remove(&path);
                    files.insert(destination.clone(), updated.clone());
                    operations.push(PatchOperation::Write {
                        path: destination.clone(),
                        contents: updated,
                    });
                    operations.push(PatchOperation::Delete { path });
                    modified.push(destination);
                } else {
                    files.insert(path.clone(), updated.clone());
                    operations.push(PatchOperation::Write {
                        path: path.clone(),
                        contents: updated,
                    });
                    modified.push(path);
                }
            }
        }
    }

    let mut summary = String::from("Success. Updated the following files:\n");
    for path in &added {
        push_summary_line(&mut summary, 'A', path);
    }
    for path in &modified {
        push_summary_line(&mut summary, 'M', path);
    }
    for path in &deleted {
        push_summary_line(&mut summary, 'D', path);
    }
    Ok(PatchPlan {
        operations,
        summary,
    })
}

#[derive(Debug, PartialEq)]
struct ApplyPatchArgs {
    patch: String,
    hunks: Vec<Hunk>,
    workdir: Option<String>,
    environment_id: Option<String>,
}

#[cfg(not(target_family = "wasm"))]
pub fn apply(patch: &str, workspace: &Path) -> Result<String, String> {
    apply_in(patch, workspace, LENIENT_MATCHING.load(Ordering::Relaxed))
}

#[cfg(not(target_family = "wasm"))]
fn apply_in(patch: &str, workspace: &Path, lenient: bool) -> Result<String, String> {
    let hunks = parse(patch)?;
    validate_unique_targets(&hunks, |path| normalize_path(&resolve(workspace, path)))?;

    let mut initial_files = HashMap::new();
    for path in required_files_from_hunks(&hunks) {
        let source = resolve(workspace, &path);
        let contents = std::fs::read_to_string(&source).map_err(|error| {
            format!(
                "Failed to read file to update {}: {error}",
                source.display()
            )
        })?;
        initial_files.insert(path, contents);
    }
    let plan = plan_hunks(hunks, &initial_files, lenient, |path| {
        normalize_path(&resolve(workspace, path))
    })?;
    for operation in plan.operations() {
        match operation {
            PatchOperation::Write { path, contents } => {
                write_file(&resolve(workspace, path), contents.as_bytes())?;
            }
            PatchOperation::Delete { path } => {
                let target = resolve(workspace, path);
                std::fs::remove_file(&target).map_err(|error| {
                    format!("Failed to delete file {}: {error}", target.display())
                })?;
            }
        }
    }
    Ok(plan.summary().to_owned())
}

pub(crate) fn touched_paths(input: &serde_json::Value) -> Vec<String> {
    let patch = match input {
        serde_json::Value::String(patch) => patch.as_str(),
        serde_json::Value::Object(object) => match object
            .get("input")
            .or_else(|| object.get("patch"))
            .and_then(serde_json::Value::as_str)
        {
            Some(patch) => patch,
            None => return Vec::new(),
        },
        _ => return Vec::new(),
    };
    let Ok(hunks) = parse(patch) else {
        return Vec::new();
    };
    hunks
        .into_iter()
        .flat_map(|hunk| match hunk {
            Hunk::AddFile { path, .. } | Hunk::DeleteFile { path } => vec![path],
            Hunk::UpdateFile {
                path, move_path, ..
            } => std::iter::once(path).chain(move_path).collect(),
        })
        .map(|path| path.to_string_lossy().into_owned())
        .collect()
}

fn parse(patch: &str) -> Result<Vec<Hunk>, String> {
    let ApplyPatchArgs {
        hunks,
        patch: _,
        workdir: _,
        environment_id: _,
    } = parse_patch(patch).map_err(|error| error.to_string())?;
    if hunks.is_empty() {
        return Err("No files were modified.".to_owned());
    }
    Ok(hunks.into_iter().map(normalize_hunk_paths).collect())
}

fn validate_unique_targets(
    hunks: &[Hunk],
    mut resolve: impl FnMut(&Path) -> PathBuf,
) -> Result<(), String> {
    let mut targets = HashSet::new();
    let mut deleted = HashSet::new();
    for hunk in hunks {
        let (source, destination) = match hunk {
            Hunk::AddFile { path, .. } | Hunk::DeleteFile { path } => (path, None),
            Hunk::UpdateFile {
                path, move_path, ..
            } => (path, move_path.as_deref()),
        };

        if let Hunk::AddFile { .. } = hunk
            && deleted.remove(&resolve(source))
        {
            continue;
        }
        for path in std::iter::once(source.as_path()).chain(destination) {
            let target = resolve(path);
            if matches!(hunk, Hunk::DeleteFile { .. }) {
                deleted.insert(target.clone());
            }
            if !targets.insert(target.clone()) {
                return Err(format!("multiple operations target {}", target.display()));
            }
        }
    }
    Ok(())
}

fn normalize_hunk_paths(hunk: Hunk) -> Hunk {
    match hunk {
        Hunk::AddFile { path, contents } => Hunk::AddFile {
            path: normalize_path(&path),
            contents,
        },
        Hunk::DeleteFile { path } => Hunk::DeleteFile {
            path: normalize_path(&path),
        },
        Hunk::UpdateFile {
            path,
            move_path,
            chunks,
        } => Hunk::UpdateFile {
            path: normalize_path(&path),
            move_path: move_path.map(|path| normalize_path(&path)),
            chunks,
        },
    }
}

fn normalize_path(path: &Path) -> PathBuf {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir
                if matches!(
                    normalized.components().next_back(),
                    Some(Component::Normal(_))
                ) =>
            {
                normalized.pop();
            }
            Component::ParentDir if normalized.has_root() => {}
            Component::ParentDir => normalized.push(component.as_os_str()),
            Component::Prefix(_) | Component::RootDir | Component::Normal(_) => {
                normalized.push(component.as_os_str());
            }
        }
    }
    normalized
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum LineEnding {
    Lf,
    CrLf,
    Cr,
}

impl LineEnding {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Lf => "\n",
            Self::CrLf => "\r\n",
            Self::Cr => "\r",
        }
    }
}

fn split_lines_with_endings(text: &str) -> (Vec<String>, Vec<Option<LineEnding>>, LineEnding) {
    let mut lines = Vec::new();
    let mut endings = Vec::new();
    let bytes = text.as_bytes();
    let mut lf = 0usize;
    let mut crlf = 0usize;
    let mut cr = 0usize;
    let mut start = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'\r' => {
                lines.push(text[start..i].to_owned());
                if i + 1 < bytes.len() && bytes[i + 1] == b'\n' {
                    endings.push(Some(LineEnding::CrLf));
                    crlf += 1;
                    i += 2;
                } else {
                    endings.push(Some(LineEnding::Cr));
                    cr += 1;
                    i += 1;
                }
                start = i;
            }
            b'\n' => {
                lines.push(text[start..i].to_owned());
                endings.push(Some(LineEnding::Lf));
                lf += 1;
                i += 1;
                start = i;
            }
            _ => {
                i += 1;
            }
        }
    }
    if start < text.len() {
        lines.push(text[start..].to_owned());
        endings.push(None);
    }
    let preferred = if crlf > lf && crlf >= cr {
        LineEnding::CrLf
    } else if cr > lf && cr > crlf {
        LineEnding::Cr
    } else {
        LineEnding::Lf
    };
    (lines, endings, preferred)
}

const DIAGNOSTIC_CONTEXT_LINES: usize = 8;
const DIAGNOSTIC_EXCERPT_MAX_CHARS: usize = 600;

fn apply_chunks(
    original: &str,
    chunks: &[UpdateFileChunk],
    path: &Path,
    lenient: bool,
) -> Result<String, String> {
    let (has_bom, body) = match original.strip_prefix('\u{FEFF}') {
        Some(stripped) => (true, stripped),
        None => (false, original),
    };
    let trailing_newline = body.ends_with('\n') || body.ends_with('\r');
    let (mut original_lines, mut line_endings, preferred_ending) = split_lines_with_endings(body);

    let mut lenient_error = None;
    let mut replacements = Vec::new();
    let mut line_index = 0;
    for chunk in chunks {
        if let Some(context) = &chunk.change_context {
            let context = [context.clone()];
            let error = || {
                format!(
                    "Failed to find context '{}' in {}",
                    context[0],
                    path.display()
                )
            };
            let found =
                match seek_sequence::seek_sequence(&original_lines, &context, line_index, false) {
                    Some(found) => found,
                    None if lenient => {
                        let found = seek_lenient(&original_lines, &context, line_index, false)
                            .ok_or_else(error)?;
                        lenient_error.get_or_insert_with(error);
                        found
                    }
                    None => return Err(error()),
                };
            line_index = found + 1;
        }

        if chunk.old_lines.is_empty() {
            replacements.push((original_lines.len(), 0, chunk.new_lines.clone()));
            continue;
        }

        let error = || format_missing_lines_error(path, &chunk.old_lines, &original_lines);
        let (found, old_lines, new_lines) = match locate(
            &original_lines,
            chunk,
            line_index,
            seek_sequence::seek_sequence,
        ) {
            Some(located) => located,
            None if lenient => {
                let located =
                    locate(&original_lines, chunk, line_index, seek_lenient).ok_or_else(error)?;
                lenient_error.get_or_insert_with(error);
                located
            }
            None => return Err(error()),
        };
        replacements.push((found, old_lines.len(), new_lines.to_vec()));
        line_index = found + old_lines.len();
    }

    replacements.sort_by_key(|(start, _, _)| *start);
    if let Some(error) = lenient_error
        && replacements
            .windows(2)
            .any(|pair| pair[0].0 + pair[0].1 > pair[1].0)
    {
        return Err(error);
    }
    for (start, old_len, new_lines) in replacements.into_iter().rev() {
        let inserted_endings = vec![Some(preferred_ending); new_lines.len()];
        original_lines.splice(start..start + old_len, new_lines);
        line_endings.splice(start..start + old_len, inserted_endings);
    }
    let mut rendered = String::with_capacity(original.len());
    if has_bom {
        rendered.push('\u{FEFF}');
    }
    let last = original_lines.len().saturating_sub(1);
    for (index, (line, ending)) in original_lines.into_iter().zip(line_endings).enumerate() {
        rendered.push_str(&line);
        if index < last || trailing_newline {
            rendered.push_str(ending.unwrap_or(preferred_ending).as_str());
        }
    }
    Ok(rendered)
}

fn format_missing_lines_error(
    path: &Path,
    old_lines: &[String],
    original_lines: &[String],
) -> String {
    let mut message = format!(
        "Failed to find expected lines in {}:\n{}",
        path.display(),
        old_lines.join("\n")
    );
    if let Some(hint) = closest_region_hint(original_lines, old_lines) {
        message.push_str("\n\n");
        message.push_str(&hint);
    }
    message
}

fn line_tokens(line: &str) -> BTreeSet<&str> {
    let mut tokens: BTreeSet<&str> = line
        .split(|character: char| !character.is_alphanumeric() && character != '_')
        .filter(|token| !token.is_empty())
        .collect();
    if tokens.is_empty() {
        tokens.extend(line.split_whitespace());
    }
    tokens
}

fn closest_region_hint(original_lines: &[String], old_lines: &[String]) -> Option<String> {
    if original_lines.is_empty() {
        return None;
    }
    let target_tokens = old_lines
        .iter()
        .map(|line| line_tokens(line))
        .find(|tokens| !tokens.is_empty())?;
    let mut best_index = 0;
    let mut best_score = 0;
    for (index, line) in original_lines.iter().enumerate() {
        let candidate = line_tokens(line);
        let score = target_tokens.intersection(&candidate).count();
        if score > best_score {
            best_score = score;
            best_index = index;
        }
    }
    if best_score == 0 {
        return None;
    }
    let end = (best_index.saturating_sub(3) + DIAGNOSTIC_CONTEXT_LINES).min(original_lines.len());
    let start = end.saturating_sub(DIAGNOSTIC_CONTEXT_LINES);
    let mut excerpt = format!("Closest matching lines (around line {}):", best_index + 1);
    for (offset, line) in original_lines[start..end].iter().enumerate() {
        let line_no = start + offset + 1;
        let _ = std::fmt::Write::write_fmt(&mut excerpt, format_args!("\n{line_no}: {line}"));
    }
    Some(truncate_chars(excerpt, DIAGNOSTIC_EXCERPT_MAX_CHARS))
}

fn truncate_chars(mut text: String, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text;
    }
    let keep = max_chars.saturating_sub(3);
    if let Some((cutoff, _)) = text.char_indices().nth(keep) {
        text.truncate(cutoff);
        if max_chars >= 3 {
            text.push_str("...");
        }
    }
    text
}

#[doc(hidden)]
pub fn check_patch_parity_for_sim() -> Result<(), String> {
    let crlf_patch = "*** Begin Patch\n*** Update File: a.txt\n@@\n-two\n+TWO\n*** End Patch";
    let parsed = parser::parse_patch(crlf_patch).map_err(|error| error.to_string())?;
    let Hunk::UpdateFile { chunks, .. } = &parsed.hunks[0] else {
        return Err("expected update hunk".to_owned());
    };
    let crlf = apply_chunks("one\r\ntwo\r\nthree\r\n", chunks, Path::new("a.txt"), false)?;
    if crlf != "one\r\nTWO\r\nthree\r\n" {
        return Err(format!("CRLF corrupted: {crlf:?}"));
    }
    let cr = apply_chunks("one\rtwo\rthree\r", chunks, Path::new("a.txt"), false)?;
    if cr != "one\rTWO\rthree\r" {
        return Err(format!("CR corrupted: {cr:?}"));
    }
    let compound = "apply_patch <<'EOF'\n*** Begin Patch\n*** End Patch\nEOF\n&& pytest";
    if heredoc(compound)?.is_some() {
        return Err("heredoc split compound && command".to_owned());
    }
    let tab_heredoc = "apply_patch <<-'EOF'\n\t*** Begin Patch\n\t*** End Patch\n\tEOF\n";
    let Some((body, _, rest)) = heredoc(tab_heredoc)? else {
        return Err("tab-stripped <<- heredoc not recognized".to_owned());
    };
    if !body.contains("*** Begin Patch") || !rest.is_empty() {
        return Err(format!(
            "unexpected tab-stripped heredoc: body={body:?} rest={rest:?}"
        ));
    }
    Ok(())
}

type Seek = fn(&[String], &[String], usize, bool) -> Option<usize>;

fn locate<'a>(
    lines: &[String],
    chunk: &'a UpdateFileChunk,
    start: usize,
    seek: Seek,
) -> Option<(usize, &'a [String], &'a [String])> {
    let old_lines = chunk.old_lines.as_slice();
    let new_lines = chunk.new_lines.as_slice();
    if let Some(found) = seek(lines, old_lines, start, chunk.is_end_of_file) {
        return Some((found, old_lines, new_lines));
    }
    if !old_lines.last().is_some_and(String::is_empty) {
        return None;
    }
    let old_lines = &old_lines[..old_lines.len() - 1];
    let new_lines = match new_lines.split_last() {
        Some((last, rest)) if last.is_empty() => rest,
        _ => new_lines,
    };
    seek(lines, old_lines, start, chunk.is_end_of_file).map(|found| (found, old_lines, new_lines))
}

fn seek_lenient(lines: &[String], pattern: &[String], start: usize, eof: bool) -> Option<usize> {
    seek_sequence::seek_sequence(lines, pattern, 0, eof)
        .or_else(|| seek_sequence::seek_whitespace(lines, pattern, start, eof))
        .or_else(|| seek_sequence::seek_whitespace(lines, pattern, 0, eof))
}

fn resolve(workspace: &Path, path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_owned()
    } else {
        workspace.join(path)
    }
}

#[cfg(not(target_family = "wasm"))]
fn write_file(path: &Path, contents: &[u8]) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|error| {
            format!(
                "Failed to create parent directories for {}: {error}",
                path.display()
            )
        })?;
    }
    std::fs::write(path, contents)
        .map_err(|error| format!("Failed to write file {}: {error}", path.display()))
}

fn push_summary_line(summary: &mut String, operation: char, path: &Path) {
    summary.push(operation);
    summary.push(' ');
    summary.push_str(&path.to_string_lossy());
    summary.push('\n');
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn apply_chunks_preserves_utf8_bom_on_line_one_edits() {
        let patch = "*** Begin Patch\n*** Update File: bom.txt\n@@\n-first\n+FIRST\n*** End Patch";
        let parsed = parser::parse_patch(patch).expect("patch parses");
        let Hunk::UpdateFile { chunks, .. } = &parsed.hunks[0] else {
            panic!("expected update hunk");
        };
        let lf = apply_chunks(
            "\u{FEFF}first\nsecond\n",
            chunks,
            Path::new("bom.txt"),
            false,
        )
        .expect("LF BOM patch succeeds");
        assert_eq!(lf, "\u{FEFF}FIRST\nsecond\n");

        let crlf = apply_chunks(
            "\u{FEFF}first\r\nsecond\r\n",
            chunks,
            Path::new("bom.txt"),
            false,
        )
        .expect("CRLF BOM patch succeeds");
        assert_eq!(crlf, "\u{FEFF}FIRST\r\nsecond\r\n");
    }

    #[test]
    fn apply_chunks_mismatch_includes_bounded_closest_region_hint() {
        let patch = "*** Begin Patch\n*** Update File: sample.rs\n@@\n-fn process_order(user_id: u64, total: u64) {\n+fn process_order(user_id: u64, total: u64) -> bool {\n*** End Patch";
        let parsed = parser::parse_patch(patch).expect("patch parses");
        let Hunk::UpdateFile { chunks, .. } = &parsed.hunks[0] else {
            panic!("expected update hunk");
        };
        let mut lines: Vec<String> = (1..=12).map(|n| format!("let filler_{n} = {n};")).collect();
        lines[7] = "fn process_order(user_id: u64, amount: u64) {".to_owned();
        let original = format!("{}\n", lines.join("\n"));

        let err = apply_chunks(&original, chunks, Path::new("sample.rs"), false)
            .expect_err("mismatch should fail");
        let expected_prefix = "Failed to find expected lines in sample.rs:\nfn process_order(user_id: u64, total: u64) {";
        assert!(err.starts_with(expected_prefix), "unexpected error: {err}");
        let hint = err
            .strip_prefix(expected_prefix)
            .and_then(|rest| rest.strip_prefix("\n\n"))
            .expect("diagnostic hint appended");
        assert!(hint.contains("8: fn process_order(user_id: u64, amount: u64) {"));
        assert!(hint.chars().count() <= DIAGNOSTIC_EXCERPT_MAX_CHARS);
        let excerpt_lines = hint.lines().skip(1).count();
        assert!(excerpt_lines <= DIAGNOSTIC_CONTEXT_LINES);
    }

    #[test]
    fn apply_chunks_mismatch_hint_truncates_long_lines_to_600_chars() {
        let patch = "*** Begin Patch\n*** Update File: wide.txt\n@@\n-target_token mismatch_value\n+target_token fixed\n*** End Patch";
        let parsed = parser::parse_patch(patch).expect("patch parses");
        let Hunk::UpdateFile { chunks, .. } = &parsed.hunks[0] else {
            panic!("expected update hunk");
        };
        let wide_line = format!("target_token {}", "x".repeat(250));
        let original = (0..10)
            .map(|_| wide_line.as_str())
            .collect::<Vec<_>>()
            .join("\n");

        let err = apply_chunks(&original, chunks, Path::new("wide.txt"), false)
            .expect_err("mismatch should fail");
        let expected_prefix =
            "Failed to find expected lines in wide.txt:\ntarget_token mismatch_value";
        let hint = err
            .strip_prefix(expected_prefix)
            .and_then(|rest| rest.strip_prefix("\n\n"))
            .expect("diagnostic hint appended");
        assert!(hint.chars().count() <= DIAGNOSTIC_EXCERPT_MAX_CHARS);
        assert!(hint.ends_with("..."));
    }
}
