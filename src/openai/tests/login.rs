use crate::openai::{OpenAi, accounts::Store, auth};
use anyhow::{Result, anyhow};
use axum::{
    Router,
    routing::{get, post},
};
use openidconnect::core::{CoreIdToken, CoreJwsSigningAlgorithm, CoreRsaPrivateSigningKey};
use openidconnect::{PkceCodeChallenge, PkceCodeVerifier, PrivateSigningKey};
use reqwest::Url;
use rsa::{
    RsaPrivateKey,
    pkcs1::{EncodeRsaPrivateKey, LineEnding},
    rand_core::OsRng,
};
use serde_json::json;
use std::{collections::HashMap, time::Duration};
use tokio::{net::TcpListener, sync::oneshot, time::timeout};

#[tokio::test]
async fn login_accepts_only_the_identity_bound_to_the_current_attempt() -> Result<()> {
    let pem = RsaPrivateKey::new(&mut OsRng, 2048)?.to_pkcs1_pem(LineEnding::LF)?;
    let key = CoreRsaPrivateSigningKey::from_pem(&pem, None).map_err(|error| anyhow!(error))?;
    let temp = tempfile::tempdir()?;
    let mut provider = OpenAi::local(String::new(), &temp.path().join("harness"))?;

    assert!(sign_in(&mut provider, &key, false).await.is_err());
    assert_eq!(provider.active(), Some("test-client"));
    assert_eq!(provider.profiles()?.len(), 1);
    sign_in(&mut provider, &key, true).await?;
    assert_eq!(provider.current_profile()?.subject, "user");
    assert_eq!(provider.active(), Some("issued"));
    assert_eq!(provider.access_token().await?, "access");
    assert_eq!(provider.profiles()?.len(), 2);
    Ok(())
}

async fn sign_in(
    provider: &mut OpenAi,
    key: &CoreRsaPrivateSigningKey,
    valid_nonce: bool,
) -> Result<()> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let issuer = format!("http://{}", listener.local_addr()?);
    provider.issuer = issuer.clone();
    let host = Store::open(&provider.directory)?.accounts.host_id;
    let http = provider.http.clone();
    let (sender, receiver) = oneshot::channel();
    let login = provider.login(None, |url| sender.send(url.to_owned()).unwrap());

    let browser = async {
        let url = Url::parse(&receiver.await?)?;
        assert_eq!(url.path(), "/api/accounts/authorize");
        let query = params(&url);
        assert_eq!(query["client_id"], "dynamic_agent_client");
        assert_eq!(query["ext_agent_host_id"], host);
        assert_eq!(query["agent_name_hint"], "harness");
        assert_eq!(query["code_challenge_method"], "S256");
        auth::check_permission(&query["scope"])?;

        let now = auth::now()?;
        let nonce = if valid_nonce {
            &query["nonce"]
        } else {
            "another-attempt"
        };
        let claims = json!({
            "iss":issuer, "sub":"user", "aud":"issued", "iat":now, "exp":now+300, "nonce":nonce
        });
        let id = CoreIdToken::new(
            serde_json::from_value(claims)?,
            key,
            CoreJwsSigningAlgorithm::RsaSsaPkcs1V15Sha256,
            None,
            None,
        )?;
        let keys = json!({"keys":[key.as_verification_key()]}).to_string();
        let token = json!({
            "access_token":"access", "refresh_token":"refresh", "token_type":"Bearer",
            "expires_in":3600, "scope":query["scope"], "id_token":id.to_string()
        })
        .to_string();
        let redirect = query["redirect_uri"].clone();
        let challenge = query["code_challenge"].clone();
        let app = Router::new()
            .route("/.well-known/jwks.json", get(move || async move { keys }))
            .route(
                "/api/accounts/oauth/token",
                post(move |body: String| async move {
                    let form = params(&Url::parse(&format!("http://127.0.0.1/?{body}")).unwrap());
                    assert_eq!(form["client_id"], "issued");
                    assert_eq!(form["code"], "code");
                    assert_eq!(form["redirect_uri"], redirect);
                    assert_eq!(form["resource"], auth::RESOURCE);
                    let verifier = PkceCodeVerifier::new(form["code_verifier"].clone());
                    assert_eq!(
                        PkceCodeChallenge::from_code_verifier_sha256(&verifier).as_str(),
                        challenge
                    );
                    token
                }),
            );
        tokio::spawn(axum::serve(listener, app).into_future());
        let mut callback = Url::parse(&query["redirect_uri"])?;
        callback.query_pairs_mut().extend_pairs([
            ("code", "code"),
            ("client_id", "issued"),
            ("state", &query["state"]),
        ]);
        http.get(callback).send().await?.error_for_status()?;
        Ok::<_, anyhow::Error>(())
    };
    let (result, callback) = timeout(Duration::from_secs(5), async {
        tokio::join!(login, browser)
    })
    .await?;
    callback?;
    result
}

fn params(url: &Url) -> HashMap<String, String> {
    url.query_pairs().into_owned().collect()
}
