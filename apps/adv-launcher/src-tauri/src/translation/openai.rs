//! OpenAI-compatible Chat Completions.
use super::{
    Config, Error, Turn,
    api::{Message, messages},
};
use reqwest::{Client, RequestBuilder, Url};
use serde::Serialize;
use serde_json::Value;

#[derive(Serialize)]
struct Chat<'a> {
    model: &'a str,
    stream: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    stream_options: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning_effort: Option<super::profiles::Effort>,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_completion_tokens: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    prompt_cache_key: Option<&'static str>,
    messages: Vec<Message<'a>>,
}

pub(super) fn request(
    client: &Client,
    url: Url,
    config: &Config,
    prompt: &str,
    context: &[Turn],
    text: &str,
) -> RequestBuilder {
    let body = Chat {
        model: &config.model,
        stream: true,
        stream_options: (!config.skip_usage).then(|| serde_json::json!({"include_usage":true})),
        reasoning_effort: config.effort,
        max_completion_tokens: config.max_tokens,
        prompt_cache_key: (url.host_str() == Some("api.openai.com"))
            .then_some("hitode-translation-v1"),
        messages: messages(Some(prompt), context, text),
    };
    client.post(url).json(&body)
}

pub(super) fn read(value: &Value, text: &mut String) -> Result<bool, Error> {
    let choice = &value["choices"][0];
    let reason = &choice["finish_reason"];
    if reason == "content_filter"
        || ["message", "delta"].iter().any(|&part| {
            choice[part]["refusal"]
                .as_str()
                .is_some_and(|text| !text.is_empty())
        })
    {
        return Err("filtered");
    }
    if reason == "length" {
        return Err("truncated");
    }
    if !reason.is_null() && reason != "stop" {
        return Err("response");
    }
    if let Some(content) = choice["message"]["content"].as_str() {
        text.push_str(content);
        return Ok(true);
    }
    if let Some(delta) = choice["delta"]["content"].as_str() {
        text.push_str(delta);
    }
    Ok(reason == "stop")
}
