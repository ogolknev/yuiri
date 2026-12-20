use super::accounts::{Account, Profile, Tokens};
use super::callback;
use anyhow::{Context, Result, bail, ensure};
use openidconnect::core::{
    CoreIdToken, CoreIdTokenVerifier, CoreJsonWebKeySet, CoreJwsSigningAlgorithm,
};
use openidconnect::{ClientId, CsrfToken, IssuerUrl, Nonce, PkceCodeChallenge};
use reqwest::{Client, Url};
use serde::Deserialize;
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::net::TcpListener;

pub const ISSUER: &str = "https://auth.openai.com";
pub const RESOURCE: &str = "https://api.openai.com/v1";
const SCOPE: &str = "openid profile email offline_access resource.invoke chatgpt.tokens.use.direct";

pub async fn login(
    http: &Client,
    issuer: &str,
    host_id: &str,
    profile: Option<&Profile>,
    request_consent: bool,
    open_browser: impl FnOnce(&str),
) -> Result<Account> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let redirect = format!("http://{}/auth/callback", listener.local_addr()?);
    let state = CsrfToken::new_random();
    let nonce = Nonce::new_random();
    let (challenge, verifier) = PkceCodeChallenge::new_random_sha256();
    let registered = profile.map(|p| p.client_id.as_str());

    let mut url = Url::parse(&format!("{issuer}/api/accounts/authorize"))?;
    url.query_pairs_mut().extend_pairs([
        ("client_id", registered.unwrap_or("dynamic_agent_client")),
        ("ext_agent_host_id", host_id),
        ("response_type", "code"),
        ("redirect_uri", &redirect),
        ("scope", SCOPE),
        ("resource", RESOURCE),
        ("state", state.secret()),
        ("nonce", nonce.secret()),
        ("code_challenge", challenge.as_str()),
        ("code_challenge_method", "S256"),
    ]);
    if registered.is_none() {
        url.query_pairs_mut()
            .append_pair("agent_name_hint", "harness");
    } else if request_consent {
        url.query_pairs_mut().append_pair("prompt", "consent");
    }
    open_browser(url.as_str());

    let callback = callback::receive(listener, state.secret().clone()).await?;
    let (client_id, code) = callback.exchange_params(registered, issuer)?;
    let params = [
        ("grant_type", "authorization_code"),
        ("client_id", &client_id),
        ("code", &code),
        ("code_verifier", verifier.secret()),
        ("redirect_uri", &redirect),
        ("resource", RESOURCE),
    ];
    let grant = exchange(http, issuer, &params)
        .await?
        .context("Код входа недействителен. Повторите вход")?;
    let tokens = grant.tokens(None)?;
    let keys = http
        .get(format!("{issuer}/.well-known/jwks.json"))
        .send()
        .await?
        .error_for_status()?
        .json::<CoreJsonWebKeySet>()
        .await?;
    let identity = verify(&tokens.id_token, keys, issuer, client_id, &nonce)?;
    if let Some(selected) = profile {
        ensure!(
            selected.subject == identity.subject,
            "Выполнен вход в другой аккаунт ChatGPT"
        );
    }
    Ok(Account {
        profile: identity,
        tokens: Some(tokens),
    })
}

fn verify(
    id_token: &str,
    keys: CoreJsonWebKeySet,
    issuer: &str,
    client_id: String,
    nonce: &Nonce,
) -> Result<Profile> {
    let verifier = CoreIdTokenVerifier::new_public_client(
        ClientId::new(client_id.clone()),
        IssuerUrl::new(issuer.to_owned())?,
        keys,
    )
    .set_allowed_algs([CoreJwsSigningAlgorithm::RsaSsaPkcs1V15Sha256]);
    let token: CoreIdToken = id_token
        .parse()
        .map_err(|_| anyhow::anyhow!("Неверный формат ID-токена"))?;
    let claims = token
        .claims(&verifier, nonce)
        .map_err(|_| anyhow::anyhow!("Не удалось подтвердить личность пользователя ChatGPT"))?;
    Ok(Profile {
        client_id,
        subject: claims.subject().as_str().to_owned(),
        email: claims.email().map(|value| value.as_str().to_owned()),
    })
}

pub async fn refresh(
    http: &Client,
    issuer: &str,
    client_id: &str,
    tokens: &Tokens,
) -> Result<Option<Tokens>> {
    let params = [
        ("grant_type", "refresh_token"),
        ("client_id", client_id),
        ("refresh_token", &tokens.refresh_token),
        ("resource", RESOURCE),
    ];
    exchange(http, issuer, &params)
        .await?
        .map(|grant| grant.tokens(Some(tokens)))
        .transpose()
}

pub async fn revoke(
    http: &Client,
    issuer: &str,
    client_id: &str,
    refresh_token: &str,
) -> Result<()> {
    let params = [
        ("token", refresh_token),
        ("token_type_hint", "refresh_token"),
        ("client_id", client_id),
    ];
    let response = http
        .post(format!("{issuer}/api/accounts/oauth/revoke"))
        .form(&params)
        .send()
        .await?;
    ensure!(
        response.status() == reqwest::StatusCode::OK,
        "ChatGPT не подтвердил отзыв токена (HTTP {})",
        response.status()
    );
    Ok(())
}

#[derive(Deserialize)]
struct Grant {
    access_token: String,
    refresh_token: String,
    token_type: String,
    expires_in: u64,
    scope: Option<String>,
    id_token: Option<String>,
}

// Только окончательный отказ OAuth означает, что сохранённые токены непригодны.
async fn exchange(http: &Client, issuer: &str, params: &[(&str, &str)]) -> Result<Option<Grant>> {
    let response = http
        .post(format!("{issuer}/api/accounts/oauth/token"))
        .form(params)
        .send()
        .await?;
    let status = response.status();
    if status.is_success() {
        return Ok(Some(response.json().await?));
    }
    if status.is_client_error() {
        let body = response
            .json::<serde_json::Value>()
            .await
            .unwrap_or_default();
        if matches!(
            body["error"]
                .as_str()
                .or_else(|| body["error"]["code"].as_str()),
            Some(
                "invalid_grant"
                    | "invalid_refresh_token"
                    | "token_expired"
                    | "refresh_token_expired"
                    | "refresh_token_invalidated"
                    | "refresh_token_reused"
            )
        ) {
            return Ok(None);
        }
    }
    bail!("Ошибка авторизации ChatGPT (HTTP {status})")
}

impl Grant {
    fn tokens(self, previous: Option<&Tokens>) -> Result<Tokens> {
        ensure!(
            self.token_type.eq_ignore_ascii_case("bearer")
                && !self.access_token.is_empty()
                && !self.refresh_token.is_empty(),
            "Неверный ответ OAuth"
        );
        let scope = self
            .scope
            .or_else(|| previous.map(|p| p.scope.clone()))
            .unwrap_or_default();
        let id_token = self
            .id_token
            .or_else(|| previous.map(|p| p.id_token.clone()))
            .context("ChatGPT не вернул ID-токен")?;
        Ok(Tokens {
            access_token: self.access_token,
            refresh_token: self.refresh_token,
            id_token,
            expires_at: now()?
                .checked_add(self.expires_in)
                .context("Неверный срок действия токена")?,
            scope,
        })
    }
}

pub fn check_permission(scope: &str) -> Result<()> {
    ensure!(
        scope
            .split_whitespace()
            .any(|s| s == "chatgpt.tokens.use.direct"),
        "Вход выполнен без доступа к подписке. Выполните harness login, выберите аккаунт и разрешите доступ в ChatGPT"
    );
    Ok(())
}

pub fn now() -> Result<u64> {
    Ok(SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs())
}
