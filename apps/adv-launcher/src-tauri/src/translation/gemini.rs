//! Gemini GenerateContent with server-sent events.
use super::{Config, Error, Turn};
use reqwest::{Client, RequestBuilder, Url};
use serde::Serialize;
use serde_json::Value;

pub(super) fn endpoint(mut url: Url, model: &str) -> Result<Url, Error> {
    let model = model.strip_prefix("models/").unwrap_or(model);
    if model.is_empty() || model.contains(['/', '\\', '?', '#', ':']) {
        return Err("model");
    }
    let path = url.path().trim_end_matches('/');
    let action = format!("{model}:streamGenerateContent");
    if path.ends_with(":streamGenerateContent") {
        if !path.ends_with(&format!("/models/{action}")) {
            return Err("model");
        }
    } else {
        let add_models = !path.ends_with("/models");
        let mut segments = url.path_segments_mut().map_err(|_| "address")?;
        segments.pop_if_empty();
        if add_models {
            segments.push("models");
        }
        segments.push(&action);
    }
    url.set_query(Some("alt=sse"));
    Ok(url)
}

#[derive(Serialize)]
struct Part<'a> {
    text: &'a str,
}

#[derive(Serialize)]
struct Content<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    role: Option<&'static str>,
    parts: [Part<'a>; 1],
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Generate<'a> {
    system_instruction: Content<'a>,
    contents: Vec<Content<'a>>,
}

pub(super) fn request(
    client: &Client,
    url: Url,
    config: &Config,
    prompt: &str,
    context: &[Turn],
    text: &str,
) -> RequestBuilder {
    let content = |role, text| Content {
        role,
        parts: [Part { text }],
    };
    let mut contents = Vec::with_capacity(2 * context.len() + 1);
    for (input, output) in context {
        contents.push(content(Some("user"), input.as_ref()));
        contents.push(content(Some("model"), output.as_ref()));
    }
    contents.push(content(Some("user"), text));
    let mut request = client.post(url).json(&Generate {
        system_instruction: content(None, prompt),
        contents,
    });
    if let Some(key) = &config.api_key {
        request = request.header("x-goog-api-key", key);
    }
    request
}

pub(super) fn read(value: &Value, text: &mut String) -> Result<bool, Error> {
    let candidate = &value["candidates"][0];
    let reason = &candidate["finishReason"];
    if !value["promptFeedback"]["blockReason"].is_null() || (!reason.is_null() && reason != "STOP")
    {
        return Err("response");
    }
    if let Some(parts) = candidate["content"]["parts"].as_array() {
        for part in parts {
            if part["thought"] != true
                && let Some(delta) = part["text"].as_str()
            {
                text.push_str(delta);
            }
        }
    }
    Ok(reason == "STOP")
}
