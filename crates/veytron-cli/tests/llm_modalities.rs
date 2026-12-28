#![allow(clippy::expect_used, clippy::unwrap_used)]

//! llm.vision / llm.embed / llm.transcribe (#105) against a local
//! mock OpenAI-compatible provider; offers appear only when a model
//! declares the modality.

use base64::Engine as _;
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use veytron_runtime::{
    CancellationToken, LatencyClass, Locality, ModelProviderConfig, ModelProviderKind, ModelTrait,
};

async fn mock_server() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let mut buffer = Vec::new();
                let mut chunk = [0_u8; 8192];
                loop {
                    let read = stream.read(&mut chunk).await.unwrap_or(0);
                    if read == 0 {
                        break;
                    }
                    buffer.extend_from_slice(&chunk[..read]);
                    let text = String::from_utf8_lossy(&buffer).into_owned();
                    if let Some(split) = text.find("\r\n\r\n") {
                        let head = &text[..split];
                        let length: usize = head
                            .lines()
                            .find_map(|line| {
                                line.to_ascii_lowercase()
                                    .strip_prefix("content-length:")
                                    .and_then(|v| v.trim().parse().ok())
                            })
                            .unwrap_or(0);
                        if buffer.len() >= split + 4 + length {
                            break;
                        }
                    }
                }
                let request = String::from_utf8_lossy(&buffer).into_owned();
                let body = if request.contains("/embeddings") {
                    r#"{"data":[{"embedding":[0.1,0.2,0.3]},{"embedding":[0.4,0.5,0.6]}],"usage":{"total_tokens":4}}"#
                } else if request.contains("/audio/transcriptions") {
                    assert!(request.contains("multipart/form-data"));
                    r#"{"text":"hello veytron"}"#
                } else {
                    r#"{"choices":[{"message":{"content":"a red square"}}],"usage":{"total_tokens":9}}"#
                };
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes()).await;
            });
        }
    });
    format!("http://{addr}/v1")
}

fn provider(base_url: String) -> ModelProviderConfig {
    ModelProviderConfig {
        id: "mock".into(),
        kind: ModelProviderKind::OpenAiCompatible,
        base_url,
        locality: Locality::Local,
        secret_name: None,
        models: vec![ModelTrait {
            model: "mock-1".into(),
            context_window_tokens: 8192,
            modalities: vec![
                "text".into(),
                "image".into(),
                "embedding".into(),
                "audio".into(),
            ],
            input_cost_micros_per_1k: 0,
            output_cost_micros_per_1k: 0,
            latency_class: LatencyClass::Low,
            tool_calling: false,
            streaming: false,
        }],
        enabled: true,
    }
}

#[tokio::test]
async fn llm_vision_embed_transcribe_roundtrip() {
    let base = mock_server().await;
    let provider = provider(base);
    let model = provider.models[0].clone();
    let deadline = Duration::from_secs(10);

    let offers = veytron_cli::agent_host::model_offers(&provider);
    let ids: Vec<&str> = offers.iter().map(|o| o.descriptor.id.as_str()).collect();
    assert_eq!(
        ids,
        ["llm.chat", "llm.vision", "llm.embed", "llm.transcribe"]
    );

    let vision = veytron_cli::model_http::vision(
        &provider,
        &model,
        "what is this?",
        "data:image/png;base64,iVBORw0KGgo=",
        None,
        deadline,
        CancellationToken::new(),
    )
    .await
    .unwrap();
    assert_eq!(vision["text"], "a red square");

    let embed = veytron_cli::model_http::embed(
        &provider,
        &model,
        &["a".into(), "b".into()],
        None,
        deadline,
        CancellationToken::new(),
    )
    .await
    .unwrap();
    assert_eq!(embed["dimensions"], 3);
    assert_eq!(embed["embeddings"].as_array().unwrap().len(), 2);

    let audio = base64::engine::general_purpose::STANDARD.encode(b"fake wav bytes");
    let transcript = veytron_cli::model_http::transcribe(
        &provider,
        &model,
        &audio,
        "note.wav",
        None,
        deadline,
        CancellationToken::new(),
    )
    .await
    .unwrap();
    assert_eq!(transcript["text"], "hello veytron");
}
