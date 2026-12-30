//! Single-account proof. Keep the registration, never persist bearer tokens.
use super::API;
use anyhow::{ensure, Context, Result};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD as B64, Engine};
use jsonwebtoken::{decode, decode_header, jwk::JwkSet, Algorithm, DecodingKey, Validation};
use rand::{rngs::OsRng, RngCore};
use reqwest::{Client, Url};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{fs, os::unix::fs::DirBuilderExt, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::TcpListener,
    time::timeout,
};

const ISSUER: &str = "https://auth.openai.com";
const INITIAL: &str = "dynamic_agent_client";
#[derive(Serialize, Deserialize)]
struct Registration {
    host: String,
    account: Option<(String, String)>,
}
#[derive(Deserialize)]
struct Grant {
    access_token: String,
    id_token: String,
    #[serde(default)]
    scope: String,
}
#[derive(Deserialize)]
struct Claims {
    sub: String,
    nonce: String,
}

fn random() -> String {
    let mut bytes = [0; 32];
    OsRng.fill_bytes(&mut bytes);
    B64.encode(bytes)
}

fn callback(target: &str, state: &str, prior: Option<&str>) -> Result<(String, String)> {
    let url = Url::parse(&format!("http://127.0.0.1{target}"))?;
    ensure!(url.path() == "/auth/callback", "Wrong callback path");
    let get = |key: &str| {
        url.query_pairs()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.into_owned())
    };
    ensure!(
        get("state").as_deref() == Some(state),
        "Invalid sign-in state"
    );
    ensure!(
        get("error").is_none(),
        "ChatGPT authorization declined or failed"
    );
    let id = get("client_id")
        .or_else(|| prior.map(String::from))
        .context("No issued client ID")?;
    ensure!(
        !id.is_empty() && id != INITIAL && prior.is_none_or(|p| p == id),
        "Unexpected client ID"
    );
    Ok((
        id,
        get("code")
            .filter(|v| !v.is_empty())
            .context("Missing authorization code")?,
    ))
}

async fn listen(
    listener: TcpListener,
    state: &str,
    prior: Option<&str>,
) -> Result<(String, String)> {
    loop {
        let (mut socket, _) = listener.accept().await?;
        let mut line = String::new();
        let mut reader = BufReader::new((&mut socket).take(16384));
        if !matches!(
            timeout(Duration::from_secs(3), reader.read_line(&mut line)).await,
            Ok(Ok(_))
        ) {
            continue;
        }
        let Some(path) = line
            .strip_prefix("GET ")
            .and_then(|s| s.split_once(' '))
            .map(|p| p.0)
        else {
            continue;
        };
        if !path.starts_with("/auth/callback?") {
            continue;
        }
        if !Url::parse(&format!("http://127.0.0.1{path}")).is_ok_and(|u| {
            u.query_pairs()
                .find(|(k, _)| k == "state")
                .is_some_and(|(_, v)| v == state)
        }) {
            let _ = socket
                .write_all(b"HTTP/1.1 400 Bad Request\r\nConnection: close\r\n\r\n")
                .await;
            continue;
        }
        let result = callback(path, state, prior);
        let _=socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nCache-Control: no-store\r\nConnection: close\r\n\r\nReturn to Syl to check sign-in.").await;
        return result;
    }
}

fn verify(grant: &Grant, keys: &JwkSet, id: &str, nonce: &str) -> Result<String> {
    let kid = decode_header(&grant.id_token)?
        .kid
        .context("Missing key ID")?;
    let key = DecodingKey::from_jwk(keys.find(&kid).context("Unknown signing key")?)?;
    let mut rules = Validation::new(Algorithm::RS256);
    rules.set_issuer(&[ISSUER]);
    rules.set_audience(&[id]);
    rules.leeway = 0;
    rules.set_required_spec_claims(&["exp", "iss", "aud", "sub"]);
    let claims = decode::<Claims>(&grant.id_token, &key, &rules)?.claims;
    ensure!(
        claims.nonce == nonce && !claims.sub.is_empty(),
        "Sign-in identity mismatch"
    );
    ensure!(
        grant
            .scope
            .split_whitespace()
            .any(|s| s == "chatgpt.tokens.use.direct"),
        "ChatGPT plan use wasn't granted"
    );
    Ok(claims.sub)
}

pub(super) async fn login(http: &Client) -> Result<String> {
    let dir = std::path::PathBuf::from(std::env::var_os("HOME").context("HOME missing")?)
        .join(".config/syl");
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&dir)?;
    let path = dir.join("chatgpt-poc.json");
    let save = |r: &Registration| -> Result<()> {
        let mut tmp = tempfile::NamedTempFile::new_in(&dir)?;
        serde_json::to_writer(tmp.as_file_mut(), r)?;
        tmp.persist(&path)?;
        Ok(())
    };
    let mut reg: Registration = match fs::read(&path) {
        Ok(bytes) => {
            serde_json::from_slice(&bytes).context("Invalid Syl ChatGPT registration file")?
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let r = Registration {
                host: uuid::Uuid::new_v4().urn().to_string(),
                account: None,
            };
            save(&r)?;
            r
        }
        Err(e) => return Err(e.into()),
    };
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let redirect = format!(
        "http://127.0.0.1:{}/auth/callback",
        listener.local_addr()?.port()
    );
    let (state, nonce, verifier) = (random(), random(), random());
    let challenge = B64.encode(Sha256::digest(verifier.as_bytes()));
    let prior = reg.account.as_ref().map(|a| a.0.as_str());
    let mut url = Url::parse(&format!("{ISSUER}/api/accounts/authorize"))?;
    url.query_pairs_mut().extend_pairs([
        ("client_id", prior.unwrap_or(INITIAL)),
        ("ext_agent_host_id", &reg.host),
        ("response_type", "code"),
        (
            "scope",
            "openid profile email offline_access resource.invoke chatgpt.tokens.use.direct",
        ),
        ("redirect_uri", &redirect),
        ("resource", API),
        ("state", &state),
        ("nonce", &nonce),
        ("code_challenge_method", "S256"),
        ("code_challenge", &challenge),
    ]);
    if prior.is_none() {
        url.query_pairs_mut()
            .append_pair("agent_name_hint", "Sylphrena");
    }
    eprintln!(
        "Continue with ChatGPT in your browser. This demo uses your ChatGPT plan for two inference requests."
    );
    let opener = if cfg!(target_os = "macos") {
        "open"
    } else {
        "xdg-open"
    };
    if !tokio::process::Command::new(opener)
        .arg(url.as_str())
        .status()
        .await
        .is_ok_and(|s| s.success())
    {
        eprintln!("Open this URL locally to continue: {url}");
    }
    let (id, code) = timeout(Duration::from_secs(300), listen(listener, &state, prior))
        .await
        .context("Sign-in expired. Run syl chatgpt-poc again.")??;
    let grant: Grant = http
        .post(format!("{ISSUER}/api/accounts/oauth/token"))
        .form(&[
            ("grant_type", "authorization_code"),
            ("client_id", &id),
            ("code", &code),
            ("code_verifier", &verifier),
            ("redirect_uri", &redirect),
            ("resource", API),
        ])
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    let keys = http
        .get(format!("{ISSUER}/.well-known/jwks.json"))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    let sub = verify(&grant, &keys, &id, &nonce)?;
    ensure!(
        reg.account.as_ref().is_none_or(|a| a.1 == sub),
        "Different ChatGPT account"
    );
    reg.account = Some((id, sub));
    save(&reg)?;
    eprintln!("Using your ChatGPT plan. Manage usage in ChatGPT settings.");
    Ok(grant.access_token)
}

#[test]
fn callback_checks_registration() {
    assert!(callback("/auth/callback?state=x&code=c&client_id=a", "y", None).is_err());
    assert!(callback("/auth/callback?state=x&code=c&client_id=a", "x", Some("b")).is_err());
    assert!(callback("/auth/callback?state=x&code=c", "x", None).is_err());
    assert!(callback("/auth/callback?state=x&error=access_denied", "x", Some("a")).is_err());
    assert_eq!(
        callback("/auth/callback?state=x&code=c", "x", Some("a"))
            .unwrap()
            .0,
        "a"
    );
}

// Synthetic signed fixture with a disposable key. No private key is retained.
#[test]
fn verifies_identity_and_permission() {
    let keys:JwkSet=serde_json::from_value(serde_json::json!({"keys":[{"kty":"RSA","n":"wu4aXmhcLcvnAgv-G4z2tKpYhlT0IFawsxbPpmSV4vqnhXBQ-bsXS_qP4wMzw3hHzDwM0kl92HmbjWKNPK4QGtD7rHNQ8j_OW_3Zy4y4uddahyH8dGELUUde-PN28bR5H0q_UEFAPCdJQxmBNvTx2_1TsTMH2HfB5fGp7jJcWr-qb6o0vca02SCLVl1Ya_bFfSyTEA4KgGkbduySnKtn48BU0UA-4kbKSxAFEWvd-78toqWquVbMb6sOMJIFSLfmRWwr6UzoRpDEFZcNpWXDg1o8lZk7a3b4aTXKG-YpU-uYg2rAcdhdMxx3vGCKCfRhdpIhpA_fYcXUgQFbCEfWuQ","e":"AQAB","kid":"test"}]})).unwrap();
    let mut g:Grant=serde_json::from_value(serde_json::json!({"access_token":"test","id_token":"eyJhbGciOiJSUzI1NiIsImtpZCI6InRlc3QifQ.eyJpc3MiOiJodHRwczovL2F1dGgub3BlbmFpLmNvbSIsImV4cCI6NDEwMjQ0NDgwMCwibm9uY2UiOiJub25jZSIsInN1YiI6InRlc3QiLCJhdWQiOiJjbGllbnQifQ.mUFxSH-hUe_Uxo57eCmFSq68_Q52LENz3wqlX4sjunxynb0Ec8ONVLavvpHk-MXk0OyX3O51SYOptCpgte5kHaMAygdHwM3TVGYE1DDfl8FY2ElnWn_A5j2hVqQvyVPqKIHnAhUV1GHDZzUKzSGgLZlDyi8U-lhxaHzV21n5hM2ZPb-qi2MGnkkDV7l2zlNxEFIJ_ZWN0v8CW-lpBA-9BRYRK4OmNp9v7qozieJrJQDIGaTJVQ_5FfgBXsvG3s6nMRfLgpYSuEDriECvQXH7vXF1TBlmxahJOpzzrHDw6HEQR3wrKObPFPCUKkoVSWVZh-E3l4G01kxQmV51J7IwbQ"})).unwrap();
    assert!(verify(&g, &keys, "client", "nonce").is_err());
    g.scope = "chatgpt.tokens.use.direct".into();
    assert_eq!(verify(&g, &keys, "client", "nonce").unwrap(), "test");
    assert!(verify(&g, &keys, "other", "nonce").is_err());
    assert!(verify(&g, &keys, "client", "other").is_err());
    assert!(verify(&g, &JwkSet { keys: vec![] }, "client", "nonce").is_err());
}

#[tokio::test]
async fn ignores_stray_callback() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let task = tokio::spawn(listen(listener, "expected", Some("id")));
    for (state, status) in [("stray", 400), ("expected", 200)] {
        let r = reqwest::get(format!("http://{addr}/auth/callback?state={state}&code=ok"))
            .await
            .unwrap();
        assert_eq!(r.status(), status);
    }
    assert_eq!(task.await.unwrap().unwrap().1, "ok");
}
