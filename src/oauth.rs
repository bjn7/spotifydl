#![allow(unused)]

use anyhow::{Result, anyhow};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use colored::Colorize;
use rand::RngExt;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::time::{SystemTime, UNIX_EPOCH};
use std::{collections::HashMap, time::Duration};
use tokio::{
    fs,
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
};

use crate::totp::totp;
use crate::utils::get_base_dir;

const CLIENT_ID: &str = "d8a5ed958d274c2e8ee717e6a4b0971d";
const REDIRECT_URI: &str = "http://127.0.0.1:8889/callback";
const SCOPES: &str = "";

#[derive(Serialize, Deserialize, Debug)]
pub struct Oauth {
    access_token: String,
    // token_type: String,
    // scope: String,
    expires_in: u64,
    refresh_token: String,
}

const OAUTH_FILE_NAME: &str = ".oauth";

impl Oauth {
    /// Initially, was coding using oauth, falls under developer ploicy
    /// HOwever, some "not so developer friendly" ploicy made it immpossibel to
    /// have this nice feature, Hence I had to reverse
    pub async fn initialize_new_oauth_system() -> Result<Self> {
        todo!()
    }

    /// Initializes the OAuth session either from cache or by starting the flow
    pub async fn initialize() -> Result<Self> {
        if let Some(cached) = Self::load_from_file().await? {
            Ok(cached)
        } else {
            Self::start_oauth_flow().await
        }
    }

    pub async fn start_oauth_flow() -> Result<Self> {
        let pkce_verifier = rand::rng()
            .sample_iter(&rand::distr::Alphanumeric)
            .take(64)
            .map(char::from)
            .collect::<String>();
        let pkce_hash = Sha256::digest(pkce_verifier.as_bytes());
        let pkce_challenge = URL_SAFE_NO_PAD.encode(pkce_hash);
        let auth_url = format!(
            "https://accounts.spotify.com/authorize?response_type=code&client_id={}&scope={}&code_challenge_method=S256&code_challenge={}&redirect_uri={}",
            CLIENT_ID,
            SCOPES.replace(" ", "%20"),
            pkce_challenge,
            REDIRECT_URI,
        );

        println!("{}", "Login at:".red().bold());
        println!("{auth_url}");
        print!("{}", "CTRL + Left-Click ".cyan().bold());
        println!("{}", "the URL to open it in your browser...".cyan());

        let code = capture_oauth_code().await?;
        let auth_data = exchange_code_for_token(&code, &pkce_verifier).await?;
        let auth = Self {
            access_token: auth_data.access_token,
            expires_in: Self::get_expire_timestamp(auth_data.expires_in),
            refresh_token: auth_data.refresh_token,
        };

        auth.save_to_file().await?;
        println!("{}", "SUCCESS!".green().bold());

        Ok(auth)
    }

    pub async fn get_access_token(&mut self) -> Result<&String> {
        if self.has_token_expired() {
            self.refresh_token().await?;
        }
        Ok(&self.access_token)
    }

    fn has_token_expired(&self) -> bool {
        Self::get_expire_timestamp(0) >= self.expires_in
    }

    async fn save_to_file(&self) -> Result<()> {
        let file_path = get_base_dir().join(OAUTH_FILE_NAME);
        let json = serde_json::to_string(&self)?;
        let mut file = fs::File::create(file_path).await?;
        file.write_all(json.as_bytes()).await?;
        Ok(())
    }

    fn get_expire_timestamp(expires_in: u64) -> u64 {
        (SystemTime::now() + Duration::from_secs(expires_in))
            .duration_since(UNIX_EPOCH)
            .expect("System time is invalid")
            .as_secs()
    }

    async fn refresh_token(&mut self) -> Result<()> {
        let http = Client::new();

        let mut params = HashMap::new();
        params.insert("client_id", CLIENT_ID);
        params.insert("grant_type", "refresh_token");
        params.insert("refresh_token", &self.refresh_token);

        let response = http
            .post("https://accounts.spotify.com/api/token")
            .form(&params)
            .send()
            .await?
            .error_for_status()?;

        #[derive(Deserialize)]
        struct RefreshTokenResponse {
            access_token: String,
            expires_in: u64,
            refresh_token: Option<String>,
        }

        let data: RefreshTokenResponse = response.json().await?;
        self.access_token = data.access_token;
        self.expires_in = Oauth::get_expire_timestamp(data.expires_in);
        if let Some(refresh_token) = data.refresh_token {
            self.refresh_token = refresh_token;
        }

        self.save_to_file().await?;
        Ok(())
    }

    async fn load_from_file() -> Result<Option<Self>> {
        let file_path = get_base_dir().join(OAUTH_FILE_NAME);
        match fs::read_to_string(file_path).await {
            Ok(json) => {
                let mut auth: Oauth = serde_json::from_str(&json)?;
                if auth.has_token_expired() {
                    auth.refresh_token().await?;
                }
                Ok(Some(auth))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.into()),
        }
    }
}

async fn capture_oauth_code() -> Result<String> {
    let listener = TcpListener::bind("127.0.0.1:8889").await?;
    let (mut socket, _) = listener.accept().await?;
    let mut buffer = [0; 1024];
    let n = socket.read(&mut buffer).await?;
    let request_line = String::from_utf8_lossy(&buffer[..n]);

    let first_line = request_line
        .lines()
        .next()
        .ok_or_else(|| anyhow!("Empty callback request"))?;
    let path = first_line
        .split_whitespace()
        .nth(1)
        .ok_or_else(|| anyhow!("Invalid request"))?;
    let query = path
        .splitn(2, '?')
        .nth(1)
        .ok_or_else(|| anyhow!("No query in callback"))?;

    let mut code_opt = None;
    let mut error_opt = None;

    for pair in query.split('&') {
        let mut kv = pair.splitn(2, '=');
        match (kv.next(), kv.next()) {
            (Some("code"), Some(code)) => code_opt = Some(code.to_string()),
            (Some("error"), Some(err)) => error_opt = Some(err.to_string()),
            _ => {}
        }
    }

    let reply = if let Some(code) = code_opt {
        socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\n\r\nSuccessfully logged in, you can close this window.").await?;
        code
    } else if let Some(err) = error_opt {
        socket
            .write_all(
                format!(
                    "HTTP/1.1 400 Bad Request\r\nContent-Type: text/plain\r\n\r\nError: {}",
                    err
                )
                .as_bytes(),
            )
            .await?;
        return Err(anyhow!("OAuth error: {}", err));
    } else {
        socket.write_all(b"HTTP/1.1 400 Bad Request\r\nContent-Type: text/plain\r\n\r\nNo code or error in callback").await?;
        return Err(anyhow!("Callback query missing 'code' and 'error'"));
    };

    socket.shutdown().await?;
    Ok(reply)
}

/// Exchanges authorization code for tokens
async fn exchange_code_for_token(code: &str, pkce_verifier: &str) -> Result<Oauth> {
    let client = Client::new();
    let mut params = HashMap::new();
    params.insert("grant_type", "authorization_code");
    params.insert("client_id", CLIENT_ID);
    params.insert("code", code);
    params.insert("redirect_uri", REDIRECT_URI);
    params.insert("code_verifier", pkce_verifier);

    let response = client
        .post("https://accounts.spotify.com/api/token")
        .form(&params)
        .send()
        .await?
        .error_for_status()?;

    Ok(response.json().await?)
}

#[derive(Serialize, Deserialize, Debug)]
pub struct InternalOauth {
    #[serde(rename = "clientId")]
    client_id: String,
    // token_type: String,
    // scope: String,
    #[serde(rename = "accessToken")]
    access_token: String,
    #[serde(rename = "accessTokenExpirationTimestampMs")]
    expires_at: u128,
}
impl InternalOauth {
    pub async fn initialize() -> Result<Self> {
        let totp_code = totp();
        let oauth = reqwest::get(format!(
            "https://open.spotify.com/api/token?reason=init&productType=web-player&totp={totp_code}&totpServer={totp_code}&totpVer=61",
        ))
        .await?
        .error_for_status()?
        .json::<InternalOauth>()
        .await?;
        Ok(oauth)
    }
    pub async fn get_access_token(&mut self) -> Result<&String> {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("Invalid system time.")
            .as_millis();

        if now >= self.expires_at {
            let totp_code = totp();
            let url = format!(
                "https://open.spotify.com/api/token?reason=init&productType=web-player&totp={totp}&totpServer={totp}&totpVer=61",
                totp = totp_code
            );

            let refreshed = reqwest::get(url)
                .await?
                .error_for_status()?
                .json::<InternalOauth>()
                .await?;
            self.access_token = refreshed.access_token;
            self.client_id = refreshed.client_id;
            self.expires_at = refreshed.expires_at;
        }

        Ok(&self.access_token)
    }
}
