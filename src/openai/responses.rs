use crate::message::{Message, Role};
use anyhow::{Context, Result, bail, ensure};
use eventsource_stream::Eventsource;
use futures_util::StreamExt;
use reqwest::{Client, Response};
use serde::Deserialize;
use serde_json::{Value, json};

#[derive(Deserialize)]
pub struct Model {
    pub slug: String,
    pub display_name: String,
    visibility: String,
}

pub async fn models(http: &Client, url: &str, token: &str) -> Result<Vec<Model>> {
    #[derive(Deserialize)]
    struct Catalog {
        models: Vec<Model>,
    }

    let response = http.get(url).bearer_auth(token).send().await?;
    let mut catalog: Catalog = checked(response).await?.json().await?;
    catalog.models.retain(|model| model.visibility == "list");
    ensure!(
        !catalog.models.is_empty(),
        "Для этого аккаунта нет доступных моделей"
    );
    Ok(catalog.models)
}

pub fn request(model: &str, instructions: &str, history: &[Message], prompt: &str) -> Value {
    let mut input: Vec<_> = history
        .iter()
        .map(|message| {
            let role = match message.role {
                Role::User => "user",
                Role::Assistant => "assistant",
            };
            json!({"role": role, "content": message.text})
        })
        .collect();
    input.push(json!({"role": "user", "content": prompt}));
    let mut body = json!({
        "model": model,
        "input": input,
        "stream": true,
        "store": false,
    });
    if !instructions.is_empty() {
        body["instructions"] = json!(instructions);
    }
    body
}

pub async fn stream(
    http: &Client,
    url: &str,
    token: &str,
    body: &Value,
    mut display: impl FnMut(&str) -> Result<()>,
) -> Result<String> {
    let response = http.post(url).bearer_auth(token).json(body).send().await?;
    let mut events = checked(response).await?.bytes_stream().eventsource();
    let mut answer = String::new();

    while let Some(event) = events.next().await {
        let event = event.map_err(|_| anyhow::anyhow!("Ошибка чтения потока OpenAI"))?;
        if event.data == "[DONE]" {
            break;
        }
        let data: Value =
            serde_json::from_str(&event.data).context("Некорректное событие Responses API")?;
        match data["type"].as_str() {
            Some("response.output_text.delta" | "response.refusal.delta") => {
                let delta = data["delta"]
                    .as_str()
                    .context("Нет текста в событии OpenAI")?;
                display(delta)?;
                answer.push_str(delta);
            }
            Some("response.completed") => {
                ensure!(!answer.is_empty(), "Модель завершила ответ без текста");
                return Ok(answer);
            }
            Some("response.failed") => return Err(api_error(&data["response"]["error"])),
            Some("response.incomplete") => bail!("OpenAI не завершил генерацию ответа"),
            Some("error") => return Err(api_error(&data)),
            _ => {}
        }
    }
    bail!("Поток прервался до подтверждения завершения ответа")
}

async fn checked(response: Response) -> Result<Response> {
    let status = response.status();
    if status.is_success() {
        return Ok(response);
    }
    let body = response.json::<Value>().await.unwrap_or_default();
    Err(api_error(&body["error"])).with_context(|| format!("OpenAI вернул HTTP {status}"))
}

fn api_error(error: &Value) -> anyhow::Error {
    let problem = match error["code"].as_str() {
        Some("subscription_sharing_usage_limit_exceeded") => {
            "Достигнут лимит подписки. Проверьте раздел Usage в настройках ChatGPT"
        }
        Some("subscription_sharing_user_not_eligible" | "chatpass_v2_scope_not_authorized") => {
            "Для этого аккаунта недоступно использование подписки ChatGPT в приложении"
        }
        Some("subscription_sharing_usage_unavailable") => {
            "Не удалось проверить лимит подписки. Повторите позже"
        }
        _ => error["message"]
            .as_str()
            .unwrap_or("Не удалось получить ответ от модели"),
    };
    anyhow::anyhow!("{problem}")
}
