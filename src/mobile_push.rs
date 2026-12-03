use std::collections::HashMap;
use std::error::Error;
use std::fs;
use std::net::SocketAddr;
use std::path::Path;
use std::sync::{Mutex as StdMutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use jsonwebtoken::{encode, Algorithm, EncodingKey, Header};
use log::{debug, info, warn};
use reqwest::StatusCode;
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};
use tokio::sync::Mutex as AsyncMutex;

use crate::call_dispatch::{CallDispatch, Disposition};
use crate::config::{ApnsCredential, Settings};
use crate::notifications::{EventDetails, EventPayload, NotificationPayload};

const FCM_TOKEN_DEFAULT_TTL_SECS: u64 = 3600;
const FCM_TOKEN_REFRESH_MARGIN_SECS: u64 = 300;
const FCM_TOKEN_MAX_CACHE_SECS: u64 = 3000;
const APNS_JWT_CACHE_TTL_SECS: u64 = 2700;
const APNS_CLIENT_CACHE_TTL: Duration = Duration::from_secs(300);

#[derive(Debug, Deserialize)]
struct FcmServiceAccount {
    project_id: String,
    private_key: String,
    client_email: String,
    token_uri: String,
}

#[derive(Debug, Deserialize)]
struct FcmTokenResponse {
    access_token: String,
    #[serde(default)]
    expires_in: Option<u64>,
}

struct CachedFcmToken {
    access_token: String,
    expires_at: u64,
}

struct CachedApnsJwt {
    jwt: String,
    issued_at: u64,
}

struct CachedApnsClient {
    client: reqwest::Client,
    created_at: Instant,
}

fn shared_fcm_client() -> Result<&'static reqwest::Client, Box<dyn Error + Send + Sync>> {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    if let Some(client) = CLIENT.get() {
        return Ok(client);
    }
    let client = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(20))
        .build()?;
    let _ = CLIENT.set(client);
    Ok(CLIENT.get().expect("FCM HTTP client initialized"))
}

fn fcm_token_cache() -> &'static AsyncMutex<HashMap<(String, String), CachedFcmToken>> {
    static CACHE: OnceLock<AsyncMutex<HashMap<(String, String), CachedFcmToken>>> = OnceLock::new();
    CACHE.get_or_init(|| AsyncMutex::new(HashMap::new()))
}

fn apns_jwt_cache() -> &'static StdMutex<HashMap<(String, String, [u8; 32]), CachedApnsJwt>> {
    static CACHE: OnceLock<StdMutex<HashMap<(String, String, [u8; 32]), CachedApnsJwt>>> =
        OnceLock::new();
    CACHE.get_or_init(|| StdMutex::new(HashMap::new()))
}

fn apns_client_cache() -> &'static AsyncMutex<HashMap<(String, bool), CachedApnsClient>> {
    static CACHE: OnceLock<AsyncMutex<HashMap<(String, bool), CachedApnsClient>>> = OnceLock::new();
    CACHE.get_or_init(|| AsyncMutex::new(HashMap::new()))
}

fn secret_file_cache() -> &'static StdMutex<HashMap<String, (Option<SystemTime>, String)>> {
    static CACHE: OnceLock<StdMutex<HashMap<String, (Option<SystemTime>, String)>>> =
        OnceLock::new();
    CACHE.get_or_init(|| StdMutex::new(HashMap::new()))
}

#[derive(Debug, Serialize)]
struct GoogleServiceAccountClaims<'a> {
    iss: &'a str,
    sub: &'a str,
    aud: &'a str,
    scope: &'a str,
    iat: u64,
    exp: u64,
}

#[derive(Debug, Serialize)]
struct ApnsClaims<'a> {
    iss: &'a str,
    iat: u64,
}

pub async fn send_fcm_push(
    token: &str,
    payload: &NotificationPayload,
    settings: &Settings,
    background: bool,
) -> Result<bool, Box<dyn Error + Send + Sync>> {
    let call = CallDispatch::for_payload(&payload.event);
    let account = match load_fcm_service_account(settings).map_err(|error| {
        call.record(Disposition::FcmCredentialsFailed);
        error
    })? {
        Some(account) => account,
        None => {
            call.record(Disposition::FcmNotConfigured);
            return Ok(false);
        }
    };

    let (access_token, from_cache) =
        get_fcm_access_token(&account, false)
            .await
            .map_err(|error| {
                call.record(Disposition::FcmAuthFailed);
                error
            })?;
    let base_url = settings.fcm_api_base_url.trim_end_matches('/');
    let endpoint = format!(
        "{}/v1/projects/{}/messages:send",
        base_url, account.project_id
    );
    let event_json = fcm_event_payload_json(&payload.event).map_err(|error| {
        call.record(Disposition::FcmPayloadFailed);
        error
    })?;
    let request_body = build_fcm_request_body(token, payload, background, event_json);
    let (should_remove, status) =
        post_fcm_request_inner(&endpoint, &access_token, &request_body, token, &call).await?;
    if status == StatusCode::UNAUTHORIZED && from_cache {
        let (fresh_token, _) = get_fcm_access_token(&account, true)
            .await
            .map_err(|error| {
                call.record(Disposition::FcmAuthFailed);
                error
            })?;
        let (retry_remove, _) =
            post_fcm_request_inner(&endpoint, &fresh_token, &request_body, token, &call).await?;
        return Ok(retry_remove);
    }
    Ok(should_remove)
}

#[cfg_attr(not(test), allow(dead_code))]
async fn post_fcm_request(
    endpoint: &str,
    access_token: &str,
    request_body: &serde_json::Value,
    token: &str,
    call: &CallDispatch,
) -> Result<bool, Box<dyn Error + Send + Sync>> {
    let (should_remove, _) =
        post_fcm_request_inner(endpoint, access_token, request_body, token, call).await?;
    Ok(should_remove)
}

async fn post_fcm_request_inner(
    endpoint: &str,
    access_token: &str,
    request_body: &serde_json::Value,
    token: &str,
    call: &CallDispatch,
) -> Result<(bool, StatusCode), Box<dyn Error + Send + Sync>> {
    if !call.is_call() {
        debug!("Sending FCM push for token {}", abbreviate_token(token));
    }
    let mut request = shared_fcm_client()?
        .post(endpoint)
        .bearer_auth(access_token)
        .json(request_body);
    if endpoint.starts_with("http://") {
        request = request.header(reqwest::header::CONNECTION, "close");
    }
    let response = request.send().await.map_err(|error| {
        call.record(Disposition::FcmTransportFailed);
        error
    })?;
    let status = response.status();
    let body = response.text().await.unwrap_or_default();

    if status.is_success() {
        call.record(Disposition::FcmAccepted {
            status: status.as_u16(),
        });
        return Ok((false, status));
    }
    let should_remove = should_remove_fcm_token(status, &body);
    call.record(Disposition::FcmRejected {
        status: status.as_u16(),
    });
    if !call.is_call() {
        warn!(
            "FCM push failed for token {} with status {}: {}",
            abbreviate_token(token),
            status,
            body
        );
    }
    Ok((should_remove, status))
}

fn build_fcm_request_body(
    token: &str,
    payload: &NotificationPayload,
    background: bool,
    event_json: String,
) -> serde_json::Value {
    let call = is_call_wakeup(&payload.event);
    let mut body = json!({
        "message": {
            "token": token,
            "data": {
                "event": event_json,
                "background": if background { "true" } else { "false" },
                "title": payload.title,
                "body": payload.body,
                "icon": payload.icon,
                "url": payload.url,
            },
            "android": {
                "priority": if background { "NORMAL" } else { "HIGH" }
            }
        }
    });

    if call {
        body["message"]["android"]["priority"] = "HIGH".into();
        body["message"]["android"]["ttl"] = "0s".into();
    }
    body
}

fn is_call_wakeup(event: &EventPayload) -> bool {
    match event {
        EventPayload::Full(event) => event.kind.as_u16() == 21_111,
        EventPayload::Details(event) => event.kind == 21_111,
    }
}

pub async fn send_apns_push(
    token: &str,
    payload: &NotificationPayload,
    settings: &Settings,
    subscription_topic: Option<&str>,
    subscription_environment: Option<&str>,
    background: bool,
) -> Result<bool, Box<dyn Error + Send + Sync>> {
    let call = CallDispatch::for_payload(&payload.event);
    let topic = match trimmed_non_empty(subscription_topic)
        .or_else(|| trimmed_non_empty(settings.apns_topic.as_deref()))
    {
        Some(value) => value,
        None => return Ok(false),
    };
    let voip = topic.ends_with(".voip");
    // PushKit is exclusively for live call invitations, never chat traffic.
    if voip != is_call_wakeup(&payload.event) {
        return Ok(false);
    }
    let credential_topic = topic.strip_suffix(".voip").unwrap_or(topic);
    let (key_id, team_id, auth_key) = match resolve_apns_credentials(
        credential_topic,
        &settings.apns_credentials,
        settings.apns_topic.as_deref(),
        settings.apns_key_id.as_deref(),
        settings.apns_team_id.as_deref(),
        settings.apns_auth_key.as_deref(),
    ) {
        Some(values) => values,
        None => return Ok(false),
    };
    let auth_key_pem = match load_secret_value(Some(auth_key))? {
        Some(value) => value,
        None => return Ok(false),
    };

    let jwt = get_or_sign_apns_jwt(team_id, key_id, &auth_key_pem)?;

    let request_body = build_apns_request_body(
        payload,
        background || voip,
        settings.apns_credentials.get(credential_topic),
    );
    let request_body_bytes = serde_json::to_vec(&request_body)?;
    let payload_size = request_body_bytes.len();

    let base_url = resolve_apns_api_base_url_values(
        &settings.apns_api_base_url,
        &settings.apns_environment,
        subscription_environment,
    );
    let parsed_base_url = reqwest::Url::parse(&base_url)?;
    let endpoint = format!("{}/3/device/{}", base_url.trim_end_matches('/'), token);
    let host = parsed_base_url
        .host_str()
        .ok_or("APNS base URL is missing a host")?
        .to_string();
    let client = get_apns_client(&host, parsed_base_url.scheme() == "https").await?;

    if !call.is_call() {
        debug!(
            "Sending APNS push for token {} with payload_bytes={}",
            abbreviate_token(token),
            payload_size
        );
    }
    let mut request = client
        .post(&endpoint)
        .header("authorization", format!("bearer {}", jwt))
        .header("apns-topic", topic)
        .header(
            "apns-push-type",
            if voip {
                "voip"
            } else if background {
                "background"
            } else {
                "alert"
            },
        )
        .header(
            "apns-priority",
            if background && !voip { "5" } else { "10" },
        )
        .header("content-type", "application/json")
        .body(request_body_bytes);
    if voip {
        request = request.header("apns-expiration", "0");
    }
    let response = request.send().await.map_err(|error| {
        format!(
            "APNS request failed for token {} (payload_bytes={}, connect={}, timeout={}): {}",
            abbreviate_token(token),
            payload_size,
            error.is_connect(),
            error.is_timeout(),
            describe_error_chain(&error),
        )
    })?;
    let status = response.status();
    let body = response.text().await.unwrap_or_default();

    if status.is_success() {
        if !call.is_call() {
            info!(
                "APNS push sent for token {} with status {} (payload_bytes={})",
                abbreviate_token(token),
                status,
                payload_size
            );
        }
        return Ok(false);
    }

    let should_remove = should_remove_apns_token(status, &body);
    if !call.is_call() {
        warn!(
            "APNS push failed for token {} with status {} (payload_bytes={}): {}",
            abbreviate_token(token),
            status,
            payload_size,
            body
        );
    }
    Ok(should_remove)
}

fn build_apns_request_body(
    payload: &NotificationPayload,
    background: bool,
    credential: Option<&ApnsCredential>,
) -> serde_json::Value {
    if background {
        return json!({
            "aps": { "content-available": 1 },
            "event": compact_event_payload_for_apns(&payload.event),
        });
    }
    let notification_title = trimmed_non_empty(
        credential.and_then(|credential| credential.notification_title.as_deref()),
    )
    .unwrap_or("Iris Chat");
    json!({
        "aps": {
            "alert": {
                "title": notification_title,
                "body": payload.body
            },
            "sound": "default",
            "mutable-content": 1
        },
        "event": compact_event_payload_for_apns(&payload.event),
        "title": payload.title,
        "body": payload.body,
        "icon": payload.icon,
        "url": payload.url
    })
}

fn fcm_event_payload_json(event: &EventPayload) -> Result<String, serde_json::Error> {
    match event {
        EventPayload::Full(event) => serde_json::to_string(event),
        EventPayload::Details(details) => serde_json::to_string(&compact_event_details(details)),
    }
}

fn compact_event_payload_for_apns(event: &EventPayload) -> serde_json::Value {
    match event {
        // Every tag is covered by the event ID and signature, including recipient
        // and extension tags that are not needed to decrypt the header itself.
        EventPayload::Full(event) => json!(event),
        EventPayload::Details(details) => compact_event_details(details),
    }
}

fn compact_event_details(details: &EventDetails) -> serde_json::Value {
    let mut event = serde_json::Map::new();
    event.insert("id".to_string(), json!(details.id));
    event.insert("pubkey".to_string(), json!(details.author));
    event.insert("kind".to_string(), json!(details.kind));
    if let Some(created_at) = details.created_at {
        event.insert("created_at".to_string(), json!(created_at));
    }
    if let Some(tags) = &details.tags {
        event.insert("tags".to_string(), json!(tags));
    }
    if let Some(content) = &details.content {
        event.insert("content".to_string(), json!(content));
    }
    if let Some(sig) = &details.sig {
        event.insert("sig".to_string(), json!(sig));
    }
    serde_json::Value::Object(event)
}

fn get_or_sign_apns_jwt(
    team_id: &str,
    key_id: &str,
    auth_key_pem: &str,
) -> Result<String, Box<dyn Error + Send + Sync>> {
    let now = unix_now()?;
    let mut key_digest = [0u8; 32];
    key_digest.copy_from_slice(&Sha256::digest(auth_key_pem.as_bytes()));
    let cache_key = (team_id.to_string(), key_id.to_string(), key_digest);

    if let Ok(cache) = apns_jwt_cache().lock() {
        if let Some(entry) = cache.get(&cache_key) {
            if now.saturating_sub(entry.issued_at) < APNS_JWT_CACHE_TTL_SECS {
                return Ok(entry.jwt.clone());
            }
        }
    }

    let mut header = Header::new(Algorithm::ES256);
    header.kid = Some(key_id.to_string());
    let jwt = encode(
        &header,
        &ApnsClaims {
            iss: team_id,
            iat: now,
        },
        &EncodingKey::from_ec_pem(auth_key_pem.as_bytes())?,
    )?;

    if let Ok(mut cache) = apns_jwt_cache().lock() {
        cache.insert(
            cache_key,
            CachedApnsJwt {
                jwt: jwt.clone(),
                issued_at: now,
            },
        );
    }
    Ok(jwt)
}

async fn get_apns_client(
    host: &str,
    require_http2: bool,
) -> Result<reqwest::Client, Box<dyn Error + Send + Sync>> {
    let key = (host.to_string(), require_http2);
    {
        let cache = apns_client_cache().lock().await;
        if let Some(entry) = cache.get(&key) {
            if entry.created_at.elapsed() < APNS_CLIENT_CACHE_TTL {
                return Ok(entry.client.clone());
            }
        }
    }

    let client = build_apns_client(host, require_http2).await?;
    let mut cache = apns_client_cache().lock().await;
    cache.insert(
        key,
        CachedApnsClient {
            client: client.clone(),
            created_at: Instant::now(),
        },
    );
    Ok(client)
}

async fn build_apns_client(
    host: &str,
    require_http2: bool,
) -> Result<reqwest::Client, Box<dyn Error + Send + Sync>> {
    let mut builder = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(20));
    if host.parse::<std::net::IpAddr>().is_err() {
        let socket_addrs = resolve_ipv4_socket_addrs(host, 443).await?;
        if !socket_addrs.is_empty() {
            builder = builder.resolve_to_addrs(host, &socket_addrs);
        }
    }
    if require_http2 {
        builder = builder
            .http2_prior_knowledge()
            .http2_keep_alive_interval(Duration::from_secs(30))
            .http2_keep_alive_while_idle(true);
    }
    Ok(builder.build()?)
}

async fn resolve_ipv4_socket_addrs(
    host: &str,
    port: u16,
) -> Result<Vec<SocketAddr>, Box<dyn Error + Send + Sync>> {
    Ok(tokio::net::lookup_host((host, port))
        .await?
        .filter(|addr| addr.is_ipv4())
        .collect())
}

fn describe_error_chain(error: &dyn Error) -> String {
    let mut parts = vec![error.to_string()];
    let mut source = error.source();
    while let Some(next) = source {
        parts.push(next.to_string());
        source = next.source();
    }
    parts.join(": ")
}

fn load_fcm_service_account(
    settings: &Settings,
) -> Result<Option<FcmServiceAccount>, Box<dyn Error + Send + Sync>> {
    let raw = match load_secret_value(settings.fcm_service_account_key.as_deref())? {
        Some(value) => value,
        None => return Ok(None),
    };
    let account = serde_json::from_str::<FcmServiceAccount>(&raw)?;
    Ok(Some(account))
}

async fn get_fcm_access_token(
    account: &FcmServiceAccount,
    force_refresh: bool,
) -> Result<(String, bool), Box<dyn Error + Send + Sync>> {
    let cache_key = (account.client_email.clone(), account.token_uri.clone());
    let now = unix_now()?;
    if !force_refresh {
        let cache = fcm_token_cache().lock().await;
        if let Some(entry) = cache.get(&cache_key) {
            if now < entry.expires_at {
                return Ok((entry.access_token.clone(), true));
            }
        }
    }

    let (token, ttl) = fetch_fcm_access_token(account).await?;
    let cache_secs = ttl
        .saturating_sub(FCM_TOKEN_REFRESH_MARGIN_SECS)
        .clamp(60, FCM_TOKEN_MAX_CACHE_SECS);
    let mut cache = fcm_token_cache().lock().await;
    cache.insert(
        cache_key,
        CachedFcmToken {
            access_token: token.clone(),
            expires_at: now.saturating_add(cache_secs),
        },
    );
    Ok((token, false))
}

async fn fetch_fcm_access_token(
    account: &FcmServiceAccount,
) -> Result<(String, u64), Box<dyn Error + Send + Sync>> {
    let now = unix_now()?;
    let claims = GoogleServiceAccountClaims {
        iss: &account.client_email,
        sub: &account.client_email,
        aud: &account.token_uri,
        scope: "https://www.googleapis.com/auth/firebase.messaging https://www.googleapis.com/auth/cloud-platform",
        iat: now,
        exp: now + FCM_TOKEN_DEFAULT_TTL_SECS,
    };
    let jwt = encode(
        &Header::new(Algorithm::RS256),
        &claims,
        &EncodingKey::from_rsa_pem(account.private_key.as_bytes())?,
    )?;

    let response = shared_fcm_client()?
        .post(&account.token_uri)
        .form(&[
            ("grant_type", "urn:ietf:params:oauth:grant-type:jwt-bearer"),
            ("assertion", jwt.as_str()),
        ])
        .send()
        .await?;
    let status = response.status();
    let body = response.text().await?;
    if !status.is_success() {
        return Err(format!("Failed to fetch FCM access token: {}", body).into());
    }
    let token = serde_json::from_str::<FcmTokenResponse>(&body)?;
    Ok((
        token.access_token,
        token.expires_in.unwrap_or(FCM_TOKEN_DEFAULT_TTL_SECS),
    ))
}

fn resolve_apns_api_base_url_values(
    configured_base_url: &str,
    configured_environment: &str,
    subscription_environment: Option<&str>,
) -> String {
    let configured = configured_base_url.trim();
    if !configured.is_empty() {
        return configured.to_string();
    }
    match subscription_environment
        .filter(|value| !value.trim().is_empty())
        .unwrap_or(configured_environment)
        .trim()
        .to_ascii_lowercase()
        .as_str()
    {
        "development" | "sandbox" => "https://api.sandbox.push.apple.com".to_string(),
        _ => "https://api.push.apple.com".to_string(),
    }
}

fn resolve_apns_credentials<'a>(
    topic: &str,
    credentials: &'a HashMap<String, ApnsCredential>,
    fallback_topic: Option<&str>,
    fallback_key_id: Option<&'a str>,
    fallback_team_id: Option<&'a str>,
    fallback_auth_key: Option<&'a str>,
) -> Option<(&'a str, &'a str, &'a str)> {
    if let Some(credential) = credentials.get(topic) {
        return Some((
            trimmed_non_empty(Some(&credential.key_id))?,
            trimmed_non_empty(Some(&credential.team_id))?,
            trimmed_non_empty(Some(&credential.auth_key))?,
        ));
    }
    if trimmed_non_empty(fallback_topic)? != topic {
        return None;
    }
    Some((
        trimmed_non_empty(fallback_key_id)?,
        trimmed_non_empty(fallback_team_id)?,
        trimmed_non_empty(fallback_auth_key)?,
    ))
}

fn load_secret_value(raw: Option<&str>) -> Result<Option<String>, Box<dyn Error + Send + Sync>> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let path = Path::new(trimmed);
    if let Ok(metadata) = fs::metadata(path) {
        if metadata.is_file() {
            let modified = metadata.modified().ok();
            if let Ok(cache) = secret_file_cache().lock() {
                if let Some((cached_mtime, cached_value)) = cache.get(trimmed) {
                    if *cached_mtime == modified {
                        return Ok(Some(cached_value.clone()));
                    }
                }
            }
            let content = fs::read_to_string(path)?;
            if let Ok(mut cache) = secret_file_cache().lock() {
                cache.insert(trimmed.to_string(), (modified, content.clone()));
            }
            return Ok(Some(content));
        }
    }
    Ok(Some(trimmed.to_string()))
}

fn should_remove_fcm_token(status: StatusCode, body: &str) -> bool {
    let Ok(response) = serde_json::from_str::<serde_json::Value>(body) else {
        return false;
    };
    let error = &response["error"];
    if status == StatusCode::NOT_FOUND {
        return error["details"].as_array().is_some_and(|details| {
            details.iter().any(|detail| {
                detail["@type"] == "type.googleapis.com/google.firebase.fcm.v1.FcmError"
                    && detail["errorCode"] == "UNREGISTERED"
            })
        });
    }
    // INVALID_ARGUMENT also covers payload errors, so require a token-specific message.
    status == StatusCode::BAD_REQUEST
        && error["message"].as_str().is_some_and(|message| {
            let normalized = message.to_ascii_lowercase();
            normalized.contains("invalid registration token")
                || normalized.contains("not a valid fcm registration token")
        })
}

fn should_remove_apns_token(status: StatusCode, body: &str) -> bool {
    if status == StatusCode::GONE {
        return true;
    }
    status == StatusCode::BAD_REQUEST
        && serde_json::from_str::<serde_json::Value>(body)
            .is_ok_and(|response| response["reason"] == "BadDeviceToken")
}

fn trimmed_non_empty(value: Option<&str>) -> Option<&str> {
    let value = value?;
    let trimmed = value.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed)
    }
}

fn unix_now() -> Result<u64, Box<dyn Error + Send + Sync>> {
    Ok(SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs())
}

fn abbreviate_token(token: &str) -> String {
    if token.len() <= 12 {
        return token.to_string();
    }
    format!("{}...{}", &token[..8], &token[token.len() - 4..])
}

#[cfg(test)]
mod tests {
    use super::{
        build_apns_request_body, compact_event_payload_for_apns, fcm_event_payload_json,
        post_fcm_request, resolve_apns_api_base_url_values, resolve_apns_credentials,
        should_remove_apns_token, should_remove_fcm_token,
    };
    use crate::call_dispatch::{
        tests::{assert_not_logged, records, start_capture},
        CallDispatch,
    };
    use crate::config::ApnsCredential;
    use crate::notifications::{EventDetails, EventPayload, NotificationPayload};
    use nostr_sdk::nostr::{Event, EventBuilder, Keys, Kind, Tag};
    use nostr_sdk::JsonUtil;
    use reqwest::StatusCode;
    use serde_json::json;
    use std::collections::HashMap;
    use warp::Filter;

    #[tokio::test]
    async fn call_dispatch_logs_real_fcm_status_without_provider_secrets() {
        start_capture();
        let secret = "private-provider-error-token-recipient-ciphertext";
        let route = warp::post()
            .and(warp::path::param::<u16>())
            .map(move |status| {
                warp::reply::with_status(
                    warp::reply::json(&json!({"error": {"message": secret}})),
                    warp::http::StatusCode::from_u16(status).unwrap(),
                )
            });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(warp::serve(route).incoming(listener).run());
        for status in [200, 429, 503] {
            let event = EventBuilder::new(Kind::from(21_111), format!("{secret}-{status}"))
                .sign_with_keys(&Keys::generate())
                .unwrap();
            let call = CallDispatch::for_event(&event);
            let result = post_fcm_request(
                &format!("{endpoint}/{status}"),
                secret,
                &json!({"message": {"token": secret}}),
                secret,
                &call,
            )
            .await
            .unwrap();
            assert!(!result, "transient/provider errors must not remove tokens");
            let captured = records(&call);
            assert_eq!(captured.len(), 1);
            assert_eq!(
                captured[0]["call_wake_dispatch"]["result"],
                json!({
                    "disposition": if status == 200 {"fcm_accepted"} else {"fcm_rejected"},
                    "status": status,
                })
            );
            assert!(!captured[0].to_string().contains(secret));
            assert!(!captured[0].to_string().contains(&event.id.to_hex()));
        }
        server.abort();
        let _ = server.await;
        let event = EventBuilder::new(Kind::from(21_111), "transport-failure")
            .sign_with_keys(&Keys::generate())
            .unwrap();
        let call = CallDispatch::for_event(&event);
        assert!(
            post_fcm_request(&endpoint, secret, &json!({}), secret, &call)
                .await
                .is_err()
        );
        assert_eq!(
            records(&call)[0]["call_wake_dispatch"]["result"],
            json!({"disposition": "fcm_transport_failed"})
        );
        assert_not_logged(secret);
    }

    #[test]
    fn apns_jwt_cache_reuses_token_for_same_key_and_rotates_for_new_key() {
        use p256::pkcs8::EncodePrivateKey;

        let pem_a = p256::SecretKey::random(&mut rand::thread_rng())
            .to_pkcs8_pem(Default::default())
            .unwrap()
            .to_string();
        let pem_b = p256::SecretKey::random(&mut rand::thread_rng())
            .to_pkcs8_pem(Default::default())
            .unwrap()
            .to_string();

        let first = super::get_or_sign_apns_jwt("TEAM1", "KEY1", &pem_a).unwrap();
        let second = super::get_or_sign_apns_jwt("TEAM1", "KEY1", &pem_a).unwrap();
        let rotated = super::get_or_sign_apns_jwt("TEAM1", "KEY1", &pem_b).unwrap();

        assert_eq!(first, second, "APNs JWT should be cached within TTL");
        assert_ne!(first, rotated, "APNs JWT cache must separate distinct keys");
    }

    #[test]
    fn fcm_cleanup_requires_a_token_error() {
        let unregistered = json!({"error": {
            "status": "NOT_FOUND",
            "details": [{
                "@type": "type.googleapis.com/google.firebase.fcm.v1.FcmError",
                "errorCode": "UNREGISTERED"
            }]
        }});
        assert!(should_remove_fcm_token(
            StatusCode::NOT_FOUND,
            &unregistered.to_string()
        ));
        assert!(should_remove_fcm_token(
            StatusCode::BAD_REQUEST,
            r#"{"error":{"status":"INVALID_ARGUMENT","message":"The registration token is not a valid FCM registration token"}}"#,
        ));
        for (status, body) in [
            (
                StatusCode::NOT_FOUND,
                r#"{"error":{"status":"NOT_FOUND","message":"Project not found"}}"#,
            ),
            (StatusCode::NOT_FOUND, "<html>Not found</html>"),
            (StatusCode::GONE, "Gateway removed"),
            (
                StatusCode::BAD_REQUEST,
                r#"{"error":{"status":"INVALID_ARGUMENT","message":"Invalid data payload"}}"#,
            ),
            (
                StatusCode::FORBIDDEN,
                r#"{"error":{"message":"Project is unregistered"}}"#,
            ),
        ] {
            assert!(!should_remove_fcm_token(status, body), "{status}: {body}");
        }
    }

    #[test]
    fn apns_cleanup_preserves_tokens_on_bad_path_and_provider_errors() {
        assert!(should_remove_apns_token(
            StatusCode::GONE,
            r#"{"reason":"Unregistered"}"#
        ));
        assert!(should_remove_apns_token(
            StatusCode::GONE,
            r#"{"reason":"ExpiredToken"}"#
        ));
        assert!(should_remove_apns_token(
            StatusCode::BAD_REQUEST,
            r#"{"reason":"BadDeviceToken"}"#
        ));
        for (status, body) in [
            (StatusCode::NOT_FOUND, r#"{"reason":"BadPath"}"#),
            (StatusCode::BAD_REQUEST, r#"{"reason":"PayloadTooLarge"}"#),
            (
                StatusCode::FORBIDDEN,
                r#"{"reason":"InvalidProviderToken"}"#,
            ),
            (
                StatusCode::SERVICE_UNAVAILABLE,
                "Unregistered upstream service",
            ),
        ] {
            assert!(!should_remove_apns_token(status, body), "{status}: {body}");
        }
    }

    #[test]
    fn own_device_push_has_no_alert_sound_or_badge() {
        let event = EventBuilder::new(Kind::from(1060), "encrypted sync")
            .sign_with_keys(&Keys::generate())
            .unwrap();
        let payload = NotificationPayload {
            event: EventPayload::Full(Box::new(event.clone())),
            title: "New message".into(),
            body: "New message".into(),
            icon: String::new(),
            url: String::new(),
        };
        let body = build_apns_request_body(&payload, true, None);
        assert_eq!(body["aps"], json!({"content-available": 1}));
        assert!(body.get("title").is_none());
        assert!(body.get("body").is_none());
        assert_eq!(
            serde_json::from_value::<Event>(body["event"].clone()).unwrap(),
            event
        );
        let alert = build_apns_request_body(&payload, false, None);
        assert!(alert["aps"]["alert"].is_object());
        assert_eq!(alert["aps"]["sound"], "default");
    }

    #[test]
    fn apns_preserves_signed_event_with_recipient_and_other_tags() {
        let event = EventBuilder::new(Kind::from(1060), "encrypted message")
            .tags([
                Tag::parse(["header", "recipient", "encrypted header"]).unwrap(),
                Tag::public_key(Keys::generate().public_key()),
                Tag::parse(["extension", "signed metadata"]).unwrap(),
            ])
            .sign_with_keys(&Keys::generate())
            .unwrap();
        event.verify().unwrap();
        let payload = NotificationPayload {
            event: EventPayload::Full(Box::new(event.clone())),
            title: "DM by Someone".into(),
            body: "New message".into(),
            icon: String::new(),
            url: String::new(),
        };

        let body = build_apns_request_body(&payload, false, None);
        let received: Event = serde_json::from_value(body["event"].clone()).unwrap();
        received
            .verify()
            .expect("APNs must preserve the signed event");
        assert_eq!(received, event);
    }

    fn sample_event_payload() -> EventPayload {
        EventPayload::Full(Box::new(
            Event::from_json(
                r#"{"id":"4b68ab3847feda7d6c62c1fbcbeebfa35eab7351ed5e78f4ddadea5df64b8015","pubkey":"f86c3c5d6a6924e0f1ff8d3cf6fcb09f5dcba238c2f1a68d0f4638b1cc403b4a","created_at":1700000000,"kind":1060,"tags":[],"content":"hello","sig":"4d7c79de55b59de3f3eb89e7dfc30ec443b13ac0b8e75cfd40c1d0acf7d500d7657ef0627c054b022cb35c50a6481d948e57843b4374c1c1ff717a8ba4a89822"}"#,
            )
            .expect("sample event should parse"),
        ))
    }

    fn large_message_details() -> EventDetails {
        EventDetails {
            id: "4b68ab3847feda7d6c62c1fbcbeebfa35eab7351ed5e78f4ddadea5df64b8015".to_string(),
            author: "f86c3c5d6a6924e0f1ff8d3cf6fcb09f5dcba238c2f1a68d0f4638b1cc403b4a".to_string(),
            kind: 1060,
            created_at: Some(1_700_000_000),
            tags: Some(vec![vec![
                "header".to_string(),
                "recipient".to_string(),
                "ciphertext".to_string(),
            ]]),
            content: Some("encrypted rumor".to_string()),
            sig: Some("a".repeat(128)),
        }
    }

    #[test]
    fn compact_event_payload_keeps_decryptable_fields_for_apns() {
        let compacted = compact_event_payload_for_apns(&sample_event_payload());

        assert_eq!(
            compacted["id"].as_str().unwrap(),
            "4b68ab3847feda7d6c62c1fbcbeebfa35eab7351ed5e78f4ddadea5df64b8015"
        );
        assert_eq!(
            compacted["pubkey"].as_str().unwrap(),
            "f86c3c5d6a6924e0f1ff8d3cf6fcb09f5dcba238c2f1a68d0f4638b1cc403b4a"
        );
        assert_eq!(compacted["kind"].as_u64().unwrap(), 1060);
        assert_eq!(compacted["content"].as_str().unwrap(), "hello");
        assert_eq!(compacted["tags"], json!([]));
        assert!(compacted["sig"].as_str().unwrap().len() >= 128);
    }

    #[test]
    fn build_apns_request_body_uses_visible_mutable_payload() {
        let payload = NotificationPayload {
            event: sample_event_payload(),
            title: "DM by Someone".to_string(),
            body: "New message".to_string(),
            icon: "https://example.com/icon.png".to_string(),
            url: "https://example.com/note".to_string(),
        };

        let request_body = build_apns_request_body(&payload, false, None);

        assert_eq!(
            request_body["aps"],
            json!({
                "alert": {
                    "title": "Iris Chat",
                    "body": "New message"
                },
                "sound": "default",
                "mutable-content": 1
            })
        );
        assert_eq!(
            request_body["event"]["id"].as_str().unwrap(),
            "4b68ab3847feda7d6c62c1fbcbeebfa35eab7351ed5e78f4ddadea5df64b8015"
        );
        assert_eq!(request_body["event"]["kind"].as_u64().unwrap(), 1060);
        assert_eq!(request_body["event"]["content"].as_str().unwrap(), "hello");
    }

    #[test]
    fn apns_notification_title_is_optional_and_topic_scoped() {
        let credentials: HashMap<String, ApnsCredential> = serde_json::from_value(json!({
            "legacy.example": {
                "key_id": "key", "team_id": "team", "auth_key": "unused"
            },
            "market.example": {
                "key_id": "key", "team_id": "team", "auth_key": "unused",
                "notification_title": " Iris Market "
            },
            "blank.example": {
                "key_id": "key", "team_id": "team", "auth_key": "unused",
                "notification_title": "  "
            },
            "other.example": {
                "key_id": "key", "team_id": "team", "auth_key": "unused",
                "notification_title": "Companion"
            }
        }))
        .expect("existing and extended credential JSON must both deserialize");
        assert!(credentials["legacy.example"].notification_title.is_none());
        let payload = NotificationPayload {
            event: sample_event_payload(),
            title: "DM by Someone".into(),
            body: "New message".into(),
            icon: String::new(),
            url: String::new(),
        };
        let legacy_background = build_apns_request_body(&payload, true, None);
        for (topic, expected_title) in [
            ("legacy.example", "Iris Chat"),
            ("market.example", "Iris Market"),
            ("blank.example", "Iris Chat"),
            ("unknown.example", "Iris Chat"),
            ("other.example", "Companion"),
        ] {
            let credential = credentials.get(topic);
            let body = build_apns_request_body(&payload, false, credential);
            assert_eq!(body["aps"]["alert"]["title"], expected_title, "{topic}");
            assert_eq!(body["aps"]["alert"]["body"], "New message");
            assert_eq!(body["title"], "DM by Someone");
            assert_eq!(body["aps"]["mutable-content"], 1);
            assert_eq!(body["event"], legacy_background["event"]);
            assert_eq!(
                build_apns_request_body(&payload, true, credential),
                legacy_background,
                "branding must not alter background/VoIP payloads"
            );
        }
    }

    #[test]
    fn build_apns_request_body_keeps_decrypt_fields_from_large_event_details() {
        let payload = NotificationPayload {
            event: EventPayload::Details(large_message_details()),
            title: "DM by Someone".to_string(),
            body: "New message".to_string(),
            icon: "https://example.com/icon.png".to_string(),
            url: "https://example.com/note".to_string(),
        };

        let request_body = build_apns_request_body(&payload, false, None);

        assert_eq!(request_body["event"]["kind"].as_u64().unwrap(), 1060);
        assert_eq!(
            request_body["event"]["created_at"].as_u64().unwrap(),
            1_700_000_000
        );
        assert_eq!(
            request_body["event"]["tags"],
            json!([["header", "recipient", "ciphertext"]])
        );
        assert_eq!(
            request_body["event"]["content"].as_str().unwrap(),
            "encrypted rumor"
        );
        assert_eq!(request_body["event"]["sig"].as_str().unwrap().len(), 128);
    }

    #[test]
    fn fcm_event_payload_keeps_decrypt_fields_from_large_event_details() {
        let event_json =
            fcm_event_payload_json(&EventPayload::Details(large_message_details())).unwrap();
        let event = serde_json::from_str::<serde_json::Value>(&event_json).unwrap();

        assert_eq!(event["kind"].as_u64().unwrap(), 1060);
        assert_eq!(
            event["pubkey"].as_str().unwrap(),
            "f86c3c5d6a6924e0f1ff8d3cf6fcb09f5dcba238c2f1a68d0f4638b1cc403b4a"
        );
        assert!(
            event.get("author").is_none(),
            "mobile event JSON must use Nostr's pubkey field"
        );
        assert_eq!(event["created_at"].as_u64().unwrap(), 1_700_000_000);
        assert_eq!(event["content"].as_str().unwrap(), "encrypted rumor");
        assert_eq!(event["sig"].as_str().unwrap().len(), 128);
    }

    #[test]
    fn subscription_environment_selects_the_matching_apns_service() {
        assert_eq!(
            resolve_apns_api_base_url_values("", "production", Some("development")),
            "https://api.sandbox.push.apple.com"
        );
        assert_eq!(
            resolve_apns_api_base_url_values("", "sandbox", Some("production")),
            "https://api.push.apple.com"
        );
        assert_eq!(
            resolve_apns_api_base_url_values(
                "https://apns.test.invalid",
                "production",
                Some("development")
            ),
            "https://apns.test.invalid"
        );
    }

    #[test]
    fn subscription_topic_selects_topic_specific_apns_credentials() {
        let credentials = HashMap::from([(
            "fi.siriusbusiness.irischat".to_string(),
            ApnsCredential {
                key_id: "chat-key".to_string(),
                team_id: "chat-team".to_string(),
                auth_key: "/run/secrets/chat-apns.p8".to_string(),
                notification_title: None,
            },
        )]);

        let selected = resolve_apns_credentials(
            "fi.siriusbusiness.irischat",
            &credentials,
            Some("to.iris.chat"),
            Some("legacy-key"),
            Some("legacy-team"),
            Some("/run/secrets/legacy-apns.p8"),
        )
        .expect("topic credentials");
        assert_eq!(
            selected,
            ("chat-key", "chat-team", "/run/secrets/chat-apns.p8")
        );

        let fallback = resolve_apns_credentials(
            "to.iris.chat",
            &credentials,
            Some("to.iris.chat"),
            Some("legacy-key"),
            Some("legacy-team"),
            Some("/run/secrets/legacy-apns.p8"),
        )
        .expect("legacy credentials");
        assert_eq!(
            fallback,
            ("legacy-key", "legacy-team", "/run/secrets/legacy-apns.p8")
        );

        assert!(resolve_apns_credentials(
            "unconfigured.example.app",
            &credentials,
            Some("to.iris.chat"),
            Some("legacy-key"),
            Some("legacy-team"),
            Some("/run/secrets/legacy-apns.p8"),
        )
        .is_none());
    }
}
