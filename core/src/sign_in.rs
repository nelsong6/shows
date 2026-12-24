//! How a PC proves to the Shows service which one it is.
//!
//! Shows has no key of its own. It signs in to OpenBao as the PC, with the one key
//! the PC has for everything (nelsong6/openbao, `pc/admin.sh --as pc key`): made in
//! its security chip, which alone can use it. The PC's token is swapped at once for
//! the Shows service's own and given back; that one lasts minutes and is held in memory.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use base64::Engine;
use base64::prelude::BASE64_URL_SAFE_NO_PAD;
use serde_json::{Value, json};

use crate::service::Token;

const OPENBAO: &str = "https://bao.home.romaine.life";

/// Signs a message with the PC's key: ES256, r and s of 32 bytes each.
type Sign = Box<dyn Fn(&[u8]) -> Result<[u8; 64], String> + Send + Sync>;

pub struct SignIn {
    device: String,
    sign: Sign,
    openbao: String,
    token: Mutex<Option<(String, Instant)>>,
}

impl SignIn {
    /// `keys` is the folder with the PC's key, `pc.pub` and `pc.priv`, sealed by its chip.
    pub fn new(computer: &str, keys: PathBuf) -> SignIn {
        SignIn::signing(computer, Box::new(move |said| chip_signs(&keys, said)))
    }

    fn signing(computer: &str, sign: Sign) -> SignIn {
        SignIn {
            device: computer.to_lowercase(),
            sign,
            openbao: OPENBAO.into(),
            token: Mutex::new(None),
        }
    }

    pub fn into_token(self) -> Token {
        Box::new(move || self.token().map(Some))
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
        let part = |v: &Value| BASE64_URL_SAFE_NO_PAD.encode(v.to_string());
        let said = format!("{}.{}", part(&json!({"alg": "ES256", "typ": "JWT"})), part(&said));
        let signature = (self.sign)(said.as_bytes())?;
        let jwt = format!("{said}.{}", BASE64_URL_SAFE_NO_PAD.encode(signature));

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
        );
        // The PC's token may do far more than Shows needs, so it isn't left to run out.
        if let Err(e) = agent
            .post(format!("{}/v1/auth/token/revoke-self", self.openbao))
            .header("X-Vault-Token", client)
            .send_empty()
        {
            log::warn!("the PC's token wasn't given back, and ends in minutes: {e}");
        }
        let given = given?;
        let token = given["data"]["token"]
            .as_str()
            .ok_or_else(|| format!("OpenBao gave {} no token: {}", self.device, given["errors"]))?
            .to_string();
        let lasts = given["data"]["ttl"].as_u64().unwrap_or(300);
        *held = Some((token.clone(), Instant::now() + Duration::from_secs(lasts)));
        Ok(token)
    }
}

/// Has the chip sign, as `pc/admin.sh` does: its parent key is made anew from the
/// chip's own seed, always the same one, and nothing is left in the chip.
fn chip_signs(keys: &Path, said: &[u8]) -> Result<[u8; 64], String> {
    let (public, private) = (keys.join("pc.pub"), keys.join("pc.priv"));
    if !private.exists() {
        return Err(format!("this PC has no sign-in yet ({})", private.display()));
    }
    let work = std::env::temp_dir().join(format!("shows-sign-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir(&work).map_err(|e| format!("signing in: {e}"))?;
    let signed = (|| {
        let (parent, key) = (work.join("parent"), work.join("key"));
        let (message, signature) = (work.join("said"), work.join("signature"));
        std::fs::write(&message, said).map_err(|e| format!("signing in: {e}"))?;
        // Spelled out as there: another template is another parent, under which the key doesn't load.
        let attributes =
            "fixedtpm|fixedparent|sensitivedataorigin|userwithauth|noda|restricted|decrypt";
        tpm2(
            Command::new("tpm2_createprimary")
                .args(["-Q", "-C", "o", "-g", "sha256", "-G", "ecc256:aes128cfb", "-a", attributes])
                .arg("-c")
                .arg(&parent),
        )?;
        tpm2(
            Command::new("tpm2_load")
                .arg("-Q")
                .arg("-C")
                .arg(&parent)
                .arg("-u")
                .arg(&public)
                .arg("-r")
                .arg(&private)
                .arg("-c")
                .arg(&key),
        )?;
        tpm2(
            Command::new("tpm2_sign")
                .arg("-Q")
                .arg("-c")
                .arg(&key)
                .args(["-g", "sha256", "-s", "ecdsa", "-f", "plain", "-o"])
                .arg(&signature)
                .arg(&message),
        )?;
        let der = std::fs::read(&signature).map_err(|e| format!("signing in: {e}"))?;
        raw_signature(&der).ok_or_else(|| "the chip's signature isn't one of P-256".to_string())
    })();
    let _ = std::fs::remove_dir_all(&work);
    signed
}

fn tpm2(command: &mut Command) -> Result<(), String> {
    let name = command.get_program().to_string_lossy().into_owned();
    let out = command
        .env("TPM2TOOLS_TCTI", "device:/dev/tpmrm0")
        .output()
        .map_err(|e| format!("{name}: {e}"))?;
    if out.status.success() {
        return Ok(());
    }
    let said = String::from_utf8_lossy(&out.stderr);
    Err(format!("{name}: {}", said.lines().last().unwrap_or("failed")))
}

/// The tools give r and s as DER, a sequence of two integers; a JWT has them bare.
fn raw_signature(der: &[u8]) -> Option<[u8; 64]> {
    let mut rest = der.strip_prefix(&[0x30])?.get(1..)?;
    let mut raw = [0; 64];
    for half in raw.chunks_exact_mut(32) {
        let (&length, after) = rest.strip_prefix(&[0x02])?.split_first()?;
        let mut number = after.get(..length as usize)?;
        rest = &after[length as usize..];
        while let Some((0, less)) = number.split_first() {
            number = less;
        }
        half.get_mut(32usize.checked_sub(number.len())?..)?
            .copy_from_slice(number);
    }
    rest.is_empty().then_some(raw)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Read, Write};

    use p256::ecdsa::signature::Signer;
    use p256::ecdsa::{Signature, SigningKey};
    use p256::elliptic_curve::rand_core::OsRng;
    use p256::pkcs8::{EncodePublicKey, LineEnding};

    /// An OpenBao that answers a login and a token, checking the login's
    /// signature against the registered half.
    fn openbao(public: String, logins: usize) -> (String, std::thread::JoinHandle<()>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = format!("http://{}", listener.local_addr().unwrap());
        let served = std::thread::spawn(move || {
            for at in 0..logins * 3 {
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
                let answer = if at % 3 == 0 {
                    assert!(head.starts_with("POST /v1/auth/device-den/login "));
                    let body: Value = serde_json::from_slice(&body).unwrap();
                    let mut check = jsonwebtoken::Validation::new(jsonwebtoken::Algorithm::ES256);
                    check.set_audience(&[OPENBAO]);
                    check.set_issuer(&["home-device"]);
                    check.sub = Some("den".into());
                    let key = jsonwebtoken::DecodingKey::from_ec_pem(public.as_bytes()).unwrap();
                    jsonwebtoken::decode::<Value>(body["jwt"].as_str().unwrap(), &key, &check)
                        .unwrap();
                    json!({"auth": {"client_token": "client"}})
                } else if at % 3 == 2 {
                    assert!(head.starts_with("POST /v1/auth/token/revoke-self "));
                    assert!(head.to_lowercase().contains("x-vault-token: client"));
                    json!({})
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

    fn key() -> (String, Sign) {
        let key = SigningKey::random(&mut OsRng);
        let public = key.verifying_key().to_public_key_pem(LineEnding::LF).unwrap();
        let sign = move |said: &[u8]| {
            let signature: Signature = key.sign(said);
            raw_signature(signature.to_der().as_bytes()).ok_or_else(|| "not raw".to_string())
        };
        (public, Box::new(sign))
    }

    #[test]
    fn shows_signs_in_as_the_pc_gives_its_token_back_and_reuses_shows_own() {
        let (public, sign) = key();
        let (address, served) = openbao(public, 1);
        let mut sign_in = SignIn::signing("DEN", sign);
        sign_in.openbao = address;
        let token = sign_in.into_token();
        assert_eq!(token().unwrap().as_deref(), Some("for-shows"));
        assert_eq!(token().unwrap().as_deref(), Some("for-shows"));
        served.join().unwrap();
    }

    #[test]
    fn a_signature_comes_out_bare_whatever_its_numbers_lengths() {
        let key = SigningKey::random(&mut OsRng);
        // Enough that some numbers have a leading zero, or lack a byte.
        for n in 0..2000u32 {
            let signature: Signature = key.sign(&n.to_be_bytes());
            let raw = raw_signature(signature.to_der().as_bytes()).unwrap();
            assert_eq!(raw[..], signature.to_bytes()[..]);
        }
        assert!(raw_signature(b"").is_none());
        assert!(raw_signature(&[0x30, 4, 2, 9, 1, 1]).is_none());
    }

    #[test]
    fn a_pc_without_its_key_says_so() {
        let dir = tempfile::tempdir().unwrap();
        let said = SignIn::new("den", dir.path().into()).token().unwrap_err();
        assert!(said.contains("no sign-in yet"), "{said}");
    }
}
