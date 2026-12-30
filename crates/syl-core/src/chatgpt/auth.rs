//! Single-account OAuth. A separate file lock serializes rotating grants across processes.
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
    #[serde(default)]
    revision: u64,
    account: Option<(String, String)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    session: Option<Session>,
}
#[derive(Serialize, Deserialize)]
struct Session {
    access_token: String,
    refresh_token: String,
    expires: u64,
}
#[derive(Deserialize)]
struct Grant {
    access_token: String,
    id_token: String,
    #[serde(default)]
    refresh_token: String,
    #[serde(default)]
    expires_in: u64,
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

struct Store {
    _lock: fs::File,
    path: std::path::PathBuf,
    reg: Registration,
}
impl Store {
    async fn open() -> Result<Self> {
        tokio::task::spawn_blocking(|| {
            let dir = std::path::PathBuf::from(std::env::var_os("HOME").context("HOME missing")?)
                .join(".config/syl");
            fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(&dir)?;
            Self::at(&dir)
        })
        .await?
    }
    fn at(dir: &std::path::Path) -> Result<Self> {
        use std::os::unix::fs::OpenOptionsExt;
        let lock = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .mode(0o600)
            .open(dir.join("chatgpt.lock"))?;
        lock.lock()?;
        let path = dir.join("chatgpt.json");
        let legacy = dir.join("chatgpt-poc.json");
        let source = if !path.try_exists()? && legacy.try_exists()? {
            legacy.as_path()
        } else {
            path.as_path()
        };
        let reg = match fs::read(source) {
            Ok(bytes) => {
                serde_json::from_slice(&bytes).context("Invalid Syl ChatGPT registration file")?
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Registration {
                revision: 0,
                host: uuid::Uuid::new_v4().urn().to_string(),
                account: None,
                session: None,
            },
            Err(e) => return Err(e.into()),
        };
        let store = Self {
            _lock: lock,
            path,
            reg,
        };
        if !store.path.try_exists()? {
            store.save()?;
        }
        Ok(store)
    }
    fn save(&self) -> Result<()> {
        let mut tmp = tempfile::NamedTempFile::new_in(self.path.parent().unwrap())?;
        serde_json::to_writer(tmp.as_file_mut(), &self.reg)?;
        tmp.as_file().sync_all()?;
        tmp.persist(&self.path)?;
        Ok(())
    }
}
pub async fn login(http: &Client, persist: bool) -> Result<String> {
    // Never keep the process lock across interactive browser consent.
    let Registration {
        host,
        account,
        revision,
        ..
    } = Store::open().await?.reg;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let redirect = format!(
        "http://127.0.0.1:{}/auth/callback",
        listener.local_addr()?.port()
    );
    let (state, nonce, verifier) = (random(), random(), random());
    let challenge = B64.encode(Sha256::digest(verifier.as_bytes()));
    let prior = account.as_ref().map(|a| a.0.as_str());
    let mut url = Url::parse(&format!("{ISSUER}/api/accounts/authorize"))?;
    url.query_pairs_mut().extend_pairs([
        ("client_id", prior.unwrap_or(INITIAL)),
        ("ext_agent_host_id", &host),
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
    eprintln!("Continue with ChatGPT in your browser. Eligible requests use your ChatGPT plan.");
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
        .context("Sign-in expired. Try signing in again.")??;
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
        account.as_ref().is_none_or(|a| a.1 == sub),
        "Different ChatGPT account"
    );
    let mut store = Store::open().await?;
    let reg = &mut store.reg;
    ensure!(
        reg.host == host && reg.revision == revision,
        "Registration changed during sign-in. Try again."
    );
    reg.revision += 1;
    reg.account = Some((id, sub));
    if persist {
        ensure!(
            !grant.refresh_token.is_empty() && grant.expires_in > 0,
            "No renewable ChatGPT grant"
        );
        reg.session = Some(Session {
            access_token: grant.access_token.clone(),
            refresh_token: grant.refresh_token,
            expires: now() + grant.expires_in,
        });
    }
    store.save()?;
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

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}
const SIGN_IN: &str = "Sign in with 'syl login chatgpt' first";
#[derive(Deserialize)]
struct Refresh {
    access_token: String,
    expires_in: u64,
    refresh_token: Option<String>,
    scope: Option<String>,
}
pub(super) async fn token(rejected: Option<String>) -> Result<String> {
    // Let an in-flight rotation finish and persist even if the caller cancels.
    tokio::spawn(async move {
        let mut store = Store::open().await?;
        renew(
            &mut store,
            rejected,
            &format!("{ISSUER}/api/accounts/oauth/token"),
        )
        .await
    })
    .await?
}

async fn renew(store: &mut Store, rejected: Option<String>, endpoint: &str) -> Result<String> {
    let session = store.reg.session.as_mut().context(SIGN_IN)?;
    if session.expires > now() + 90 && rejected.as_ref() != Some(&session.access_token) {
        return Ok(session.access_token.clone());
    }
    let id = &store.reg.account.as_ref().context(SIGN_IN)?.0;
    let response = super::client()?
        .post(endpoint)
        .form(&[
            ("grant_type", "refresh_token"),
            ("client_id", id),
            ("refresh_token", &session.refresh_token),
            ("resource", API),
        ])
        .send()
        .await?;
    if response.status().is_client_error() && response.status() != 429 {
        anyhow::bail!("ChatGPT session could not be renewed. Run syl login chatgpt")
    }
    let grant: Refresh = response.error_for_status()?.json().await?;
    ensure!(
        grant.scope.as_ref().is_none_or(|s| s
            .split_whitespace()
            .any(|x| x == "chatgpt.tokens.use.direct")),
        "ChatGPT plan use is disabled"
    );
    ensure!(
        !grant.access_token.is_empty() && grant.expires_in > 0,
        "Invalid renewed grant"
    );
    session.access_token = grant.access_token.clone();
    if let Some(t) = grant.refresh_token.filter(|t| !t.is_empty()) {
        session.refresh_token = t;
    }
    session.expires = now() + grant.expires_in;
    store.save()?;
    Ok(grant.access_token)
}
pub async fn command(action: &str) -> Result<()> {
    let http = super::client()?;
    if action == "login" {
        login(&http, true).await?;
        return Ok(());
    }
    let store = Store::open().await?;
    let Some(session) = store.reg.session.as_ref() else {
        println!("ChatGPT signed out");
        return Ok(());
    };
    if action == "auth-status" {
        println!(
            "ChatGPT registration saved. Access token expires in {} seconds. Refresh is automatic.",
            session.expires.saturating_sub(now())
        );
        return Ok(());
    }
    ensure!(action == "logout", "Unknown authentication command");
    let confirmed = logout(&http, store, &format!("{ISSUER}/api/accounts/oauth/revoke")).await?;
    println!("Signed out locally.");
    if !confirmed {
        eprintln!("Remote revocation was not confirmed. Disconnect Sylphrena in ChatGPT settings.")
    }
    Ok(())
}

async fn logout(http: &Client, mut store: Store, endpoint: &str) -> Result<bool> {
    let session = store.reg.session.take().context(SIGN_IN)?;
    let id = store.reg.account.as_ref().context(SIGN_IN)?.0.clone();
    store.reg.revision += 1;
    store.save()?;
    drop(store);
    let mut confirmed = false;
    for delay in [0, 1, 2] {
        tokio::time::sleep(Duration::from_secs(delay)).await;
        let r = http
            .post(endpoint)
            .timeout(Duration::from_secs(8))
            .form(&[
                ("token", session.refresh_token.as_str()),
                ("token_type_hint", "refresh_token"),
                ("client_id", id.as_str()),
            ])
            .send()
            .await;
        if let Ok(resp) = r {
            if resp.status() == 200 {
                confirmed = true;
                break;
            }
            if resp.status().is_client_error() {
                break;
            }
        }
    }
    Ok(confirmed)
}

#[tokio::test]
async fn renewal_rotates_once_and_persists_privately() {
    use std::os::unix::fs::PermissionsExt;
    use wiremock::{
        matchers::{body_string_contains, method},
        Mock, MockServer, ResponseTemplate,
    };
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(body_string_contains("refresh_token=old"))
        .and(body_string_contains("client_id=client"))
        .and(body_string_contains("grant_type=refresh_token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "access_token":"updated","refresh_token":"replacement","expires_in":3600
        })))
        .expect(1)
        .mount(&server)
        .await;
    let dir = tempfile::tempdir().unwrap();
    fs::write(
        dir.path().join("chatgpt-poc.json"),
        r#"{"host":"test","account":["client","subject"]}"#,
    )
    .unwrap();
    let mut store = Store::at(dir.path()).unwrap();
    assert_eq!(store.reg.host, "test");
    assert!(renew(&mut store, None, &server.uri()).await.is_err());
    store.reg.session = Some(Session {
        access_token: "expired".into(),
        refresh_token: "old".into(),
        expires: 0,
    });
    assert_eq!(
        renew(&mut store, None, &server.uri()).await.unwrap(),
        "updated"
    );
    drop(store);
    let mut reopened = Store::at(dir.path()).unwrap();
    assert_eq!(
        fs::metadata(&reopened.path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert_eq!(
        reopened.reg.session.as_ref().unwrap().refresh_token,
        "replacement"
    );
    // A late 401 for the previous access token must not rotate the new one.
    assert_eq!(
        renew(&mut reopened, Some("expired".into()), &server.uri())
            .await
            .unwrap(),
        "updated"
    );
}

#[tokio::test]
async fn logout_revokes_and_forgets_tokens_but_keeps_registration() {
    use wiremock::{
        matchers::{body_string_contains, method},
        Mock, MockServer, ResponseTemplate,
    };
    for status in [200, 400] {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::at(dir.path()).unwrap();
        store.reg.account = Some(("client".into(), "subject".into()));
        store.reg.session = Some(Session {
            access_token: "test".into(),
            refresh_token: "renewable".into(),
            expires: 0,
        });
        store.save().unwrap();
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(body_string_contains("token=renewable"))
            .and(body_string_contains("client_id=client"))
            .and(body_string_contains("token_type_hint=refresh_token"))
            .respond_with(ResponseTemplate::new(status))
            .expect(1)
            .mount(&server)
            .await;
        assert_eq!(
            logout(&super::client().unwrap(), store, &server.uri())
                .await
                .unwrap(),
            status == 200
        );
        let reopened = Store::at(dir.path()).unwrap();
        assert!(reopened.reg.session.is_none());
        assert_eq!(reopened.reg.account.unwrap().0, "client");
    }
}
