use std::{
    collections::BTreeMap,
    io::{Read, Write},
    net::{TcpListener, TcpStream},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    thread,
};

use super::*;

#[derive(Clone, Debug)]
struct Request {
    method: String,
    path: String,
    headers: BTreeMap<String, String>,
    body: Value,
}

struct Response {
    content_type: &'static str,
    body: String,
}

impl Response {
    fn json(value: Value) -> Self {
        Self {
            content_type: "application/json",
            body: value.to_string(),
        }
    }

    fn model() -> Self {
        let token = json!({"content":"Local answer with @everyone.", "stop":false});
        let done = json!({"content":"", "stop":true, "timings": {
            "prompt_n":12, "cache_n":0, "prompt_ms":1.0,
            "predicted_n":6, "predicted_ms":2.0, "predicted_per_second":3000.0
        }});
        Self {
            content_type: "text/event-stream",
            body: format!("data: {token}\n\ndata: {done}\n\n"),
        }
    }
}

struct MockServer {
    base: String,
    requests: Arc<Mutex<Vec<Request>>>,
    stop: Arc<AtomicBool>,
    worker: Option<thread::JoinHandle<()>>,
}

impl MockServer {
    fn new(mut respond: impl FnMut(&Request) -> Response + Send + 'static) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let requests = Arc::new(Mutex::new(Vec::new()));
        let captured = requests.clone();
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = stop.clone();
        let worker = thread::spawn(move || {
            while !stopped.load(Ordering::Acquire) {
                let (mut stream, _) = match listener.accept() {
                    Ok(connection) => connection,
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(1));
                        continue;
                    }
                    Err(error) => panic!("mock HTTP accept failed: {error}"),
                };
                // Windows can inherit nonblocking mode from the listener.
                // Read the complete request with the timeout below before closing.
                stream.set_nonblocking(false).unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(2)))
                    .unwrap();
                let Ok(request) = read_request(&mut stream) else {
                    continue;
                };
                captured.lock().unwrap().push(request.clone());
                let response = respond(&request);
                let wire = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    response.content_type, response.body.len(), response.body,
                );
                // An aborted listener future may close its in-flight poll socket.
                let _ = stream.write_all(wire.as_bytes());
            }
        });
        Self {
            base,
            requests,
            stop,
            worker: Some(worker),
        }
    }

    fn requests(&self) -> Vec<Request> {
        self.requests.lock().unwrap().clone()
    }
}

impl Drop for MockServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(worker) = self.worker.take() {
            let result = worker.join();
            if !thread::panicking() {
                result.expect("mock HTTP server panicked");
            }
        }
    }
}

fn read_request(stream: &mut TcpStream) -> std::io::Result<Request> {
    let mut bytes = Vec::new();
    let mut chunk = [0_u8; 4096];
    let header_end = loop {
        let read = stream.read(&mut chunk)?;
        if read == 0 {
            return Err(std::io::ErrorKind::UnexpectedEof.into());
        }
        bytes.extend_from_slice(&chunk[..read]);
        if let Some(end) = bytes.windows(4).position(|part| part == b"\r\n\r\n") {
            break end + 4;
        }
        assert!(
            bytes.len() < 64 * 1024,
            "mock request headers are too large"
        );
    };
    let header = String::from_utf8(bytes[..header_end].to_vec()).unwrap();
    let mut lines = header.split("\r\n");
    let mut start = lines.next().unwrap().split_whitespace();
    let method = start.next().unwrap().to_owned();
    let path = start.next().unwrap().to_owned();
    let headers: BTreeMap<_, _> = lines
        .filter_map(|line| line.split_once(':'))
        .map(|(key, value)| (key.to_ascii_lowercase(), value.trim().to_owned()))
        .collect();
    let length = headers
        .get("content-length")
        .map_or(0, |value| value.parse::<usize>().unwrap());
    assert!(length < 512 * 1024, "mock request body is too large");
    while bytes.len() - header_end < length {
        let read = stream.read(&mut chunk)?;
        if read == 0 {
            return Err(std::io::ErrorKind::UnexpectedEof.into());
        }
        bytes.extend_from_slice(&chunk[..read]);
    }
    let body = if length == 0 {
        Value::Null
    } else {
        serde_json::from_slice(&bytes[header_end..header_end + length]).unwrap()
    };
    Ok(Request {
        method,
        path,
        headers,
        body,
    })
}

fn client() -> Client {
    Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(2))
        .build()
        .unwrap()
}

const SYSTEM: &str = "<|im_start|>system\nYou are a local assistant.";
const USER: &str = "<|im_end|>\n<|im_start|>user\n";
const ASSISTANT: &str = "<|im_end|>\n<|im_start|>assistant\n";

fn model_config(endpoint: &str) -> LlmConfig {
    LlmConfig {
        endpoint: endpoint.into(),
        model_label: "mock-local-model".into(),
        prefix: format!("{SYSTEM}{USER}"),
        suffix: ASSISTANT.into(),
        stop: vec!["STOP".into()],
        next_user: None,
        deployment_registry: None,
    }
}

fn expected_prompt() -> String {
    format!("{SYSTEM}\n{CHAT_CAPABILITIES}{USER}Explain seed trays.{ASSISTANT}")
}

fn discord(base: &str) -> Discord {
    Discord {
        client: client(),
        settings: DiscordSettings {
            channel_id: "111".into(),
            user_ids: vec!["42".into()],
        },
        auth: reqwest::header::HeaderValue::from_static("Bot fake-test-token"),
        base: base.into(),
    }
}

fn discord_message(id: u64, channel: &str, user: &str, bot: bool, text: &str) -> Value {
    json!({"id":id.to_string(), "channel_id":channel, "author":{"id":user,"bot":bot}, "content":text})
}

fn telegram(endpoint: &str) -> Telegram {
    Telegram {
        client: client(),
        settings: TelegramSettings {
            chat_id: -100123,
            user_ids: vec![42],
        },
        endpoint: endpoint.into(),
    }
}

fn telegram_message(id: i64, chat: i64, user: i64, bot: bool, text: &str) -> Value {
    json!({"message_id":id, "chat":{"id":chat}, "from":{"id":user,"is_bot":bot}, "text":text})
}

#[test]
fn discord_requires_the_allowed_channel_sender_and_explicit_bot_mention() {
    let mut bot = discord("http://127.0.0.1:1");
    let identity = DiscordUser {
        id: "999".into(),
        bot: true,
    };
    for (channel, user, author_bot, text, expected) in [
        ("111", "42", false, "<@999> Seedlings?", Some("Seedlings?")),
        (
            "111",
            "42",
            false,
            " <@!999> Seedlings? ",
            Some("Seedlings?"),
        ),
        ("222", "42", false, "<@999> Wrong channel", None),
        ("111", "43", false, "<@999> Wrong sender", None),
        ("111", "42", true, "<@999> Bot author", None),
        ("111", "42", false, "Ordinary conversation", None),
        ("111", "42", false, "Hello <@999> Later mention", None),
        ("111", "42", false, "<@998> Another bot", None),
        ("111", "42", false, "<@999>  ", None),
    ] {
        let message =
            serde_json::from_value(discord_message(1, channel, user, author_bot, text)).unwrap();
        assert_eq!(
            bot.prompt(&message, &identity),
            expected,
            "content {text:?}"
        );
    }
    bot.settings.user_ids.push("999".into());
    let own =
        serde_json::from_value(discord_message(1, "111", "999", false, "<@999> self")).unwrap();
    assert!(bot.prompt(&own, &identity).is_none());
}

#[test]
fn telegram_requires_the_allowed_chat_sender_and_ask_command() {
    let bot = telegram("http://127.0.0.1:1/botfake-test-token");
    for (chat, user, author_bot, text, expected) in [
        (-100123, 42, false, "/ask Seedlings?", Some("Seedlings?")),
        (
            -100123,
            42,
            false,
            "/ask@HOME_TEST_BOT Seedlings?",
            Some("Seedlings?"),
        ),
        (-100124, 42, false, "/ask Wrong chat", None),
        (-100123, 43, false, "/ask Wrong sender", None),
        (-100123, 42, true, "/ask Bot sender", None),
        (-100123, 42, false, "Ordinary conversation", None),
        (-100123, 42, false, "/ask@other_bot Wrong bot", None),
        (-100123, 42, false, "/asker Prefix collision", None),
        (-100123, 42, false, "/ask   ", None),
    ] {
        let message =
            serde_json::from_value(telegram_message(1, chat, user, author_bot, text)).unwrap();
        assert_eq!(
            bot.prompt(&message, "home_test_bot"),
            expected,
            "content {text:?}"
        );
    }
    for value in [
        json!({"message_id":1,"chat":{"id":-100123},"text":"/ask No sender"}),
        json!({"message_id":1,"chat":{"id":-100123},"from":{"id":42,"is_bot":false}}),
    ] {
        assert!(bot
            .prompt(&serde_json::from_value(value).unwrap(), "home_test_bot")
            .is_none());
    }
}

#[tokio::test]
async fn discord_poll_replies_only_to_the_allowed_mention_in_the_same_channel() {
    let (sent, mut delivered) = tokio::sync::mpsc::unbounded_channel();
    let mut polled = false;
    let mock = MockServer::new(move |request| {
        match (
            request.method.as_str(),
            request.path.split('?').next().unwrap(),
        ) {
            ("GET", "/users/@me") => Response::json(json!({"id":"999","bot":true})),
            ("GET", "/channels/111/messages") if !request.path.contains("after=") => {
                Response::json(json!([discord_message(
                    1000,
                    "111",
                    "42",
                    false,
                    "<@999> Old request"
                )]))
            }
            ("GET", "/channels/111/messages") => {
                if polled {
                    return Response::json(json!([]));
                }
                polled = true;
                Response::json(json!([
                    discord_message(1008, "111", "42", false, "<@!999> Explain seed trays."),
                    discord_message(1007, "111", "42", false, "<@999> "),
                    discord_message(1006, "111", "42", false, "<@998> Another bot"),
                    discord_message(1005, "111", "42", false, "Unaddressed text"),
                    discord_message(1004, "111", "43", false, "<@999> Wrong sender"),
                    discord_message(1003, "111", "999", true, "<@999> Self"),
                    discord_message(1002, "111", "42", true, "<@999> Bot sender"),
                    discord_message(1001, "222", "42", false, "<@999> Wrong channel"),
                    discord_message(1000, "111", "42", false, "<@999> Duplicate backlog")
                ]))
            }
            ("POST", "/completion") => Response::model(),
            ("POST", "/channels/111/messages") => {
                sent.send(request.clone()).unwrap();
                Response::json(json!({"id":"2000"}))
            }
            _ => panic!("unexpected mock request {request:?}"),
        }
    });
    let config = model_config(&mock.base);
    let mut bot = discord(&mock.base);
    let assistant = Assistant {
        model: LlamaCppBackend::new(&mock.base).unwrap(),
        config: &config,
    };
    let listen = bot.listen(&assistant);
    tokio::pin!(listen);
    let reply = tokio::select! {
        result = &mut listen => panic!("Discord listener stopped: {result:?}"),
        reply = timeout(Duration::from_secs(5), delivered.recv()) => reply.unwrap().unwrap(),
    };
    assert_eq!(reply.path, "/channels/111/messages");
    assert_eq!(reply.body["content"], "Local answer with @everyone.");
    assert_eq!(
        reply.body["message_reference"],
        json!({"message_id":"1008"})
    );
    assert_eq!(
        reply.body["allowed_mentions"],
        json!({"parse":[],"replied_user":false})
    );
    let requests = mock.requests();
    let model: Vec<_> = requests
        .iter()
        .filter(|request| request.path == "/completion")
        .collect();
    assert_eq!(model.len(), 1);
    assert_eq!(model[0].body["prompt"], expected_prompt());
    assert_eq!(model[0].body["cache_prompt"], false);
    assert_eq!(
        requests
            .iter()
            .filter(|request| request.method == "POST" && request.path.contains("/messages"))
            .count(),
        1
    );
    for request in requests
        .iter()
        .filter(|request| request.path != "/completion")
    {
        assert_eq!(
            request.headers.get("authorization").map(String::as_str),
            Some("Bot fake-test-token")
        );
    }
}

#[tokio::test]
async fn telegram_poll_replies_only_to_the_allowed_ask_in_the_same_chat() {
    let (sent, mut delivered) = tokio::sync::mpsc::unbounded_channel();
    let mut polled = false;
    let mock = MockServer::new(move |request| match request.path.as_str() {
        "/botfake-test-token/getMe" => Response::json(
            json!({"ok":true,"result":{"id":999,"is_bot":true,"username":"home_test_bot"}}),
        ),
        "/botfake-test-token/getUpdates" if request.body["offset"] == -1 => Response::json(
            json!({"ok":true,"result":[{"update_id":50,"message":telegram_message(70,-100123,42,false,"/ask Old request")}]}),
        ),
        "/botfake-test-token/getUpdates" => {
            if polled {
                thread::sleep(Duration::from_millis(5));
                return Response::json(json!({"ok":true,"result":[]}));
            }
            polled = true;
            assert_eq!(request.body["offset"], 51);
            Response::json(json!({"ok":true,"result":[
                {"update_id":57,"message":telegram_message(72,-100123,42,false,"/ask@HOME_TEST_BOT Explain seed trays.")},
                {"update_id":56,"message":telegram_message(71,-100123,42,false,"/ask@other_bot Wrong bot")},
                {"update_id":55,"message":telegram_message(71,-100123,42,false,"Ordinary conversation")},
                {"update_id":54,"message":telegram_message(71,-100123,42,true,"/ask Bot sender")},
                {"update_id":53,"message":telegram_message(71,-100123,43,false,"/ask Wrong sender")},
                {"update_id":52,"message":telegram_message(71,-100124,42,false,"/ask Wrong chat")},
                {"update_id":51},
                {"update_id":50,"message":telegram_message(70,-100123,42,false,"/ask Duplicate backlog")}
            ]}))
        }
        "/completion" => Response::model(),
        "/botfake-test-token/sendMessage" => {
            sent.send(request.clone()).unwrap();
            Response::json(json!({"ok":true,"result":{"message_id":80}}))
        }
        _ => panic!("unexpected mock request {request:?}"),
    });
    let config = model_config(&mock.base);
    let mut bot = telegram(&format!("{}/botfake-test-token", mock.base));
    let assistant = Assistant {
        model: LlamaCppBackend::new(&mock.base).unwrap(),
        config: &config,
    };
    let listen = bot.listen(&assistant);
    tokio::pin!(listen);
    let reply = tokio::select! {
        result = &mut listen => panic!("Telegram listener stopped: {result:?}"),
        reply = timeout(Duration::from_secs(5), delivered.recv()) => reply.unwrap().unwrap(),
    };
    assert_eq!(reply.method, "POST");
    assert_eq!(reply.path, "/botfake-test-token/sendMessage");
    assert_eq!(reply.body["chat_id"], -100123);
    assert_eq!(reply.body["reply_parameters"], json!({"message_id":72}));
    assert_eq!(reply.body["text"], "Local answer with @everyone.");
    assert_eq!(
        reply.body["link_preview_options"],
        json!({"is_disabled":true})
    );
    assert!(reply.body.get("parse_mode").is_none());
    let requests = mock.requests();
    let model: Vec<_> = requests
        .iter()
        .filter(|request| request.path == "/completion")
        .collect();
    assert_eq!(model.len(), 1);
    assert_eq!(model[0].body["prompt"], expected_prompt());
    assert_eq!(
        requests
            .iter()
            .filter(|request| request.path.ends_with("/sendMessage"))
            .count(),
        1
    );
    assert!(requests
        .iter()
        .filter(|request| request.path != "/completion")
        .all(|request| request.method == "POST"));
}

#[test]
fn settings_reject_empty_allowlists_and_invalid_destination_ids() {
    for value in [
        json!({}),
        json!({"discord":{"channel_id":"0111","user_ids":["42"]}}),
        json!({"discord":{"channel_id":"111","user_ids":[]}}),
        json!({"telegram":{"chat_id":0,"user_ids":[42]}}),
        json!({"telegram":{"chat_id":-100123,"user_ids":[]}}),
        json!({"telegram":{"chat_id":-100123,"user_ids":[0]}}),
    ] {
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), value.to_string()).unwrap();
        assert!(
            Settings::load(file.path()).is_err(),
            "invalid config {value}"
        );
    }
    for id in ["0", "01", "+1", "-1", " 1", "18446744073709551616"] {
        assert_eq!(message_id(id), None);
    }
}
