//! Anthropic Messages. Only text blocks belong in the subtitle.
use super::{
    Config, Error, Turn,
    api::{Message, messages},
};
use reqwest::{Client, RequestBuilder, Url};
use serde::Serialize;
use serde_json::Value;

#[derive(Serialize)]
struct OutputConfig {
    effort: super::profiles::Effort,
}

#[derive(Serialize)]
struct Messages<'a> {
    model: &'a str,
    max_tokens: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    output_config: Option<OutputConfig>,
    stream: bool,
    system: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    cache_control: Option<CacheControl>,
    messages: Vec<Message<'a>>,
}

#[derive(Serialize)]
struct CacheControl {
    r#type: &'static str,
}

pub(super) fn request(
    client: &Client,
    url: Url,
    config: &Config,
    prompt: &str,
    context: &[Turn],
    text: &str,
) -> RequestBuilder {
    let body = Messages {
        model: &config.model,
        max_tokens: config.max_tokens.unwrap_or(4096),
        output_config: config.effort.map(|effort| OutputConfig { effort }),
        stream: true,
        system: prompt,
        cache_control: (url.host_str() == Some("api.anthropic.com")).then_some(CacheControl {
            r#type: "ephemeral",
        }),
        messages: messages(None, context, text),
    };
    client.post(url).json(&body)
}

fn append(block: &Value, text: &mut String) -> Result<(), Error> {
    if matches!(block["type"].as_str(), Some("text" | "text_delta")) {
        text.push_str(block["text"].as_str().ok_or("response")?);
    }
    Ok(())
}

pub(super) fn read(value: &Value, text: &mut String) -> Result<bool, Error> {
    let kind = value["type"].as_str();
    let reason = if kind == Some("message_delta") {
        &value["delta"]["stop_reason"]
    } else {
        &value["stop_reason"]
    };
    if reason == "refusal" {
        return Err("filtered");
    }
    if reason == "max_tokens" {
        return Err("truncated");
    }
    if !reason.is_null() && !matches!(reason.as_str(), Some("end_turn" | "stop_sequence")) {
        return Err("response");
    }
    match kind {
        Some("content_block_start") => append(&value["content_block"], text)?,
        Some("content_block_delta") => append(&value["delta"], text)?,
        Some("message_stop") => return Ok(true),
        Some("message") => {
            for block in value["content"].as_array().ok_or("response")? {
                append(block, text)?;
            }
            return Ok(!reason.is_null());
        }
        Some("error") => return Err("server"),
        _ => {}
    }
    Ok(false)
}
