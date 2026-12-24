//! How a PC proves to the Shows service which one it is.
//!
//! Shows on each PC has an OpenBao device of its own, `<pc>-shows`, which may ask
//! for the Shows service's token and nothing else (nelsong6/openbao). Its key is a
//! file only this user can read, made the first time; its public half is
//! registered in that repository. The token lasts minutes and is held in memory.

use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use jsonwebtoken::{Algorithm, EncodingKey, Header, encode};
use p256::SecretKey;
use p256::elliptic_curve::rand_core::OsRng;
use p256::pkcs8::{DecodePrivateKey, EncodePrivateKey, EncodePublicKey, LineEnding};
use serde_json::{Value, json};

use crate::service::Token;

const OPENBAO: &str = "https://bao.home.romaine.life";
/// Ends the name of Shows' own device on a PC.
pub const DEVICE_SUFFIX: &str = "-shows";

pub struct SignIn {
    device: String,
    key: PathBuf,
    openbao: String,
    token: Mutex<Option<(String, Instant)>>,
}

impl SignIn {
    /// `key` is the file the key is kept in; it is made when first needed.
    pub fn new(computer: &str, key: PathBuf) -> SignIn {
        SignIn {
            device: format!("{}{DEVICE_SUFFIX}", computer.to_lowercase()),
            key,
            openbao: OPENBAO.into(),
            token: Mutex::new(None),
        }
    }

    #[cfg(test)]
    fn at(mut self, openbao: String) -> SignIn {
        self.openbao = openbao;
        self
    }

    pub fn device(&self) -> &str {
        &self.device
    }

    /// The public half, to register this PC with.
    pub fn public_key(&self) -> Result<String, String> {
        self.secret()?
            .public_key()
            .to_public_key_pem(LineEnding::LF)
            .map_err(|e| e.to_string())
    }

    pub fn into_token(self) -> Token {
        Box::new(move || self.token().map(Some))
    }

    fn secret(&self) -> Result<SecretKey, String> {
        let at = |e: String| format!("the key {}: {e}", self.key.display());
        match std::fs::read_to_string(&self.key) {
            Ok(pem) => SecretKey::from_pkcs8_pem(&pem).map_err(|e| at(e.to_string())),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                let made = SecretKey::random(&mut OsRng);
                let pem = made
                    .to_pkcs8_pem(LineEnding::LF)
                    .map_err(|e| at(e.to_string()))?;
                write_private(&self.key, pem.as_bytes()).map_err(|e| at(e.to_string()))?;
                Ok(made)
            }
            Err(e) => Err(at(e.to_string())),
        }
    }

    /// A token good for at least another minute.
    fn token(&self) -> Result<String, String> {
        let mut held = self.token.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((token, until)) = &*held
            && Instant::now() + Duration::from_secs(60) < *until
        {
            return Ok(token.clone());
        }
        let now = chrono::Utc::now().timestamp();
        let said = json!({
            "aud": OPENBAO, "iss": "home-device", "sub": self.device,
            "iat": now, "exp": now + 120, "jti": uuid::Uuid::new_v4().to_string(),
        });
        let pem = self
            .secret()?
            .to_pkcs8_pem(LineEnding::LF)
            .map_err(|e| e.to_string())?;
        let key = EncodingKey::from_ec_pem(pem.as_bytes()).map_err(|e| e.to_string())?;
        let jwt = encode(&Header::new(Algorithm::ES256), &said, &key).map_err(|e| e.to_string())?;

        let agent: ureq::Agent = ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(5)))
            .http_status_as_error(false)
            .build()
            .into();
        let answer = |sent: Result<ureq::http::Response<ureq::Body>, ureq::Error>| {
            let text = sent
                .and_then(|mut r| r.body_mut().read_to_string())
                .map_err(|e| format!("signing in: {e}"))?;
            serde_json::from_str::<Value>(&text).map_err(|e| format!("signing in: {e}"))
        };
        let login = answer(
            agent
                .post(format!("{}/v1/auth/device-{}/login", self.openbao, self.device))
                .send(json!({"role": "login", "jwt": jwt}).to_string()),
        )?;
        let client = login["auth"]["client_token"]
            .as_str()
            .ok_or_else(|| format!("OpenBao refused {}: {}", self.device, login["errors"]))?;
        let given = answer(
            agent
                .get(format!("{}/v1/identity/oidc/token/shows", self.openbao))
                .header("X-Vault-Token", client)
                .call(),
        )?;
        let token = given["data"]["token"]
            .as_str()
            .ok_or_else(|| format!("OpenBao gave {} no token: {}", self.device, given["errors"]))?
            .to_string();
        let lasts = given["data"]["ttl"].as_u64().unwrap_or(300);
        *held = Some((token.clone(), Instant::now() + Duration::from_secs(lasts)));
        Ok(token)
    }
}

/// A new file only this user can read, whole or not there at all.
fn write_private(path: &Path, bytes: &[u8]) -> io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let temporary = path.with_extension("tmp");
    let mut file = options.open(&temporary)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    drop(file);
    std::fs::rename(&temporary, path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Read};

    /// An OpenBao that answers a login and a token, checking the login's
    /// signature against the registered half.
    fn openbao(public: String, logins: usize) -> (String, std::thread::JoinHandle<()>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = format!("http://{}", listener.local_addr().unwrap());
        let served = std::thread::spawn(move || {
            for at in 0..logins * 2 {
                let (socket, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(socket);
                let (mut head, mut length) = (String::new(), 0);
                loop {
                    let mut line = String::new();
                    reader.read_line(&mut line).unwrap();
                    if let Some(n) = line.to_lowercase().strip_prefix("content-length:") {
                        length = n.trim().parse().unwrap();
                    }
                    if line.trim().is_empty() {
                        break;
                    }
                    head.push_str(&line);
                }
                let mut body = vec![0; length];
                reader.read_exact(&mut body).unwrap();
                let answer = if at % 2 == 0 {
                    assert!(head.starts_with("POST /v1/auth/device-den-shows/login "));
                    let body: Value = serde_json::from_slice(&body).unwrap();
                    let mut check = jsonwebtoken::Validation::new(Algorithm::ES256);
                    check.set_audience(&[OPENBAO]);
                    check.set_issuer(&["home-device"]);
                    check.sub = Some("den-shows".into());
                    let key = jsonwebtoken::DecodingKey::from_ec_pem(public.as_bytes()).unwrap();
                    jsonwebtoken::decode::<Value>(body["jwt"].as_str().unwrap(), &key, &check)
                        .unwrap();
                    json!({"auth": {"client_token": "client"}})
                } else {
                    assert!(head.starts_with("GET /v1/identity/oidc/token/shows "));
                    assert!(head.to_lowercase().contains("x-vault-token: client"));
                    json!({"data": {"token": "for-shows", "ttl": 300}})
                }
                .to_string();
                let mut socket = reader.into_inner();
                write!(
                    socket,
                    "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{answer}",
                    answer.len()
                )
                .unwrap();
            }
        });
        (address, served)
    }

    #[test]
    fn a_pc_signs_in_with_its_own_key_and_reuses_the_token() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("key.pem");
        let public = SignIn::new("DEN", file.clone()).public_key().unwrap();
        // The key outlives the run that made it.
        assert_eq!(SignIn::new("den", file.clone()).public_key().unwrap(), public);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&file).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        let (address, served) = openbao(public, 1);
        let token = SignIn::new("den", file).at(address).into_token();
        assert_eq!(token().unwrap().as_deref(), Some("for-shows"));
        assert_eq!(token().unwrap().as_deref(), Some("for-shows"));
        served.join().unwrap();
    }
}
