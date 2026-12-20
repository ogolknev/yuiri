use super::Session;
use crate::openai::OpenAi;
use anyhow::Result;
use axum::{
    Router,
    body::Body,
    http::HeaderMap,
    routing::{get, post},
};
use futures_util::{StreamExt, stream};
use serde_json::{Value, json};
use std::convert::Infallible;
use std::time::Duration;
use tokio::{net::TcpListener, sync::mpsc};

#[tokio::test]
async fn switching_models_preserves_completed_turns_only() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let (api, mut requests) = start_server().await?;
    let provider = OpenAi::local(api, &temp.path().join("harness"))?;
    let mut session = Session::start(provider, None, String::new()).await?;
    assert_eq!(session.model(), "a");
    assert_eq!(session.models().len(), 2);
    assert!(session.change_model("hidden").is_err());
    assert_eq!(session.model(), "a");

    let mut parts = Vec::new();
    session
        .ask("привет".into(), |text| {
            parts.push(text.to_owned());
            Ok(())
        })
        .await?;
    assert_eq!(parts, ["Добрый ", "день"]);
    assert_eq!(
        requests.try_recv()?,
        json!({
            "model":"a", "stream":true, "store":false,
            "input":[{"role":"user","content":"привет"}]
        })
    );

    for prompt in ["обрыв", "лимит", "неполный", "ошибка", "битый JSON"]
    {
        let err = session.ask(prompt.into(), |_| Ok(())).await.unwrap_err();
        if prompt == "лимит" {
            assert!(err.to_string().contains("лимит подписки"));
        }
        requests.try_recv()?;
    }

    session.change_model("b")?;
    session.ask("продолжай".into(), |_| Ok(())).await?;
    let body = requests.try_recv()?;
    assert_eq!(body["model"], "b");
    assert_eq!(
        body["input"],
        json!([
            {"role":"user","content":"привет"},
            {"role":"assistant","content":"Добрый день"},
            {"role":"user","content":"продолжай"}
        ])
    );
    Ok(())
}

#[tokio::test]
async fn cancelling_during_generation_leaves_the_next_prompt_clean() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let (api, mut requests) = start_server().await?;
    let provider = OpenAi::local(api, &temp.path().join("harness"))?;
    let instructions = "  Отвечай кратко.\n";
    let mut session = Session::start(provider, Some("b".into()), instructions.into()).await?;
    let (sender, mut received) = mpsc::channel(1);
    tokio::select! {
        result = session.ask("остановка".into(), |text| {
            sender.try_send(text.to_owned())?;
            Ok(())
        }) => panic!("Запрос завершился до отмены {result:?}"),
        text = received.recv() => assert_eq!(text.as_deref(), Some("часть")),
        _ = tokio::time::sleep(Duration::from_secs(5)) => panic!("Поток не начался"),
    }
    assert_eq!(requests.try_recv()?["instructions"], instructions);
    session.ask("новый запрос".into(), |_| Ok(())).await?;
    let body = requests.try_recv()?;
    assert_eq!(body["model"], "b");
    assert_eq!(body["instructions"], instructions);
    assert_eq!(
        body["input"],
        json!([{"role":"user","content":"новый запрос"}])
    );
    Ok(())
}

async fn start_server() -> Result<(String, mpsc::UnboundedReceiver<Value>)> {
    let (sender, requests) = mpsc::unbounded_channel();
    let app = Router::new()
        .route(
            "/models",
            get(|headers: HeaderMap| async move {
                assert_eq!(headers["authorization"], "Bearer test-access");
                json!({"models":[
                    {"slug":"hidden","display_name":"Hidden","visibility":"hide"},
                    {"slug":"a","display_name":"Model A","visibility":"list"},
                    {"slug":"b","display_name":"Model B","visibility":"list"}
                ]})
                .to_string()
            }),
        )
        .route(
            "/responses",
            post(move |headers: HeaderMap, body: String| async move {
                assert_eq!(headers["authorization"], "Bearer test-access");
                let request: Value = serde_json::from_str(&body).unwrap();
                let last = request["input"].as_array().unwrap().last().unwrap();
                let response = response_body(last["content"].as_str().unwrap());
                sender.send(request).unwrap();
                ([("content-type", "text/event-stream")], response)
            }),
        );
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let api = format!("http://{}", listener.local_addr()?);
    tokio::spawn(axum::serve(listener, app).into_future());
    Ok((api, requests))
}

fn response_body(prompt: &str) -> Body {
    let delta = |text| {
        format!(
            "data: {}\n\n",
            json!({"type":"response.output_text.delta","delta":text})
        )
    };
    let partial = delta("часть");
    let terminal = match prompt {
        "обрыв" => return Body::from(partial),
        "остановка" => {
            let first = stream::iter([Ok::<_, Infallible>(partial)]);
            return Body::from_stream(first.chain(stream::pending()));
        }
        "лимит" => {
            json!({"type":"response.failed","response":{"error":{"code":"subscription_sharing_usage_limit_exceeded"}}})
        }
        "неполный" => json!({"type":"response.incomplete"}),
        "ошибка" => json!({"type":"error","message":"Ошибка сервера"}),
        "битый JSON" => return Body::from("data: {\n\n"),
        _ => {
            return Body::from(
                delta("Добрый ") + &delta("день") + "data: {\"type\":\"response.completed\"}\n\n",
            );
        }
    };
    Body::from(format!("{partial}data: {terminal}\n\n"))
}
