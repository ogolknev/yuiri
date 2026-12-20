use super::accounts::{Account, Profile, Store, Tokens};
use super::{OpenAi, auth, callback};
use anyhow::Result;
use axum::{Router, routing::post};
use reqwest::{Client, StatusCode};
use serde_json::json;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use tokio::net::TcpListener;

mod login;

impl OpenAi {
    pub fn local(api: String, directory: &Path) -> Result<Self> {
        let mut store = Store::open(directory)?;
        store
            .accounts
            .activate(account("test-client", "test-user"))?;
        store.save()?;
        Ok(Self {
            http: Client::builder().no_proxy().build()?,
            issuer: api.clone(),
            api,
            directory: directory.to_owned(),
            active: store.accounts.active,
        })
    }
}

#[tokio::test]
async fn refresh_rotates_both_tokens_and_logout_revokes_the_latest() -> Result<()> {
    let app = Router::new()
        .route(
            "/api/accounts/oauth/token",
            post(|body: String| async move {
                assert!(body.contains("grant_type=refresh_token"));
                assert!(body.contains("refresh_token=test-refresh"));
                assert!(body.contains("client_id=test-client"));
                assert!(body.contains("resource=https%3A%2F%2Fapi.openai.com%2Fv1"));
                assert!(!body.contains("scope="));
                json!({
                    "access_token":"new-access", "refresh_token":"new-refresh",
                    "token_type":"Bearer", "expires_in":3600
                })
                .to_string()
            }),
        )
        .route(
            "/api/accounts/oauth/revoke",
            post(|body: String| async move {
                assert!(body.contains("token=new-refresh"));
                assert!(body.contains("token_type_hint=refresh_token"));
                assert!(body.contains("client_id=test-client"));
                StatusCode::OK
            }),
        );
    let temp = tempfile::tempdir()?;
    let mut provider = expired_account(app, temp.path()).await?;
    assert_eq!(provider.access_token().await?, "new-access");
    let stored = Store::open(&provider.directory)?.accounts;
    let tokens = stored.entries[0].tokens.as_ref().unwrap();
    assert_eq!(tokens.refresh_token, "new-refresh");
    assert_eq!(tokens.id_token, "test-id");
    assert!(tokens.expires_at > auth::now()?);
    auth::check_permission(&tokens.scope)?;

    provider.logout().await?;
    let logged_out = Store::open(&provider.directory)?.accounts;
    assert!(logged_out.active.is_none());
    assert!(logged_out.get("test-client").unwrap().tokens.is_none());
    Ok(())
}

#[tokio::test]
async fn refresh_preserves_credentials_on_outage_and_clears_a_revoked_grant() -> Result<()> {
    for (status, error, retained) in [
        (
            StatusCode::SERVICE_UNAVAILABLE,
            "temporarily_unavailable",
            true,
        ),
        (StatusCode::BAD_REQUEST, "invalid_grant", false),
    ] {
        let app = Router::new().route(
            "/api/accounts/oauth/token",
            post(move || async move { (status, json!({"error": error}).to_string()) }),
        );
        let temp = tempfile::tempdir()?;
        let provider = expired_account(app, temp.path()).await?;
        assert!(provider.access_token().await.is_err());
        let stored = Store::open(&provider.directory)?.accounts;
        assert_eq!(stored.active.is_some(), retained);
        assert_eq!(
            stored.get("test-client").unwrap().tokens.is_some(),
            retained
        );
    }
    Ok(())
}

async fn expired_account(app: Router, directory: &Path) -> Result<OpenAi> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("http://{}", listener.local_addr()?);
    tokio::spawn(axum::serve(listener, app).into_future());
    let provider = OpenAi::local(url, &directory.join("harness"))?;
    let mut store = Store::open(&provider.directory)?;
    store.accounts.entries[0]
        .tokens
        .as_mut()
        .unwrap()
        .expires_at = 0;
    store.save()?;
    Ok(provider)
}

fn account(client_id: &str, subject: &str) -> Account {
    Account {
        profile: Profile {
            client_id: client_id.to_owned(),
            subject: subject.to_owned(),
            email: None,
        },
        tokens: Some(Tokens {
            access_token: "test-access".into(),
            refresh_token: "test-refresh".into(),
            id_token: "test-id".into(),
            expires_at: u64::MAX,
            scope: "openid chatgpt.tokens.use.direct".into(),
        }),
    }
}

#[test]
fn registrations_survive_restart_and_cannot_change_identity() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("harness");
    let mut store = Store::open(&path)?;
    let host = store.accounts.host_id.clone();
    assert!(Store::open(&path).is_err());
    store.accounts.activate(account("workspace-a", "user"))?;
    store.accounts.activate(account("workspace-b", "user"))?;
    assert!(
        store
            .accounts
            .activate(account("workspace-b", "other"))
            .is_err()
    );
    store.save()?;
    drop(store);

    let reopened = Store::open(&path)?;
    assert_eq!(reopened.accounts.host_id, host);
    assert_eq!(reopened.accounts.active.as_deref(), Some("workspace-b"));
    assert_eq!(reopened.accounts.entries.len(), 2);
    assert_eq!(
        reopened
            .accounts
            .get("workspace-b")
            .unwrap()
            .profile
            .subject,
        "user"
    );
    let file = path.join("accounts.json");
    assert_eq!(file.metadata()?.permissions().mode() & 0o777, 0o600);
    drop(reopened);
    fs::set_permissions(&file, fs::Permissions::from_mode(0o644))?;
    assert!(Store::open(&path).is_err());
    Ok(())
}

#[tokio::test]
async fn callback_ignores_wrong_state_and_accepts_issued_client() -> Result<()> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("http://{}/auth/callback", listener.local_addr()?);
    let result = tokio::spawn(callback::receive(listener, "expected".into()));
    let http = Client::builder().no_proxy().build()?;
    let wrong = http
        .get(format!("{url}?state=wrong&error=access_denied"))
        .send()
        .await?;
    assert_eq!(wrong.status(), StatusCode::BAD_REQUEST);
    let success = http
        .get(format!(
            "{url}?state=expected&client_id=registered&code=test"
        ))
        .send()
        .await?;
    assert_eq!(success.status(), StatusCode::OK);
    let params = result.await??.exchange_params(None, "issuer")?;
    assert_eq!(params, ("registered".into(), "test".into()));
    Ok(())
}

#[test]
fn callback_checks_registration_issuer_and_consent() -> Result<()> {
    let parse = |value| serde_json::from_value::<callback::Callback>(value).unwrap();
    let callback = |id| parse(serde_json::json!({"state":"s","code":"a","client_id":id}));
    assert_eq!(
        callback(None).exchange_params(Some("old"), "issuer")?.0,
        "old"
    );
    assert!(
        callback(Some("new"))
            .exchange_params(Some("old"), "issuer")
            .is_err()
    );
    assert!(callback(None).exchange_params(None, "issuer").is_err());
    assert!(
        callback(Some("dynamic_agent_client"))
            .exchange_params(None, "issuer")
            .is_err()
    );
    for data in [
        serde_json::json!({"state":"s","code":"a","iss":"other"}),
        serde_json::json!({"state":"s","code":"a","error":"access_denied"}),
    ] {
        assert!(parse(data).exchange_params(Some("old"), "issuer").is_err());
    }
    Ok(())
}

#[tokio::test]
async fn signed_in_account_without_direct_permission_cannot_make_requests() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let provider = OpenAi::local("http://127.0.0.1:0".into(), &temp.path().join("harness"))?;
    let mut store = Store::open(&provider.directory)?;
    let tokens = store.accounts.entries[0].tokens.as_mut().unwrap();
    tokens.scope = "openid chatgpt.tokens.use.direct.other".into();
    store.save()?;
    drop(store);

    assert!(provider.current_profile().is_err());
    assert!(
        provider
            .access_token()
            .await
            .unwrap_err()
            .to_string()
            .contains("harness login")
    );
    assert_eq!(provider.profiles()?.len(), 1);
    assert!(auth::check_permission("openid chatgpt.tokens.use.direct email").is_ok());
    Ok(())
}
