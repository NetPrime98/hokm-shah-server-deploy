//! JWT auth. This milestone ships a guest/dev login only; real phone /
//! Google auth is a later owner-approved feature. Providers implement
//! [`AuthProvider`] and plug in without touching rooms or tables.

use crate::repo::{now_unix, RepoError, UserRecord, UserRepository};
use async_trait::async_trait;
use jsonwebtoken::{
    decode, decode_header, encode, Algorithm, DecodingKey, EncodingKey, Header, Validation,
};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use std::time::Duration;
use uuid::Uuid;

/// JWT claims.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Claims {
    /// User id.
    pub sub: Uuid,
    /// Display name at issue time.
    pub name: String,
    pub iat: i64,
    pub exp: i64,
}

/// Issues a signed JWT for a user.
pub fn issue_token(
    secret: &str,
    user: &UserRecord,
    ttl: Duration,
) -> Result<String, jsonwebtoken::errors::Error> {
    let now = now_unix();
    let claims = Claims {
        sub: user.id,
        name: user.display_name.clone(),
        iat: now,
        exp: now + ttl.as_secs() as i64,
    };
    encode(
        &Header::default(),
        &claims,
        &EncodingKey::from_secret(secret.as_bytes()),
    )
}

/// Verifies a JWT and returns its claims.
pub fn verify_token(secret: &str, token: &str) -> Result<Claims, jsonwebtoken::errors::Error> {
    let data = decode::<Claims>(
        token,
        &DecodingKey::from_secret(secret.as_bytes()),
        &Validation::default(),
    )?;
    Ok(data.claims)
}

/// A login provider. Guest now; phone/Google later.
#[async_trait]
pub trait AuthProvider: Send + Sync {
    /// Authenticates (or registers) a user from provider credentials.
    /// `credential` is the display name for guest login.
    async fn login(&self, credential: &str) -> Result<UserRecord, RepoError>;
}

/// Guest/dev provider: creates a fresh user per login.
pub struct GuestProvider {
    users: Arc<dyn UserRepository>,
}

impl GuestProvider {
    pub fn new(users: Arc<dyn UserRepository>) -> Self {
        Self { users }
    }
}

#[async_trait]
impl AuthProvider for GuestProvider {
    async fn login(&self, display_name: &str) -> Result<UserRecord, RepoError> {
        self.users.create_user(display_name).await
    }
}

/// Validates a display name: 1..=32 chars, no control characters.
pub fn validate_display_name(name: &str) -> Option<String> {
    let trimmed = name.trim();
    if trimmed.is_empty() || trimmed.chars().count() > 32 {
        return None;
    }
    if trimmed.chars().any(|c| c.is_control()) {
        return None;
    }
    Some(trimmed.to_string())
}

/// Google ID-token claims we rely on.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GoogleClaims {
    pub sub: String,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub email: Option<String>,
    pub aud: String,
    pub iss: String,
    pub exp: i64,
}

/// Verifies a Google ID token against a JWKS document (fetched from
/// https://www.googleapis.com/oauth2/v3/certs by the caller):
/// RS256 signature by `kid`, issuer, audience (our Web client ID)
/// and expiry. Pure function so tests can use mocked keys.
pub fn verify_google_id_token(
    token: &str,
    jwks: &serde_json::Value,
    audience: &str,
) -> Result<GoogleClaims, String> {
    let header = decode_header(token).map_err(|e| e.to_string())?;
    if header.alg != Algorithm::RS256 {
        return Err("unexpected alg".into());
    }
    let kid = header.kid.ok_or("missing kid")?;
    let key = jwks
        .get("keys")
        .and_then(|k| k.as_array())
        .and_then(|keys| {
            keys.iter()
                .find(|k| k.get("kid").and_then(|v| v.as_str()) == Some(kid.as_str()))
        })
        .ok_or("unknown kid")?;
    let n = key.get("n").and_then(|v| v.as_str()).ok_or("missing n")?;
    let e = key.get("e").and_then(|v| v.as_str()).ok_or("missing e")?;
    let decoding = DecodingKey::from_rsa_components(n, e).map_err(|e| e.to_string())?;
    let mut validation = Validation::new(Algorithm::RS256);
    validation.set_audience(&[audience]);
    validation.set_issuer(&["https://accounts.google.com", "accounts.google.com"]);
    let data = decode::<GoogleClaims>(token, &decoding, &validation).map_err(|e| e.to_string())?;
    Ok(data.claims)
}

/// Fetches Google's JWKS. Network call; cached by caller if desired.
pub async fn fetch_google_jwks() -> Result<serde_json::Value, String> {
    let resp = reqwest::get("https://www.googleapis.com/oauth2/v3/certs")
        .await
        .map_err(|e| e.to_string())?;
    resp.json::<serde_json::Value>()
        .await
        .map_err(|e| e.to_string())
}

/// Username rules (owner decision 2026-12-14): any name the user
/// wants, 3..=20 chars, English letters / digits / `_` / `-` only.
/// No Persian or other scripts, and no extra restrictions beyond
/// length, charset and uniqueness (checked by the repository).
pub fn validate_username(name: &str) -> Option<String> {
    let trimmed = name.trim();
    let count = trimmed.chars().count();
    if !(3..=20).contains(&count) {
        return None;
    }
    let ok = trimmed
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
    if !ok {
        return None;
    }
    Some(trimmed.to_string())
}

/// Suggestions when a username is taken (kept inside the rules).
pub fn username_suggestions(base: &str) -> Vec<String> {
    let stem: String = base.chars().take(17).collect();
    vec![
        format!("{stem}_1"),
        format!("{stem}-shah"),
        format!("{stem}2"),
    ]
    .into_iter()
    .filter(|s| validate_username(s).is_some())
    .collect()
}

/// Derives a username base from a Google profile (owner
/// 2026-12-28: «خودکار از گوگل بگیر»): display name first, email
/// prefix when the name has no usable English letters (e.g. a
/// Persian name). Sanitized to the username rules; uniqueness
/// numbering is the caller's job ([`username_candidate`]).
pub fn derive_username_base(name: Option<&str>, email: Option<&str>) -> String {
    fn sanitize(raw: &str) -> String {
        let mut out = String::new();
        for c in raw.chars() {
            let c = c.to_ascii_lowercase();
            if c.is_ascii_alphanumeric() || c == '-' {
                out.push(c);
            } else if (c == ' ' || c == '.' || c == '_') && !out.ends_with('_') && !out.is_empty() {
                out.push('_');
            }
        }
        let out: String = out.trim_matches(['_', '-']).chars().take(20).collect();
        out.trim_end_matches(['_', '-']).to_string()
    }
    let from_name = name.map(sanitize).unwrap_or_default();
    if from_name.len() >= 3 {
        return from_name;
    }
    let from_email = email
        .and_then(|e| e.split('@').next())
        .map(sanitize)
        .unwrap_or_default();
    if from_email.len() >= 3 {
        return from_email;
    }
    // Nothing usable (Persian name, short email): a friendly base
    // the numbering step makes unique.
    if from_name.is_empty() && from_email.is_empty() {
        "shah_player".to_string()
    } else {
        format!("{}_shah", if from_name.is_empty() { from_email } else { from_name })
    }
}

/// Nth candidate for a derived base: base, base2, base3, ...
/// always inside the 3..=20 username rules.
pub fn username_candidate(base: &str, n: u32) -> String {
    if n <= 1 {
        return base.chars().take(20).collect();
    }
    let suffix = n.to_string();
    let stem: String = base.chars().take(20 - suffix.len()).collect();
    format!("{}{}", stem.trim_end_matches(['_', '-']), suffix)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::repo::InMemoryRepo;

    #[tokio::test]
    async fn guest_login_and_jwt_round_trip() {
        let repo: Arc<dyn UserRepository> = Arc::new(InMemoryRepo::new());
        let provider = GuestProvider::new(repo);
        let user = provider.login("مهران").await.unwrap();
        let token = issue_token("secret", &user, Duration::from_secs(3600)).unwrap();
        let claims = verify_token("secret", &token).unwrap();
        assert_eq!(claims.sub, user.id);
        assert_eq!(claims.name, "مهران");
        assert!(verify_token("wrong-secret", &token).is_err());
        assert!(verify_token("secret", "not-a-token").is_err());
    }

    #[test]
    fn expired_token_rejected() {
        let user = UserRecord {
            id: Uuid::new_v4(),
            display_name: "x".into(),
            username: None,
            google_sub: None,
            email: None,
            device_id: None,
            avatar_id: 1,
            created_at: 0,
            username_changed_at: None,
        };
        // Negative TTL via manual claims: issue with 0 ttl then backdate by
        // crafting an already-expired token.
        let claims = Claims {
            sub: user.id,
            name: user.display_name.clone(),
            iat: now_unix() - 7200,
            exp: now_unix() - 3600,
        };
        let token = encode(
            &Header::default(),
            &claims,
            &EncodingKey::from_secret(b"secret"),
        )
        .unwrap();
        assert!(verify_token("secret", &token).is_err());
    }

    #[test]
    fn display_name_validation() {
        assert_eq!(validate_display_name("  مهران ").as_deref(), Some("مهران"));
        assert_eq!(validate_display_name(""), None);
        assert_eq!(validate_display_name(&"a".repeat(33)), None);
        assert_eq!(validate_display_name("a\nb"), None);
    }

    #[test]
    fn google_id_token_verifies_with_mocked_jwks() {
        // Throwaway RSA key generated for this test only.
        let pem = r#"-----BEGIN PRIVATE KEY-----
MIIEvQIBADANBgkqhkiG9w0BAQEFAASCBKcwggSjAgEAAoIBAQCZ3/uRDuzs4lBl
8Gfrv3gMMdGxDSpFPAxpKKQxLHBY3T+/kqnLv73xTJ2e7IZcQVk7sxMXMASqJojn
IHwdUIpzcdo9POhXIbmuNDrbPYle1fhmyp9YyaPLZJK2vgp7oyXjbaOksihiQ4B+
sX0/2OInYLtPKncs8Sj4eTllU+FML93+EXPzpZRM0ThUAVY7ucvkm2m8m8Q67vnJ
KpeQY/j4+c7y4GMlN7EEbwbkwYQca3Bag9dEP1NseIFbB1OXXiamovchfWYjC6Ux
gpl+Zz5iOsfx1W+RFM6reM3k5Re8kegq7klGr9kRUzc76VAgVJXZ3MUhJpy0xkKU
itgbwutXAgMBAAECggEAOkpVt7lSOlhvQXalP3K8bM4wk+QbV7fsMafyLyiY9Kj3
vcA271bXAwJVkX8jVO5yecGYIUgQ9E39vaSaL9azZBFErb8VevBtMRdbFnOExvbC
j1oBrDZShLm4NF7ghL6kmzeM7taIotTUZ+ofuuCTp3wm6NH67Hz82se9XOu+JMhE
oOTC93JkEIEDiszhDFnxgORKfapAgE5fcF5KU86AINkX2ZcWKenmoiciIxn1hgbv
mnrY8EHYbn9d9NHUoL7iuRFecBenRgGVrpCENVUEtO2FZnac4+90jG4ZdF6lZTqq
Cxe/crQ8JEVHgcDOl+tqDK42Ml/xBGctG1ye4qOaoQKBgQDTdsSW4tFjKVPB4b8M
vyFy9ryU9yv7UH7hxSzigErH9JplnVVpW0vOAxXs/qO55jyrp2rVlgaVrQ13gFkN
n1eGFEirlj9mJL8LloTB9uC1BEjcvwZW+80HerLbzw6Td0rdKPLXRc2FFkKo7KaA
cug4sw7zI2pKn7G9WbP59oVUtwKBgQC6SEL7OZOUX39WwsRrqCa3KG6SA782jDZM
1YZYAVQwk0NM03FKy9/zW92Hkfu8Exu7W7KH9jgdizPTYaf5NsWH2aasOw2qeQdl
rhYnXPJejc3DVYnF3P+3RUlbfYui9DZprPCTlrWOjOLt9ZahXvuwk4gUTHvNY71r
JslBApK+YQKBgAaEjqKn8xQ/XdmH/7+A1KMaf82HoM9qN771uOByW9u16lxfcRaC
Pd/nsHFRl/JO6mfQDTbwHNvYLaYVSqlk0+nKDkNbqjCXyVuuFAF2fo6Vxzkmmids
M3Gbko+73hMlhiUy8ek4uZD0krFqOeeToxy8SCWuXcRXD79qWGXH92wZAoGBAI9R
xWbwF2FST/B6jRCfIJpOWzOv+k+HdMeMiH3xF8r/ognbrBB15umfRkNlx54dvXpa
xHLitq3USZ1aRxfwUe2BQUDFdnAwCcbrN1Q1qKuiwiqFByjaLUvd3OCtKN/IsIyB
Z97FVw5Dytx11Nx27YIfH9UuOxn8oOFtx+1ig3BBAoGALM+tITb0cjpY8psCDY9m
rm+nGTB/fjbzQRTIfVxTaPvKbhb9muMisANP1cSkKDqZBK6ixb+X8Lu7tsRHYiY3
++dFIGbevfgLWj6BRbWe+PRyxGXiBubMT40++HQ91Ynbuy1WczCoPXjC5fuXxmpl
vUlhMMf3oiN8IzazReNgmc0=
-----END PRIVATE KEY-----"#;
        let mut header = Header::new(Algorithm::RS256);
        header.kid = Some("test-kid".into());
        let claims = GoogleClaims {
            sub: "google-sub-123".into(),
            name: Some("مهران".into()),
            email: None,
            aud: "web-client-id".into(),
            iss: "https://accounts.google.com".into(),
            exp: now_unix() + 3600,
        };
        let token = encode(
            &header,
            &claims,
            &EncodingKey::from_rsa_pem(pem.as_bytes()).unwrap(),
        )
        .unwrap();
        let jwks = serde_json::json!({"keys": [{
            "kid": "test-kid", "kty": "RSA", "alg": "RS256",
            "n": "md_7kQ7s7OJQZfBn6794DDHRsQ0qRTwMaSikMSxwWN0_v5Kpy7-98UydnuyGXEFZO7MTFzAEqiaI5yB8HVCKc3HaPTzoVyG5rjQ62z2JXtX4ZsqfWMmjy2SStr4Ke6Ml422jpLIoYkOAfrF9P9jiJ2C7Typ3LPEo-Hk5ZVPhTC_d_hFz86WUTNE4VAFWO7nL5JtpvJvEOu75ySqXkGP4-PnO8uBjJTexBG8G5MGEHGtwWoPXRD9TbHiBWwdTl14mpqL3IX1mIwulMYKZfmc-YjrH8dVvkRTOq3jN5OUXvJHoKu5JRq_ZEVM3O-lQIFSV2dzFISactMZClIrYG8LrVw", "e": "AQAB",
        }]});
        let verified = verify_google_id_token(&token, &jwks, "web-client-id").unwrap();
        assert_eq!(verified.sub, "google-sub-123");
        // Wrong audience and unknown kid are rejected.
        assert!(verify_google_id_token(&token, &jwks, "other-client").is_err());
        let bad_jwks = serde_json::json!({"keys": []});
        assert!(verify_google_id_token(&token, &bad_jwks, "web-client-id").is_err());
    }

    #[test]
    fn username_rules() {
        assert_eq!(validate_username("mehran99").as_deref(), Some("mehran99"));
        assert_eq!(validate_username("mehran-shah_99").as_deref(), Some("mehran-shah_99"));
        assert_eq!(validate_username("_mehran").as_deref(), Some("_mehran"));
        assert!(validate_username("مهران_شاه").is_none());
        assert!(validate_username("ab").is_none());
        assert!(validate_username("a b c").is_none());
        assert!(validate_username("mehran!").is_none());
        assert!(validate_username("x".repeat(21).as_str()).is_none());
    }


    #[test]
    fn derive_username_from_google() {
        // English display name wins, spaces become underscores.
        assert_eq!(derive_username_base(Some("Mehran Musazade"), Some("x@y.com")), "mehran_musazade");
        // Persian name falls back to the email prefix.
        assert_eq!(derive_username_base(Some("مهران"), Some("mehran.musazade2@gmail.com")), "mehran_musazade2");
        // Invalid chars are dropped, length capped at 20.
        assert_eq!(derive_username_base(Some("Ali!@# Rezaei$%"), None), "ali_rezaei");
        assert!(derive_username_base(Some("a very long english name here"), None).len() <= 20);
        // Nothing usable still yields a valid base.
        assert!(validate_username(&derive_username_base(Some("علی"), Some("a@b.com"))).is_some());
        assert!(validate_username(&derive_username_base(None, None)).is_some());
        // Numbering stays inside the rules.
        assert_eq!(username_candidate("mehran", 1), "mehran");
        assert_eq!(username_candidate("mehran", 2), "mehran2");
        assert_eq!(username_candidate(&"x".repeat(20), 12).len(), 20);
        assert!(validate_username(&username_candidate("mehran_musazade2", 99)).is_some());
    }

    #[tokio::test]
    async fn google_user_and_username_uniqueness() {
        let repo = InMemoryRepo::new();
        let a = repo
            .get_or_create_google_user("sub-a", "علی")
            .await
            .unwrap();
        let again = repo
            .get_or_create_google_user("sub-a", "علی")
            .await
            .unwrap();
        assert_eq!(a.id, again.id);
        assert!(a.username.is_none());
        let b = repo
            .get_or_create_google_user("sub-b", "رضا")
            .await
            .unwrap();
        repo.set_username(a.id, "shah_hokm", 3).await.unwrap();
        assert!(repo.username_taken("shah_hokm", None).await.unwrap());
        assert_eq!(
            repo.set_username(b.id, "shah_hokm", 1).await.unwrap_err().0,
            "username_taken"
        );
        // Immediate change is blocked by the 30-day rule.
        assert_eq!(
            repo.set_username(a.id, "other_name", 1).await.unwrap_err().0,
            "username_change_too_soon"
        );
    }

    #[tokio::test]
    async fn email_user_duplicate_and_auto_username() {
        // Owner 2026-12-28: email registration active; duplicate
        // email logs into the same account, username auto-derived
        // from the email prefix and numbered when taken.
        let repo = InMemoryRepo::new();
        let a = repo.get_or_create_email_user("mehran.musazade2@gmail.com", "mehran")
            .await.unwrap();
        let again = repo.get_or_create_email_user("mehran.musazade2@gmail.com", "mehran")
            .await.unwrap();
        assert_eq!(a.id, again.id);
        assert_eq!(derive_username_base(None, Some("mehran.musazade2@gmail.com")),
                   "mehran_musazade2");
        repo.set_username(a.id, "mehran_musazade2", 3).await.unwrap();
        assert!(repo.username_taken("mehran_musazade2", None).await.unwrap());
        assert_eq!(username_candidate("mehran_musazade2", 2), "mehran_musazade22");
        assert!(validate_username(&username_candidate("mehran_musazade2", 2)).is_some());
    }
}
