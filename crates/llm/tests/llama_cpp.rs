use std::{io::ErrorKind, time::Duration};

use futures_util::StreamExt;
use home_ai_llm::{Backend, CompletionEvent, CompletionRequest, LlamaCppBackend, LlmError};
use serde_json::Value;
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
    sync::oneshot,
    time::timeout,
};

const DEADLINE: Duration = Duration::from_secs(5);
const STREAM_HEADERS: &[u8] = b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream; charset=utf-8\r\nTransfer-Encoding: chunked\r\n\r\n";

fn request() -> CompletionRequest {
    CompletionRequest {
        prompt: "private local prompt".into(),
        max_tokens: 32,
        cache_prompt: true,
        slot: Some(2),
        stop: vec!["END".into()],
    }
}

async fn loopback() -> (TcpListener, LlamaCppBackend) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let client =
        LlamaCppBackend::new(&format!("http://{}", listener.local_addr().unwrap())).unwrap();
    (listener, client)
}

async fn read_request(socket: &mut TcpStream, path: &str) -> Vec<u8> {
    let mut reader = BufReader::new(socket);
    let mut line = String::new();
    reader.read_line(&mut line).await.unwrap();
    assert_eq!(line, format!("{path} HTTP/1.1\r\n"));
    let mut length = 0;
    loop {
        line.clear();
        assert_ne!(reader.read_line(&mut line).await.unwrap(), 0);
        if line == "\r\n" {
            break;
        }
        if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
            length = value.trim().parse().unwrap();
        }
    }
    let mut body = vec![0; length];
    reader.read_exact(&mut body).await.unwrap();
    body
}

async fn write_chunk(socket: &mut TcpStream, bytes: &[u8]) {
    socket
        .write_all(format!("{:x}\r\n", bytes.len()).as_bytes())
        .await
        .unwrap();
    socket.write_all(bytes).await.unwrap();
    socket.write_all(b"\r\n").await.unwrap();
}

#[test]
fn enforces_loopback() {
    for endpoint in [
        "https://127.0.0.1:8080",
        "http://192.0.2.1:8080",
        "http://localhost:8080",
        "http://127.0.0.1:8080/not-root",
        "http://127.0.0.1:8080?query=yes",
        "http://127.0.0.1:8080#fragment",
        "http://127.0.0.1:8080@example.test",
    ] {
        assert!(
            matches!(
                LlamaCppBackend::new(endpoint),
                Err(LlmError::InvalidEndpoint)
            ),
            "{endpoint}"
        );
    }
    assert!(LlamaCppBackend::new("http://[::1]:8080/").is_ok());
}

#[tokio::test]
async fn reports_text_before_completion_and_measures_actual_cache_hits() {
    let (listener, client) = loopback().await;
    let (release, wait_for_text) = oneshot::channel();
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let body = read_request(&mut socket, "POST /completion").await;
        let body: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["prompt"], "private local prompt");
        assert_eq!(body["n_predict"], 32);
        assert_eq!(body["cache_prompt"], true);
        assert_eq!(body["stream"], true);
        assert_eq!(body["id_slot"], 2);
        assert_eq!(body["stop"][0], "END");
        assert!(body.get("json_schema").is_none());

        socket.write_all(STREAM_HEADERS).await.unwrap();
        write_chunk(&mut socket, b": ping\r\n\r\ndata: {\"content\":\"h\xc3").await;
        write_chunk(
            &mut socket,
            b"\xa9llo\",\"stop\":false,\"id_slot\":-1}\r\n\r\n",
        )
        .await;
        timeout(DEADLINE, wait_for_text).await.unwrap().unwrap();
        write_chunk(&mut socket, br#"data: {"content":"!","stop":true,"id_slot":2,"stop_type":"eos","tokens_cached":103,"timings":{"prompt_n":3,"cache_n":98,"prompt_ms":11.25,"predicted_n":2,"predicted_ms":10.0,"predicted_per_second":200.0}}"#).await;
        write_chunk(&mut socket, b"\n\n").await;
        socket.write_all(b"0\r\n\r\n").await.unwrap();
    });

    let backend: &dyn Backend = &client;
    let mut stream = timeout(DEADLINE, backend.complete(request()))
        .await
        .unwrap()
        .unwrap();
    let first = timeout(DEADLINE, stream.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(first, CompletionEvent::Text("héllo".into()));
    release.send(()).unwrap();

    let text = timeout(DEADLINE, stream.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(text, CompletionEvent::Text("!".into()));
    let event = timeout(DEADLINE, stream.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let CompletionEvent::Finished(stats) = event else {
        panic!("expected metrics")
    };
    assert_eq!(stats.generated_tokens, 2);
    assert_eq!(stats.prompt_tokens_processed, 3);
    assert_eq!(stats.prompt_tokens_cached, Some(98));
    assert_eq!(stats.prompt_ms, 11.25);
    assert_eq!(stats.generation_tokens_per_second, 200.0);
    assert_eq!(stats.slot, Some(2));
    assert_eq!(stats.stop_reason.as_deref(), Some("eos"));
    assert!(stream.next().await.is_none());
    server.await.unwrap();
}

#[tokio::test]
async fn structured_completion_transmits_exact_schema_and_uses_the_same_stream_contract() {
    let (listener, client) = loopback().await;
    let schema = serde_json::json!({
        "type":"object",
        "properties": {
            "done":{"type":"boolean"},
            "actions":{"type":"array","maxItems":8,"items":{
                "type":"object",
                "properties":{"machine":{"enum":["kali","windows"]}},
                "required":["machine"],
                "additionalProperties":false
            }}
        },
        "required":["done","actions"],
        "additionalProperties":false
    });
    let expected_schema = schema.clone();
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let body = read_request(&mut socket, "POST /completion").await;
        let body: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["json_schema"], expected_schema);
        assert_eq!(body["prompt"], "private local prompt");
        assert_eq!(body["n_predict"], 32);
        assert_eq!(body["cache_prompt"], true);
        assert_eq!(body["stream"], true);
        assert_eq!(body["id_slot"], 2);
        assert_eq!(body["stop"], serde_json::json!(["END"]));
        socket.write_all(STREAM_HEADERS).await.unwrap();
        write_chunk(
            &mut socket,
            b"data: {\"content\":\"{\\\"done\\\":true,\\\"actions\\\":[]}\",\"stop\":false}\n\n",
        )
        .await;
        write_chunk(&mut socket, b"data: {\"stop\":true,\"timings\":{\"prompt_n\":12,\"cache_n\":4,\"prompt_ms\":1.25,\"predicted_n\":9,\"predicted_ms\":10.0,\"predicted_per_second\":900.0}}\n\n").await;
        socket.write_all(b"0\r\n\r\n").await.unwrap();
    });
    let backend: &dyn Backend = &client;
    let mut stream = timeout(DEADLINE, backend.complete_json(request(), schema))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        stream.next().await.unwrap().unwrap(),
        CompletionEvent::Text("{\"done\":true,\"actions\":[]}".into())
    );
    let CompletionEvent::Finished(stats) = stream.next().await.unwrap().unwrap() else {
        panic!("expected completion statistics")
    };
    assert_eq!(stats.generated_tokens, 9);
    assert_eq!(stats.prompt_tokens_processed, 12);
    assert_eq!(stats.prompt_tokens_cached, Some(4));
    assert!(stream.next().await.is_none());
    server.await.unwrap();
}

#[tokio::test]
async fn fails_incomplete_streams() {
    let (listener, client) = loopback().await;
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        read_request(&mut socket, "POST /completion").await;
        socket.write_all(STREAM_HEADERS).await.unwrap();
        write_chunk(&mut socket, b"data: [DONE]\n\n").await;
        socket.write_all(b"0\r\n\r\n").await.unwrap();
    });
    let mut stream = timeout(DEADLINE, client.complete(request()))
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(
        stream.next().await,
        Some(Err(LlmError::Protocol(_)))
    ));
    assert!(stream.next().await.is_none());
    server.await.unwrap();
}

#[tokio::test]
async fn health_validates_readiness() {
    let (listener, client) = loopback().await;
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        read_request(&mut socket, "GET /health").await;
        socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 15\r\n\r\n{\"status\":\"ok\"}").await.unwrap();
    });
    timeout(DEADLINE, client.health()).await.unwrap().unwrap();
    server.await.unwrap();
}

#[tokio::test]
async fn does_not_follow_redirects() {
    let (listener, client) = loopback().await;
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        read_request(&mut socket, "POST /completion").await;
        socket.write_all(b"HTTP/1.1 307 Temporary Redirect\r\nLocation: http://192.0.2.1/completion\r\nContent-Length: 0\r\n\r\n").await.unwrap();
    });
    assert!(matches!(
        timeout(DEADLINE, client.complete(request())).await.unwrap(),
        Err(LlmError::HttpStatus(307))
    ));
    server.await.unwrap();
}

#[tokio::test]
async fn dropping_stream_disconnects_in_flight_request() {
    let (listener, client) = loopback().await;
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        read_request(&mut socket, "POST /completion").await;
        socket.write_all(STREAM_HEADERS).await.unwrap();
        write_chunk(
            &mut socket,
            b"data: {\"content\":\"first\",\"stop\":false}\n\n",
        )
        .await;

        match timeout(DEADLINE, socket.read_u8()).await.unwrap() {
            Err(error)
                if matches!(
                    error.kind(),
                    ErrorKind::UnexpectedEof | ErrorKind::ConnectionReset
                ) => {}
            other => panic!("expected client disconnect, got {other:?}"),
        }
    });

    let mut stream = timeout(DEADLINE, client.complete(request()))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        timeout(DEADLINE, stream.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap(),
        CompletionEvent::Text("first".into())
    );
    drop(stream);
    server.await.unwrap();
}
