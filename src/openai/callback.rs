use anyhow::{Context, Result, bail, ensure};
use axum::{Router, extract::Query, http::StatusCode, routing::get};
use serde::Deserialize;
use std::time::Duration;
use tokio::{net::TcpListener, sync::mpsc, time::timeout};

#[derive(Deserialize)]
pub struct Callback {
    state: String,
    code: Option<String>,
    client_id: Option<String>,
    error: Option<String>,
    iss: Option<String>,
}

impl Callback {
    pub fn exchange_params(
        self,
        registered: Option<&str>,
        issuer: &str,
    ) -> Result<(String, String)> {
        ensure!(
            self.iss.as_deref().is_none_or(|value| value == issuer),
            "Неверный источник ответа"
        );
        if self.error.as_deref() == Some("access_denied") {
            bail!("Доступ к подписке ChatGPT отклонён");
        }
        ensure!(self.error.is_none(), "ChatGPT не разрешил вход");
        let client_id = match (registered, self.client_id) {
            (Some(expected), Some(id)) if expected != id => {
                bail!("Регистрация ChatGPT не совпадает")
            }
            (Some(expected), _) => expected.to_owned(),
            (None, Some(id)) if !id.is_empty() && id != "dynamic_agent_client" => id,
            _ => bail!("ChatGPT не вернул идентификатор регистрации"),
        };
        let code = self
            .code
            .filter(|code| !code.is_empty())
            .context("Нет кода авторизации")?;
        Ok((client_id, code))
    }
}

pub async fn receive(listener: TcpListener, state: String) -> Result<Callback> {
    let (sender, mut receiver) = mpsc::channel(1);
    let app = Router::new().route(
        "/auth/callback",
        get(move |Query(data): Query<Callback>| async move {
            if data.state != state {
                return (
                    StatusCode::BAD_REQUEST,
                    "Неверный параметр state. Вернитесь в терминал.",
                );
            }
            let _ = sender.try_send(data);
            (
                StatusCode::OK,
                "Ответ получен. Вернитесь в терминал, чтобы проверить результат входа.",
            )
        }),
    );

    tokio::select! {
        result = axum::serve(listener, app).into_future() => {
            result?;
            bail!("Сервер авторизации остановлен")
        }
        received = timeout(Duration::from_secs(600), receiver.recv()) => {
            received.context("Время ожидания входа истекло")?.context("Вход прерван")
        }
    }
}
