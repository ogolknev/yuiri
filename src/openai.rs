mod accounts;
mod auth;
mod callback;
mod responses;
#[cfg(test)]
mod tests;

use crate::message::Message;
use accounts::Store;
use anyhow::{Context, Result};
use reqwest::Client;
use std::path::PathBuf;
use std::time::Duration;

pub use accounts::Profile;
pub use responses::Model;

pub struct OpenAi {
    http: Client,
    api: String,
    issuer: String,
    directory: PathBuf,
    active: Option<String>,
}

impl OpenAi {
    pub fn new() -> Result<Self> {
        let http = Client::builder()
            .user_agent(concat!("harness/", env!("CARGO_PKG_VERSION")))
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(15))
            .read_timeout(Duration::from_secs(120))
            .build()?;
        let directory = std::env::home_dir()
            .context("Не удалось определить домашнюю директорию")?
            .join(".config/harness");
        let active = Store::open(&directory)?.accounts.active;
        Ok(Self {
            http,
            api: auth::RESOURCE.to_owned(),
            issuer: auth::ISSUER.to_owned(),
            directory,
            active,
        })
    }

    pub fn profiles(&self) -> Result<Vec<Profile>> {
        Ok(Store::open(&self.directory)?
            .accounts
            .entries
            .into_iter()
            .map(|entry| entry.profile)
            .collect())
    }

    pub fn active(&self) -> Option<&str> {
        self.active.as_deref()
    }

    pub fn current_profile(&self) -> Result<Profile> {
        let client_id = self.active().context("Выполните harness login")?;
        let store = Store::open(&self.directory)?;
        let account = store.accounts.get(client_id).context("Аккаунт не найден")?;
        let tokens = account.tokens.as_ref().context("Выполните harness login")?;
        auth::check_permission(&tokens.scope)?;
        Ok(account.profile.clone())
    }

    pub async fn login(
        &mut self,
        selected: Option<&Profile>,
        open_browser: impl FnOnce(&str),
    ) -> Result<()> {
        let accounts = Store::open(&self.directory)?.accounts;
        let request_consent = selected
            .and_then(|profile| accounts.get(&profile.client_id))
            .and_then(|account| account.tokens.as_ref())
            .is_some_and(|tokens| auth::check_permission(&tokens.scope).is_err());
        let account = auth::login(
            &self.http,
            &self.issuer,
            &accounts.host_id,
            selected,
            request_consent,
            open_browser,
        )
        .await?;
        let mut store = Store::open(&self.directory)?;
        store.accounts.activate(account)?;
        store.save()?;
        self.active = store.accounts.active;
        Ok(())
    }

    pub async fn logout(&mut self) -> Result<()> {
        let Some(client_id) = self.active() else {
            return Ok(());
        };
        let mut store = Store::open(&self.directory)?;
        let account = store
            .accounts
            .entries
            .iter_mut()
            .find(|a| a.profile.client_id == client_id)
            .context("Аккаунт не найден")?;
        let mut revocation = Ok(());
        if let Some(tokens) = account.tokens.take() {
            revocation =
                auth::revoke(&self.http, &self.issuer, client_id, &tokens.refresh_token).await;
        }
        if store.accounts.active.as_deref() == Some(client_id) {
            store.accounts.active = None;
        }
        store.save()?;
        self.active = None;
        revocation.context(
            "Локальный выход выполнен. Проверьте отключение приложения в настройках ChatGPT",
        )
    }

    pub async fn models(&self) -> Result<Vec<Model>> {
        let token = self.access_token().await?;
        responses::models(&self.http, &format!("{}/models", self.api), &token).await
    }

    pub async fn respond(
        &self,
        model: &str,
        instructions: &str,
        history: &[Message],
        prompt: &str,
        display: impl FnMut(&str) -> Result<()>,
    ) -> Result<String> {
        let token = self.access_token().await?;
        let body = responses::request(model, instructions, history, prompt);
        responses::stream(
            &self.http,
            &format!("{}/responses", self.api),
            &token,
            &body,
            display,
        )
        .await
    }

    async fn access_token(&self) -> Result<String> {
        let client_id = self.active().context("Выполните harness login")?;
        let mut store = Store::open(&self.directory)?;
        let account = store
            .accounts
            .entries
            .iter_mut()
            .find(|entry| entry.profile.client_id == client_id)
            .context("Аккаунт не найден")?;
        let tokens = account.tokens.as_ref().context("Выполните harness login")?;
        auth::check_permission(&tokens.scope)?;
        if tokens.expires_at > auth::now()? + 30 {
            return Ok(tokens.access_token.clone());
        }

        account.tokens = auth::refresh(&self.http, &self.issuer, client_id, tokens).await?;
        if account.tokens.is_none() && store.accounts.active.as_deref() == Some(client_id) {
            store.accounts.active = None;
        }
        store.save()?;
        let tokens = store
            .accounts
            .get(client_id)
            .and_then(|account| account.tokens.as_ref())
            .context("Срок действия авторизации истёк. Выполните harness login")?;
        auth::check_permission(&tokens.scope)?;
        Ok(tokens.access_token.clone())
    }
}
