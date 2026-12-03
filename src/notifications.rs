use crate::call_dispatch::{CallDispatch, Disposition};
use crate::config::Settings;
use crate::db::DbHandler;
use crate::mobile_push::{send_apns_push, send_fcm_push};
use crate::subscription::Subscription;
use crate::web_push::send_web_push;
use log::{debug, error, info};
use nostr_sdk::nostr::{Event, TagStandard};
use nostr_sdk::prelude::*;
use nostr_sdk::{Kind, ToBech32};
use serde::Serialize;
use serde_json;
use std::collections::HashSet;
use std::error::Error;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const MAX_REACTION_LENGTH: usize = 20;

#[derive(Serialize, Debug, Clone)]
pub struct EventDetails {
    pub id: String,
    pub author: String,
    pub kind: u16,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub created_at: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tags: Option<Vec<Vec<String>>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sig: Option<String>,
}

#[derive(Serialize, Debug, Clone)]
#[serde(untagged)]
pub enum EventPayload {
    Full(Box<Event>),
    Details(EventDetails),
}

#[derive(Serialize, Debug, Clone)]
pub struct NotificationPayload {
    pub event: EventPayload,
    pub title: String,
    pub body: String,
    pub icon: String,
    pub url: String,
}

#[derive(Serialize, Debug, Clone)]
pub struct Author {
    pub name: Option<String>,
    pub picture: Option<String>,
}

pub async fn create_notification_payload(
    event: &Event,
    settings: &Settings,
    db_handler: &Arc<DbHandler>,
) -> NotificationPayload {
    let pubkey = extract_pubkey(event);
    let event_type = get_event_type(event);
    let author_name = db_handler
        .profiles
        .get_name(&pubkey)
        .ok()
        .flatten()
        .unwrap_or_else(|| "Someone".to_string());

    let title = create_title(&event_type, &author_name, event.kind);
    let body = create_body(event);
    let icon = get_author_icon(&pubkey, db_handler, settings);
    let event_payload = create_event_payload(event);
    let note_id = event
        .id
        .to_bech32()
        .expect("Failed to convert event id to bech32");

    NotificationPayload {
        event: event_payload,
        title,
        body,
        icon,
        url: format!("{}/{}", settings.notification_base_url, note_id),
    }
}

fn extract_pubkey(event: &Event) -> String {
    if event.kind == Kind::ZapReceipt {
        event
            .tags
            .iter()
            .find_map(|tag| {
                if let Some(TagStandard::Description(desc)) = tag.as_standardized() {
                    Event::from_json(desc)
                        .ok()
                        .map(|zap_request| zap_request.pubkey.to_hex())
                } else {
                    None
                }
            })
            .unwrap_or_else(|| event.pubkey.to_hex())
    } else {
        event.pubkey.to_hex()
    }
}

fn current_unix_timestamp() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn subscription_allows_event(
    subscription: &Subscription,
    event: &Event,
    db_handler: &Arc<DbHandler>,
) -> Result<bool, Box<dyn Error + Send + Sync>> {
    let sender_pubkey = extract_pubkey(event);
    if db_handler.recipient_has_muted_author(&subscription.subscriber, &sender_pubkey)? {
        if event.kind.as_u16() != 21_111 {
            debug!(
                "Skipping notification for subscription {} because subscriber muted {}",
                subscription.subscriber, sender_pubkey
            );
        }
        return Ok(false);
    }

    if event.kind == Kind::EncryptedDirectMessage
        || event.kind == Kind::PrivateDirectMessage
        || event.kind == Kind::GiftWrap
        || event.kind.as_u16() == 1060
    {
        return Ok(true);
    }

    if !subscription.social_graph_filter {
        return Ok(true);
    }

    let is_visible =
        db_handler.is_notification_author_visible(&subscription.subscriber, &sender_pubkey)?;
    if !is_visible {
        if event.kind.as_u16() != 21_111 {
            debug!(
                "Skipping notification for subscription {} because {} is unknown or overmuted",
                subscription.subscriber, sender_pubkey
            );
        }
    }
    Ok(is_visible)
}

fn get_event_type(event: &Event) -> String {
    match event.kind {
        Kind::TextNote => "Mention".to_string(),
        Kind::EncryptedDirectMessage | Kind::GiftWrap => "DM".to_string(),
        Kind::Repost => "Repost".to_string(),
        Kind::ZapReceipt => create_zap_message(event),
        Kind::Reaction => create_reaction_message(&event.content),
        _ if event.kind.as_u16() == 1060 => "DM".to_string(),
        _ => "Notification".to_string(),
    }
}

fn create_zap_message(event: &Event) -> String {
    let amount = event.tags.iter().find_map(|tag| {
        if let Some(TagStandard::Amount { millisats, .. }) = tag.as_standardized() {
            Some(millisats)
        } else {
            None
        }
    });

    match amount {
        Some(millisats) => {
            if *millisats < 1000 {
                format!("zapped {:.3} sats", *millisats as f64 / 1000.0)
            } else {
                format!("zapped {} sats", millisats / 1000)
            }
        }
        None => {
            debug!("Failed to extract zap amount from event: {}", event.id);
            "sent a zap".to_string()
        }
    }
}

fn create_reaction_message(content: &str) -> String {
    let reaction_content = if content.chars().count() > MAX_REACTION_LENGTH {
        format!(
            "{}...",
            content
                .chars()
                .take(MAX_REACTION_LENGTH)
                .collect::<String>()
        )
    } else {
        content.to_string()
    };

    if reaction_content == "+" {
        "liked your post".to_string()
    } else {
        format!("reacted {}", reaction_content)
    }
}

fn create_title(event_type: &str, author_name: &str, kind: Kind) -> String {
    if kind == Kind::Reaction || kind == Kind::ZapReceipt {
        format!("{} {}", author_name, event_type)
    } else {
        format!("{} by {}", event_type, author_name)
    }
}

fn create_body(event: &Event) -> String {
    const MAX_BODY_LENGTH: usize = 140;

    match event.kind {
        Kind::TextNote => {
            if event.content.chars().count() > MAX_BODY_LENGTH {
                format!(
                    "{}...",
                    event
                        .content
                        .chars()
                        .take(MAX_BODY_LENGTH)
                        .collect::<String>()
                )
            } else {
                event.content.clone()
            }
        }
        Kind::ZapReceipt => {
            // Extract zap comment from the description tag
            event
                .tags
                .iter()
                .find_map(|tag| {
                    if let Some(TagStandard::Description(desc)) = tag.as_standardized() {
                        Event::from_json(desc)
                            .ok()
                            .map(|zap_request| zap_request.content)
                    } else {
                        None
                    }
                })
                .unwrap_or_default()
        }
        _ if event.kind.as_u16() == 1060 => "New message".to_string(),
        _ => String::new(),
    }
}

fn get_author_icon(pubkey: &str, db_handler: &Arc<DbHandler>, settings: &Settings) -> String {
    db_handler
        .profiles
        .get_picture(pubkey)
        .ok()
        .flatten()
        .unwrap_or_else(|| settings.icon_url.clone())
}

fn create_event_payload(event: &Event) -> EventPayload {
    match serde_json::to_vec(event) {
        Ok(serialized) if serialized.len() <= 4096 => EventPayload::Full(Box::new(event.clone())),
        _ => EventPayload::Details(create_event_details(event)),
    }
}

fn create_event_details(event: &Event) -> EventDetails {
    let mut details = EventDetails {
        id: event.id.to_hex(),
        author: event.pubkey.to_hex(),
        kind: event.kind.as_u16(),
        created_at: None,
        tags: None,
        content: None,
        sig: None,
    };
    if event.kind.as_u16() == 1060 {
        details.created_at = Some(event.created_at.as_secs());
        details.tags = Some(event.tags.iter().map(|tag| tag.clone().to_vec()).collect());
        details.content = Some(event.content.clone());
        details.sig = Some(event.sig.to_string());
    }
    details
}

fn webhook_http_client() -> Result<&'static reqwest::Client, Box<dyn Error + Send + Sync>> {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    if let Some(client) = CLIENT.get() {
        return Ok(client);
    }
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(15))
        .connect_timeout(Duration::from_secs(10))
        .build()?;
    let _ = CLIENT.set(client);
    Ok(CLIENT.get().expect("webhook HTTP client initialized"))
}

async fn send_webhook(
    webhook_url: &str,
    payload: &NotificationPayload,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    webhook_http_client()?
        .post(webhook_url)
        .json(payload)
        .send()
        .await?
        .error_for_status()?;
    Ok(())
}

pub async fn handle_incoming_event(
    event: &Event,
    db_handler: Arc<DbHandler>,
    settings: &Settings,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    handle_incoming_event_inner(event, db_handler, settings, false).await
}

pub async fn handle_verified_incoming_event(
    event: &Event,
    db_handler: Arc<DbHandler>,
    settings: &Settings,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    handle_incoming_event_inner(event, db_handler, settings, true).await
}

async fn handle_incoming_event_inner(
    event: &Event,
    db_handler: Arc<DbHandler>,
    settings: &Settings,
    already_verified: bool,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    let start = Instant::now();
    let call = CallDispatch::for_event(event);
    call.record(Disposition::Received);
    if call.is_call() {
        let now = current_unix_timestamp();
        if event.created_at.as_secs() > now.saturating_add(5)
            || now.saturating_sub(event.created_at.as_secs()) > 40
        {
            call.record(Disposition::Stale);
            return Ok(());
        }
    }

    let author_hex = event.pubkey.to_hex();
    let uses_external_graph = db_handler.uses_external_social_graph();
    let update_profile = event.kind == Kind::Metadata
        && (!uses_external_graph
            || db_handler.is_watched_pubkey(&author_hex)
            || db_handler
                .is_pubkey_in_social_graph(&author_hex)
                .unwrap_or(false));
    let update_local_social_graph =
        event.kind == Kind::ContactList && settings.use_social_graph && !uses_external_graph;
    let update_mute_list = event.kind.as_u16() == 10_000
        && (!uses_external_graph || db_handler.has_subscriber(&author_hex));
    let updates_local_state = update_profile || update_local_social_graph || update_mute_list;

    let notification_jobs =
        collect_notification_jobs_for_author(event, &author_hex, &db_handler, settings).map_err(
            |error| {
                call.record(Disposition::MatchFailed);
                error
            },
        )?;
    call.record(Disposition::Matched {
        matches: notification_jobs.len(),
    });
    if notification_jobs.is_empty() && !updates_local_state {
        debug!("Total event processing took: {:?}", start.elapsed());
        return Ok(());
    }

    if !already_verified {
        if let Err(e) = event.verify() {
            call.record(Disposition::SignatureRejected);
            if !call.is_call() {
                debug!("Event signature verification failed: {:?}", e);
            }
            return Ok(());
        }
    }

    if update_profile {
        db_handler.profiles.handle_event(event)?;
    } else if update_local_social_graph {
        db_handler.social_graph.handle_event(event)?;
    } else if update_mute_list {
        db_handler.handle_mute_list_event(event)?;
    }

    if !call.is_call() {
        debug!(
            "Processing event with kind: {} and content: {}",
            event.kind,
            &event.content.chars().take(50).collect::<String>()
        );
    }

    if notification_jobs.is_empty() {
        debug!("Total event processing took: {:?}", start.elapsed());
        return Ok(());
    }

    let event_id = event.id.to_string();
    match db_handler.claim_event(&event_id, settings.max_seen_events) {
        Ok(false) => {
            call.record(Disposition::Duplicate);
            if !call.is_call() {
                debug!("Event {} already seen, skipping", event_id);
            }
            return Ok(());
        }
        Ok(true) => {}
        Err(e) => {
            call.record(Disposition::ClaimFailed);
            if !call.is_call() {
                error!("Failed to claim event: {}", e);
            }
            // Continue processing to avoid missing events due to DB errors.
        }
    }

    for job in notification_jobs {
        let event_clone = event.clone();
        let settings_clone = settings.clone();
        let db_handler_clone = db_handler.clone();
        let subscription_id = job.subscription_id;
        let call = call.clone();

        tokio::spawn(async move {
            if let Err(e) = send_notifications(
                job.subscription,
                &subscription_id,
                event_clone,
                Arc::new(settings_clone),
                db_handler_clone,
            )
            .await
            {
                if call.is_call() {
                    call.record(Disposition::DeliveryFailed);
                } else {
                    error!("Failed to send notification: {}", e);
                }
            }
        });
    }

    debug!("Total event processing took: {:?}", start.elapsed());
    Ok(())
}

struct NotificationJob {
    subscription_id: String,
    subscription: Subscription,
}

#[cfg(test)]
fn collect_notification_jobs(
    event: &Event,
    db_handler: &Arc<DbHandler>,
    settings: &Settings,
) -> Result<Vec<NotificationJob>, Box<dyn Error + Send + Sync>> {
    let author_hex = event.pubkey.to_hex();
    collect_notification_jobs_for_author(event, &author_hex, db_handler, settings)
}

fn collect_notification_jobs_for_author(
    event: &Event,
    author: &str,
    db_handler: &Arc<DbHandler>,
    settings: &Settings,
) -> Result<Vec<NotificationJob>, Box<dyn Error + Send + Sync>> {
    let p_tag_values = unique_p_tag_values(event, settings.max_p_tags);
    let p_tags_slice: &[&str] = match &p_tag_values {
        Some(values) => values.as_slice(),
        None => {
            if event.kind.as_u16() != 21_111 {
                debug!(
                    "Skipping p-tag notifications for event {} with >{} unique p tags",
                    event.id, settings.max_p_tags
                );
            }
            &[]
        }
    };

    let (author_subscriptions, p_tag_subscriptions) =
        db_handler.get_candidate_subscriptions(author, p_tags_slice)?;

    if author_subscriptions.is_empty() && p_tag_subscriptions.is_empty() {
        return Ok(Vec::new());
    }

    let mut jobs = Vec::new();
    let mut seen_subscription_ids = HashSet::new();

    if !author_subscriptions.is_empty() {
        let should_log_info = event.kind == Kind::from(30078)
            && event
                .tags
                .iter()
                .any(|tag| tag.as_slice().first().is_some_and(|v| *v == "header"));
        if should_log_info {
            info!(
                "Found {} subscriptions for author: {}",
                author_subscriptions.len(),
                author
            );
        }
        for (subscription_id, subscription) in author_subscriptions {
            if should_log_info {
                info!("Processing subscription for {}", subscription.subscriber);
            }
            if subscription.matches_event(event)
                && subscription_allows_event(&subscription, event, db_handler)?
            {
                push_notification_job(
                    subscription_id,
                    subscription,
                    &mut seen_subscription_ids,
                    &mut jobs,
                    event,
                );
            }
        }
    }

    for (subscription_id, subscription) in p_tag_subscriptions {
        if event.kind.as_u16() != 21_111 {
            debug!("Processing subscription for {}", subscription.subscriber);
        }
        if subscription.matches_event(event)
            && subscription_allows_event(&subscription, event, db_handler)?
        {
            push_notification_job(
                subscription_id,
                subscription,
                &mut seen_subscription_ids,
                &mut jobs,
                event,
            );
        }
    }

    Ok(jobs)
}

/// Returns `None` when `max_p_tags > 0` and the event has more than `max_p_tags`
/// unique `#p` tag values.
fn unique_p_tag_values(event: &Event, max_p_tags: usize) -> Option<Vec<&str>> {
    let mut values: Vec<&str> = Vec::new();
    let mut seen: Option<HashSet<&str>> = None;
    for tag in event.tags.iter() {
        let Some(p_value) = extract_p_tag_value(tag) else {
            continue;
        };
        let is_new = if let Some(seen_set) = seen.as_mut() {
            seen_set.insert(p_value)
        } else if values.len() < 8 {
            !values.contains(&p_value)
        } else {
            let mut set: HashSet<&str> = values.iter().copied().collect();
            let inserted = set.insert(p_value);
            seen = Some(set);
            inserted
        };
        if !is_new {
            continue;
        }
        values.push(p_value);
        if max_p_tags > 0 && values.len() > max_p_tags {
            return None;
        }
    }
    Some(values)
}

fn extract_p_tag_value(tag: &nostr_sdk::nostr::Tag) -> Option<&str> {
    let values = tag.as_slice();
    if values.first().map(|v| *v == "p").unwrap_or(false) {
        values.get(1).map(|v| v.as_str())
    } else {
        None
    }
}

fn push_notification_job(
    subscription_id: String,
    subscription: Subscription,
    seen_subscription_ids: &mut HashSet<String>,
    jobs: &mut Vec<NotificationJob>,
    event: &Event,
) {
    if !seen_subscription_ids.insert(subscription_id.clone()) {
        if event.kind.as_u16() != 21_111 {
            debug!(
                "Skipping duplicate subscription {} for event {}",
                subscription_id, event.id
            );
        }
        return;
    }

    jobs.push(NotificationJob {
        subscription_id,
        subscription,
    });
}

pub async fn send_notifications(
    subscription: Subscription,
    subscription_id: &str,
    event: Event,
    settings: Arc<Settings>,
    db_handler: Arc<DbHandler>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    let background = subscription.is_background_event(&event);
    let call = CallDispatch::for_event(&event);
    let mut tasks = Vec::new();
    let payload = create_notification_payload(&event, &settings, &db_handler).await;
    let now = current_unix_timestamp();
    let mut queued_targets = HashSet::new();

    for webhook_url in subscription.webhooks.clone() {
        let webhook_url = webhook_url.trim().to_string();
        if webhook_url.is_empty() || !queued_targets.insert(format!("webhook:{webhook_url}")) {
            continue;
        }

        let payload = payload.clone();
        tasks.push(tokio::spawn(async move {
            send_webhook(&webhook_url, &payload)
                .await
                .map(|_| NotificationTargetRemoval::default())
        }));
    }

    for mut push_sub in subscription.web_push_subscriptions.clone() {
        push_sub.endpoint = push_sub.endpoint.trim().to_string();
        if push_sub.endpoint.is_empty() {
            continue;
        }

        let target_key = format!("web_push:{}", push_sub.endpoint);
        if !queued_targets.insert(target_key.clone()) {
            if event.kind.as_u16() != 21_111 {
                debug!("Skipping duplicate web push target: {}", push_sub.endpoint);
            }
            continue;
        }

        if !db_handler.should_send_push_target(
            &target_key,
            now,
            settings.push_rate_limit_burst,
            settings.push_rate_limit_refill_seconds,
        )? {
            if event.kind.as_u16() != 21_111 {
                debug!(
                    "Skipping web push target due to rate limit: {}",
                    push_sub.endpoint
                );
            }
            continue;
        }

        let payload = payload.clone();
        let settings = settings.clone();
        tasks.push(tokio::spawn(async move {
            send_web_push(&push_sub, &payload, &settings)
                .await
                .map(|should_remove| NotificationTargetRemoval {
                    web_push_endpoint: should_remove.then_some(push_sub.endpoint),
                    fcm_token: None,
                    apns_token: None,
                })
        }));
    }

    for fcm_token in subscription.fcm_tokens.clone() {
        let fcm_token = fcm_token.trim().to_string();
        if fcm_token.is_empty() {
            continue;
        }

        let target_key = format!(
            "fcm:{}:{fcm_token}",
            if event.kind.as_u16() == 21_111 {
                "call"
            } else if background {
                "background"
            } else {
                "alert"
            }
        );
        if !queued_targets.insert(target_key.clone()) {
            debug!("Skipping duplicate FCM target");
            continue;
        }

        if !db_handler.should_send_push_target(
            &target_key,
            now,
            settings.push_rate_limit_burst,
            settings.push_rate_limit_refill_seconds,
        )? {
            call.record(Disposition::FcmRateLimited);
            debug!("Skipping FCM target due to rate limit");
            continue;
        }

        call.record(Disposition::FcmQueued);
        let payload = payload.clone();
        let settings = settings.clone();
        tasks.push(tokio::spawn(async move {
            send_fcm_push(&fcm_token, &payload, &settings, background)
                .await
                .map(|should_remove| NotificationTargetRemoval {
                    web_push_endpoint: None,
                    fcm_token: should_remove.then_some(fcm_token),
                    apns_token: None,
                })
        }));
    }

    for apns_token in subscription.apns_tokens.clone() {
        let apns_token = apns_token.trim().to_string();
        if apns_token.is_empty() {
            continue;
        }

        let target_key = format!(
            "apns:{}:{apns_token}",
            if background { "background" } else { "alert" }
        );
        if !queued_targets.insert(target_key.clone()) {
            debug!("Skipping duplicate APNS target");
            continue;
        }

        if !db_handler.should_send_push_target(
            &target_key,
            now,
            settings.push_rate_limit_burst,
            settings.push_rate_limit_refill_seconds,
        )? {
            debug!("Skipping APNS target due to rate limit");
            continue;
        }

        let payload = payload.clone();
        let settings = settings.clone();
        let apns_topic = subscription.apns_topic.clone();
        let apns_environment = subscription.apns_environment.clone();
        tasks.push(tokio::spawn(async move {
            send_apns_push(
                &apns_token,
                &payload,
                &settings,
                apns_topic.as_deref(),
                apns_environment.as_deref(),
                background,
            )
            .await
            .map(|should_remove| NotificationTargetRemoval {
                web_push_endpoint: None,
                fcm_token: None,
                apns_token: should_remove.then_some(apns_token),
            })
        }));
    }

    let mut endpoints_to_remove = Vec::new();
    let mut fcm_tokens_to_remove = Vec::new();
    let mut apns_tokens_to_remove = Vec::new();
    for task in tasks {
        match task.await? {
            Ok(removal) => {
                if let Some(endpoint) = removal.web_push_endpoint {
                    endpoints_to_remove.push(endpoint);
                }
                if let Some(token) = removal.fcm_token {
                    fcm_tokens_to_remove.push(token);
                }
                if let Some(token) = removal.apns_token {
                    apns_tokens_to_remove.push(token);
                }
            }
            Err(error) => {
                if call.is_call() {
                    call.record(Disposition::DeliveryFailed);
                } else {
                    error!(
                        "Notification delivery task failed: {}",
                        describe_error_chain(error.as_ref())
                    );
                }
            }
        }
    }

    if !endpoints_to_remove.is_empty()
        || !fcm_tokens_to_remove.is_empty()
        || !apns_tokens_to_remove.is_empty()
    {
        db_handler.remove_invalid_push_targets(
            subscription_id,
            &subscription,
            &endpoints_to_remove,
            &fcm_tokens_to_remove,
            &apns_tokens_to_remove,
        )?;
    }

    Ok(())
}

#[derive(Default)]
struct NotificationTargetRemoval {
    web_push_endpoint: Option<String>,
    fcm_token: Option<String>,
    apns_token: Option<String>,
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::filter::SubscriptionFilter;
    use std::collections::BTreeMap;
    use tokio::sync::Mutex;
    use tokio::time::{sleep, Duration};
    use warp::Filter;

    use nostr_sdk::{EventBuilder, Keys, Tag};

    fn test_settings(db_path: String) -> Settings {
        Settings {
            http_port: 3030,
            base_url: "http://127.0.0.1:3030".to_string(),
            vapid_public_key: String::new(),
            vapid_private_key: String::new(),
            db_path,
            relays: Vec::new(),
            db_map_size: 201_326_592,
            icon_url: String::new(),
            notification_base_url: "https://iris.to".to_string(),
            social_graph_root_pubkey:
                "d262414114b4dcfc6b8a2f8cb5fd26527636405d956316295debcb879f7c7cdf".to_string(),
            use_social_graph: false,
            social_graph_snapshot_path: None,
            max_seen_events: 100,
            max_p_tags: 10,
            push_rate_limit_burst: 20,
            push_rate_limit_refill_seconds: 6,
            fcm_service_account_key: None,
            fcm_api_base_url: String::new(),
            apns_key_id: None,
            apns_team_id: None,
            apns_topic: None,
            apns_environment: "production".to_string(),
            apns_auth_key: None,
            apns_credentials: Default::default(),
            apns_api_base_url: String::new(),
        }
    }

    fn filter(
        authors: Option<Vec<String>>,
        kinds: Option<Vec<u16>>,
        tags: BTreeMap<String, Vec<String>>,
    ) -> SubscriptionFilter {
        SubscriptionFilter {
            ids: None,
            authors,
            kinds,
            search: None,
            since: None,
            until: None,
            tags,
        }
    }

    #[tokio::test]
    async fn call_dispatch_distinguishes_matching_dedup_and_rate_limit(
    ) -> Result<(), Box<dyn Error + Send + Sync>> {
        use crate::call_dispatch::tests::{records, start_capture};

        start_capture();
        let path = std::env::temp_dir().join(format!("call-dispatch-{}", uuid::Uuid::new_v4()));
        let mut settings = test_settings(path.to_string_lossy().into_owned());
        settings.push_rate_limit_burst = 1;
        settings.push_rate_limit_refill_seconds = 60;
        let db = Arc::new(DbHandler::new(&settings)?);
        let recipient = Keys::generate().public_key();
        let sender = Keys::generate();
        let make_event = |content: &str| {
            EventBuilder::new(Kind::from(21_111), content)
                .tags([Tag::public_key(recipient)])
                .sign_with_keys(&sender)
        };
        let event = make_event("opaque-call-one")?;
        let call = CallDispatch::for_event(&event);
        handle_incoming_event(&event, db.clone(), &settings).await?;
        let subscription = serde_json::from_value::<Subscription>(serde_json::json!({
            "subscriber": recipient.to_hex(),
            "filter": {"kinds": [21111], "#p": [recipient.to_hex()]},
            "fcm_tokens": ["private-test-token"]
        }))?;
        db.save_subscription(
            &recipient.to_hex(),
            "private-test-subscription",
            &subscription,
        )?;
        handle_incoming_event(&event, db.clone(), &settings).await?;
        handle_incoming_event(&event, db.clone(), &settings).await?;
        tokio::time::timeout(Duration::from_secs(2), async {
            while !records(&call).iter().any(|record| {
                record["call_wake_dispatch"]["result"]["disposition"] == "fcm_not_configured"
            }) {
                sleep(Duration::from_millis(5)).await;
            }
        })
        .await?;
        let second = make_event("opaque-call-two")?;
        let second_call = CallDispatch::for_event(&second);
        handle_incoming_event(&second, db.clone(), &settings).await?;

        let dispositions = |call: &CallDispatch| {
            records(call)
                .into_iter()
                .map(|record| record["call_wake_dispatch"]["result"].clone())
                .collect::<Vec<_>>()
        };
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if dispositions(&call)
                    .contains(&serde_json::json!({"disposition": "fcm_not_configured"}))
                    && dispositions(&second_call)
                        .contains(&serde_json::json!({"disposition": "fcm_rate_limited"}))
                {
                    break;
                }
                sleep(Duration::from_millis(5)).await;
            }
        })
        .await?;
        let first = dispositions(&call);
        assert!(first.contains(&serde_json::json!({"disposition": "matched", "matches": 0})));
        assert!(first.contains(&serde_json::json!({"disposition": "matched", "matches": 1})));
        assert!(first.contains(&serde_json::json!({"disposition": "duplicate"})));
        assert_eq!(
            first
                .iter()
                .filter(|record| record["disposition"] == "fcm_queued")
                .count(),
            1
        );
        assert!(
            !dispositions(&second_call).contains(&serde_json::json!({"disposition": "fcm_queued"}))
        );
        drop(db);
        std::fs::remove_dir_all(path)?;
        Ok(())
    }

    #[test]
    fn zap_titles_include_the_sender_once() {
        for (amount, expected) in [
            (None, "Alice sent a zap"),
            (Some("100"), "Alice zapped 0.100 sats"),
            (Some("1000"), "Alice zapped 1 sats"),
        ] {
            let tags = amount.map(|value| Tag::parse(["amount", value]).unwrap());
            let event = EventBuilder::new(Kind::ZapReceipt, "")
                .tags(tags)
                .sign_with_keys(&Keys::generate())
                .unwrap();
            assert_eq!(
                create_title(&get_event_type(&event), "Alice", event.kind),
                expected
            );
        }
    }

    #[tokio::test]
    async fn webhook_rejects_unsuccessful_http_responses(
    ) -> Result<(), Box<dyn Error + Send + Sync>> {
        let route = warp::post().and(warp::path::param::<u16>()).map(|status| {
            warp::reply::with_status("", warp::http::StatusCode::from_u16(status).unwrap())
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let endpoint = format!("http://{}", listener.local_addr()?);
        let server = tokio::spawn(warp::serve(route).incoming(listener).run());
        let event = EventBuilder::new(Kind::TextNote, "hello").sign_with_keys(&Keys::generate())?;
        let payload = NotificationPayload {
            event: create_event_payload(&event),
            title: String::new(),
            body: String::new(),
            icon: String::new(),
            url: String::new(),
        };
        let mut results = Vec::new();
        for status in [204, 400, 500] {
            results.push(
                send_webhook(&format!("{endpoint}/{status}"), &payload)
                    .await
                    .is_ok(),
            );
        }
        server.abort();
        let _ = server.await;
        assert_eq!(results, [true, false, false]);
        Ok(())
    }

    async fn invalid_apns_cleanup_after_update(
        update: impl FnOnce(&mut Subscription) -> bool,
    ) -> Result<(), Box<dyn Error + Send + Sync>> {
        use p256::pkcs8::EncodePrivateKey;

        let path = std::env::temp_dir().join(format!("push-cleanup-{}", uuid::Uuid::new_v4()));
        let mut settings = test_settings(path.to_string_lossy().into_owned());
        let db = Arc::new(DbHandler::new(&settings)?);
        let sender = Keys::generate();
        let allowed_sender = Keys::generate();
        let subscriber = Keys::generate().public_key().to_hex();
        let original: Subscription = serde_json::from_value(serde_json::json!({
            "subscriber": subscriber,
            "filter": {
                "kinds": [21111],
                "authors": [sender.public_key().to_hex(), allowed_sender.public_key().to_hex()]
            },
            "apns_tokens": ["invalid-token"],
            "apns_topic": "test.voip",
            "fcm_tokens": ["existing-token"]
        }))?;
        db.save_subscription(&subscriber, "calls", &original)?;
        let mut latest = original.clone();
        // A block removes the caller while APNs is processing the older request.
        latest.filter.authors = Some(vec![allowed_sender.public_key().to_hex()]);
        let deleted = update(&mut latest);
        let expected = if deleted {
            None
        } else {
            let mut expected = latest.clone();
            if expected.apns_topic == original.apns_topic
                && expected.apns_environment == original.apns_environment
            {
                expected
                    .apns_tokens
                    .retain(|token| token != "invalid-token");
            }
            (!expected.is_empty()).then_some(expected)
        };

        let handler_db = db.clone();
        let handler_subscriber = subscriber.clone();
        let route = warp::post().map(move || {
            if deleted {
                handler_db
                    .delete_subscription(&handler_subscriber, "calls")
                    .unwrap();
            } else {
                handler_db
                    .save_subscription(&handler_subscriber, "calls", &latest)
                    .unwrap();
            }
            warp::reply::with_status(
                warp::reply::json(&serde_json::json!({"reason": "Unregistered"})),
                warp::http::StatusCode::GONE,
            )
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        settings.apns_api_base_url = format!("http://{}", listener.local_addr()?);
        settings.apns_key_id = Some("test-key".into());
        settings.apns_team_id = Some("test-team".into());
        settings.apns_topic = Some("test".into());
        settings.apns_auth_key = Some(
            p256::SecretKey::random(&mut rand::thread_rng())
                .to_pkcs8_pem(Default::default())?
                .to_string(),
        );
        let server = tokio::spawn(warp::serve(route).incoming(listener).run());
        let event =
            EventBuilder::new(Kind::from(21111), "encrypted call offer").sign_with_keys(&sender)?;
        let result = tokio::time::timeout(
            Duration::from_secs(5),
            send_notifications(
                original,
                "calls",
                event.clone(),
                Arc::new(settings),
                db.clone(),
            ),
        )
        .await;
        server.abort();
        let _ = server.await;
        result??;

        let stored = db.get_subscription(&subscriber, "calls")?;
        assert_eq!(
            serde_json::to_value(&stored)?,
            serde_json::to_value(&expected)?,
            "invalid-token cleanup must retain the latest block filter and targets"
        );
        assert!(
            db.get_subscriptions_by_author(&sender.public_key().to_hex())?
                .is_empty(),
            "cleanup must not restore the blocked caller's author index"
        );
        assert_eq!(
            db.get_subscriptions_by_author(&allowed_sender.public_key().to_hex())?
                .len(),
            usize::from(expected.is_some())
        );
        drop(db);
        std::fs::remove_dir_all(path)?;
        Ok(())
    }

    #[tokio::test]
    async fn invalid_apns_cleanup_preserves_new_block_filter_and_targets(
    ) -> Result<(), Box<dyn Error + Send + Sync>> {
        invalid_apns_cleanup_after_update(|latest| {
            latest.fcm_tokens.push("new-token".into());
            false
        })
        .await
    }

    #[tokio::test]
    async fn invalid_apns_cleanup_does_not_recreate_deleted_subscription(
    ) -> Result<(), Box<dyn Error + Send + Sync>> {
        invalid_apns_cleanup_after_update(|_| true).await
    }

    #[tokio::test]
    async fn invalid_apns_cleanup_deletes_only_when_latest_subscription_is_empty(
    ) -> Result<(), Box<dyn Error + Send + Sync>> {
        invalid_apns_cleanup_after_update(|latest| {
            latest.fcm_tokens.clear();
            false
        })
        .await
    }

    #[tokio::test]
    async fn invalid_apns_cleanup_preserves_replacement_token(
    ) -> Result<(), Box<dyn Error + Send + Sync>> {
        invalid_apns_cleanup_after_update(|latest| {
            latest.apns_tokens = vec!["replacement-token".into()];
            false
        })
        .await
    }

    #[tokio::test]
    async fn invalid_apns_cleanup_preserves_token_registered_for_new_environment(
    ) -> Result<(), Box<dyn Error + Send + Sync>> {
        invalid_apns_cleanup_after_update(|latest| {
            latest.apns_environment = Some("development".into());
            false
        })
        .await
    }

    #[tokio::test]
    async fn irrelevant_firehose_event_is_not_persisted_as_seen(
    ) -> Result<(), Box<dyn Error + Send + Sync>> {
        let unique = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
        let db_path = std::env::temp_dir()
            .join(format!("nostr-notification-server-test-{unique}"))
            .to_string_lossy()
            .to_string();
        let settings = test_settings(db_path.clone());
        let db_handler = Arc::new(DbHandler::new(&settings)?);

        let event = EventBuilder::new(Kind::TextNote, "firehose noise")
            .sign_with_keys(&Keys::generate())
            .expect("event");

        handle_incoming_event(&event, db_handler.clone(), &settings).await?;

        assert_eq!(
            db_handler.get_seen_events_count()?,
            0,
            "events without notification jobs should not grow seen_events"
        );

        std::fs::remove_dir_all(db_path).ok();
        Ok(())
    }

    #[test]
    fn large_encrypted_message_payload_keeps_mobile_decrypt_fields() {
        let keys = Keys::generate();
        let mut tags = Vec::new();
        for index in 0..80 {
            let value = format!("{}-{index}", "x".repeat(100));
            tags.push(Tag::parse(["noise", value.as_str()]).expect("noise tag"));
        }
        tags.push(Tag::parse(["header", "recipient", "ciphertext"]).expect("header tag"));
        let event = EventBuilder::new(Kind::from(1060), "encrypted rumor")
            .tags(tags)
            .sign_with_keys(&keys)
            .expect("event");
        assert!(
            serde_json::to_vec(&event).expect("event json").len() > 4096,
            "fixture must trigger compact event details"
        );

        let payload = create_event_payload(&event);

        let EventPayload::Details(details) = payload else {
            panic!("large event should use details payload");
        };
        assert_eq!(details.id, event.id.to_hex());
        assert_eq!(details.author, event.pubkey.to_hex());
        assert_eq!(details.kind, 1060);
        assert_eq!(details.created_at, Some(event.created_at.as_secs()));
        assert_eq!(details.content.as_deref(), Some("encrypted rumor"));
        let sig = event.sig.to_string();
        assert_eq!(details.sig.as_deref(), Some(sig.as_str()));
        let reconstructed = serde_json::json!({
            "id": details.id,
            "pubkey": details.author,
            "created_at": details.created_at,
            "kind": details.kind,
            "tags": details.tags,
            "content": details.content,
            "sig": details.sig,
        });
        let received: Event = serde_json::from_value(reconstructed).unwrap();
        received
            .verify()
            .expect("large payloads must retain every signed field");
        assert_eq!(received, event);
    }

    #[tokio::test]
    async fn handle_incoming_event_sends_once_for_overlapping_subscription_matches(
    ) -> Result<(), Box<dyn Error + Send + Sync>> {
        let received_webhooks = Arc::new(Mutex::new(Vec::new()));
        let received_webhooks_clone = received_webhooks.clone();
        let route = warp::post()
            .and(warp::body::json())
            .map(move |body: serde_json::Value| {
                let received_webhooks = received_webhooks_clone.clone();
                tokio::spawn(async move {
                    received_webhooks.lock().await.push(body);
                });
                warp::reply::with_status(
                    warp::reply::json(&serde_json::json!({})),
                    warp::http::StatusCode::OK,
                )
            });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock server");
        let addr = listener.local_addr().expect("mock server address");
        let server = warp::serve(route).incoming(listener).run();
        tokio::spawn(server);

        let unique = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
        let db_path = std::env::temp_dir()
            .join(format!("nostr-notification-server-test-{unique}"))
            .to_string_lossy()
            .to_string();
        let settings = test_settings(db_path.clone());
        let db_handler = Arc::new(DbHandler::new(&settings)?);

        let subscriber_keys = Keys::generate();
        let sender_keys = Keys::generate();
        let subscriber = subscriber_keys.public_key().to_hex();
        let sender = sender_keys.public_key().to_hex();
        let mut tags = BTreeMap::new();
        tags.insert("#p".to_string(), vec![subscriber.clone()]);
        let subscription = Subscription {
            webhooks: vec![format!("http://127.0.0.1:{}/webhook", addr.port())],
            web_push_subscriptions: Vec::new(),
            fcm_tokens: Vec::new(),
            apns_tokens: Vec::new(),
            apns_topic: None,
            apns_environment: None,
            background_authors: Vec::new(),
            social_graph_filter: false,
            filter: filter(Some(vec![sender.clone()]), Some(vec![1]), tags),
            filters: Vec::new(),
            subscriber: subscriber.clone(),
        };
        db_handler.save_subscription(&subscriber, "overlapping-subscription", &subscription)?;

        let p_tag = Tag::public_key(subscriber_keys.public_key());
        let event = EventBuilder::new(Kind::TextNote, "hello")
            .tags([p_tag.clone(), p_tag])
            .sign_with_keys(&sender_keys)
            .expect("event");

        handle_incoming_event(&event, db_handler, &settings).await?;
        sleep(Duration::from_millis(200)).await;

        assert_eq!(
            received_webhooks.lock().await.len(),
            1,
            "same subscription should be delivered once per event"
        );

        std::fs::remove_dir_all(db_path).ok();
        Ok(())
    }

    #[test]
    fn root_public_notification_respects_same_false_toggle_as_other_accounts(
    ) -> Result<(), Box<dyn Error + Send + Sync>> {
        let unique = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
        let db_path = std::env::temp_dir()
            .join(format!("nostr-notification-server-test-{unique}"))
            .to_string_lossy()
            .to_string();
        let settings = test_settings(db_path.clone());
        let db_handler = Arc::new(DbHandler::new(&settings)?);
        let root = db_handler.social_graph.get_root()?;
        let sender_keys = Keys::generate();
        let mut tags = BTreeMap::new();
        tags.insert("#p".to_string(), vec![root.clone()]);
        let subscription = Subscription {
            webhooks: vec!["https://example.invalid/hook".to_string()],
            web_push_subscriptions: Vec::new(),
            fcm_tokens: Vec::new(),
            apns_tokens: Vec::new(),
            apns_topic: None,
            apns_environment: None,
            background_authors: Vec::new(),
            social_graph_filter: false,
            filter: filter(None, Some(vec![1]), tags),
            filters: Vec::new(),
            subscriber: root.clone(),
        };
        db_handler.save_subscription(&root, "root-public", &subscription)?;
        let root_key = PublicKey::from_hex(&root)?;
        let event = EventBuilder::new(Kind::TextNote, "unsolicited")
            .tags([Tag::public_key(root_key)])
            .sign_with_keys(&sender_keys)?;

        assert_eq!(
            collect_notification_jobs(&event, &db_handler, &settings)?.len(),
            1
        );

        std::fs::remove_dir_all(db_path).ok();
        Ok(())
    }

    #[test]
    fn persisted_root_notification_filter_survives_legacy_id_corruption(
    ) -> Result<(), Box<dyn Error + Send + Sync>> {
        let db_path =
            std::env::temp_dir().join(format!("notification-root-{}", uuid::Uuid::new_v4()));
        let settings = test_settings(db_path.to_string_lossy().into_owned());
        let root = settings.social_graph_root_pubkey.clone();
        let sender = Keys::generate();
        let mut tags = BTreeMap::new();
        tags.insert("#p".into(), vec![root.clone()]);
        let subscription = Subscription {
            webhooks: vec!["https://example.invalid/hook".into()],
            web_push_subscriptions: Vec::new(),
            fcm_tokens: Vec::new(),
            apns_tokens: Vec::new(),
            apns_topic: None,
            apns_environment: None,
            background_authors: Vec::new(),
            social_graph_filter: true,
            filter: filter(None, Some(vec![1]), tags),
            filters: Vec::new(),
            subscriber: root.clone(),
        };
        {
            let db = DbHandler::new(&settings)?;
            db.save_subscription(&root, "root-public", &subscription)?;
        }
        // Older servers reused ID zero after restart, leaving the root's forward
        // mapping in place but replacing its reverse mapping with a new author.
        {
            let ids = nostr_social_graph::UniqueIds::new_with_map_size(
                db_path.join("unique_ids"),
                Some(vec![(Keys::generate().public_key().to_hex(), 0)]),
                settings.db_map_size,
            )
            .map_err(|error| std::io::Error::other(error.to_string()))?;
            assert_ne!(ids.str(0).unwrap(), root);
        }
        let db = Arc::new(DbHandler::new(&settings)?);
        let event = EventBuilder::new(Kind::TextNote, "unsolicited airdrop")
            .tags([Tag::public_key(PublicKey::from_hex(&root)?)])
            .sign_with_keys(&sender)?;
        assert!(
            collect_notification_jobs(&event, &db, &settings)?.is_empty(),
            "persisted legacy mappings must never disable subscription filtering"
        );
        drop(db);
        std::fs::remove_dir_all(db_path)?;
        Ok(())
    }

    #[test]
    fn non_root_public_notification_preserves_legacy_false_toggle(
    ) -> Result<(), Box<dyn Error + Send + Sync>> {
        let unique = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
        let db_path = std::env::temp_dir()
            .join(format!("nostr-notification-server-test-{unique}"))
            .to_string_lossy()
            .to_string();
        let settings = test_settings(db_path.clone());
        let db_handler = Arc::new(DbHandler::new(&settings)?);
        let subscriber_keys = Keys::generate();
        let subscriber = subscriber_keys.public_key().to_hex();
        let sender_keys = Keys::generate();
        let mut tags = BTreeMap::new();
        tags.insert("#p".to_string(), vec![subscriber.clone()]);
        let subscription = Subscription {
            webhooks: vec!["https://example.invalid/hook".to_string()],
            web_push_subscriptions: Vec::new(),
            fcm_tokens: Vec::new(),
            apns_tokens: Vec::new(),
            apns_topic: None,
            apns_environment: None,
            background_authors: Vec::new(),
            social_graph_filter: false,
            filter: filter(None, Some(vec![1]), tags),
            filters: Vec::new(),
            subscriber: subscriber.clone(),
        };
        db_handler.save_subscription(&subscriber, "non-root-public", &subscription)?;
        let event = EventBuilder::new(Kind::TextNote, "legacy opt-out")
            .tags([Tag::public_key(subscriber_keys.public_key())])
            .sign_with_keys(&sender_keys)?;

        assert_eq!(
            collect_notification_jobs(&event, &db_handler, &settings)?.len(),
            1
        );

        std::fs::remove_dir_all(db_path).ok();
        Ok(())
    }

    #[test]
    fn encrypted_notification_kinds_bypass_graph_visibility(
    ) -> Result<(), Box<dyn Error + Send + Sync>> {
        let unique = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
        let db_path = std::env::temp_dir()
            .join(format!("nostr-notification-server-test-{unique}"))
            .to_string_lossy()
            .to_string();
        let settings = test_settings(db_path.clone());
        let db_handler = Arc::new(DbHandler::new(&settings)?);
        let root = db_handler.social_graph.get_root()?;

        for kind in [4_u16, 14, 1059, 1060] {
            let sender_keys = Keys::generate();
            let sender = sender_keys.public_key().to_hex();
            let subscription = Subscription {
                webhooks: vec!["https://example.invalid/hook".to_string()],
                web_push_subscriptions: Vec::new(),
                fcm_tokens: Vec::new(),
                apns_tokens: Vec::new(),
                apns_topic: None,
                apns_environment: None,
                background_authors: Vec::new(),
                social_graph_filter: true,
                filter: filter(Some(vec![sender]), Some(vec![kind]), BTreeMap::new()),
                filters: Vec::new(),
                subscriber: root.clone(),
            };
            let subscription_id = format!("encrypted-{kind}");
            db_handler.save_subscription(&root, &subscription_id, &subscription)?;
            let event =
                EventBuilder::new(Kind::from(kind), "ciphertext").sign_with_keys(&sender_keys)?;

            assert_eq!(
                collect_notification_jobs(&event, &db_handler, &settings)?.len(),
                1,
                "encrypted kind {kind} must not depend on public graph visibility"
            );
        }

        std::fs::remove_dir_all(db_path).ok();
        Ok(())
    }

    #[test]
    fn encrypted_notifications_still_honor_direct_recipient_mutes(
    ) -> Result<(), Box<dyn Error + Send + Sync>> {
        let unique = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
        let db_path = std::env::temp_dir()
            .join(format!("nostr-notification-server-test-{unique}"))
            .to_string_lossy()
            .to_string();
        let subscriber_keys = Keys::generate();
        let sender_keys = Keys::generate();
        let subscriber = subscriber_keys.public_key().to_hex();
        let sender = sender_keys.public_key().to_hex();
        let mut settings = test_settings(db_path.clone());
        settings.social_graph_root_pubkey = subscriber.clone();
        let db_handler = Arc::new(DbHandler::new(&settings)?);
        let mute_event = EventBuilder::new(Kind::from(10_000), "")
            .tags([Tag::public_key(sender_keys.public_key())])
            .sign_with_keys(&subscriber_keys)?;
        db_handler.handle_mute_list_event(&mute_event)?;

        let subscription = Subscription {
            webhooks: vec!["https://example.invalid/hook".to_string()],
            web_push_subscriptions: Vec::new(),
            fcm_tokens: Vec::new(),
            apns_tokens: Vec::new(),
            apns_topic: None,
            apns_environment: None,
            background_authors: Vec::new(),
            social_graph_filter: false,
            filter: filter(Some(vec![sender]), Some(vec![1060]), BTreeMap::new()),
            filters: Vec::new(),
            subscriber: subscriber.clone(),
        };
        db_handler.save_subscription(&subscriber, "muted-encrypted", &subscription)?;
        let event =
            EventBuilder::new(Kind::from(1060), "ciphertext").sign_with_keys(&sender_keys)?;

        assert!(collect_notification_jobs(&event, &db_handler, &settings)?.is_empty());

        std::fs::remove_dir_all(db_path).ok();
        Ok(())
    }

    #[tokio::test]
    async fn external_social_graph_skips_dead_local_writes_and_keeps_subscriber_mutes(
    ) -> Result<(), Box<dyn Error + Send + Sync>> {
        let db_path =
            std::env::temp_dir().join(format!("external-writes-{}", uuid::Uuid::new_v4()));
        let root_keys = Keys::generate();
        let in_graph_keys = Keys::generate();
        let outsider_keys = Keys::generate();
        let subscriber_keys = Keys::generate();
        let muted_keys = Keys::generate();

        let root = root_keys.public_key().to_hex();
        let in_graph = in_graph_keys.public_key().to_hex();
        let outsider = outsider_keys.public_key().to_hex();
        let subscriber = subscriber_keys.public_key().to_hex();
        let muted = muted_keys.public_key().to_hex();

        let mut settings = test_settings(db_path.to_string_lossy().into_owned());
        settings.use_social_graph = true;
        settings.social_graph_root_pubkey = root.clone();

        // Write a tiny v2 binary snapshot containing only root -> in_graph.
        let mut binary = vec![2, 2];
        for key in [&root, &in_graph] {
            for idx in (0..key.len()).step_by(2) {
                binary.push(u8::from_str_radix(&key[idx..idx + 2], 16)?);
            }
            binary.push(if key == &root { 1 } else { 2 });
        }
        binary.extend([1, 1, 0, 1, 2, 0]);

        let mut db = DbHandler::new(&settings)?;
        db.set_external_social_graph_for_test(
            crate::external_social_graph::ExternalSocialGraph::from_social_graph_binary(
                &root, &binary,
            )?,
        );
        let db = Arc::new(db);

        // Save a subscription for subscriber so subscriber is watched.
        let sub = Subscription {
            webhooks: vec!["https://example.invalid/hook".into()],
            web_push_subscriptions: Vec::new(),
            fcm_tokens: Vec::new(),
            apns_tokens: Vec::new(),
            apns_topic: None,
            apns_environment: None,
            background_authors: Vec::new(),
            social_graph_filter: false,
            filter: filter(Some(vec![muted.clone()]), Some(vec![1060]), BTreeMap::new()),
            filters: Vec::new(),
            subscriber: subscriber.clone(),
        };
        db.save_subscription(&subscriber, "sub-1", &sub)?;

        // 1. ContactList must NOT write to local social_graph when external graph is active.
        let contact_event = EventBuilder::new(Kind::ContactList, "")
            .tags([Tag::public_key(outsider_keys.public_key())])
            .sign_with_keys(&root_keys)?;
        handle_incoming_event(&contact_event, db.clone(), &settings).await?;
        assert!(
            !db.social_graph.is_following(&root, &outsider)?,
            "local social_graph must not be written when external social graph is active"
        );

        // 2. Metadata for out-of-graph unwatched user is skipped; in-graph user is persisted.
        let outsider_meta = EventBuilder::new(Kind::Metadata, r#"{"name":"SpamBot"}"#)
            .sign_with_keys(&outsider_keys)?;
        let in_graph_meta = EventBuilder::new(Kind::Metadata, r#"{"name":"Alice"}"#)
            .sign_with_keys(&in_graph_keys)?;
        handle_incoming_event(&outsider_meta, db.clone(), &settings).await?;
        handle_incoming_event(&in_graph_meta, db.clone(), &settings).await?;
        assert_eq!(db.profiles.get_name(&outsider)?, None);
        assert_eq!(db.profiles.get_name(&in_graph)?.as_deref(), Some("Alice"));

        // 3. Mute list for non-subscriber is skipped; mute list for active subscriber is persisted.
        let outsider_mute = EventBuilder::new(Kind::from(10_000), "")
            .tags([Tag::public_key(muted_keys.public_key())])
            .sign_with_keys(&outsider_keys)?;
        let subscriber_mute = EventBuilder::new(Kind::from(10_000), "")
            .tags([Tag::public_key(muted_keys.public_key())])
            .sign_with_keys(&subscriber_keys)?;
        handle_incoming_event(&outsider_mute, db.clone(), &settings).await?;
        handle_incoming_event(&subscriber_mute, db.clone(), &settings).await?;
        assert!(!db.recipient_has_muted_author(&outsider, &muted)?);
        assert!(db.recipient_has_muted_author(&subscriber, &muted)?);

        drop(db);
        std::fs::remove_dir_all(db_path).ok();
        Ok(())
    }
}
