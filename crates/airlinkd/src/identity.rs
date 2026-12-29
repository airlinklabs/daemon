use base64::{Engine, prelude::BASE64_URL_SAFE_NO_PAD as B64};
use ed25519_dalek::{Signer, SigningKey, Verifier, VerifyingKey};
use serde::Deserialize;
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

pub fn random<const N: usize>() -> [u8; N] {
    let mut b = [0; N];
    getrandom::fill(&mut b).expect("the system has a random source");
    b
}
pub fn random_id() -> String {
    hex::encode(random::<16>())
}

pub fn load_or_create(path: &Path) -> anyhow::Result<SigningKey> {
    if let Ok(b) = std::fs::read(path) {
        return Ok(SigningKey::from_bytes(
            b.as_slice().try_into().map_err(|_| anyhow::anyhow!("{} is damaged", path.display()))?,
        ));
    }
    let k = SigningKey::from_bytes(&random());
    if let Some(p) = path.parent() {
        std::fs::create_dir_all(p)?;
    }
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?
        .write_all(&k.to_bytes())?;
    Ok(k)
}
pub fn public(k: &SigningKey) -> String {
    B64.encode(k.verifying_key().to_bytes())
}
pub fn answer(k: &SigningKey, nonce: &[u8], panel: &str, node: &str) -> Vec<u8> {
    k.sign(&[b"airlink-node-auth", nonce, panel.as_bytes(), node.as_bytes()].concat()).to_bytes().to_vec()
}

#[derive(Debug, Clone, Deserialize)]
pub struct Claims {
    pub iss: String,
    pub aud: String,
    pub sub: String,
    pub srv: String,
    #[serde(default)]
    pub scp: Vec<String>,
    pub jti: String,
    #[serde(default)]
    pub one: bool,
    pub iat: i64,
    pub exp: i64,
    /// Seconds a long-lived connection may stay open after it was authorized.
    #[serde(default = "session")]
    pub ses: u64,
}
fn session() -> u64 {
    600
}
impl Claims {
    pub fn can(&self, p: &str) -> bool {
        self.scp.iter().any(|s| s == p)
    }
}

pub fn verify(token: &str, key: &VerifyingKey, panel: &str, node: &str, now: i64) -> Option<Claims> {
    let (signed, sig) = token.rsplit_once('.')?;
    let (head, body) = signed.split_once('.')?;
    let head: serde_json::Value = serde_json::from_slice(&B64.decode(head).ok()?).ok()?;
    if head.get("alg")? != "EdDSA" {
        return None;
    }
    key.verify(signed.as_bytes(), &ed25519_dalek::Signature::from_slice(&B64.decode(sig).ok()?).ok()?)
        .ok()?;
    let c: Claims = serde_json::from_slice(&B64.decode(body).ok()?).ok()?;
    // Clocks of panel and node may differ a little.
    (c.iss == panel && c.aud == node && now < c.exp + 30 && c.iat < now + 60).then_some(c)
}
pub fn parse_key(s: &str) -> Option<VerifyingKey> {
    VerifyingKey::from_bytes(B64.decode(s).ok()?.as_slice().try_into().ok()?).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    fn token(k: &SigningKey, body: &str) -> String {
        let s = format!("{}.{}", B64.encode(r#"{"alg":"EdDSA"}"#), B64.encode(body));
        format!("{s}.{}", B64.encode(k.sign(s.as_bytes()).to_bytes()))
    }
    #[test]
    fn tokens_are_bound_to_panel_node_time_and_key() {
        let k = SigningKey::from_bytes(&random());
        let v = k.verifying_key();
        let t = token(
            &k,
            r#"{"iss":"p","aud":"n","sub":"u","srv":"s","scp":["a"],"jti":"1","iat":100,"exp":160}"#,
        );
        assert!(verify(&t, &v, "p", "n", 120).unwrap().can("a"));
        assert!(verify(&t, &v, "x", "n", 120).is_none());
        assert!(verify(&t, &v, "p", "other", 120).is_none());
        assert!(verify(&t, &v, "p", "n", 191).is_none());
        assert!(verify(&t, &SigningKey::from_bytes(&random()).verifying_key(), "p", "n", 120).is_none());
        let mut bad = t.clone().into_bytes();
        bad[30] ^= 1;
        assert!(verify(&String::from_utf8_lossy(&bad), &v, "p", "n", 120).is_none());
    }
}
