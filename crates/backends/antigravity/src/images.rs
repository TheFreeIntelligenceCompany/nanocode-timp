use std::{collections::HashMap, sync::Arc};

use nanocode_agent_core::{
    Result,
    input::{Prompt, PromptInput, UserInput},
};
use nanocode_backend_antigravity_client::{Content, InlineData, Part};
use nanocode_durability::{BlobUrl, agent_store_error};
use nanocode_tool_host::image::ImageHistory;

enum Resolved {
    Inline(InlineData),
    Omit(String),
}

fn file_omission(filename: Option<&str>) -> String {
    match filename {
        Some(name) => {
            format!("[file omitted ({name}): Antigravity requires base64 data URLs for files]")
        }
        None => "[file omitted: Antigravity requires base64 data URLs for files]".to_owned(),
    }
}

fn unsupported_media_omission(mime_type: &str) -> &'static str {
    if mime_type.starts_with("image/") {
        "[image omitted: Antigravity requires base64 data URLs for images]"
    } else {
        "[file omitted: Antigravity requires base64 data URLs for files]"
    }
}

/// Deterministic request text for a prompt or steer.
///
/// Must stay independent of runtime storage configuration so steer matching and
/// durable fold recovery always agree with the request text recorded in history.
pub(crate) fn prompt_text(input: &PromptInput) -> String {
    match input {
        PromptInput::Text(text) => text.clone(),
        PromptInput::Content(items) => {
            let mut texts = Vec::new();
            for item in items {
                match item {
                    UserInput::Text { text } => texts.push(text.clone()),
                    UserInput::Image { image_url, .. } => {
                        if BlobUrl::parse(image_url).is_none()
                            && InlineData::from_data_url(image_url).is_none()
                        {
                            texts.push(
                                "[image omitted: Antigravity requires base64 data URLs for images]"
                                    .to_owned(),
                            );
                        }
                    }
                    UserInput::File {
                        file_data,
                        filename,
                    } => {
                        if BlobUrl::parse(file_data).is_none()
                            && InlineData::from_data_url(file_data).is_none()
                        {
                            texts.push(file_omission(filename.as_deref()));
                        }
                    }
                    UserInput::ImageFile { .. } => texts.push(
                        "[image omitted: Antigravity does not support image file references]"
                            .to_owned(),
                    ),
                    UserInput::LocalImage { path, .. } => texts.push(format!(
                        "[image omitted: local image path {} must be provided as inline data]",
                        path.display()
                    )),
                    UserInput::Audio { .. } => texts.push(
                        "[audio omitted: Antigravity does not support audio content]".to_owned(),
                    ),
                    UserInput::LocalAudio { path } => texts.push(format!(
                        "[audio omitted: local audio path {} is not supported by Antigravity]",
                        path.display()
                    )),
                }
            }
            texts.join("\n")
        }
    }
}

/// Offloads inline base64 images and files in a prompt to the blob store before
/// durable admission. No-op when no blob store is configured or history is inlined.
pub(crate) async fn store_prompt_images(images: &ImageHistory, prompt: &mut Prompt) -> Result<()> {
    if !images.has_blob_store() || images.is_inlined() {
        return Ok(());
    }
    let PromptInput::Content(items) = &mut prompt.instruction else {
        return Ok(());
    };
    for item in items {
        let url = match item {
            UserInput::Image { image_url, .. } => image_url,
            UserInput::File { file_data, .. } => file_data,
            _ => continue,
        };
        if BlobUrl::is_blob_url(url) {
            continue;
        }
        let Some(inline) = InlineData::from_data_url(url) else {
            continue;
        };
        let normalized = format!("data:{};base64,{}", inline.mime_type, inline.data);
        if let Some(blob_url) = images.store(&normalized).await.map_err(agent_store_error)? {
            *url = blob_url;
        }
    }
    Ok(())
}

pub(crate) async fn store_prompt_parts(
    images: &ImageHistory,
    input: &PromptInput,
) -> Result<(String, Vec<Part>)> {
    let text = prompt_text(input);
    let PromptInput::Content(items) = input else {
        return Ok((text, Vec::new()));
    };
    let mut attachments = Vec::new();
    for item in items {
        let url = match item {
            UserInput::Image { image_url, .. } => image_url.as_str(),
            UserInput::File { file_data, .. } => file_data.as_str(),
            _ => continue,
        };
        if let Some(part) = store_media_url(images, url).await? {
            attachments.push(part);
        }
    }
    Ok((text, attachments))
}

async fn store_media_url(images: &ImageHistory, url: &str) -> Result<Option<Part>> {
    if let Some(blob) = BlobUrl::parse(url) {
        if !images.has_blob_store() {
            return Ok(Some(Part::text(format!(
                "image content omitted because no blob store is configured to read {url}"
            ))));
        }
        if images.is_inlined() {
            let inlined = images.inline(url).await.map_err(agent_store_error)?;
            return Ok(Some(
                match inlined.as_deref().and_then(InlineData::from_data_url) {
                    Some(inline) => Part::inline_data(inline.mime_type, inline.data),
                    None => Part::text(unsupported_media_omission(blob.media_type())),
                },
            ));
        }
        return Ok(Some(Part::inline_data(blob.media_type(), url)));
    }
    let Some(inline) = InlineData::from_data_url(url) else {
        return Ok(None);
    };
    let normalized = format!("data:{};base64,{}", inline.mime_type, inline.data);
    if let Some(blob_url) = images.store(&normalized).await.map_err(agent_store_error)? {
        return Ok(Some(Part::inline_data(inline.mime_type, blob_url)));
    }
    Ok(Some(Part::inline_data(inline.mime_type, inline.data)))
}

pub(crate) async fn offload_parts(images: &ImageHistory, parts: &mut [Part]) -> Result<()> {
    if images.is_inlined() {
        let mut cache = HashMap::new();
        for part in parts.iter() {
            resolve_part_blobs(images, part, &mut cache).await?;
        }
        if !cache.is_empty() {
            for part in parts.iter_mut() {
                if part_has_blob(part) {
                    *part = apply_part_blobs(part, &cache);
                }
            }
        }
        return Ok(());
    }
    if !images.has_blob_store() {
        return Ok(());
    }
    for part in parts {
        offload_part(images, part).await?;
    }
    Ok(())
}

async fn offload_part(images: &ImageHistory, part: &mut Part) -> Result<()> {
    if let Some(inline) = part.inline_data.as_mut()
        && !BlobUrl::is_blob_url(&inline.data)
    {
        let data_url = format!("data:{};base64,{}", inline.mime_type, inline.data);
        if let Some(blob_url) = images.store(&data_url).await.map_err(agent_store_error)? {
            inline.data = blob_url;
        }
    }
    if let Some(response) = part.function_response.as_mut() {
        for nested in &mut response.parts {
            if let Some(inline) = nested.inline_data.as_mut()
                && !BlobUrl::is_blob_url(&inline.data)
            {
                let data_url = format!("data:{};base64,{}", inline.mime_type, inline.data);
                if let Some(blob_url) = images.store(&data_url).await.map_err(agent_store_error)? {
                    inline.data = blob_url;
                }
            }
        }
    }
    Ok(())
}

pub(crate) async fn inline_contents(
    images: &ImageHistory,
    contents: Arc<Vec<Content>>,
) -> Result<Arc<Vec<Content>>> {
    if !contents.iter().any(content_has_blob) {
        return Ok(contents);
    }
    let mut cache = HashMap::new();
    for content in contents.iter() {
        resolve_content_blobs(images, content, &mut cache).await?;
    }
    let hydrated = contents
        .iter()
        .map(|content| apply_content_blobs(content, &cache))
        .collect();
    Ok(Arc::new(hydrated))
}

pub(crate) async fn inline_content(images: &ImageHistory, content: &Content) -> Result<Content> {
    if !content_has_blob(content) {
        return Ok(content.clone());
    }
    let mut cache = HashMap::new();
    resolve_content_blobs(images, content, &mut cache).await?;
    Ok(apply_content_blobs(content, &cache))
}

fn content_has_blob(content: &Content) -> bool {
    content.parts.iter().any(part_has_blob)
}

fn part_has_blob(part: &Part) -> bool {
    part.inline_data
        .as_ref()
        .is_some_and(|inline| BlobUrl::is_blob_url(&inline.data))
        || part
            .function_response
            .as_ref()
            .is_some_and(|response| response.parts.iter().any(part_has_blob))
}

async fn resolve_content_blobs(
    images: &ImageHistory,
    content: &Content,
    cache: &mut HashMap<String, Resolved>,
) -> Result<()> {
    for part in content.parts.iter() {
        resolve_part_blobs(images, part, cache).await?;
    }
    Ok(())
}

async fn resolve_part_blobs(
    images: &ImageHistory,
    part: &Part,
    cache: &mut HashMap<String, Resolved>,
) -> Result<()> {
    if let Some(inline) = &part.inline_data
        && BlobUrl::is_blob_url(&inline.data)
    {
        resolve_url(images, &inline.mime_type, &inline.data, cache).await?;
    }
    if let Some(response) = &part.function_response {
        for nested in &response.parts {
            if let Some(inline) = &nested.inline_data
                && BlobUrl::is_blob_url(&inline.data)
            {
                resolve_url(images, &inline.mime_type, &inline.data, cache).await?;
            }
        }
    }
    Ok(())
}

async fn resolve_url(
    images: &ImageHistory,
    mime_type: &str,
    url: &str,
    cache: &mut HashMap<String, Resolved>,
) -> Result<()> {
    if cache.contains_key(url) {
        return Ok(());
    }
    let resolved = if !images.has_blob_store() {
        Resolved::Omit(format!(
            "image content omitted because no blob store is configured to read {url}"
        ))
    } else {
        match images
            .inline(url)
            .await
            .map_err(agent_store_error)?
            .as_deref()
            .and_then(InlineData::from_data_url)
        {
            Some(inline) => Resolved::Inline(inline),
            None => Resolved::Omit(unsupported_media_omission(mime_type).to_owned()),
        }
    };
    cache.insert(url.to_owned(), resolved);
    Ok(())
}

fn apply_content_blobs(content: &Content, cache: &HashMap<String, Resolved>) -> Content {
    if !content_has_blob(content) {
        return content.clone();
    }
    Content {
        role: content.role.clone(),
        parts: Arc::new(
            content
                .parts
                .iter()
                .map(|part| apply_part_blobs(part, cache))
                .collect(),
        ),
    }
}

fn apply_part_blobs(part: &Part, cache: &HashMap<String, Resolved>) -> Part {
    if let Some(inline) = &part.inline_data
        && let Some(resolved) = cache.get(&inline.data)
    {
        return match resolved {
            Resolved::Inline(data) => {
                let mut cloned = part.clone();
                cloned.inline_data = Some(data.clone());
                cloned
            }
            Resolved::Omit(text) => Part::text(text.clone()),
        };
    }
    if let Some(response) = &part.function_response
        && response.parts.iter().any(part_has_blob)
    {
        let mut cloned = part.clone();
        if let Some(response) = cloned.function_response.as_mut() {
            let mut hydrated = Vec::with_capacity(response.parts.len());
            let mut omissions = Vec::new();
            for nested in &response.parts {
                if let Some(inline) = &nested.inline_data
                    && let Some(resolved) = cache.get(&inline.data)
                {
                    match resolved {
                        Resolved::Inline(data) => {
                            let mut part = nested.clone();
                            part.inline_data = Some(data.clone());
                            hydrated.push(part);
                        }
                        Resolved::Omit(note) => omissions.push(note.as_str()),
                    }
                } else {
                    hydrated.push(nested.clone());
                }
            }
            response.parts = hydrated;
            if !omissions.is_empty() {
                append_response_omission(&mut response.response, &omissions.join("\n"));
            }
        }
        return cloned;
    }
    part.clone()
}

fn append_response_omission(response: &mut serde_json::Value, note: &str) {
    let Some(object) = response.as_object_mut() else {
        return;
    };
    let key = if object.contains_key("output") {
        "output"
    } else if object.contains_key("error") {
        "error"
    } else {
        "output"
    };
    match object.get_mut(key) {
        Some(serde_json::Value::String(existing)) if !existing.is_empty() => {
            existing.push('\n');
            existing.push_str(note);
        }
        _ => {
            object.insert(key.to_owned(), serde_json::Value::String(note.to_owned()));
        }
    }
}
