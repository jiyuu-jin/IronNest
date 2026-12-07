//! Signing in to the eufy cloud and listing the account's devices.
//!
//! The flow: `estimate_domain` finds the account's region shard; one key
//! exchange per region gives the session key every later call is encrypted
//! and signed with; `/passport/login` (password encrypted to the server's
//! fixed key) gives the auth token, after which the key is exchanged again
//! with the token so the server binds it to the user. Two-factor sign-in
//! sends a code (by email) and finishes with [`Cloud::submit_code`]. The
//! token and session key can be kept ([`Session`]) and resumed, so a
//! restart does not sign in (or ask for a code) again.
//!
//! The token and the session key do not last alike. The token lasts until
//! the expiry the sign-in gave (kept as [`Session::token_expires_at`]), or
//! until another sign-in with the same account and install id displaces it
//! (the cloud holds about one session per pair). The cloud forgets a
//! session key sooner, answering "get identity error": a new one is then
//! exchanged with the token, as it is every 12 hours, and nothing signs in.
//! [`session_ended`] tells an error that only a new sign-in mends.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};

use crate::crypto::{self, SessionKey};
use crate::p2p::CipherKeys;

/// The app identity the API expects.
const APP_NAME: &str = "eufy_mega";
const APP_VERSION: &str = "6.0.41_26142";

/// How to sign in.
#[derive(Clone)]
pub struct Config {
    pub email: String,
    pub password: String,
    /// The account's two-letter country code ("US", "GB", "DE").
    pub country: String,
    /// The phone model reported as this install's device.
    pub phone_model: String,
    /// The install id; derived from the email when blank.
    pub openudid: String,
    /// The name lock commands attribute themselves to; the email's local
    /// part (what the app writes) when blank.
    pub account_name: String,
}

impl std::fmt::Debug for Config {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Config")
            .field("country", &self.country)
            .field("phone_model", &self.phone_model)
            .finish_non_exhaustive()
    }
}

impl Config {
    pub fn new(email: &str, password: &str) -> Self {
        Self {
            email: email.trim().to_string(),
            password: password.to_string(),
            country: "US".to_string(),
            phone_model: "Pixel 8".to_string(),
            openudid: String::new(),
            account_name: String::new(),
        }
    }

    /// The acting name lock commands carry: [`Config::account_name`], else
    /// the email's local part.
    pub fn acting_name(&self) -> String {
        let pinned = self.account_name.trim();
        if !pinned.is_empty() {
            return pinned.to_string();
        }
        local_part(&self.email)
    }

    /// A stable per-install id the token is bound to.
    fn openudid(&self) -> String {
        if !self.openudid.is_empty() {
            return self.openudid.clone();
        }
        crypto::md5_hex(&format!("eufy-mega:{}", self.email))[..16].to_string()
    }
}

/// A signed-in session, to keep and resume. A credential: its `Debug` names
/// no token or key.
#[derive(Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Session {
    pub region: String,
    pub user_id: String,
    pub account_user_id: String,
    pub auth_token: String,
    pub key: SessionKey,
    /// The install id the token is bound to; a resumed session must send the
    /// same one.
    #[serde(default)]
    pub openudid: String,
    /// The account's acting name, as the sign-in named it (see
    /// [`Cloud::acting_name`]), so a resumed session needs no email to act.
    /// Absent from sessions kept before it existed, and not written when
    /// empty.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub account_name: String,
    /// When the auth token expires (Unix seconds), as the sign-in said;
    /// 0 when it did not say, and for sessions kept before this was.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub token_expires_at: u64,
    /// The host the sign-in's region lookup named for key exchanges, when
    /// it named one, so a resumed session exchanges a new key where the
    /// first one was made.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bootstrap_host: Option<String>,
}

fn is_zero(value: &u64) -> bool {
    *value == 0
}

impl Session {
    /// Whether the token is past the expiry the sign-in gave, at `now`
    /// (Unix seconds). A session that was given none is never expired by
    /// this: only eufy refusing it ends it.
    pub fn expired(&self, now: u64) -> bool {
        self.token_expires_at != 0 && now >= self.token_expires_at
    }
}

impl std::fmt::Debug for Session {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Session")
            .field("region", &self.region)
            .finish_non_exhaustive()
    }
}

/// Where a sign-in stands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Login {
    /// Signed in.
    Done,
    /// A code was sent (by email); finish with [`Cloud::submit_code`].
    CodeSent,
    /// The cloud wants a picture puzzle answered first (a data: URL).
    Captcha { id: String, image: String },
}

/// A device on the account, as the cloud lists it.
#[derive(Debug, Clone, PartialEq)]
pub struct Device {
    pub serial: String,
    pub name: String,
    pub device_type: i64,
    pub model: String,
    /// The station the device belongs to (itself, for a stand-alone device).
    pub station_serial: String,
    /// The peer-to-peer id, when the device takes P2P sessions.
    pub p2p_did: Option<String>,
    /// Its parameters as last reported: id → value.
    pub params: BTreeMap<u32, String>,
    /// The listing as it came.
    pub raw: Value,
}

impl Device {
    /// A lock's state: `Some(true)` locked, `Some(false)` unlocked, `None`
    /// when it has not reported one (parameter 6000: "4" locked, "3"
    /// unlocked).
    pub fn locked(&self) -> Option<bool> {
        match self.params.get(&6000).map(|value| value.trim()) {
            Some("4") => Some(true),
            Some("3") => Some(false),
            _ => None,
        }
    }

    /// A smart lock's auto-lock setting as last reported, or `None` when the
    /// listing does not say both whether it is on and after how long.
    /// eufy-security-client reads it from the device's parameters: 6500
    /// whether it is on, 6600 its delay in seconds, 6501 whether a daily
    /// window confines it, 6601 and 6602 that window's start and end as
    /// four hex digits, hour then minute ("0600"; off, 06:00 and 23:00 when
    /// unstated, that client's defaults). The delay is never guessed: a
    /// setting is sent whole ([`crate::ff09::AutoLock`]), so a guessed delay
    /// would change the lock's own when it was only meant to be switched off
    /// and on again.
    pub fn auto_lock(&self) -> Option<crate::ff09::AutoLock> {
        let flag = |id: u32| match self.params.get(&id)?.trim() {
            "1" | "true" => Some(true),
            "0" | "false" => Some(false),
            _ => None,
        };
        let clock = |id: u32, default: (u8, u8)| {
            self.params
                .get(&id)
                .and_then(|value| {
                    let bytes = hex::decode(value.trim()).ok()?;
                    let [hour, minute] = bytes[..] else {
                        return None;
                    };
                    (hour < 24 && minute < 60).then_some((hour, minute))
                })
                .unwrap_or(default)
        };
        Some(crate::ff09::AutoLock {
            enabled: flag(6500)?,
            seconds: self.params.get(&6600)?.trim().parse().ok()?,
            schedule: flag(6501).unwrap_or(false),
            schedule_start: clock(6601, (6, 0)),
            schedule_end: clock(6602, (23, 0)),
        })
    }

    /// A battery's charge in percent, when reported (parameter 6001 on smart
    /// locks, 1101 elsewhere).
    pub fn battery(&self) -> Option<u8> {
        [6001, 1101]
            .iter()
            .find_map(|id| self.params.get(id)?.trim().parse::<u8>().ok())
    }
}

/// The parameters out of a listing: `params` as a list of
/// `{param_type, param_value}`, or an object of id → value.
fn params_of(raw: &Value) -> BTreeMap<u32, String> {
    let text = |value: &Value| match value {
        Value::String(text) => Some(text.clone()),
        Value::Number(number) => Some(number.to_string()),
        Value::Bool(flag) => Some(flag.to_string()),
        _ => None,
    };
    let mut params = BTreeMap::new();
    match raw.get("params") {
        Some(Value::Array(list)) => {
            for entry in list {
                let id = entry
                    .get("param_type")
                    .and_then(|id| id.as_u64().or_else(|| id.as_str()?.parse().ok()));
                if let (Some(id), Some(value)) = (id, entry.get("param_value").and_then(text)) {
                    params.insert(id as u32, value);
                }
            }
        }
        Some(Value::Object(map)) => {
            for (id, value) in map {
                if let (Ok(id), Some(value)) = (id.parse::<u32>(), text(value)) {
                    params.insert(id, value);
                }
            }
        }
        _ => {}
    }
    params
}

/// One listed device, or `None` for an entry with no serial.
pub fn device_of(raw: &Value) -> Option<Device> {
    let text = |key: &str| {
        raw.get(key)
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string()
    };
    let serial = text("device_sn");
    if serial.is_empty() {
        return None;
    }
    let station = text("station_sn");
    let p2p_did = Some(text("p2p_did")).filter(|did| !did.is_empty());
    Some(Device {
        name: text("device_name"),
        device_type: raw.get("device_type").and_then(Value::as_i64).unwrap_or(-1),
        model: text("device_model"),
        station_serial: if station.is_empty() {
            serial.clone()
        } else {
            station
        },
        p2p_did,
        params: params_of(raw),
        serial,
        raw: raw.clone(),
    })
}

fn now_secs() -> String {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs())
        .to_string()
}

/// How long before the expiry the cloud gave a DSK key is asked for again.
const DSK_RENEW_BEFORE_SECS: u64 = 5 * 60;
/// How long a DSK key the cloud gave no expiry for is kept.
const DSK_KEEP_UNDATED_SECS: u64 = 60 * 60;

/// Each station's DSK key as last given, until shortly before it expires
/// (eufy-security-client's `renewDSKKey` keeps it the same way), so a lock
/// command is not one HTTPS round trip slower for asking again. One entry
/// per station the account commands: bounded by the account's devices.
#[derive(Debug, Clone, Default)]
struct DskKeys {
    /// Station serial → (key, kept until, Unix seconds).
    kept: HashMap<String, (String, u64)>,
}

impl DskKeys {
    fn get(&self, station: &str, now: u64) -> Option<String> {
        self.kept
            .get(station)
            .filter(|(_, until)| now < *until)
            .map(|(key, _)| key.clone())
    }

    /// Keep `key`, which the cloud said expires at `expiration` (Unix
    /// seconds, or milliseconds when it reads as such; `None`: not said).
    fn put(&mut self, station: &str, (key, expiration): (String, Option<u64>), now: u64) {
        let until = match expiration {
            // Past the year 33658 in seconds: milliseconds.
            Some(at) if at > 1_000_000_000_000 => (at / 1000).saturating_sub(DSK_RENEW_BEFORE_SECS),
            Some(at) => at.saturating_sub(DSK_RENEW_BEFORE_SECS),
            None => now + DSK_KEEP_UNDATED_SECS,
        };
        self.kept.insert(station.to_string(), (key, until));
    }

    fn forget(&mut self, station: &str) {
        self.kept.remove(station);
    }
}

fn unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs())
}

/// How long a session key is used before a new one is exchanged (with the
/// token, so the user stays bound to it). The cloud forgets a key-ident on
/// its own schedule: a session resumed after days answers every call "get
/// identity error" (4404) while its token is still good. mega-yfue's SDK
/// exchanges a fresh key after 12 hours, and on that error.
const KEY_RENEW_AFTER: Duration = Duration::from_secs(12 * 60 * 60);

/// The start of every error that means eufy no longer takes the session's
/// token, which only a new sign-in mends ([`session_ended`]).
pub const SESSION_ENDED: &str = "eufy no longer accepts this session";

const NOT_SIGNED_IN: &str = "not signed in";

/// Whether an error from this client means the session is finished (eufy
/// refused the token, or would not exchange a key with it), rather than
/// that one call failed: the network, a busy cloud, a refused request.
pub fn session_ended(error: &str) -> bool {
    error.contains(SESSION_ENDED) || error == NOT_SIGNED_IN
}

/// One HTTP POST: url, body, headers to status and the JSON envelope. The
/// seam tests answer in place of eufy.
type Transport =
    Arc<dyn Fn(&str, &str, &[(&str, String)]) -> Result<(u16, Value), String> + Send + Sync>;

fn ureq_transport() -> Transport {
    let agent = ureq::AgentBuilder::new()
        .timeout(Duration::from_secs(20))
        .build();
    Arc::new(move |url: &str, body: &str, headers: &[(&str, String)]| {
        let mut request = agent.post(url);
        for (name, value) in headers {
            request = request.set(name, value);
        }
        let (status, text) = match request.send_string(body) {
            Ok(response) => (
                response.status(),
                response.into_string().unwrap_or_default(),
            ),
            Err(ureq::Error::Status(status, response)) => {
                (status, response.into_string().unwrap_or_default())
            }
            Err(error) => return Err(format!("reaching {url}: {error}")),
        };
        Ok((
            status,
            serde_json::from_str(&text).unwrap_or(Value::String(text)),
        ))
    })
}

/// A refused signed call, as the cloud answered it.
struct Refusal {
    status: u16,
    code: Option<i64>,
    message: String,
}

impl Refusal {
    /// "get identity error" (code 4404, usually HTTP 463): the cloud no
    /// longer knows the session key's ident. The token may be fine.
    fn stale_key(&self) -> bool {
        self.code == Some(4404)
            || self.status == 463
            || self.message.to_lowercase().contains("identity error")
    }

    /// A 401 whose code or words say the token is finished: displaced by
    /// another sign-in of the same account and install id (26084), expired,
    /// or unknown. mega-yfue's SDK reads it the same way: a 401 alone can be
    /// a rate limit, and a `gtoken` complaint is a header fault.
    fn token_refused(&self) -> bool {
        if self.status != 401 {
            return false;
        }
        let words = self.message.to_lowercase();
        let about_the_token = words
            .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
            .any(|word| word == "token");
        self.code == Some(26084)
            || words.contains("kicked")
            || words.contains("unauthor")
            || (about_the_token
                && !words.contains("gtoken")
                && (words.contains("expired")
                    || words.contains("error")
                    || words.contains("not exist")))
    }

    fn describe(&self, path: &str) -> String {
        format!(
            "{path} failed ({}/{}): {}",
            self.status,
            self.code.unwrap_or(-1),
            self.message
        )
    }
}

/// A client of the eufy cloud.
pub struct Cloud {
    config: Config,
    region: String,
    bootstrap_host: Option<String>,
    key: Option<SessionKey>,
    /// The key for the `*.eufylife.com` data host, which runs its own
    /// exchange (its own bootstrap key and `/v3/` path).
    life_key: Option<SessionKey>,
    auth: Option<(String, String, String)>,
    /// The acting name the sign-in (or the kept session) named.
    account_name: String,
    /// When the token expires (Unix seconds; 0: not said).
    token_expires_at: u64,
    /// When the session key in `key` was made (or picked up), for
    /// [`KEY_RENEW_AFTER`].
    key_made: Option<Instant>,
    transport: Transport,
    /// DSK keys as last given, per station ([`DskKeys`]).
    dsk_keys: DskKeys,
}

impl Cloud {
    pub fn new(config: Config) -> Self {
        Self {
            config,
            region: "us-pr".to_string(),
            bootstrap_host: None,
            key: None,
            life_key: None,
            auth: None,
            account_name: String::new(),
            token_expires_at: 0,
            key_made: None,
            transport: ureq_transport(),
            dsk_keys: DskKeys::default(),
        }
    }

    /// Answer every request with `transport` instead of the network.
    #[cfg(test)]
    fn with_transport(mut self, transport: Transport) -> Self {
        self.transport = transport;
        self
    }

    /// Pick up a kept session: no sign-in, no code.
    /// `config` may carry no email or password when the session holds its
    /// install id; it is used again only to sign in afresh.
    pub fn resume(mut config: Config, session: Session) -> Self {
        if !session.openudid.is_empty() {
            config.openudid = session.openudid.clone();
        }
        let mut cloud = Self::new(config);
        cloud.region = session.region;
        cloud.bootstrap_host = session.bootstrap_host;
        cloud.key = Some(session.key);
        // Its age is not known: counted from now, as mega-yfue's SDK does; a
        // key the cloud has already forgotten is exchanged on its refusal.
        cloud.key_made = Some(Instant::now());
        cloud.auth = Some((session.user_id, session.account_user_id, session.auth_token));
        cloud.account_name = session.account_name;
        cloud.token_expires_at = session.token_expires_at;
        cloud
    }

    /// When the token expires (Unix seconds), if the sign-in said.
    pub fn token_expires_at(&self) -> Option<u64> {
        (self.token_expires_at != 0).then_some(self.token_expires_at)
    }

    /// The session to keep, once signed in.
    pub fn session(&self) -> Option<Session> {
        let (user_id, account_user_id, auth_token) = self.auth.clone()?;
        Some(Session {
            region: self.region.clone(),
            user_id,
            account_user_id,
            auth_token,
            key: self.key.clone()?,
            openudid: self.config.openudid(),
            account_name: self.account_name.clone(),
            token_expires_at: self.token_expires_at,
            bootstrap_host: self.bootstrap_host.clone(),
        })
    }

    fn base_headers(&self) -> Vec<(&'static str, String)> {
        let country = self.config.country.to_uppercase();
        vec![
            ("app-name", APP_NAME.to_string()),
            ("app-version", APP_VERSION.to_string()),
            ("app_version", APP_VERSION.to_string()),
            ("os-type", "android".to_string()),
            ("os_type", "android".to_string()),
            ("os-version", "36".to_string()),
            ("os_version", "36".to_string()),
            ("phone-model", self.config.phone_model.clone()),
            ("phone_model", self.config.phone_model.clone()),
            ("model-type", "PHONE".to_string()),
            ("country", country.clone()),
            ("ab_code", country),
            ("openudid", self.config.openudid()),
            ("language", "en".to_string()),
            ("test-flag", "false".to_string()),
            ("user-agent", "ktor-client".to_string()),
            ("accept", "application/json".to_string()),
        ]
    }

    fn auth_headers(&self) -> Vec<(&'static str, String)> {
        match &self.auth {
            Some((user_id, account_user_id, token)) => {
                let gtoken_id = if account_user_id.is_empty() {
                    user_id
                } else {
                    account_user_id
                };
                vec![
                    ("x-auth-token", token.clone()),
                    ("authorization", token.clone()),
                    ("gtoken", crypto::gtoken(gtoken_id)),
                ]
            }
            None => Vec::new(),
        }
    }

    /// POST and read the JSON envelope, whatever the HTTP status.
    fn post(
        &self,
        url: &str,
        body: &str,
        headers: &[(&str, String)],
    ) -> Result<(u16, Value), String> {
        (self.transport)(url, body, headers)
    }

    /// Find the account's region shard.
    fn estimate_domain(&mut self) -> Result<(), String> {
        let url = format!(
            "https://mega-{}.eufy.com/passport/estimate_domain",
            self.region
        );
        let mut headers = self.base_headers();
        headers.push(("content-type", "application/json".to_string()));
        let body = json!({"ab": self.config.country.to_lowercase(), "mode": 1}).to_string();
        let (_, envelope) = self.post(&url, &body, &headers)?;
        let data = envelope.get("data").cloned().unwrap_or(Value::Null);
        let domain = ["domain", "host"]
            .iter()
            .find_map(|key| data.get(key).and_then(Value::as_str))
            .unwrap_or_default()
            .to_string();
        let blob = data.to_string();
        if blob.contains("-eu-") {
            self.region = "eu-pr".to_string();
        } else if blob.contains("-us-") {
            self.region = "us-pr".to_string();
        }
        if !domain.is_empty() && !domain.starts_with("mega-") {
            self.bootstrap_host = Some(domain);
        }
        Ok(())
    }

    /// Exchange a session key with the API, as the current user if any.
    fn exchange_key(&mut self) -> Result<(), String> {
        let host = self
            .bootstrap_host
            .clone()
            .unwrap_or_else(|| format!("app-openapi-{}.eufy.com", self.region));
        self.key = Some(self.exchange(
            &host,
            "/openapi/oauth/key/exchange",
            crypto::MEGA_LOCAL_KEY_HEX,
        )?);
        self.key_made = Some(Instant::now());
        Ok(())
    }

    /// One key exchange against `host` under the bootstrap `local_key`.
    fn exchange(&self, host: &str, path: &str, local_key: &str) -> Result<SessionKey, String> {
        let exchange = crypto::prepare_key_exchange(local_key, &now_secs())?;
        let mut headers = self.base_headers();
        headers.extend([
            ("x-encryption-info", "algo_ecdh".to_string()),
            ("x-replay-info", "replay".to_string()),
            ("x-key-ident", exchange.key_ident.clone()),
            ("x-request-ts", exchange.ts.clone()),
            ("x-request-once", exchange.once.clone()),
            ("x-signature", exchange.signature.clone()),
            ("content-type", "application/json".to_string()),
        ]);
        headers.extend(self.auth_headers());
        let body = json!({"client_public_key": exchange.encrypted_client_public_key}).to_string();
        let (status, envelope) = self.post(&format!("https://{host}{path}"), &body, &headers)?;
        let server = envelope
            .pointer("/data/server_public_key")
            .and_then(Value::as_str)
            .filter(|_| status == 200 && envelope.get("code").and_then(Value::as_i64) == Some(0))
            .ok_or_else(|| {
                format!(
                    "the key exchange was refused ({status}): {}",
                    envelope_message(&envelope)
                )
            })?;
        exchange.finish(server)
    }

    /// An encrypted, signed POST to `host`; the decrypted `data`.
    ///
    /// The session key is exchanged again (with the token) once it is
    /// [`KEY_RENEW_AFTER`] old, and when the cloud answers that it no longer
    /// knows it ("get identity error"), after which the call is sent once
    /// more: the token outlives the key, and reading that refusal as a dead
    /// session asked the owner to sign in again for nothing. Only a token
    /// eufy refuses, or a key it will not exchange with the token, is an
    /// ended session ([`session_ended`]).
    fn post_signed(
        &mut self,
        host: &str,
        path: &str,
        body: &Value,
        authed: bool,
    ) -> Result<Value, String> {
        let life = host.ends_with(".eufylife.com");
        let with_token = authed && self.auth.is_some();
        // A refusal on the sign-in itself is the sign-in's to report.
        let judged = with_token && !path.contains("/passport/");
        // A key eufy will not exchange with the token: the token is done
        // (the network failing to ask is not).
        let ended = |error: String, before: &str| {
            if error.starts_with("reaching ") || !judged {
                error
            } else {
                format!("{SESSION_ENDED}: {before}a new key was refused: {error}")
            }
        };
        let aged = !life
            && self
                .key_made
                .is_some_and(|made| made.elapsed() >= KEY_RENEW_AFTER);
        let missing = if life {
            self.life_key.is_none()
        } else {
            self.key.is_none()
        };
        if with_token && (aged || missing) {
            self.renew_key(host, life)
                .map_err(|error| ended(error, ""))?;
        }
        let refusal = match self.post_signed_once(host, path, body, authed)? {
            Ok(data) => return Ok(data),
            Err(refusal) => refusal,
        };
        if with_token && refusal.stale_key() {
            let before = format!("{}, and ", refusal.describe(path));
            self.renew_key(host, life)
                .map_err(|error| ended(error, &before))?;
            return match self.post_signed_once(host, path, body, authed)? {
                Ok(data) => Ok(data),
                Err(again) if judged && (again.stale_key() || again.token_refused()) => {
                    Err(format!("{SESSION_ENDED}: {}", again.describe(path)))
                }
                Err(again) => Err(again.describe(path)),
            };
        }
        if judged && refusal.token_refused() {
            return Err(format!("{SESSION_ENDED}: {}", refusal.describe(path)));
        }
        Err(refusal.describe(path))
    }

    /// Exchange a new session key for `host` (the data host's own, or the
    /// API's), with the token.
    fn renew_key(&mut self, host: &str, life: bool) -> Result<(), String> {
        if life {
            self.life_key = None;
            self.life_key = Some(self.exchange(
                host,
                "/v3/openapi/oauth/key/exchange",
                crypto::EUFYLIFE_LOCAL_KEY_HEX,
            )?);
        } else {
            self.key = None;
            self.exchange_key()?;
        }
        Ok(())
    }

    /// One signed POST: the decrypted `data`, or how the cloud refused it.
    /// `Err` when it could not be asked at all (the network, a key exchange).
    fn post_signed_once(
        &mut self,
        host: &str,
        path: &str,
        body: &Value,
        authed: bool,
    ) -> Result<Result<Value, Refusal>, String> {
        let life = host.ends_with(".eufylife.com");
        let key = if life {
            if self.life_key.is_none() {
                self.life_key = Some(self.exchange(
                    host,
                    "/v3/openapi/oauth/key/exchange",
                    crypto::EUFYLIFE_LOCAL_KEY_HEX,
                )?);
            }
            self.life_key.clone().expect("exchanged")
        } else {
            if self.key.is_none() {
                self.exchange_key()?;
            }
            self.key.clone().expect("exchanged")
        };
        let encrypted = crypto::encrypt_body(body.to_string().as_bytes(), &key.share_key)?;
        let text_first = life || path.contains("/passport/");
        let mut last = Refusal {
            status: 0,
            code: None,
            message: String::new(),
        };
        for content_type in if text_first {
            ["text/plain", "application/json"]
        } else {
            ["application/json", "text/plain"]
        } {
            let ts = now_secs();
            let once = crypto::gen_id();
            let mut headers = self.base_headers();
            headers.extend([
                ("content-type", content_type.to_string()),
                ("x-encryption-info", "algo_ecdh".to_string()),
                ("x-key-ident", key.key_ident.clone()),
                ("x-request-ts", ts.clone()),
                ("x-request-once", once.clone()),
                (
                    "x-signature",
                    crypto::sign_request(&key.share_key, &ts, &once, Some(&encrypted)),
                ),
                ("x-replay-info", "replay".to_string()),
            ]);
            if authed {
                headers.extend(self.auth_headers());
            }
            let (status, envelope) =
                self.post(&format!("https://{host}{path}"), &encrypted, &headers)?;
            let code = envelope.get("code").and_then(Value::as_i64);
            if status == 200 && code == Some(0) {
                return Ok(Ok(match envelope.get("data") {
                    Some(Value::String(data)) if !data.is_empty() => {
                        let plain = crypto::decrypt_body(data, &key.share_key)?;
                        serde_json::from_slice(&plain)
                            .unwrap_or(Value::String(String::from_utf8_lossy(&plain).into()))
                    }
                    Some(data) => data.clone(),
                    None => Value::Null,
                }));
            }
            last = Refusal {
                status,
                code,
                message: envelope_message(&envelope),
            };
            // A wrong content type is answered "signature invalid" (4416) or 400; anything else is final.
            if !(status == 400 || code == Some(4416) || code == Some(10000)) {
                break;
            }
        }
        Ok(Err(last))
    }

    fn passport_host(&self) -> String {
        format!("app-passport-{}.eufy.com", self.region)
    }

    fn login_body(&self, extra: Value) -> Result<Value, String> {
        let (public_key, password) = crypto::encrypt_login_password(&self.config.password)?;
        let mut body = json!({
            "email": self.config.email,
            "password": password,
            "ab": self.config.country.to_uppercase(),
            "client_secret_info": {"public_key": public_key},
            "answer": "", "captcha_id": "", "verify_code": "", "login_id": "",
        });
        if let (Some(body), Some(extra)) = (body.as_object_mut(), extra.as_object()) {
            body.extend(extra.clone());
        }
        Ok(body)
    }

    fn login_with(&mut self, body: Value, verifying: bool) -> Result<Login, String> {
        if self.bootstrap_host.is_none() && !verifying {
            self.estimate_domain()?;
        }
        let host = self.passport_host();
        let authed = self.auth.is_some();
        let answer = match self.post_signed(&host, "/passport/login", &body, authed) {
            Ok(answer) => answer,
            Err(error)
                if error.contains("/26006)")
                    || error.contains("/26052)")
                    || error.contains("captcha") =>
            {
                let captcha =
                    self.post_signed(&host, "/passport/generate/captcha", &json!({}), false)?;
                return Ok(Login::Captcha {
                    id: captcha
                        .get("captcha_id")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string(),
                    image: captcha
                        .get("item")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string(),
                });
            }
            Err(error) => return Err(error),
        };
        let text = |keys: &[&str]| {
            keys.iter()
                .find_map(|key| answer.get(*key).and_then(Value::as_str))
                .map(str::to_string)
        };
        let user_id =
            text(&["ap_cloud_user_id", "user_id", "userId"]).ok_or("the sign-in gave no user")?;
        let token = text(&["auth_token", "token"]).ok_or("the sign-in gave no token")?;
        let account = text(&["user_id", "userId"]).unwrap_or_else(|| user_id.clone());
        self.auth = Some((user_id, account, token));
        self.account_name = account_name_of(&self.config, &answer);
        self.token_expires_at = expiry_of(&answer);
        let pending = answer
            .pointer("/fa_info/info")
            .and_then(Value::as_str)
            .is_some_and(|info| !info.is_empty());
        if pending && !verifying {
            let push = format!("app-push-{}.eufy.com", self.region);
            self.post_signed(
                &push,
                "/app/sendmsg/verify_code",
                &json!({"message_type": 2, "biz_type": 1004}),
                true,
            )?;
            return Ok(Login::CodeSent);
        }
        // Bind the session key to the user.
        self.key = None;
        self.exchange_key()?;
        Ok(Login::Done)
    }

    /// Sign in with the email and password.
    pub fn login(&mut self) -> Result<Login, String> {
        let body = self.login_body(json!({}))?;
        self.login_with(body, false)
    }

    /// Finish a two-factor sign-in with the code that was sent.
    pub fn submit_code(&mut self, code: &str) -> Result<Login, String> {
        let body = self.login_body(json!({"verify_code": code.trim(), "login_id": ""}))?;
        self.login_with(body, true)
    }

    /// Answer a captcha, then sign in.
    pub fn solve_captcha(&mut self, id: &str, answer: &str) -> Result<Login, String> {
        let body = self.login_body(json!({"captcha_id": id, "answer": answer.trim()}))?;
        self.login_with(body, false)
    }

    /// Ask eufy to trust this install, with the code that finished a
    /// sign-in, as eufy-security-client does after its two-factor sign-in
    /// (`/v1/app/trust_device/add` on the data host) so a later sign-in of
    /// the same install is not asked for a code again. Not seen to work
    /// against the mega API yet: a refusal changes nothing about the
    /// session, so a caller reports it and carries on.
    pub fn trust_this_install(&mut self, code: &str) -> Result<(), String> {
        let body = json!({
            "verify_code": code.trim(),
            "transaction": (unix_secs() * 1000).to_string(),
        });
        self.request_security_app("/v1/app/trust_device/add", &body)
            .map(|_| ())
    }

    /// An authed call to `app-{service}-{region}.eufy.com{path}`.
    pub fn request(&mut self, service: &str, path: &str, body: &Value) -> Result<Value, String> {
        if self.auth.is_none() {
            return Err(NOT_SIGNED_IN.to_string());
        }
        let host = format!("app-{service}-{}.eufy.com", self.region);
        self.post_signed(&host, path, body, true)
    }

    /// The signed-in user's id.
    pub fn user_id(&self) -> Option<&str> {
        self.auth.as_ref().map(|(user_id, _, _)| user_id.as_str())
    }

    /// The name lock commands attribute themselves to: a pinned
    /// [`Config::account_name`], else the name the sign-in gave the account
    /// (kept in the [`Session`]), else the config's email local part. Empty
    /// when none says — a session kept before the name was, resumed with no
    /// email; the lock's own record then names the member
    /// ([`crate::lock::identity_of`]).
    pub fn acting_name(&self) -> String {
        if !self.config.account_name.trim().is_empty() {
            return self.config.acting_name();
        }
        let kept = self.account_name.trim();
        if !kept.is_empty() {
            return kept.to_string();
        }
        self.config.acting_name()
    }

    /// The security-app data host: no suffix for the US shard.
    fn security_app_host(&self) -> String {
        match self.region.split('-').next().unwrap_or("us") {
            "us" => "security-app.eufylife.com".to_string(),
            shard => format!("security-app-{shard}.eufylife.com"),
        }
    }

    /// An authed call to the security-app (`*.eufylife.com`) data host.
    pub fn request_security_app(&mut self, path: &str, body: &Value) -> Result<Value, String> {
        if self.auth.is_none() {
            return Err(NOT_SIGNED_IN.to_string());
        }
        let host = self.security_app_host();
        self.post_signed(&host, path, body, true)
    }

    /// A station's DSK key, which the P2P cloud lookup carries: the one
    /// last given while it is good ([`DskKeys`]), else asked for.
    pub fn dsk_key(&mut self, station_serial: &str) -> Result<String, String> {
        let now = unix_secs();
        if let Some(key) = self.dsk_keys.get(station_serial, now) {
            return Ok(key);
        }
        let body = json!({
            "device_dsks": [{"invalid_dsk": "", "device_sn": station_serial, "category": "eufy_security"}],
            "invalid_dsks": {station_serial: ""},
            "station_sns": [station_serial],
        });
        let answer = self.request("devicerelation", "/app/devicerelation/get_dsk_keys", &body)?;
        let given = dsk_of(&answer, station_serial)
            .ok_or_else(|| format!("the cloud gave no DSK key for {station_serial}"))?;
        let key = given.0.clone();
        self.dsk_keys.put(station_serial, given, now);
        Ok(key)
    }

    /// Ask the cloud for the station's DSK key afresh next time (a
    /// connection that could not be made may have carried a stale one).
    pub fn forget_dsk_key(&mut self, station_serial: &str) {
        self.dsk_keys.forget(station_serial);
    }

    /// A cipher's private keys (`/v3/app/cipher/get_ciphers`); `user_id`
    /// is the station's `member.admin_user_id`. `Ok(None)`: the cloud
    /// answered and has no keys for it — the device offers no level-2 key,
    /// and its commands are sealed at level 1.
    pub fn cipher_keys(
        &mut self,
        cipher_id: u16,
        user_id: &str,
        station_serial: &str,
    ) -> Result<Option<CipherKeys>, String> {
        let body =
            json!({"cipher_ids": [cipher_id], "user_id": user_id, "station_sn": station_serial});
        let answer = self.request_security_app("/v3/app/cipher/get_ciphers", &body)?;
        Ok(cipher_of(&answer, cipher_id))
    }

    /// Every device on the account. The device list is scoped by house in a
    /// way no one call covers, so the unscoped list and every house's list
    /// are merged by serial.
    pub fn devices(&mut self) -> Result<Vec<Device>, String> {
        let mut bodies = vec![json!({})];
        if let Ok(houses) = self.request("house", "/app/house/get_house_list", &json!({})) {
            for house in houses
                .get("house_infos")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                if let Some(id) = house.get("house_id") {
                    bodies.push(json!({"house_id": id}));
                }
            }
        }
        let mut seen: BTreeMap<String, Device> = BTreeMap::new();
        let mut first_error = None;
        for body in bodies {
            match self.request("house", "/app/house/get_devs_list", &body) {
                Ok(listing) => {
                    for raw in listing
                        .get("devices")
                        .and_then(Value::as_array)
                        .into_iter()
                        .flatten()
                    {
                        if let Some(device) = device_of(raw) {
                            seen.insert(device.serial.clone(), device);
                        }
                    }
                }
                Err(error) => {
                    first_error.get_or_insert(error);
                }
            }
        }
        match (seen.is_empty(), first_error) {
            (true, Some(error)) => Err(error),
            _ => Ok(seen.into_values().collect()),
        }
    }
}

/// The DSK key for `station` out of a `get_dsk_keys` answer, and the
/// expiry it carries, if any.
fn dsk_of(answer: &Value, station: &str) -> Option<(String, Option<u64>)> {
    let entry = answer
        .get("device_dsks")?
        .as_array()?
        .iter()
        .find(|entry| entry.get("device_sn").and_then(Value::as_str) == Some(station))?;
    let key = entry
        .get("dsk_key")?
        .as_str()
        .filter(|key| !key.is_empty())?
        .to_string();
    Some((key, entry.get("expiration").and_then(Value::as_u64)))
}

/// A cipher's keys out of a `get_ciphers` answer (a list, or one under
/// `ciphers` or `data`): the asked cipher, or, when it carries no ECC key
/// and the first listed one does, that one.
fn cipher_of(answer: &Value, cipher_id: u16) -> Option<CipherKeys> {
    let list = match answer {
        Value::Array(list) => list,
        other => other
            .get("ciphers")
            .or_else(|| other.get("data"))?
            .as_array()?,
    };
    let text = |entry: &Value, key: &str| {
        entry
            .get(key)
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
    };
    let keys = |entry: &Value| CipherKeys {
        ecc: text(entry, "ecc_private_key"),
        rsa: text(entry, "private_key"),
    };
    let id_of = |entry: &Value| {
        entry
            .get("cipher_id")
            .and_then(|id| id.as_u64().or_else(|| id.as_str()?.parse().ok()))
    };
    let asked = list
        .iter()
        .find(|entry| id_of(entry) == Some(cipher_id as u64))
        .map(keys);
    let first = list.first().map(keys);
    let chosen = match (asked, first) {
        (Some(asked), Some(first)) if asked.ecc.is_none() && first.ecc.is_some() => first,
        (Some(asked), _) => asked,
        (None, first) => first?,
    };
    (chosen.ecc.is_some() || chosen.rsa.is_some()).then_some(chosen)
}

/// When a sign-in's token expires, Unix seconds (0: not said), from its
/// `token_expires_at` (seconds, or milliseconds when it reads as such).
fn expiry_of(answer: &Value) -> u64 {
    let at = match answer.get("token_expires_at") {
        Some(Value::Number(number)) => number.as_u64().unwrap_or(0),
        Some(Value::String(text)) => text.trim().parse().unwrap_or(0),
        _ => 0,
    };
    if at > 1_000_000_000_000 {
        at / 1000
    } else {
        at
    }
}

/// The acting name a sign-in gives the account: the config's (pinned name or
/// email local part), else the answer's own `email` local part, else its
/// `nick_name`.
fn account_name_of(config: &Config, answer: &Value) -> String {
    let named = config.acting_name();
    if !named.trim().is_empty() {
        return named.trim().to_string();
    }
    let field = |key: &str| {
        answer
            .get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
    };
    field("email")
        .map(local_part)
        .or_else(|| field("nick_name").map(str::to_string))
        .unwrap_or_default()
}

/// An email's local part (the whole text when it has no `@`), as the app
/// names an account.
pub(crate) fn local_part(email: &str) -> String {
    match email.find('@') {
        Some(at) if at > 0 => email[..at].to_string(),
        _ => email.to_string(),
    }
}

fn envelope_message(envelope: &Value) -> String {
    envelope
        .get("msg")
        .and_then(Value::as_str)
        .map(str::to_string)
        .unwrap_or_else(|| envelope.to_string().chars().take(160).collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use p256::elliptic_curve::sec1::ToEncodedPoint;

    #[test]
    fn a_listed_lock_reads_its_state_and_battery() {
        let raw = json!({
            "device_sn": "T8000P0000000000",
            "device_name": "Example lock",
            "device_type": 184,
            "station_sn": "",
            "p2p_did": "",
            "params": [
                {"param_type": 6000, "param_value": "4"},
                {"param_type": 6001, "param_value": "87"},
            ],
        });
        let device = device_of(&raw).expect("a device");
        assert_eq!(device.serial, "T8000P0000000000");
        assert_eq!(device.station_serial, "T8000P0000000000", "stand-alone");
        assert_eq!(device.p2p_did, None);
        assert_eq!(device.locked(), Some(true));
        assert_eq!(device.battery(), Some(87));
        let mut unlocked = raw.clone();
        unlocked["params"][0]["param_value"] = json!("3");
        assert_eq!(device_of(&unlocked).expect("device").locked(), Some(false));
        unlocked["params"][0]["param_value"] = json!("1");
        assert_eq!(
            device_of(&unlocked).expect("device").locked(),
            None,
            "unknown is unknown"
        );
    }

    #[test]
    fn params_come_as_a_list_or_an_object_and_an_entry_needs_a_serial() {
        let object = device_of(
            &json!({"device_sn": "T8000P0000000001", "params": {"6000": 3, "1101": "55"}}),
        )
        .expect("a device");
        assert_eq!(object.locked(), Some(false));
        assert_eq!(object.battery(), Some(55));
        assert!(device_of(&json!({"device_name": "no serial"})).is_none());
    }

    #[test]
    fn a_kept_session_resumes_with_the_install_id_it_was_bound_to() {
        let mut cloud = Cloud::new(Config::new("someone@example.com", "pw"));
        cloud.auth = Some(("u".into(), "a".into(), "t".into()));
        cloud.key = Some(SessionKey {
            key_ident: "k".into(),
            share_key: "0".repeat(32),
        });
        let kept = cloud.session().expect("a session");
        assert_eq!(
            kept.openudid,
            Config::new("someone@example.com", "").openudid()
        );
        let text = serde_json::to_string(&kept).expect("json");
        let back: Session = serde_json::from_str(&text).expect("read back");
        let resumed = Cloud::resume(Config::new("", ""), back);
        assert_eq!(resumed.session(), Some(kept), "no email needed to carry on");
    }

    #[test]
    fn a_lock_reports_its_auto_lock_setting() {
        let listing = |params: Value| {
            device_of(&json!({
                "device_sn": "T8506P0000000000",
                "device_type": 184,
                "params": params,
            }))
            .unwrap()
        };
        let lock = listing(json!([
            {"param_type": 6500, "param_value": "1"},
            {"param_type": 6600, "param_value": "30"},
            {"param_type": 6501, "param_value": "0"},
            {"param_type": 6601, "param_value": "0700"},
            {"param_type": 6602, "param_value": "1600"},
        ]));
        assert_eq!(
            lock.auto_lock(),
            Some(crate::ff09::AutoLock {
                enabled: true,
                seconds: 30,
                schedule: false,
                schedule_start: (7, 0),
                schedule_end: (22, 0),
            })
        );
        // Off after 45 s, nothing else stated: the window's defaults.
        let off = listing(json!({"6500": "0", "6600": "45"}));
        assert_eq!(
            off.auto_lock(),
            Some(crate::ff09::AutoLock {
                enabled: false,
                seconds: 45,
                schedule: false,
                schedule_start: (6, 0),
                schedule_end: (23, 0),
            })
        );
        // On, with no delay stated: not a setting — a guessed delay would be
        // sent back to the lock as its own.
        assert_eq!(listing(json!({"6500": "1"})).auto_lock(), None);
        // No word on whether it is on is no setting, whatever else is said.
        assert_eq!(listing(json!({"6600": "30"})).auto_lock(), None);
        assert_eq!(listing(json!({"6500": "maybe"})).auto_lock(), None);
        // A window that is not a time falls back rather than inventing one.
        let odd = listing(json!({"6500": "1", "6600": "30", "6601": "3000", "6602": "zz"}));
        let odd = odd.auto_lock().unwrap();
        assert_eq!((odd.schedule_start, odd.schedule_end), ((6, 0), (23, 0)));
    }

    #[test]
    fn the_password_never_appears_in_debug_output() {
        let config = Config::new("someone@example.com", "hunter2-secret");
        let shown = format!("{config:?}");
        assert!(!shown.contains("hunter2"), "{shown}");
        assert!(!shown.contains("someone@"), "{shown}");
        let session = Session {
            region: "us-pr".into(),
            user_id: "u".into(),
            account_user_id: "a".into(),
            auth_token: "token-secret".into(),
            key: SessionKey {
                key_ident: "ident".into(),
                share_key: "share-secret".into(),
            },
            openudid: "o".into(),
            account_name: String::new(),
            token_expires_at: 0,
            bootstrap_host: None,
        };
        let shown = format!("{session:?}");
        assert!(
            !shown.contains("token-secret") && !shown.contains("share-secret"),
            "{shown}"
        );
    }

    #[test]
    fn a_session_keeps_the_account_name_and_an_older_one_still_reads() {
        let mut cloud = Cloud::new(Config::new("someone@example.com", "pw"));
        cloud.auth = Some(("u".into(), "a".into(), "t".into()));
        cloud.key = Some(SessionKey {
            key_ident: "k".into(),
            share_key: "0".repeat(32),
        });
        cloud.account_name = "someone".into();
        let kept = cloud.session().expect("a session");
        assert_eq!(kept.account_name, "someone");
        // Resumed with no email, the name still comes from the session.
        let resumed = Cloud::resume(Config::new("", ""), kept.clone());
        assert_eq!(resumed.acting_name(), "someone");
        // A pinned name still wins.
        let mut pinned = Config::new("", "");
        pinned.account_name = "Pinned".into();
        assert_eq!(Cloud::resume(pinned, kept.clone()).acting_name(), "Pinned");
        // A session kept before the field existed reads, and names nobody.
        let mut old = serde_json::to_value(&kept).expect("json");
        old.as_object_mut().unwrap().remove("account_name");
        let old: Session = serde_json::from_value(old).expect("an older session reads");
        assert_eq!(old.account_name, "");
        assert_eq!(Cloud::resume(Config::new("", ""), old).acting_name(), "");
        // ... and an empty name is not written, so an older reader is unmoved.
        let mut nameless = kept;
        nameless.account_name.clear();
        let text = serde_json::to_string(&nameless).expect("json");
        assert!(!text.contains("account_name"), "{text}");
    }

    #[test]
    fn the_sign_in_names_the_account_from_the_email_or_the_answer() {
        let answer = json!({"email": "other@example.com", "nick_name": "Nick"});
        assert_eq!(
            account_name_of(&Config::new("someone@example.com", "p"), &answer),
            "someone"
        );
        assert_eq!(account_name_of(&Config::new("", ""), &answer), "other");
        assert_eq!(
            account_name_of(&Config::new("", ""), &json!({"nick_name": " Nick "})),
            "Nick"
        );
        assert_eq!(account_name_of(&Config::new("", ""), &json!({})), "");
    }

    #[test]
    fn the_acting_name_is_the_pinned_one_or_the_email_local_part() {
        let mut config = Config::new("someone+tag@example.com", "p");
        assert_eq!(config.acting_name(), "someone+tag");
        config.account_name = "  Front door  ".into();
        assert_eq!(config.acting_name(), "Front door");
        assert_eq!(Config::new("no-at-sign", "p").acting_name(), "no-at-sign");
        assert_eq!(Config::new("", "p").acting_name(), "");
    }

    #[test]
    fn a_dsk_key_is_read_for_its_station() {
        let answer = json!({"device_dsks": [
            {"device_sn": "T8000P0000000001", "dsk_key": "AAAA"},
            {"device_sn": "T8000P0000000000", "dsk_key": "XXXXXXXXXXXXXXXXXXXX", "expiration": 1}
        ]});
        assert_eq!(
            dsk_of(&answer, "T8000P0000000000"),
            Some(("XXXXXXXXXXXXXXXXXXXX".to_string(), Some(1)))
        );
        assert_eq!(
            dsk_of(&answer, "T8000P0000000001"),
            Some(("AAAA".to_string(), None))
        );
        assert_eq!(dsk_of(&answer, "T8000P0000000002"), None);
        assert_eq!(
            dsk_of(
                &json!({"device_dsks": [{"device_sn": "T", "dsk_key": ""}]}),
                "T"
            ),
            None
        );
    }

    /// A command asks the cloud for the station's DSK key once, then
    /// reuses it until shortly before the expiry the cloud gave
    /// (eufy-security-client's `renewDSKKey`): one HTTPS round trip less
    /// in front of every lock command.
    #[test]
    fn a_dsk_key_is_kept_until_shortly_before_it_expires() {
        let mut kept = DskKeys::default();
        assert_eq!(kept.get("S", 1_000), None, "nothing asked yet");
        kept.put("S", ("K".to_string(), Some(1_000 + 3_600)), 1_000);
        assert_eq!(kept.get("S", 1_000).as_deref(), Some("K"));
        assert_eq!(
            kept.get("S", 1_000 + 3_600 - DSK_RENEW_BEFORE_SECS - 1)
                .as_deref(),
            Some("K")
        );
        assert_eq!(
            kept.get("S", 1_000 + 3_600 - DSK_RENEW_BEFORE_SECS),
            None,
            "renewed before it expires"
        );
        assert_eq!(kept.get("other", 1_000), None, "kept per station");
        // No expiry given: kept for an hour at most.
        kept.put("T", ("J".to_string(), None), 5_000);
        assert_eq!(
            kept.get("T", 5_000 + DSK_KEEP_UNDATED_SECS - 1).as_deref(),
            Some("J")
        );
        assert_eq!(kept.get("T", 5_000 + DSK_KEEP_UNDATED_SECS), None);
        // An expiry in milliseconds is read as such, not as a far future.
        let now = 1_796_000_000;
        kept.put("M", ("L".to_string(), Some((now + 3_600) * 1000)), now);
        assert_eq!(kept.get("M", now).as_deref(), Some("L"));
        assert_eq!(kept.get("M", now + 3_600), None);
        // Forgetting one (a lookup that failed with it) asks again.
        kept.put("S", ("K".to_string(), Some(1_000 + 3_600)), 1_000);
        kept.forget("S");
        assert_eq!(kept.get("S", 1_000), None);
    }

    #[test]
    fn cipher_keys_are_read_in_every_shape_the_cloud_answers() {
        let listed = json!([
            {"cipher_id": 3, "ecc_private_key": "aa", "private_key": "bb"},
            {"cipher_id": 9, "private_key": "rr"}
        ]);
        let keys = |ecc: Option<&str>, rsa: Option<&str>| CipherKeys {
            ecc: ecc.map(str::to_string),
            rsa: rsa.map(str::to_string),
        };
        assert_eq!(cipher_of(&listed, 3), Some(keys(Some("aa"), Some("bb"))));
        // The asked cipher carries no ECC key and the first does: that one.
        assert_eq!(cipher_of(&listed, 9), Some(keys(Some("aa"), Some("bb"))));
        let rsa_only = json!({"ciphers": [{"cipher_id": "9", "private_key": "rr"}]});
        assert_eq!(cipher_of(&rsa_only, 9), Some(keys(None, Some("rr"))));
        assert_eq!(cipher_of(&json!({"data": [{"cipher_id": 1}]}), 1), None);
        assert_eq!(cipher_of(&json!({"data": []}), 1), None);
        assert_eq!(cipher_of(&json!("text"), 1), None);
        assert!(!format!("{:?}", keys(Some("aa"), None)).contains("aa"));
    }

    /// A stand-in for eufy's cloud: answers each request from `answer`
    /// (given the path, the `x-key-ident` sent, and whether a token went
    /// with it) and records every path asked, with that ident and token.
    struct FakeEufy {
        asked: Arc<std::sync::Mutex<Vec<(String, String, bool)>>>,
    }

    type Answer = dyn Fn(&str, &str, bool) -> Result<(u16, Value), String> + Send + Sync;

    impl FakeEufy {
        fn new() -> Self {
            Self {
                asked: Arc::default(),
            }
        }

        /// The transport, answering key exchanges itself and everything
        /// else with `answer`.
        fn transport(&self, answer: Arc<Answer>) -> Transport {
            let asked = self.asked.clone();
            Arc::new(move |url: &str, _body: &str, headers: &[(&str, String)]| {
                let path = url
                    .trim_start_matches("https://")
                    .split_once('/')
                    .map(|(_, path)| format!("/{path}"))
                    .unwrap_or_default();
                let header = |name: &str| {
                    headers
                        .iter()
                        .rev()
                        .find(|(key, _)| *key == name)
                        .map(|(_, value)| value.clone())
                        .unwrap_or_default()
                };
                let ident = header("x-key-ident");
                let token = !header("x-auth-token").is_empty();
                asked
                    .lock()
                    .unwrap()
                    .push((path.clone(), ident.clone(), token));
                if path.ends_with("/oauth/key/exchange") {
                    // A scripted refusal, else eufy's key.
                    return match answer(&path, &ident, token) {
                        Err(unscripted) if unscripted == "not scripted" => {
                            Ok(key_exchange_answer(&path))
                        }
                        other => other,
                    };
                }
                answer(&path, &ident, token)
            })
        }

        fn paths(&self) -> Vec<String> {
            self.asked
                .lock()
                .unwrap()
                .iter()
                .map(|(path, _, _)| path.clone())
                .collect()
        }

        fn asked(&self) -> Vec<(String, String, bool)> {
            self.asked.lock().unwrap().clone()
        }
    }

    /// What eufy answers a key exchange: its public key, wrapped under the
    /// bootstrap key the path uses.
    fn key_exchange_answer(path: &str) -> (u16, Value) {
        let local_hex = if path.starts_with("/v3/") {
            crypto::EUFYLIFE_LOCAL_KEY_HEX
        } else {
            crypto::MEGA_LOCAL_KEY_HEX
        };
        let local: [u8; 16] = hex::decode(local_hex).unwrap().try_into().unwrap();
        let secret = p256::ecdh::EphemeralSecret::random(&mut rand_core::OsRng);
        let public = hex::encode(
            p256::PublicKey::from(&secret)
                .to_encoded_point(false)
                .as_bytes(),
        );
        let wrapped = crypto::wrap_128(&local, crypto::random_iv(), public.as_bytes());
        (
            200,
            json!({"code": 0, "data": {"server_public_key": wrapped}}),
        )
    }

    /// The answer a key exchange gets unless a test scripts another.
    fn not_scripted() -> Result<(u16, Value), String> {
        Err("not scripted".to_string())
    }

    fn ok(data: Value) -> Result<(u16, Value), String> {
        Ok((200, json!({"code": 0, "data": data})))
    }

    fn listing() -> Value {
        json!({"devices": [{"device_sn": "T8506P0000000000", "params": {"6000": "4"}}]})
    }

    /// A session as a sign-in keeps it, bound to key ident `old`.
    fn kept_session() -> Session {
        Session {
            region: "us-pr".into(),
            user_id: "u".into(),
            account_user_id: "a".into(),
            auth_token: "t".into(),
            key: SessionKey {
                key_ident: "old".into(),
                share_key: "0".repeat(32),
            },
            openudid: "0123456789abcdef".into(),
            account_name: "someone".into(),
            token_expires_at: 4_000_000_000,
            bootstrap_host: None,
        }
    }

    fn resumed(fake: &FakeEufy, answer: Arc<Answer>) -> Cloud {
        Cloud::resume(Config::new("", ""), kept_session()).with_transport(fake.transport(answer))
    }

    /// A restart resumes the kept session: its key and token are used as
    /// they are, with no sign-in and no new key.
    #[test]
    fn a_resumed_session_lists_devices_with_no_sign_in() {
        let fake = FakeEufy::new();
        let mut cloud = resumed(
            &fake,
            Arc::new(|path, _, _| match path {
                "/app/house/get_devs_list" => ok(listing()),
                "/app/house/get_house_list" => ok(json!({"house_infos": []})),
                _ => not_scripted(),
            }),
        );
        let devices = cloud.devices().expect("listed");
        assert_eq!(devices.len(), 1);
        assert!(
            fake.paths()
                .iter()
                .all(|path| !path.contains("/passport/") && !path.ends_with("/key/exchange")),
            "{:?}",
            fake.paths()
        );
        assert!(
            fake.asked()
                .iter()
                .all(|(_, ident, token)| ident == "old" && *token)
        );
        assert_eq!(
            cloud.session(),
            Some(kept_session()),
            "nothing to keep anew"
        );
    }

    /// The fault behind "get identity error — sign in again" (2026-12):
    /// eufy forgets a session key while the token is still good. The key
    /// is exchanged again with the token and the call carries on; nothing
    /// signs in.
    #[test]
    fn a_forgotten_session_key_is_exchanged_again_and_the_call_carries_on() {
        let fake = FakeEufy::new();
        let mut cloud = resumed(
            &fake,
            Arc::new(|path, ident, _| match path {
                _ if path.ends_with("/key/exchange") => not_scripted(),
                _ if ident == "old" => {
                    Ok((463, json!({"code": 4404, "msg": "get identity error"})))
                }
                "/app/house/get_devs_list" => ok(listing()),
                "/app/house/get_house_list" => ok(json!({"house_infos": []})),
                _ => not_scripted(),
            }),
        );
        let devices = cloud.devices().expect("listed after a new key");
        assert_eq!(devices[0].locked(), Some(true));
        let asked = fake.asked();
        let exchanges: Vec<_> = asked
            .iter()
            .filter(|(path, _, _)| path.ends_with("/key/exchange"))
            .collect();
        assert_eq!(exchanges.len(), 1, "one new key: {asked:?}");
        assert!(
            exchanges[0].2,
            "exchanged with the token, so it stays bound to the user"
        );
        assert!(
            asked
                .iter()
                .all(|(path, _, _)| !path.contains("/passport/")),
            "never signed in: {asked:?}"
        );
        let kept = cloud.session().expect("a session");
        assert_ne!(kept.key.key_ident, "old", "the new key is the one to keep");
        assert_eq!(kept.auth_token, "t", "the token is unchanged");
        assert_eq!(kept.token_expires_at, 4_000_000_000);
    }

    /// A key past [`KEY_RENEW_AFTER`] is replaced before eufy refuses it.
    #[test]
    fn an_old_session_key_is_renewed_before_it_is_refused() {
        let fake = FakeEufy::new();
        let mut cloud = resumed(
            &fake,
            Arc::new(|path, ident, _| match path {
                _ if path.ends_with("/key/exchange") => not_scripted(),
                _ if ident == "old" => panic!("the old key was used for {path}"),
                "/app/house/get_devs_list" => ok(listing()),
                "/app/house/get_house_list" => ok(json!({"house_infos": []})),
                _ => not_scripted(),
            }),
        );
        cloud.key_made = Instant::now().checked_sub(KEY_RENEW_AFTER + Duration::from_secs(1));
        assert_eq!(cloud.devices().expect("listed").len(), 1);
        assert_eq!(fake.paths()[0], "/openapi/oauth/key/exchange");
        // ... and a fresh key is not exchanged again.
        let before = fake.paths().len();
        cloud.devices().expect("listed");
        assert!(
            fake.paths()[before..]
                .iter()
                .all(|path| !path.ends_with("/key/exchange"))
        );
    }

    /// A token eufy refuses (another sign-in of the same install displaced
    /// it) is an ended session; one call failing is not.
    #[test]
    fn only_a_refused_token_is_an_ended_session() {
        let refused = |status: u16, body: Value| -> Arc<Answer> {
            Arc::new(move |path, _, _| {
                if path.ends_with("/key/exchange") {
                    not_scripted()
                } else {
                    Ok((status, body.clone()))
                }
            })
        };
        let error_of = |answer: Arc<Answer>| {
            let fake = FakeEufy::new();
            let error = resumed(&fake, answer).devices().unwrap_err();
            assert!(
                fake.paths().iter().all(|path| !path.contains("/passport/")),
                "nothing signs in"
            );
            error
        };
        let kicked = error_of(refused(
            401,
            json!({"code": 26084, "msg": "token does not exist because it was kicked out"}),
        ));
        assert!(session_ended(&kicked), "{kicked}");
        let expired = error_of(refused(401, json!({"code": 401, "msg": "token error"})));
        assert!(session_ended(&expired), "{expired}");
        // A header fault on a good token, a busy cloud, a rate limit: not ended.
        for (status, body) in [
            (
                401,
                json!({"code": 401, "msg": "token = x, gtoken not equal userid error"}),
            ),
            (500, json!({"code": 500, "msg": "internal error"})),
            (401, json!({"code": 100028, "msg": "too many requests"})),
        ] {
            let error = error_of(refused(status, body));
            assert!(!session_ended(&error), "{error}");
        }
        // The network: not ended.
        let error = error_of(Arc::new(|_, _, _| {
            Err("reaching https://example.invalid: timed out".to_string())
        }));
        assert!(!session_ended(&error), "{error}");
        assert!(session_ended(
            &Cloud::new(Config::new("", ""))
                .request("house", "/x", &json!({}))
                .unwrap_err()
        ));
    }

    /// A forgotten key the token cannot renew is an ended session; a key
    /// renewed and still refused too.
    #[test]
    fn a_key_the_token_cannot_renew_is_an_ended_session() {
        let fake = FakeEufy::new();
        let error = resumed(
            &fake,
            Arc::new(|path, _, _| {
                if path.ends_with("/key/exchange") {
                    Ok((401, json!({"code": 26084, "msg": "kicked out"})))
                } else {
                    Ok((463, json!({"code": 4404, "msg": "get identity error"})))
                }
            }),
        )
        .devices()
        .unwrap_err();
        assert!(session_ended(&error), "{error}");
        let fake = FakeEufy::new();
        let error = resumed(
            &fake,
            Arc::new(|path, _, _| {
                if path.ends_with("/key/exchange") {
                    not_scripted()
                } else {
                    Ok((463, json!({"code": 4404, "msg": "get identity error"})))
                }
            }),
        )
        .devices()
        .unwrap_err();
        assert!(session_ended(&error), "{error}");
        // The network failing during the new exchange: not ended.
        let fake = FakeEufy::new();
        let error = resumed(
            &fake,
            Arc::new(|path, _, _| {
                if path.ends_with("/key/exchange") {
                    Err("reaching https://example.invalid: timed out".to_string())
                } else {
                    Ok((463, json!({"code": 4404, "msg": "get identity error"})))
                }
            }),
        )
        .devices()
        .unwrap_err();
        assert!(!session_ended(&error), "{error}");
    }

    /// A sign-in keeps the token's expiry and the key-exchange host, so a
    /// resumed session carries both; an older session still reads.
    #[test]
    fn a_sign_in_keeps_when_its_token_expires() {
        let fake = FakeEufy::new();
        let mut cloud = Cloud::new(Config::new("someone@example.com", "pw")).with_transport(
            fake.transport(Arc::new(|path, _, _| match path {
                "/passport/estimate_domain" => Ok((
                    200,
                    json!({"code": 0, "data": {"domain": "app-openapi-us-pr.example.com"}}),
                )),
                "/passport/login" => ok(json!({
                    "user_id": "u", "auth_token": "t", "token_expires_at": 1_900_000_000u64,
                    "email": "someone@example.com",
                })),
                _ => not_scripted(),
            })),
        );
        assert_eq!(cloud.login(), Ok(Login::Done));
        let kept = cloud.session().expect("signed in");
        assert_eq!(kept.token_expires_at, 1_900_000_000);
        assert_eq!(cloud.token_expires_at(), Some(1_900_000_000));
        assert_eq!(
            kept.bootstrap_host.as_deref(),
            Some("app-openapi-us-pr.example.com")
        );
        assert!(!kept.expired(1_899_999_999));
        assert!(kept.expired(1_900_000_000));
        let text = serde_json::to_string(&kept).expect("json");
        let back: Session = serde_json::from_str(&text).expect("reads back");
        let resumed = Cloud::resume(Config::new("", ""), back);
        assert_eq!(resumed.session(), Some(kept.clone()));
        // A session kept before either existed reads, expiring never by
        // this, and an absent value is not written.
        let mut old = serde_json::to_value(&kept).expect("json");
        let object = old.as_object_mut().unwrap();
        object.remove("token_expires_at");
        object.remove("bootstrap_host");
        let old: Session = serde_json::from_value(old).expect("an older session reads");
        assert_eq!(
            (old.token_expires_at, old.bootstrap_host.clone()),
            (0, None)
        );
        assert!(!old.expired(u64::MAX));
        let text = serde_json::to_string(&old).expect("json");
        assert!(
            !text.contains("token_expires_at") && !text.contains("bootstrap_host"),
            "{text}"
        );
        assert_eq!(
            expiry_of(&json!({"token_expires_at": "1900000000"})),
            1_900_000_000
        );
        assert_eq!(
            expiry_of(&json!({"token_expires_at": 1_900_000_000_000u64})),
            1_900_000_000
        );
        assert_eq!(expiry_of(&json!({})), 0);
    }
}
