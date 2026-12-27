use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use secrecy::zeroize::Zeroizing;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

use super::jwks::{
    Algorithm, JwksClient, JwksError, KeyLookup, REFRESH_INTERVAL, VerifyingKey, decode_base64url,
};
use crate::config::{AuthSettings, Mode, OauthSettings, Secret, Settings};
use crate::error::{Error, Result};
use crate::identity::Principal;
use crate::identity::PrincipalKind;
use crate::notices::{NoticeBoard, TOKEN_LINES, TOKEN_LIST, file_name_of};
use crate::secrets::text_without_secrets;
use crate::tool_specs::{
    SCOPE_DDL, SCOPE_HOST, SCOPE_MAINTENANCE, SCOPE_READ, SCOPE_ROLES, SCOPE_WRITE,
};
use crate::watched_file::WatchedFile;

pub const ALL_SCOPES: [&str; 6] = [
    SCOPE_READ,
    SCOPE_WRITE,
    SCOPE_DDL,
    SCOPE_ROLES,
    SCOPE_MAINTENANCE,
    SCOPE_HOST,
];
pub const LEEWAY_SECONDS: u64 = 30;
pub const MAX_TOKEN_BYTES: usize = 8 * 1024;
const DEFAULT_NAME_HEX_CHARS: usize = 8;
const LEFT_OUT: &str = "the line was left out";

#[must_use]
pub fn scopes_for_mode(mode: Mode) -> Vec<String> {
    let scopes: &[&str] = match mode {
        Mode::ReadOnly => &[SCOPE_READ],
        Mode::WriteOnly => &[
            SCOPE_WRITE,
            SCOPE_DDL,
            SCOPE_ROLES,
            SCOPE_MAINTENANCE,
            SCOPE_HOST,
        ],
        Mode::ReadWrite => &ALL_SCOPES,
    };
    scopes.iter().map(|scope| (*scope).to_owned()).collect()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rejection {
    pub status: u16,
    pub error: Option<&'static str>,
    pub description: String,
    pub scope: Option<String>,
    pub retry_after_seconds: Option<u64>,
}

impl Rejection {
    fn unauthorized(description: impl Into<String>) -> Self {
        Self {
            status: 401,
            error: Some("invalid_token"),
            description: description.into(),
            scope: None,
            retry_after_seconds: None,
        }
    }

    fn renewable(what: &str) -> Self {
        Self::unauthorized(format!("{what}; get a new token from the issuer"))
    }

    fn too_long() -> Self {
        Self::unauthorized(format!(
            "the token is longer than {MAX_TOKEN_BYTES} bytes; send the token alone, as `Bearer TOKEN`"
        ))
    }

    fn missing() -> Self {
        Self {
            status: 401,
            error: None,
            description: "a bearer token is required".to_owned(),
            scope: None,
            retry_after_seconds: None,
        }
    }

    fn unavailable(description: impl Into<String>, wait: Duration) -> Self {
        Self {
            status: 503,
            error: None,
            description: description.into(),
            scope: None,
            retry_after_seconds: Some(super::retry_after_seconds(wait)),
        }
    }

    #[must_use]
    pub fn insufficient(scope: &str) -> Self {
        Self {
            status: 403,
            error: Some("insufficient_scope"),
            description: format!("the token does not carry the {scope} scope"),
            scope: Some(scope.to_owned()),
            retry_after_seconds: None,
        }
    }
}

pub struct BearerToken {
    digest: [u8; 32],
    name: String,
    scopes: Vec<String>,
}

fn digest_of(secret: &[u8]) -> [u8; 32] {
    Sha256::digest(secret).into()
}

impl std::fmt::Debug for BearerToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BearerToken")
            .field("name", &self.name)
            .field("scopes", &self.scopes)
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Default)]
pub struct BearerTokens {
    tokens: Vec<BearerToken>,
    notes: Vec<String>,
}

fn short_name(digest: &[u8; 32]) -> String {
    digest
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>()
        .chars()
        .take(DEFAULT_NAME_HEX_CHARS)
        .collect()
}

fn read_line(
    line: &str,
    label: &str,
) -> std::result::Result<(BearerToken, Option<&'static str>), &'static str> {
    let mut parts = line.split_whitespace();
    let first = parts.next().unwrap_or_default();
    let second = parts.next().unwrap_or("read-only");
    let name = parts.next();
    if parts.next().is_some() {
        return Err("it has more than the three columns `<token> <mode> [name]`");
    }
    let is_swapped = parse_scopes(second).is_none() && parse_scopes(first).is_some();
    let (secret, grant) = if is_swapped {
        (second, first)
    } else {
        (first, second)
    };
    if secret.len() < 16 {
        return Err("a bearer token needs at least 16 characters");
    }
    if secret.len() > MAX_TOKEN_BYTES {
        return Err("the bearer token is too long");
    }
    let Some(scopes) = parse_scopes(grant) else {
        return Err(
            "the second column is read-only, write-only, read-write, or a comma list of ownpg:* scopes",
        );
    };
    let digest = digest_of(secret.as_bytes());
    let name = name.map_or_else(|| format!("{label}-{}", short_name(&digest)), str::to_owned);
    let token = BearerToken {
        digest,
        name,
        scopes,
    };
    Ok((
        token,
        is_swapped.then_some("the mode stands before the token; it was read as `<token> <mode>`"),
    ))
}

fn parse_scopes(text: &str) -> Option<Vec<String>> {
    if let Some(mode) = Mode::parse(text) {
        return Some(scopes_for_mode(mode));
    }
    let scopes: Vec<String> = text
        .split(',')
        .map(str::trim)
        .filter(|scope| !scope.is_empty())
        .map(str::to_owned)
        .collect();
    if scopes.is_empty()
        || scopes
            .iter()
            .any(|scope| !ALL_SCOPES.contains(&scope.as_str()))
    {
        return None;
    }
    Some(scopes)
}

impl BearerTokens {
    pub fn parse(text: &str, source: &str) -> Result<Self> {
        Self::parse_labeled(text, source, "token")
    }

    fn parse_labeled(text: &str, source: &str, label: &str) -> Result<Self> {
        let tokens = Self::read_lines(text, label);
        if tokens.is_empty() {
            return Err(tokens.without_a_token(source));
        }
        Ok(tokens)
    }

    fn read_lines(text: &str, label: &str) -> Self {
        let mut tokens = Self::default();
        for (index, line) in text.lines().enumerate() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let line_label = format!("line {}", index + 1);
            match read_line(line, label) {
                Ok((token, note)) => {
                    tokens
                        .notes
                        .extend(note.map(|note| format!("{line_label}: {note}")));
                    tokens.add(token, &line_label);
                }
                Err(problem) => tokens
                    .notes
                    .push(format!("{line_label}: {problem}; {LEFT_OUT}")),
            }
        }
        tokens
    }

    fn without_a_token(&self, source: &str) -> Error {
        Error::ConfigInvalid {
            setting: source.to_owned(),
            value: String::new(),
            detail: format!(
                "no bearer token was found; one token per line as `<token> <mode> [name]`{}",
                if self.notes.is_empty() {
                    String::new()
                } else {
                    format!(" ({})", self.notes.join("; "))
                }
            ),
        }
    }

    fn add(&mut self, mut token: BearerToken, line_label: &str) {
        if self.tokens.iter().any(|known| known.digest == token.digest) {
            self.notes.push(format!(
                "{line_label}: this token is there already, and its first line counts"
            ));
            return;
        }
        if self.tokens.iter().any(|known| known.name == token.name) {
            let name = format!("{}-{}", token.name, short_name(&token.digest));
            self.notes.push(format!(
                "{line_label}: its name is taken by another token, so a part of its fingerprint was added to it"
            ));
            token.name = name;
        }
        self.tokens.push(token);
    }

    pub fn from_file(path: &Path) -> Result<Self> {
        let text = Self::file_text(path)?;
        Self::parse_labeled(&text, &path.display().to_string(), "file")
    }

    fn from_changed_file(path: &Path) -> Result<Option<Self>> {
        if !path.exists() {
            return Ok(None);
        }
        let source = path.display().to_string();
        let mut tokens = Self::read_lines(&Self::file_text(path)?, "file");
        let has_left_out = tokens.notes.iter().any(|note| note.ends_with(LEFT_OUT));
        if tokens.is_empty() && has_left_out {
            return Err(tokens.without_a_token(&source));
        }
        if let Some(mode) = crate::config::profile::open_permissions(path)? {
            tokens.notes.push(format!(
                "other users of this machine can reach the file (mode {mode:o}); chmod 600 closes it"
            ));
        }
        Ok(Some(tokens))
    }

    fn follow_the_notes(&self, notices: &NoticeBoard) {
        if self.notes.is_empty() {
            notices.recovered(
                &TOKEN_LINES,
                "every line of the token list counts as written again",
            );
        } else {
            notices.failing(
                TOKEN_LINES
                    .report("a part of the token list does not count as written")
                    .because(&self.notes.join("; ")),
            );
        }
    }

    fn file_text(path: &Path) -> Result<Zeroizing<String>> {
        let file = crate::config::profile::open_file(path)?;
        crate::config::profile::read_capped_handle(file, path).map(Zeroizing::new)
    }

    fn merge(&mut self, other: Self, source: &str) {
        self.notes.extend(
            other
                .notes
                .into_iter()
                .map(|note| format!("{source}: {note}")),
        );
        for token in other.tokens {
            self.add(token, source);
        }
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.tokens.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.tokens.is_empty()
    }

    fn lookup(&self, presented_secret: &[u8]) -> Option<&BearerToken> {
        let digest = digest_of(presented_secret);
        let mut found = None;
        for token in &self.tokens {
            if bool::from(token.digest.ct_eq(&digest)) {
                found = Some(token);
            }
        }
        found
    }
}

#[derive(Debug)]
pub struct TokenList(WatchedFile<BearerTokens>);

const ENVIRONMENT_TOKENS: &str = "OWNPG_BEARER_TOKENS";

fn environment_tokens(text: &str) -> Result<BearerTokens> {
    let lines = Zeroizing::new(text.replace(';', "\n"));
    BearerTokens::parse_labeled(&lines, ENVIRONMENT_TOKENS, "env")
}

impl TokenList {
    fn open(
        file: Option<&Path>,
        environment_token_text: Option<&str>,
        notices: &Arc<NoticeBoard>,
    ) -> Result<Self> {
        if let Some(file) = file {
            BearerTokens::from_file(file)?;
        }
        if let Some(text) = environment_token_text {
            environment_tokens(text)?;
        }
        let environment_token_text =
            environment_token_text.map(|text| Secret::new(text.to_owned()));
        let has_file = file.is_some();
        let board = Arc::clone(notices);
        let read = move |path: &Path| {
            let mut tokens = BearerTokens::default();
            if has_file {
                let Some(from_file) = BearerTokens::from_changed_file(path)? else {
                    return Ok(None);
                };
                tokens.merge(from_file, &file_name_of(path));
            }
            if let Some(text) = &environment_token_text {
                tokens.merge(environment_tokens(text.expose())?, ENVIRONMENT_TOKENS);
            }
            tokens.follow_the_notes(&board);
            Ok(Some(tokens))
        };
        WatchedFile::open(
            file.map(Path::to_path_buf).unwrap_or_default(),
            &TOKEN_LIST,
            "the token list",
            Arc::clone(notices),
            read,
            None,
        )
        .map(Self)
    }

    #[must_use]
    pub fn current(&self) -> Arc<BearerTokens> {
        self.0.current()
    }
}

#[derive(Debug, Deserialize)]
struct Header {
    alg: String,
    #[serde(default)]
    kid: Option<String>,
}

fn read_header(text: &str) -> std::result::Result<Header, Rejection> {
    let fields: serde_json::Map<String, serde_json::Value> = decode_base64url(text)
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .ok_or_else(|| Rejection::renewable("the token header is not valid"))?;
    if fields.contains_key("crit") {
        return Err(Rejection::unauthorized(
            "the token header marks a parameter as critical, and this server knows none of those; the issuer has to leave `crit` out",
        ));
    }
    serde_json::from_value(serde_json::Value::Object(fields))
        .map_err(|_| Rejection::renewable("the token header is not valid"))
}

struct SignedToken<'a> {
    algorithm: Algorithm,
    kid: String,
    header_text: &'a str,
    payload_text: &'a str,
    signature_text: &'a str,
}

impl<'a> SignedToken<'a> {
    fn read(token: &'a str) -> std::result::Result<Self, Rejection> {
        let mut parts = token.split('.');
        let (Some(header_text), Some(payload_text), Some(signature_text), None) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            return Err(Rejection::renewable(
                "the token is not a compact JWS with three parts",
            ));
        };
        let header = read_header(header_text)?;
        let Some(algorithm) = Algorithm::parse(&header.alg) else {
            return Err(Rejection::unauthorized(format!(
                "the token algorithm {} is not accepted; the issuer has to sign with RS256 to RS512, PS256 to PS512, ES256, ES384, or EdDSA",
                header.alg.chars().take(16).collect::<String>()
            )));
        };
        let Some(kid) = header.kid else {
            return Err(Rejection::unauthorized(
                "the token names no key id; the issuer has to put `kid` into its header",
            ));
        };
        Ok(Self {
            algorithm,
            kid,
            header_text,
            payload_text,
            signature_text,
        })
    }

    fn claims(&self, key: &VerifyingKey) -> std::result::Result<Claims, Rejection> {
        if !key.accepts(self.algorithm) {
            return Err(Rejection::renewable(
                "the token algorithm does not match its key",
            ));
        }
        let signature = decode_base64url(self.signature_text)
            .ok_or_else(|| Rejection::renewable("the token signature is not valid"))?;
        let signed = format!("{}.{}", self.header_text, self.payload_text);
        if !key.verify(self.algorithm, signed.as_bytes(), &signature) {
            return Err(Rejection::renewable("the token signature does not verify"));
        }
        decode_base64url(self.payload_text)
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .ok_or_else(|| Rejection::renewable("the token claims are not valid"))
    }
}

fn key_or_refusal(
    lookup: std::result::Result<KeyLookup, JwksError>,
) -> std::result::Result<Arc<VerifyingKey>, Rejection> {
    match lookup {
        Ok(KeyLookup::Found(key)) => Ok(key),
        Ok(KeyLookup::Unknown) => Err(Rejection::renewable(
            "the token's key id is unknown to the issuer",
        )),
        Ok(KeyLookup::NotLookedYet { wait }) => Err(Rejection::unavailable(
            "the key of this token is not among the keys that the issuer published at the last look, so the token cannot be checked before the next one; keep the token",
            wait,
        )),
        Err(JwksError::Unreachable(detail)) => {
            tracing::warn!(%detail, "the key endpoint is unreachable; the token cannot be checked");
            Err(Rejection::unavailable(
                "the key endpoint could not be reached, so the token cannot be checked yet",
                REFRESH_INTERVAL,
            ))
        }
        Err(JwksError::Unusable(detail)) => {
            tracing::warn!(%detail, "the key endpoint document is unusable; the token cannot be checked");
            Err(Rejection::unavailable(
                "the key endpoint returned an unusable key set, so the token cannot be checked yet",
                REFRESH_INTERVAL,
            ))
        }
    }
}

#[derive(Debug, Deserialize)]
pub struct Claims {
    #[serde(default)]
    iss: Option<String>,
    #[serde(default)]
    aud: Option<serde_json::Value>,
    #[serde(default, deserialize_with = "numeric_date")]
    exp: Option<u64>,
    #[serde(default, deserialize_with = "numeric_date")]
    nbf: Option<u64>,
    #[serde(default)]
    sub: Option<String>,
    #[serde(default)]
    client_id: Option<String>,
    #[serde(default)]
    scope: Option<String>,
    #[serde(default)]
    scp: Option<serde_json::Value>,
}

fn numeric_date<'de, D>(deserializer: D) -> Result<Option<u64>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let claim_value = Option::<serde_json::Value>::deserialize(deserializer)?;
    match claim_value {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(serde_json::Value::Number(number)) => number
            .as_u64()
            .or_else(|| {
                number
                    .as_f64()
                    .filter(|seconds| seconds.is_finite() && *seconds >= 0.0)
                    .map(|seconds| seconds.floor() as u64)
            })
            .map(Some)
            .ok_or_else(|| serde::de::Error::custom("a NumericDate must be a non-negative number")),
        Some(_) => Err(serde::de::Error::custom("a NumericDate must be a number")),
    }
}

impl Claims {
    fn principal_name(&self) -> Option<String> {
        self.sub
            .as_deref()
            .filter(|subject| !subject.trim().is_empty())
            .map(|subject| format!("sub:{subject}"))
            .or_else(|| {
                self.client_id
                    .as_deref()
                    .filter(|id| !id.trim().is_empty())
                    .map(|id| format!("client:{id}"))
            })
    }

    fn audiences(&self) -> Vec<String> {
        match &self.aud {
            Some(serde_json::Value::String(text)) => vec![text.clone()],
            Some(serde_json::Value::Array(items)) => items
                .iter()
                .filter_map(|scope| scope.as_str())
                .map(str::to_owned)
                .collect(),
            _ => Vec::new(),
        }
    }

    fn scopes(&self) -> Vec<String> {
        let mut scopes: Vec<String> = self
            .scope
            .as_deref()
            .unwrap_or_default()
            .split_whitespace()
            .map(str::to_owned)
            .collect();
        match &self.scp {
            Some(serde_json::Value::Array(items)) => {
                scopes.extend(
                    items
                        .iter()
                        .filter_map(|scope| scope.as_str())
                        .map(str::to_owned),
                );
            }
            Some(serde_json::Value::String(text)) => {
                scopes.extend(text.split_whitespace().map(str::to_owned));
            }
            _ => {}
        }
        scopes.sort();
        scopes.dedup();
        scopes
    }
}

pub struct Oauth {
    pub settings: OauthSettings,
    pub jwks: Arc<JwksClient>,
}

impl std::fmt::Debug for Oauth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Oauth")
            .field("issuer", &self.settings.issuer.value)
            .finish_non_exhaustive()
    }
}

fn now_seconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or_default()
}

pub fn principal_from_claims(
    claims: &Claims,
    issuer: &str,
    audience: &str,
    now: u64,
) -> std::result::Result<String, Rejection> {
    let Some(exp) = claims.exp else {
        return Err(Rejection::unauthorized(
            "the token carries no expiry; the issuer has to put `exp` into it",
        ));
    };
    if now > exp.saturating_add(LEEWAY_SECONDS) {
        return Err(Rejection::renewable("the token has expired"));
    }
    let seconds_to_wait = claims
        .nbf
        .unwrap_or_default()
        .saturating_sub(now.saturating_add(LEEWAY_SECONDS));
    if seconds_to_wait > 0 {
        return Err(Rejection::unauthorized(format!(
            "the token is not valid yet; send it again in {seconds_to_wait} seconds, or get one from the issuer that counts now"
        )));
    }
    if claims.iss.as_deref() != Some(issuer) {
        return Err(Rejection::unauthorized(format!(
            "the token was issued by another issuer; get one from {issuer}"
        )));
    }
    if !claims.audiences().iter().any(|held| held == audience) {
        return Err(Rejection::unauthorized(format!(
            "the token was issued for another audience; ask the issuer for one for {audience}"
        )));
    }
    claims.principal_name().ok_or_else(|| {
        Rejection::unauthorized(
            "the token names no subject: it carries neither sub nor client_id, and the issuer has to add one",
        )
    })
}

impl Oauth {
    async fn validate(&self, token: &str) -> std::result::Result<Principal, Rejection> {
        let signed = SignedToken::read(token)?;
        let key = key_or_refusal(self.jwks.key(&signed.kid).await)?;
        let claims = signed.claims(&key)?;
        let name = principal_from_claims(
            &claims,
            &self.settings.issuer.value,
            &self.settings.audience.value,
            now_seconds(),
        )?;
        Ok(Principal::from_token(
            name,
            PrincipalKind::TokenSubject,
            claims.scopes(),
        ))
    }
}

#[derive(Debug)]
pub enum Authenticator {
    None,
    Bearer(TokenList),
    Oauth(Oauth),
}

impl Authenticator {
    pub fn build(
        settings: &Settings,
        environment_token_text: Option<&str>,
        notices: &Arc<NoticeBoard>,
    ) -> Result<Self> {
        match &settings.http.auth {
            AuthSettings::None => Ok(Self::None),
            AuthSettings::Bearer {
                tokens_file,
                has_environment_tokens,
            } => {
                let tokens = TokenList::open(
                    tokens_file.as_ref().map(|file| file.value.as_path()),
                    environment_token_text.filter(|_| *has_environment_tokens),
                    notices,
                )?;
                if tokens.current().is_empty() {
                    return Err(Error::ConfigInvalid {
                        setting: "auth".to_owned(),
                        value: "bearer".to_owned(),
                        detail: "no bearer token was configured".to_owned(),
                    });
                }
                Ok(Self::Bearer(tokens))
            }
            AuthSettings::Oauth(oauth) => {
                let jwks = JwksClient::new(oauth.jwks_url.value.clone(), Arc::clone(notices))
                    .map_err(|error| Error::ConfigInvalid {
                        setting: "http.oauth_jwks_url".to_owned(),
                        value: text_without_secrets(&oauth.jwks_url.value),
                        detail: text_without_secrets(&error.to_string()),
                    })?;
                Ok(Self::Oauth(Oauth {
                    settings: oauth.clone(),
                    jwks: Arc::new(jwks),
                }))
            }
        }
    }

    #[must_use]
    pub fn still_knows(&self, caller: &str) -> bool {
        match self {
            Self::Bearer(tokens) => tokens
                .current()
                .tokens
                .iter()
                .any(|token| token.name == caller),
            Self::None | Self::Oauth(_) => true,
        }
    }

    #[must_use]
    pub const fn requires_token(&self) -> bool {
        !matches!(self, Self::None)
    }

    pub async fn authenticate(
        &self,
        authorization: Option<&str>,
        anonymous: &Principal,
    ) -> std::result::Result<Principal, Rejection> {
        let presented = authorization.and_then(|header_value| {
            let (scheme, rest) = header_value.trim().split_once(' ')?;
            scheme
                .eq_ignore_ascii_case("bearer")
                .then(|| Zeroizing::new(rest.trim().to_owned()))
        });
        match self {
            Self::None => Ok(anonymous.clone()),
            Self::Bearer(tokens) => {
                let Some(token) = presented else {
                    return Err(Rejection::missing());
                };
                if token.len() > MAX_TOKEN_BYTES {
                    return Err(Rejection::too_long());
                }
                let known_tokens = tokens.current();
                let Some(found) = known_tokens.lookup(token.as_bytes()) else {
                    return Err(Rejection::unauthorized(
                        "the token is not known; ask the operator of this server for one that its token list holds",
                    ));
                };
                Ok(Principal::from_token(
                    found.name.clone(),
                    PrincipalKind::Bearer,
                    found.scopes.clone(),
                ))
            }
            Self::Oauth(oauth) => {
                let Some(token) = presented else {
                    return Err(Rejection::missing());
                };
                if token.len() > MAX_TOKEN_BYTES {
                    return Err(Rejection::too_long());
                }
                oauth.validate(&token).await
            }
        }
    }

    pub async fn ready(&self) -> std::result::Result<(), String> {
        match self {
            Self::Oauth(oauth) => oauth.jwks.ready().await.map_err(|error| error.to_string()),
            _ => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Resolved;
    use crate::hash::sha256_hex;

    #[cfg(unix)]
    #[test]
    fn an_oversized_token_file_is_refused_before_it_is_read_whole() {
        use std::os::unix::fs::PermissionsExt;
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("tokens");
        let line = "abcdefghijklmnop0123 read-only\n";
        let text = line.repeat((crate::config::FILE_CAP_BYTES as usize).div_euclid(line.len()) + 2);
        std::fs::write(&path, text).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        let refused = BearerTokens::from_file(&path).unwrap_err();
        assert_eq!(refused.id().as_str(), "config.too_large");
    }

    #[test]
    fn bearer_lines_carry_a_mode_or_explicit_scopes() {
        let tokens = BearerTokens::parse(
            "# comment\nabcdefghijklmnop0123 read-only reader\nzyxwvutsrqponmlk9876 ownpg:read,ownpg:write\n",
            "test",
        )
        .unwrap();
        assert_eq!(tokens.len(), 2);
        let reader = tokens.lookup(b"abcdefghijklmnop0123").unwrap();
        assert_eq!(reader.name, "reader");
        assert_eq!(reader.scopes, vec![SCOPE_READ.to_owned()]);
        let writer = tokens.lookup(b"zyxwvutsrqponmlk9876").unwrap();
        let writer_fingerprint: String = sha256_hex(b"zyxwvutsrqponmlk9876")
            .chars()
            .take(8)
            .collect();
        assert_eq!(writer.name, format!("token-{writer_fingerprint}"));
        let moved =
            BearerTokens::parse("\n\n\n\nzyxwvutsrqponmlk9876 read-write\n", "test").unwrap();
        assert_eq!(moved.tokens[0].name, writer.name);
        let mut merged =
            BearerTokens::parse_labeled("abcdefghijklmnop0123 read-only\n", "f", "file").unwrap();
        let file_fingerprint: String = sha256_hex(b"abcdefghijklmnop0123")
            .chars()
            .take(8)
            .collect();
        assert_eq!(merged.tokens[0].name, format!("file-{file_fingerprint}"));
        let env =
            BearerTokens::parse_labeled("zyxwvutsrqponmlk9876 read-only\n", "e", "env").unwrap();
        assert_eq!(env.tokens[0].name, format!("env-{writer_fingerprint}"));
        merged.merge(env, "e");
        assert_eq!(merged.len(), 2);
        let clash =
            BearerTokens::parse_labeled("abcdefghijklmnop0123 read-only other\n", "e", "env")
                .unwrap();
        merged.merge(clash, "e");
        assert_eq!(merged.len(), 2, "the same token counts once");
        assert_eq!(
            writer.scopes,
            vec![SCOPE_READ.to_owned(), SCOPE_WRITE.to_owned()]
        );
        assert!(tokens.lookup(b"abcdefghijklmnop0124").is_none());
        assert!(tokens.lookup(b"abcdefghijklmnop012").is_none());
        assert!(BearerTokens::parse("short read-only\n", "test").is_err());
        assert!(BearerTokens::parse("abcdefghijklmnop0123 admin\n", "test").is_err());
        assert!(BearerTokens::parse("\n\n", "test").is_err());
    }

    #[test]
    fn a_bad_token_line_is_left_out_and_no_message_holds_a_token() {
        let good = "abcdefghijklmnop0123";
        let text = format!(
            "{good} read-only reader\nshort read-only\nqqqqqqqqqqqqqqqq9876 admin\nread-write zyxwvutsrqponmlk9876 writer\nmmmmmmmmmmmmmmmm1234 read-write reader\n{good} read-write other\nkkkkkkkkkkkkkkkk1234 read-only my laptop\n"
        );
        let tokens = BearerTokens::parse(&text, "test").unwrap();
        let names: Vec<&str> = tokens
            .tokens
            .iter()
            .map(|token| token.name.as_str())
            .collect();
        assert_eq!(names.first(), Some(&"reader"));
        assert_eq!(names.get(1), Some(&"writer"));
        assert!(names[2].starts_with("reader-"), "{names:?}");
        assert_eq!(names.len(), 3);
        assert_eq!(
            tokens.lookup(b"zyxwvutsrqponmlk9876").unwrap().scopes.len(),
            6
        );
        let told = tokens.notes.join("\n");
        for line in ["line 2", "line 3", "line 4", "line 5", "line 6", "line 7"] {
            assert!(told.contains(line), "{told}");
        }
        let refused = BearerTokens::parse("admin zyxwvutsrqponmlk9876\n", "test")
            .unwrap_err()
            .to_string();
        for secret in [good, "zyxwvutsrqponmlk", "qqqqqqqq", "mmmmmmmm", "kkkkkkkk"] {
            assert!(
                !told.contains(secret) && !refused.contains(secret),
                "{told} {refused}"
            );
        }
    }

    #[test]
    fn a_removed_token_stops_at_once_and_a_broken_list_opens_nothing_new() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("tokens");
        let (first, second) = ("abcdefghijklmnop0123", "zyxwvutsrqponmlk9876");
        std::fs::write(
            &path,
            format!("{first} read-only ana\n{second} read-only ben\n"),
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
        let notices = Arc::new(NoticeBoard::in_memory());
        let list = TokenList::open(Some(&path), None, &notices).unwrap();
        let opens = |token: &str| list.current().lookup(token.as_bytes()).is_some();
        assert!(opens(first) && opens(second));
        std::fs::write(&path, format!("{second} read-only ben\n")).unwrap();
        assert!(!opens(first), "a removed token stops at its next request");
        assert!(opens(second));
        std::fs::write(&path, "short read-only\n").unwrap();
        assert!(opens(second), "the last good list stays in force");
        assert!(!opens(first));
        let told = notices.take_news_for("ben", &[]);
        assert!(told[0].message.contains("last good version"), "{told:?}");
        assert!(!told[0].message.contains(second), "{told:?}");
        std::fs::write(&path, format!("{first} read-only ana\nshort read-only\n")).unwrap();
        assert!(opens(first) && !opens(second));
        assert!(notices.is_failing(&TOKEN_LINES));
        let told = format!("{:?}", notices.take_news_for("ben", &[]));
        assert!(told.contains("line 2") && !told.contains(first), "{told}");
        std::fs::write(&path, "# nobody\n").unwrap();
        assert!(
            !opens(first) && !opens(second),
            "an empty list lets nobody in"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_token_file_that_others_can_read_still_serves() {
        use std::os::unix::fs::PermissionsExt;
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("tokens");
        std::fs::write(&path, "abcdefghijklmnop0123 read-only\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o444)).unwrap();
        assert_eq!(BearerTokens::from_file(&path).unwrap().len(), 1);
    }

    #[test]
    fn a_header_with_a_critical_parameter_is_refused() {
        use base64::Engine as _;
        let read = |header: serde_json::Value| {
            read_header(
                &base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(header.to_string()),
            )
        };
        let plain = read(serde_json::json!({"alg": "EdDSA", "kid": "k1"})).unwrap();
        assert_eq!(plain.kid.as_deref(), Some("k1"));
        for crit in [
            serde_json::json!(["exp"]),
            serde_json::json!([]),
            serde_json::Value::Null,
        ] {
            let refused =
                read(serde_json::json!({"alg": "EdDSA", "kid": "k1", "crit": crit})).unwrap_err();
            assert_eq!(refused.error, Some("invalid_token"));
            assert!(refused.description.contains("critical"), "{refused:?}");
        }
        assert!(read(serde_json::json!(["EdDSA"])).is_err());
    }

    #[test]
    fn modes_map_onto_scope_sets() {
        assert_eq!(scopes_for_mode(Mode::ReadOnly), vec![SCOPE_READ.to_owned()]);
        assert!(!scopes_for_mode(Mode::WriteOnly).contains(&SCOPE_READ.to_owned()));
        assert_eq!(scopes_for_mode(Mode::ReadWrite).len(), 6);
    }

    fn claims(exp: Option<u64>, nbf: Option<u64>, iss: &str, aud: serde_json::Value) -> Claims {
        Claims {
            iss: Some(iss.to_owned()),
            aud: Some(aud),
            exp,
            nbf,
            sub: Some("alice".to_owned()),
            client_id: None,
            scope: Some("ownpg:read ownpg:write".to_owned()),
            scp: Some(serde_json::json!(["ownpg:ddl", "ownpg:read"])),
        }
    }

    #[test]
    fn numeric_dates_accept_integers_and_fractions_and_refuse_text() {
        let parsed: Claims =
            serde_json::from_value(serde_json::json!({"exp": 1700000000.75, "nbf": 1699999999}))
                .unwrap();
        assert_eq!(parsed.exp, Some(1_700_000_000));
        assert_eq!(parsed.nbf, Some(1_699_999_999));
        assert!(serde_json::from_value::<Claims>(serde_json::json!({"exp": "soon"})).is_err());
        assert!(serde_json::from_value::<Claims>(serde_json::json!({"exp": -5})).is_err());
    }

    #[test]
    fn scope_claims_come_from_scope_and_scp() {
        let claims = claims(Some(100), None, "https://issuer", serde_json::json!("aud"));
        assert_eq!(claims.scopes(), ["ownpg:ddl", "ownpg:read", "ownpg:write"]);
    }

    #[test]
    fn claims_are_checked_for_time_issuer_and_audience() {
        let issuer = "https://auth.example.com";
        let audience = "https://db.example.com/mcp";
        let good = claims(
            Some(1_000),
            None,
            issuer,
            serde_json::json!([audience, "x"]),
        );
        assert!(principal_from_claims(&good, issuer, audience, 990).is_ok());
        assert!(principal_from_claims(&good, issuer, audience, 1_000 + LEEWAY_SECONDS).is_ok());
        assert!(
            principal_from_claims(&good, issuer, audience, 1_000 + LEEWAY_SECONDS + 1).is_err()
        );
        let early = claims(Some(1_000), Some(900), issuer, serde_json::json!(audience));
        assert!(principal_from_claims(&early, issuer, audience, 900 - LEEWAY_SECONDS - 1).is_err());
        assert!(principal_from_claims(&early, issuer, audience, 900 - LEEWAY_SECONDS).is_ok());
        let other_issuer = claims(
            Some(1_000),
            None,
            "https://other",
            serde_json::json!(audience),
        );
        assert!(principal_from_claims(&other_issuer, issuer, audience, 10).is_err());
        let other_audience = claims(
            Some(1_000),
            None,
            issuer,
            serde_json::json!("https://x/mcp"),
        );
        assert!(principal_from_claims(&other_audience, issuer, audience, 10).is_err());
        let no_exp = claims(None, None, issuer, serde_json::json!(audience));
        assert!(principal_from_claims(&no_exp, issuer, audience, 10).is_err());
        assert_eq!(
            principal_from_claims(&good, issuer, audience, 990)
                .ok()
                .as_deref(),
            Some("sub:alice")
        );
        let mut client = claims(Some(1_000), None, issuer, serde_json::json!(audience));
        client.sub = None;
        client.client_id = Some("svc-7".to_owned());
        assert_eq!(
            principal_from_claims(&client, issuer, audience, 990)
                .ok()
                .as_deref(),
            Some("client:svc-7")
        );
        let mut anonymous = claims(Some(1_000), None, issuer, serde_json::json!(audience));
        anonymous.sub = Some("  ".to_owned());
        let refusal = principal_from_claims(&anonymous, issuer, audience, 990).unwrap_err();
        assert!(refusal.description.contains("neither sub nor client_id"));
    }

    fn encoded(value: &serde_json::Value) -> String {
        use base64::Engine as _;
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(value.to_string())
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Sent {
        NoHeader,
        AnotherScheme,
        NoToken,
        TooLong,
        Unknown,
        Known,
    }

    #[tokio::test]
    async fn every_authorization_header_signs_in_or_names_what_to_send() {
        const KNOWN: &str = "abcdefghijklmnop0123";
        let notices = Arc::new(NoticeBoard::in_memory());
        let line = format!("{KNOWN} read-only ana");
        let list = TokenList::open(None, Some(&line), &notices).unwrap();
        let oauth = Oauth {
            settings: OauthSettings {
                issuer: Resolved::preset("https://auth.example.com".to_owned()),
                jwks_url: Resolved::preset("https://127.0.0.1:9/jwks.json".to_owned()),
                audience: Resolved::preset("https://db.example.com/mcp".to_owned()),
            },
            jwks: Arc::new(
                JwksClient::new("https://127.0.0.1:9/jwks.json".to_owned(), notices).unwrap(),
            ),
        };
        let anonymous = Principal::local(None);
        for way_in in [
            Authenticator::None,
            Authenticator::Bearer(list),
            Authenticator::Oauth(oauth),
        ] {
            for sent in [
                Sent::NoHeader,
                Sent::AnotherScheme,
                Sent::NoToken,
                Sent::TooLong,
                Sent::Unknown,
                Sent::Known,
            ] {
                let header = match sent {
                    Sent::NoHeader => None,
                    Sent::AnotherScheme => Some("Basic YW5hOmFuYQ==".to_owned()),
                    Sent::NoToken => Some("Bearer ".to_owned()),
                    Sent::TooLong => Some(format!("Bearer {}", "a".repeat(MAX_TOKEN_BYTES + 1))),
                    Sent::Unknown => Some("Bearer zyxwvutsrqponmlk9876".to_owned()),
                    Sent::Known => Some(format!("bearer {KNOWN}")),
                };
                let expected = match (&way_in, sent) {
                    (Authenticator::None, _) | (Authenticator::Bearer(_), Sent::Known) => None,
                    (_, Sent::NoHeader | Sent::AnotherScheme | Sent::NoToken) => {
                        Some((None, "a bearer token is required"))
                    }
                    (_, Sent::TooLong) => Some((Some("invalid_token"), "send the token alone")),
                    (Authenticator::Bearer(_), Sent::Unknown) => {
                        Some((Some("invalid_token"), "ask the operator of this server"))
                    }
                    (Authenticator::Oauth(_), Sent::Unknown | Sent::Known) => {
                        Some((Some("invalid_token"), "get a new token from the issuer"))
                    }
                };
                let answer = way_in.authenticate(header.as_deref(), &anonymous).await;
                let Some((error, step)) = expected else {
                    assert!(answer.is_ok(), "{way_in:?} {sent:?}: {answer:?}");
                    continue;
                };
                let refused = answer.unwrap_err();
                assert_eq!((refused.status, refused.error), (401, error), "{refused:?}");
                assert_eq!(refused.retry_after_seconds, None, "{refused:?}");
                assert!(refused.description.contains(step), "{refused:?}");
            }
        }
    }

    #[test]
    fn every_token_header_is_read_or_names_what_the_issuer_has_to_change() {
        let renew = "get a new token from the issuer";
        for broken in ["", "a", "a.b", "a.b.c.d", "!!.b.c", "bm8.b.c"] {
            let refused = SignedToken::read(broken).err().unwrap();
            assert!(refused.description.contains(renew), "{broken}: {refused:?}");
        }
        let without_alg = format!("{}.b.c", encoded(&serde_json::json!({"kid": "k1"})));
        let refused = SignedToken::read(&without_alg).err().unwrap();
        assert!(refused.description.contains(renew), "{refused:?}");
        for alg in ["RS256", "PS384", "ES256", "EdDSA", "HS256", "none"] {
            for kid in [None, Some("k1")] {
                for is_critical in [false, true] {
                    let mut header = serde_json::json!({"alg": alg, "kid": kid});
                    if is_critical {
                        header["crit"] = serde_json::json!(["exp"]);
                    }
                    let step = if is_critical {
                        Some("the issuer has to leave `crit` out")
                    } else if matches!(alg, "HS256" | "none") {
                        Some("the issuer has to sign with RS256")
                    } else if kid.is_none() {
                        Some("the issuer has to put `kid` into its header")
                    } else {
                        None
                    };
                    let token = format!("{}.b.c", encoded(&header));
                    let refused = SignedToken::read(&token).err();
                    assert_eq!(refused.is_some(), step.is_some(), "{header}: {refused:?}");
                    if let (Some(refused), Some(step)) = (refused, step) {
                        assert_eq!(refused.error, Some("invalid_token"), "{refused:?}");
                        assert!(refused.description.contains(step), "{refused:?}");
                    }
                }
            }
        }
    }

    #[test]
    fn every_answer_of_the_key_lookup_lets_the_token_on_or_names_the_wait() {
        let key = Arc::new(VerifyingKey::Ed25519(vec![0; 32]));
        let wait = Duration::from_secs(7);
        for lookup in [
            Ok(KeyLookup::Found(key)),
            Ok(KeyLookup::Unknown),
            Ok(KeyLookup::NotLookedYet { wait }),
            Err(JwksError::Unreachable("x".to_owned())),
            Err(JwksError::Unusable("x".to_owned())),
        ] {
            let expected = match &lookup {
                Ok(KeyLookup::Found(_)) => None,
                Ok(KeyLookup::Unknown) => Some((401, None, "get a new token from the issuer")),
                Ok(KeyLookup::NotLookedYet { .. }) => Some((503, Some(7), "keep the token")),
                Err(JwksError::Unreachable(_)) => Some((503, Some(60), "could not be reached")),
                Err(JwksError::Unusable(_)) => Some((503, Some(60), "unusable key set")),
            };
            let answer = key_or_refusal(lookup);
            let Some((status, seconds, step)) = expected else {
                assert!(answer.is_ok(), "{answer:?}");
                continue;
            };
            let refused = answer.unwrap_err();
            assert_eq!(refused.status, status, "{refused:?}");
            assert_eq!(refused.retry_after_seconds, seconds, "{refused:?}");
            assert!(refused.description.contains(step), "{refused:?}");
        }
    }

    #[test]
    fn every_proof_of_a_token_gives_its_claims_or_asks_for_a_new_token() {
        use base64::Engine as _;
        use ring::signature::{Ed25519KeyPair, KeyPair as _};
        let base64url = base64::engine::general_purpose::URL_SAFE_NO_PAD;
        let renew = "get a new token from the issuer";
        let random = ring::rand::SystemRandom::new();
        let secret = Ed25519KeyPair::generate_pkcs8(&random).unwrap();
        let pair = Ed25519KeyPair::from_pkcs8(secret.as_ref()).unwrap();
        let key = VerifyingKey::Ed25519(pair.public_key().as_ref().to_vec());
        let good = encoded(&serde_json::json!({"sub": "alice"}));
        let no_claims = encoded(&serde_json::json!("alice"));
        for algorithm in [Algorithm::EdDsa, Algorithm::Rs256] {
            for payload_text in [&good, &no_claims] {
                let signed = pair.sign(format!("h.{payload_text}").as_bytes());
                let forged = pair.sign(b"another text");
                for signature_text in [
                    base64url.encode(signed.as_ref()),
                    base64url.encode(forged.as_ref()),
                    "!!".to_owned(),
                ] {
                    let is_signed = signature_text == base64url.encode(signed.as_ref());
                    let token = SignedToken {
                        algorithm,
                        kid: "k1".to_owned(),
                        header_text: "h",
                        payload_text,
                        signature_text: &signature_text,
                    };
                    let cause = if algorithm != Algorithm::EdDsa {
                        "does not match its key"
                    } else if signature_text == "!!" {
                        "the token signature is not valid"
                    } else if !is_signed {
                        "does not verify"
                    } else if payload_text == &no_claims {
                        "the token claims are not valid"
                    } else {
                        assert_eq!(token.claims(&key).unwrap().sub.as_deref(), Some("alice"));
                        continue;
                    };
                    let refused = token.claims(&key).unwrap_err();
                    assert_eq!(
                        (refused.status, refused.error),
                        (401, Some("invalid_token")),
                        "{refused:?}"
                    );
                    assert!(refused.description.contains(cause), "{cause}: {refused:?}");
                    assert!(refused.description.ends_with(renew), "{refused:?}");
                }
            }
        }
    }

    #[test]
    fn every_combination_of_claims_signs_in_or_names_the_first_thing_to_change() {
        const NOW: u64 = 1_000_000;
        let issuer = "https://auth.example.com";
        let audience = "https://db.example.com/mcp";
        let other = "https://other.example.com";
        let get_one_here = format!("get one from {issuer}");
        let ask_for_this = format!("ask the issuer for one for {audience}");
        for exp in [None, Some(NOW - LEEWAY_SECONDS - 1), Some(NOW + 100)] {
            for nbf in [None, Some(NOW), Some(NOW + LEEWAY_SECONDS + 7)] {
                for iss in [None, Some(other), Some(issuer)] {
                    for aud in [None, Some(other), Some(audience)] {
                        for (sub, client_id) in [
                            (None, None),
                            (Some(" "), Some("")),
                            (Some("alice"), None),
                            (None, Some("svc")),
                        ] {
                            let claims: Claims = serde_json::from_value(serde_json::json!({
                                "exp": exp, "nbf": nbf, "iss": iss, "aud": aud,
                                "sub": sub, "client_id": client_id,
                            }))
                            .unwrap();
                            let is_early = nbf > Some(NOW);
                            let has_name = sub == Some("alice") || client_id == Some("svc");
                            let step = [
                                (exp.is_none(), "the issuer has to put `exp` into it"),
                                (exp < Some(NOW), "get a new token from the issuer"),
                                (is_early, "send it again in 7 seconds"),
                                (iss != Some(issuer), get_one_here.as_str()),
                                (aud != Some(audience), ask_for_this.as_str()),
                                (!has_name, "the issuer has to add one"),
                            ]
                            .into_iter()
                            .find_map(|(is_wrong, step)| is_wrong.then_some(step));
                            let answer = principal_from_claims(&claims, issuer, audience, NOW);
                            let Some(step) = step else {
                                assert!(answer.is_ok(), "{claims:?}: {answer:?}");
                                continue;
                            };
                            let refused = answer.unwrap_err();
                            assert_eq!(refused.error, Some("invalid_token"), "{refused:?}");
                            assert!(
                                refused.description.contains(step),
                                "{claims:?}: {refused:?}"
                            );
                            let later = principal_from_claims(&claims, issuer, audience, NOW + 7);
                            if let Err(refused) = later {
                                let told = refused.description;
                                assert!(!told.contains("not valid yet"), "{claims:?}: {told}");
                            }
                        }
                    }
                }
            }
        }
    }
}
