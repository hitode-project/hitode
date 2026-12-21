use super::*;
// spec: HOST-OVL-11
#[test]
fn chat_events_survive_arbitrary_network_boundaries() {
    let wire = concat!(
        "\u{feff}data: {\"choices\":[{\"delta\":{\"content\":\"晚\"}}]}\r\r",
        ": keepalive\r\n\r\n",
        "data: {\"choices\":[{\"delta\":{\"role\":\"assistant\",\"content\":null}}]}\r\n\r\n",
        "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"private\"}}]}\n\n",
        "data: {\"choices\":\r\ndata: [{\"delta\":{\"content\":\"风\"}}]}\r\n\r\n",
        "data:{\"choices\":[{\"delta\":{\"content\":\"起了。\"}}]}\n\n",
        "data: [DONE]\n\n"
    );
    for size in 1..=wire.len() {
        let mut stream = Stream::default();
        for bytes in wire.as_bytes().chunks(size) {
            stream.push(bytes).unwrap();
        }
        assert!(stream.finished);
        assert_eq!(stream.text, "晚风起了。");
    }
    let mut stream = Stream::default();
    stream
        .push(b"data: {\"choices\":[{\"delta\":{\"content\":\"A\"}}]}\n\n")
        .unwrap();
    assert_eq!(
        stream.push(b"data: {\"choices\":[{\"delta\":{\"refusal\":\"blocked\"},\"finish_reason\":\"stop\"}]}\n\n"),
        Err("filtered")
    );
    assert!(!stream.finished);
    let mut stream = Stream::default();
    assert_eq!(
        stream.push(b"data: {\"error\":{\"message\":\"private\"}}\n\n"),
        Err("server")
    );
    assert_eq!(stream.push(b"data: broken\n\n"), Err("response"));
}

// spec: HOST-OVL-11
#[test]
fn free_form_targets_survive_a_prompt_without_a_placeholder() {
    let instructions = Instructions {
        target: "Gaeilge".into(),
        ..Default::default()
    };
    let mut config = Config::default();
    assert!(prompt(&config, &instructions).contains("into Gaeilge."));
    config.system_prompt = "Preserve line breaks.".into();
    assert_eq!(
        prompt(&config, &instructions),
        "Translate into Gaeilge.\nPreserve line breaks."
    );
}

// spec: HOST-OVL-11
#[test]
fn each_protocol_keeps_the_prefix_and_uses_only_its_own_auth() {
    let client = client().unwrap();
    let instructions = Instructions {
        target: "zh-CN".into(),
        terms: "空港 = 机场".into(),
        names: "春 = 小春".into(),
    };
    let history = [("空港へ。".into(), "去机场。".into())];
    for (protocol, base, path, auth, key) in [
        (
            Protocol::OpenAI,
            "https://api.openai.com/v1",
            "/v1/chat/completions",
            "authorization",
            "Bearer local",
        ),
        (
            Protocol::Gemini,
            "https://generativelanguage.googleapis.com/v1beta",
            "/v1beta/models/sample:streamGenerateContent",
            "x-goog-api-key",
            "local",
        ),
        (
            Protocol::Claude,
            "https://api.anthropic.com/v1",
            "/v1/messages",
            "x-api-key",
            "local",
        ),
    ] {
        let mut config = Config {
            protocol,
            system_prompt: "Translate into {target}.".into(),
            base_url: base.into(),
            model: "sample".into(),
            api_key: Some("local".into()),
            ..Default::default()
        };
        let build = |config: &Config, context: &[Turn], text: &str| {
            let req = request(&client, config, &instructions, context, text)
                .unwrap()
                .build()
                .unwrap();
            let body: Value =
                serde_json::from_slice(req.body().unwrap().as_bytes().unwrap()).unwrap();
            (req, body)
        };
        let (_, first) = build(&config, &[], "空港へ。");
        let (req, next) = build(&config, &history, "春です。");
        assert_eq!(req.url().path(), path);
        assert_eq!(req.headers()[auth], key);
        for header in ["authorization", "x-goog-api-key", "x-api-key"] {
            assert_eq!(req.headers().contains_key(header), auth == header);
        }
        let (instructions, messages) = match protocol {
            Protocol::OpenAI => {
                assert!(first["prompt_cache_key"].is_string());
                assert_eq!(first["prompt_cache_key"], next["prompt_cache_key"]);
                assert_eq!(next["messages"][0]["role"], "system");
                (&next["messages"][0]["content"], "messages")
            }
            Protocol::Gemini => {
                assert_eq!(req.url().query(), Some("alt=sse"));
                assert_eq!(first["systemInstruction"], next["systemInstruction"]);
                assert_eq!(next["contents"][1]["role"], "model");
                assert_eq!(next["contents"][1]["parts"][0]["text"], "去机场。");
                assert_eq!(next["contents"][2]["parts"][0]["text"], "春です。");
                (&next["systemInstruction"]["parts"][0]["text"], "contents")
            }
            Protocol::Claude => {
                assert_eq!(req.headers()["anthropic-version"], "2023-06-01");
                assert_eq!(first["system"], next["system"]);
                assert_eq!(next["cache_control"]["type"], "ephemeral");
                assert!(next["max_tokens"].as_u64().unwrap() > 0);
                (&next["system"], "messages")
            }
        };
        assert!(
            instructions
                .as_str()
                .unwrap()
                .starts_with("Translate into Simplified Chinese.\n\nUse these terms")
        );
        assert!(
            instructions
                .as_str()
                .unwrap()
                .ends_with("空港 = 机场\n\nUse these character names\n春 = 小春")
        );
        let turns = next[messages].as_array().unwrap();
        assert_eq!(
            first[messages].as_array().unwrap(),
            &turns[..turns.len() - 2]
        );
        if protocol != Protocol::Gemini {
            assert_eq!(next["stream"], true);
            assert_eq!(turns[turns.len() - 2]["role"], "assistant");
            assert_eq!(turns[turns.len() - 2]["content"], "去机场。");
            assert_eq!(turns.last().unwrap()["content"], "春です。");
        }
        config.base_url = req.url().as_str().into();
        assert_eq!(endpoint(&config).unwrap(), *req.url());
        config.base_url = "http://127.0.0.1:8080/proxy".into();
        let (_, proxy) = build(&config, &history, "春です。");
        assert!(proxy.get("prompt_cache_key").is_none() && proxy.get("cache_control").is_none());
    }
}

// spec: HOST-OVL-11
#[test]
fn only_complete_native_replies_can_enter_the_history() {
    for (protocol, start, end, truncated) in [
        (
            Protocol::Gemini,
            r#"{"candidates":[{"content":{"parts":[{"text":"hidden","thought":true},{"text":"早"},{"text":"安"}]}}]}"#,
            r#"{"candidates":[{"content":{"parts":[{"text":"。"}]},"finishReason":"STOP"}]}"#,
            r#"{"candidates":[{"finishReason":"MAX_TOKENS"}]}"#,
        ),
        (
            Protocol::Claude,
            r#"{"type":"content_block_delta","delta":{"type":"thinking_delta","thinking":"hidden"}}

event: content_block_delta
data: {"type":"content_block_delta","delta":{"type":"text_delta","text":"早安"}}"#,
            r#"{"type":"content_block_delta","delta":{"type":"text_delta","text":"。"}}

data: {"type":"message_delta","delta":{"stop_reason":"end_turn"}}

data: {"type":"message_stop"}"#,
            r#"{"type":"message_delta","delta":{"stop_reason":"max_tokens"}}"#,
        ),
    ] {
        let mut stream = Stream {
            protocol,
            ..Default::default()
        };
        let preview = format!("data: {start}\n\n");
        for byte in preview.as_bytes() {
            assert!(!stream.push(&[*byte]).unwrap());
        }
        assert_eq!(stream.text, "早安");
        assert!(stream.push(format!("data: {end}\n\n").as_bytes()).unwrap());
        assert_eq!(stream.text, "早安。");
        let mut stream = Stream {
            protocol,
            ..Default::default()
        };
        stream.push(preview.as_bytes()).unwrap();
        assert_eq!(
            stream.push(format!("data: {truncated}\n\n").as_bytes()),
            Err("truncated")
        );
        assert!(!stream.finished);
    }
}

// spec: HOST-OVL-11
#[test]
fn single_json_responses_filter_thoughts_and_refusals() {
    for (protocol, reply, refused) in [
        (
            Protocol::OpenAI,
            r#"{"choices":[{"message":{"content":"雪","reasoning_content":"hidden"},"finish_reason":"stop"}]}"#,
            r#"{"choices":[{"message":{"content":"hidden"},"finish_reason":"content_filter"}]}"#,
        ),
        (
            Protocol::Gemini,
            r#"{"candidates":[{"content":{"parts":[{"thought":true,"text":"hidden"},{"text":"雪"}]},"finishReason":"STOP"}]}"#,
            r#"{"promptFeedback":{"blockReason":"SAFETY"}}"#,
        ),
        (
            Protocol::Claude,
            r#"{"type":"message","content":[{"type":"thinking","thinking":"hidden"},{"type":"text","text":"雪"}],"stop_reason":"end_turn"}"#,
            r#"{"type":"message","content":[{"type":"text","text":"hidden"}],"stop_reason":"refusal"}"#,
        ),
    ] {
        let parse = |data: &str| {
            let mut stream = Stream {
                protocol,
                data: data.as_bytes().to_vec(),
                ..Default::default()
            };
            stream.event().map(|()| (stream.finished, stream.text))
        };
        assert_eq!(parse(reply), Ok((true, "雪".into())));
        assert_eq!(parse(refused), Err("filtered"));
        assert_eq!(parse(r#"{"error":{"message":"private"}}"#), Err("server"));
    }
}

// spec: HOST-OVL-11
#[test]
fn prompt_places_each_table_once_without_reinterpreting_entries() {
    let config = Config {
        system_prompt: "{target}: {terms} / {names}".into(),
        ..Default::default()
    };
    let instr = Instructions {
        target: "en".into(),
        terms: "{names}".into(),
        names: "B".into(),
    };
    assert_eq!(prompt(&config, &instr), "English: {names} / B");
}

// spec: HOST-OVL-11
#[test]
fn gateway_settings_follow_each_wire_format() {
    let client = client().unwrap();
    let body = |config: &Config| -> Value {
        let req = request(&client, config, &Instructions::default(), &[], "test")
            .unwrap()
            .build()
            .unwrap();
        serde_json::from_slice(req.body().unwrap().as_bytes().unwrap()).unwrap()
    };
    let mut config = Config {
        base_url: "http://localhost:8080/proxy/v1".into(),
        model: "sample".into(),
        max_tokens: Some(777),
        ..Default::default()
    };
    for protocol in [Protocol::OpenAI, Protocol::Claude, Protocol::Gemini] {
        config.protocol = protocol;
        let data = body(&config);
        let mut full = config.clone();
        full.base_url = endpoint(&config).unwrap().to_string();
        assert_eq!(models_url(&config).unwrap().path(), "/proxy/v1/models");
        assert_eq!(models_url(&config).unwrap(), models_url(&full).unwrap());
        match protocol {
            Protocol::OpenAI => {
                assert_eq!(data["reasoning_effort"], "low");
                assert_eq!(data["max_completion_tokens"], 777);
            }
            Protocol::Claude => {
                assert_eq!(data["output_config"]["effort"], "low");
                assert_eq!(data["max_tokens"], 777);
            }
            Protocol::Gemini => {
                assert_eq!(
                    data["generationConfig"]["thinkingConfig"]["thinkingLevel"],
                    "LOW"
                );
                assert_eq!(data["generationConfig"]["maxOutputTokens"], 777);
                let settings = data["safetySettings"].as_array().unwrap();
                assert_eq!(settings.len(), 4);
                assert!(settings.iter().all(|s| s["threshold"] == "OFF"));
            }
        }
    }
    config.model = "gemini-2.5-flash".into();
    assert_eq!(
        body(&config)["generationConfig"]["thinkingConfig"]["thinkingBudget"],
        128
    );
    config.effort = None;
    assert!(
        body(&config)["generationConfig"]
            .get("thinkingConfig")
            .is_none()
    );
}

// spec: HOST-OVL-11
#[test]
fn model_listing_uses_the_gateway_prefix_and_never_posts_a_prompt() {
    use std::{
        io::{BufRead, BufReader, Write},
        net::TcpListener,
    };
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let mut config = Config {
        base_url: format!("http://{}/bridge/v1", listener.local_addr().unwrap()),
        api_key: Some("local".into()),
        ..Default::default()
    };
    let server = std::thread::spawn(move || {
        for (query, auth, body) in [
            (
                "",
                "authorization: bearer local",
                r#"{"data":[{"id":"chat"}]}"#,
            ),
            (
                "",
                "x-api-key: local",
                r#"{"data":[{"id":"b"}],"has_more":true,"last_id":"b"}"#,
            ),
            (
                "?after_id=b",
                "x-api-key: local",
                r#"{"data":[{"id":"a"}]}"#,
            ),
            (
                "",
                "x-goog-api-key: local",
                r#"{"models":[{"name":"models/embed","supportedGenerationMethods":["embedContent"]}],"nextPageToken":"a+b"}"#,
            ),
            (
                "?pageToken=a%2Bb",
                "x-goog-api-key: local",
                r#"{"models":[{"name":"models/chat"},{"name":"models/chat"}]}"#,
            ),
        ] {
            let mut io = BufReader::new(listener.accept().unwrap().0);
            let mut headers = String::new();
            while !headers.ends_with("\r\n\r\n") {
                assert_ne!(io.read_line(&mut headers).unwrap(), 0);
            }
            assert!(headers.starts_with(&format!("GET /bridge/v1/models{query} ")));
            assert!(headers.to_lowercase().contains(auth));
            write!(
                io.get_mut(),
                "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
        }
    });
    tauri::async_runtime::block_on(async {
        assert_eq!(models(&config).await.unwrap(), ["chat"]);
        config.protocol = Protocol::Claude;
        assert_eq!(models(&config).await.unwrap(), ["a", "b"]);
        config.protocol = Protocol::Gemini;
        assert_eq!(models(&config).await.unwrap(), ["chat"]);
    });
    server.join().unwrap();
}
