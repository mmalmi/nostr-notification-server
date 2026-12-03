use crate::call_dispatch::CallDispatch;
use crate::config::Settings;
use crate::notifications::{EventPayload, NotificationPayload};
use log::{debug, error, info};
use serde::{Deserialize, Serialize};
use std::error::Error;
use std::sync::OnceLock;
use web_push::{
    ContentEncoding, IsahcWebPushClient, SubscriptionInfo, VapidSignatureBuilder, WebPushClient,
    WebPushError, WebPushMessageBuilder,
};

fn shared_web_push_client() -> Result<&'static IsahcWebPushClient, Box<dyn Error + Send + Sync>> {
    static CLIENT: OnceLock<IsahcWebPushClient> = OnceLock::new();
    if let Some(client) = CLIENT.get() {
        return Ok(client);
    }
    let client = IsahcWebPushClient::new()?;
    let _ = CLIENT.set(client);
    Ok(CLIENT.get().expect("web push client initialized"))
}

#[derive(Debug, Serialize, Deserialize, Clone, PartialEq, Eq)]
pub struct WebPushSubscription {
    pub endpoint: String,
    pub auth: String,
    pub p256dh: String,
}

impl WebPushSubscription {
    fn normalize_base64url(input: &str) -> String {
        let without_padding = input.trim_end_matches('=');

        without_padding.replace('+', "-").replace('/', "_")
    }

    pub fn normalized(&self) -> Self {
        WebPushSubscription {
            endpoint: self.endpoint.clone(),
            auth: Self::normalize_base64url(&self.auth),
            p256dh: Self::normalize_base64url(&self.p256dh),
        }
    }
}

pub async fn send_web_push(
    subscription: &WebPushSubscription,
    payload: &NotificationPayload,
    settings: &Settings,
) -> Result<bool, Box<dyn Error + Send + Sync>> {
    let call = CallDispatch::for_payload(&payload.event);
    let event_id = match &payload.event {
        EventPayload::Full(event) => event.id.to_string(),
        EventPayload::Details(details) => details.id.clone(),
    };

    if !call.is_call() {
        info!(
            "Sending web push notification{}",
            if event_id.is_empty() {
                String::new()
            } else {
                format!(" for event: {}", event_id)
            }
        );
    }

    let normalized = subscription.normalized();

    let subscription_info =
        SubscriptionInfo::new(&normalized.endpoint, &normalized.p256dh, &normalized.auth);

    let content = serde_json::to_vec(payload)?;

    debug!("Creating VAPID signature builder");
    let sig_builder =
        VapidSignatureBuilder::from_pem(settings.vapid_private_key.as_bytes(), &subscription_info)?;

    debug!("Building web push message");
    let mut builder = WebPushMessageBuilder::new(&subscription_info);
    builder.set_payload(ContentEncoding::Aes128Gcm, &content);

    debug!("Building VAPID signature");
    let signature = sig_builder.build().map_err(|e| {
        if !call.is_call() {
            error!("Failed to build VAPID signature: {}", e);
        }
        e
    })?;
    builder.set_vapid_signature(signature);

    debug!("Building final web push message");
    let message = builder.build().map_err(|e| {
        if !call.is_call() {
            error!("Failed to build web push message: {}", e);
        }
        e
    })?;

    if !call.is_call() {
        debug!(
            "Sending push notification to endpoint: {}",
            subscription.endpoint
        );
    }
    let client = shared_web_push_client()?;
    let result = client.send(message).await;

    match result {
        Ok(response) => {
            if !call.is_call() {
                debug!("Push notification response: {:?}", response);
            }
            info!("Web push notification sent successfully");
            Ok(false)
        }
        Err(e) => {
            let should_remove = matches!(
                e,
                WebPushError::EndpointNotValid | WebPushError::EndpointNotFound
            );
            if !call.is_call() {
                info!("Failed to send push notification: {}", e);
            }
            Ok(should_remove)
        }
    }
}
