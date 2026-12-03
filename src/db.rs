use crate::config::Settings;
use crate::external_social_graph::ExternalSocialGraph;
use crate::subscription::Subscription;
use crate::web_push::WebPushSubscription;
use heed::byteorder::BigEndian;
use heed::types::*;
use heed::{Database, Env, EnvOpenOptions};
use log::{debug, warn};
use nostr_sdk::{Event, FromBech32, PublicKey};
use nostr_social_graph::{ProfileHandler, SerializedSocialGraph, SocialGraph};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::error::Error as StdError;
use std::fs;
use std::sync::RwLock;
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Default)]
struct SubscriptionWatchIndex {
    subscribers: HashMap<String, usize>,
    authors: HashMap<String, usize>,
    p_tags: HashMap<String, usize>,
}

impl SubscriptionWatchIndex {
    fn add_subscription(&mut self, owner_pubkey: &str, subscription: &Subscription) {
        Self::update_subscription(self, owner_pubkey, subscription, true);
    }

    fn remove_subscription(&mut self, owner_pubkey: &str, subscription: &Subscription) {
        Self::update_subscription(self, owner_pubkey, subscription, false);
    }

    fn update_subscription(
        &mut self,
        owner_pubkey: &str,
        subscription: &Subscription,
        add: bool,
    ) {
        let mut subscribers = HashSet::new();
        if !owner_pubkey.is_empty() {
            subscribers.insert(owner_pubkey);
        }
        if !subscription.subscriber.is_empty() {
            subscribers.insert(subscription.subscriber.as_str());
        }
        for key in subscribers {
            Self::adjust_count(&mut self.subscribers, key, add);
        }

        let mut authors = HashSet::new();
        let mut p_tags = HashSet::new();
        for filter in subscription.effective_filters() {
            if let Some(filter_authors) = &filter.authors {
                for author in filter_authors {
                    authors.insert(author.as_str());
                }
            }
            if let Some(filter_p_tags) = filter.tags.get("#p") {
                for p_tag in filter_p_tags {
                    p_tags.insert(p_tag.as_str());
                }
            }
        }
        for author in authors {
            Self::adjust_count(&mut self.authors, author, add);
        }
        for p_tag in p_tags {
            Self::adjust_count(&mut self.p_tags, p_tag, add);
        }
    }

    fn adjust_count(map: &mut HashMap<String, usize>, key: &str, add: bool) {
        if add {
            if let Some(count) = map.get_mut(key) {
                *count += 1;
            } else {
                map.insert(key.to_owned(), 1);
            }
        } else if let Some(count) = map.get_mut(key) {
            if *count <= 1 {
                map.remove(key);
            } else {
                *count -= 1;
            }
        }
    }
}

pub struct DbHandler {
    pub env: Env,
    pub subscriptions: Database<Str, Bytes>,
    subscriptions_by_p_tag_and_id: Database<Str, Str>,
    subscriptions_by_pubkey_and_id: Database<Str, Str>,
    subscriptions_by_author_and_id: Database<Str, Str>,
    subscriptions_by_web_push_endpoint_and_id: Database<Str, Str>,
    subscriptions_by_fcm_token_and_id: Database<Str, Str>,
    subscriptions_by_apns_token_and_id: Database<Str, Str>,
    pub social_graph: SocialGraph,
    pub profiles: ProfileHandler,
    metadata: Database<Str, Bytes>,
    seen_events: Database<Str, Bytes>,
    recipient_muted_pubkeys: Database<Str, SerdeBincode<HashSet<String>>>,
    recipient_mute_list_created_at: Database<Str, U64<BigEndian>>,
    push_target_rate_limits: Database<Str, SerdeBincode<PushTargetRateLimitState>>,
    external_social_graph: Option<ExternalSocialGraph>,
    social_graph_root_pubkey: String,
    watch_index: RwLock<SubscriptionWatchIndex>,
}

const PUSH_TARGET_INDEX_VERSION_KEY: &str = "push_target_indices_version";
const PUSH_TARGET_INDEX_VERSION: &[u8] = b"2";

#[derive(Clone, Copy)]
enum PushTargetKind {
    WebPush,
    Fcm,
    Apns,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
struct PushTargetRateLimitState {
    tokens: u32,
    last_refill_at: u64,
}

impl DbHandler {
    pub fn new(settings: &Settings) -> Result<Self, Box<dyn StdError + Send + Sync>> {
        fs::create_dir_all(&settings.db_path)?;

        let environment = unsafe {
            EnvOpenOptions::new()
                .map_size(settings.db_map_size)
                .max_dbs(32)
                .open(&settings.db_path)?
        };

        let (
            subscriptions,
            subscriptions_by_p_tag_and_id,
            subscriptions_by_pubkey_and_id,
            subscriptions_by_author_and_id,
            subscriptions_by_web_push_endpoint_and_id,
            subscriptions_by_fcm_token_and_id,
            subscriptions_by_apns_token_and_id,
            metadata,
            seen_events,
            recipient_muted_pubkeys,
            recipient_mute_list_created_at,
            push_target_rate_limits,
        ) = {
            let mut wtxn = environment.write_txn()?;
            let subscriptions = environment.create_database(&mut wtxn, Some("subscriptions"))?;
            let subscriptions_by_p_tag_and_id =
                environment.create_database(&mut wtxn, Some("subscriptions_by_p_tag_and_id"))?;
            let subscriptions_by_pubkey_and_id =
                environment.create_database(&mut wtxn, Some("subscriptions_by_pubkey_and_id"))?;
            let subscriptions_by_author_and_id =
                environment.create_database(&mut wtxn, Some("subscriptions_by_author_and_id"))?;
            let subscriptions_by_web_push_endpoint_and_id = environment
                .create_database(&mut wtxn, Some("subscriptions_by_web_push_endpoint_and_id"))?;
            let subscriptions_by_fcm_token_and_id = environment
                .create_database(&mut wtxn, Some("subscriptions_by_fcm_token_and_id"))?;
            let subscriptions_by_apns_token_and_id = environment
                .create_database(&mut wtxn, Some("subscriptions_by_apns_token_and_id"))?;
            let metadata = environment.create_database(&mut wtxn, Some("metadata"))?;
            let seen_events = environment.create_database(&mut wtxn, Some("seen_events"))?;
            let recipient_muted_pubkeys =
                environment.create_database(&mut wtxn, Some("recipient_muted_pubkeys"))?;
            let recipient_mute_list_created_at =
                environment.create_database(&mut wtxn, Some("recipient_mute_list_created_at"))?;
            let push_target_rate_limits =
                environment.create_database(&mut wtxn, Some("push_target_rate_limits"))?;
            wtxn.commit()?;
            (
                subscriptions,
                subscriptions_by_p_tag_and_id,
                subscriptions_by_pubkey_and_id,
                subscriptions_by_author_and_id,
                subscriptions_by_web_push_endpoint_and_id,
                subscriptions_by_fcm_token_and_id,
                subscriptions_by_apns_token_and_id,
                metadata,
                seen_events,
                recipient_muted_pubkeys,
                recipient_mute_list_created_at,
                push_target_rate_limits,
            )
        };

        let root_pubkey = &settings.social_graph_root_pubkey;
        let root_hex = if root_pubkey.starts_with("npub") {
            PublicKey::from_bech32(root_pubkey)
                .map_err(|e| {
                    Box::new(std::io::Error::other(e.to_string()))
                        as Box<dyn StdError + Send + Sync>
                })?
                .to_hex()
        } else {
            root_pubkey.to_string()
        };

        let social_graph = SocialGraph::new(
            &root_hex,
            environment.clone(),
            None as Option<SerializedSocialGraph>,
        )
        .map_err(|e| {
            let err_string = e.to_string();
            Box::new(std::io::Error::other(err_string)) as Box<dyn StdError + Send + Sync>
        })?;

        let profiles = ProfileHandler::new(environment.clone()).map_err(|e| {
            let err_string = e.to_string();
            Box::new(std::io::Error::other(err_string)) as Box<dyn StdError + Send + Sync>
        })?;

        let hashtree_cache_dir = std::path::Path::new(&settings.db_path).join("hashtree-blocks");
        let external_social_graph = settings
            .social_graph_snapshot_path
            .as_deref()
            .filter(|path| !path.trim().is_empty())
            .map(|path| {
                ExternalSocialGraph::open_with_cache_dir(
                    path,
                    &root_hex,
                    Some(hashtree_cache_dir.clone()),
                )
            })
            .transpose()?;

        let handler = Self {
            env: environment,
            subscriptions,
            subscriptions_by_p_tag_and_id,
            subscriptions_by_pubkey_and_id,
            subscriptions_by_author_and_id,
            subscriptions_by_web_push_endpoint_and_id,
            subscriptions_by_fcm_token_and_id,
            subscriptions_by_apns_token_and_id,
            social_graph,
            profiles,
            metadata,
            seen_events,
            recipient_muted_pubkeys,
            recipient_mute_list_created_at,
            push_target_rate_limits,
            external_social_graph,
            social_graph_root_pubkey: root_hex,
            watch_index: RwLock::new(SubscriptionWatchIndex::default()),
        };

        handler.ensure_push_target_indices()?;
        handler.rebuild_watch_index()?;
        Ok(handler)
    }

    fn rebuild_watch_index(&self) -> Result<(), Box<dyn StdError + Send + Sync>> {
        let rtxn = self.env.read_txn()?;
        let mut index = SubscriptionWatchIndex::default();
        for entry in self.subscriptions_by_pubkey_and_id.iter(&rtxn)? {
            let (key, _) = entry?;
            if let Some((owner_pubkey, id)) = key.split_once(':') {
                if let Some(bytes) = self.subscriptions.get(&rtxn, id)? {
                    match Subscription::deserialize(bytes) {
                        Ok(subscription) => index.add_subscription(owner_pubkey, &subscription),
                        Err(error) => warn!(
                            "Skipping corrupt subscription {} while building watch index: {}",
                            id, error
                        ),
                    }
                }
            }
        }
        drop(rtxn);
        *self
            .watch_index
            .write()
            .map_err(|_| "watch index lock poisoned")? = index;
        Ok(())
    }

    pub fn uses_external_social_graph(&self) -> bool {
        self.external_social_graph.is_some()
    }

    #[cfg(test)]
    pub(crate) fn set_external_social_graph_for_test(&mut self, graph: ExternalSocialGraph) {
        self.external_social_graph = Some(graph);
    }

    pub fn has_subscriber(&self, pubkey: &str) -> bool {
        self.watch_index
            .read()
            .map(|index| index.subscribers.contains_key(pubkey))
            .unwrap_or(true)
    }

    pub fn is_watched_pubkey(&self, pubkey: &str) -> bool {
        self.watch_index
            .read()
            .map(|index| {
                index.subscribers.contains_key(pubkey)
                    || index.authors.contains_key(pubkey)
                    || index.p_tags.contains_key(pubkey)
            })
            .unwrap_or(true)
    }

    pub fn has_watched_author(&self, author: &str) -> bool {
        self.watch_index
            .read()
            .map(|index| index.authors.contains_key(author))
            .unwrap_or(true)
    }

    pub fn has_watched_p_tag(&self, p_tag: &str) -> bool {
        self.watch_index
            .read()
            .map(|index| index.p_tags.contains_key(p_tag))
            .unwrap_or(true)
    }

    /// Look up subscriptions matching the event's author and `#p` tags using
    /// the in-memory watch index to skip LMDB on non-matching firehose events,
    /// and a single shared read transaction when at least one key matches.
    pub fn get_candidate_subscriptions(
        &self,
        author: &str,
        p_tags: &[&str],
    ) -> Result<(Vec<(String, Subscription)>, Vec<(String, Subscription)>), Box<dyn StdError + Send + Sync>>
    {
        let (author_watched, matched_p_tags) = {
            let index = self
                .watch_index
                .read()
                .map_err(|_| "watch index lock poisoned")?;
            let author_watched = index.authors.contains_key(author);
            let mut matched = Vec::new();
            for &p_tag in p_tags {
                if index.p_tags.contains_key(p_tag) {
                    matched.push(p_tag);
                }
            }
            (author_watched, matched)
        };

        if !author_watched && matched_p_tags.is_empty() {
            return Ok((Vec::new(), Vec::new()));
        }

        let rtxn = self.env.read_txn()?;
        let author_subs = if author_watched {
            self.get_indexed_subscriptions_with_txn(
                &rtxn,
                &self.subscriptions_by_author_and_id,
                author,
            )?
        } else {
            Vec::new()
        };

        let mut p_tag_subs = Vec::new();
        for p_tag in matched_p_tags {
            let subs = self.get_indexed_subscriptions_with_txn(
                &rtxn,
                &self.subscriptions_by_p_tag_and_id,
                p_tag,
            )?;
            p_tag_subs.extend(subs);
        }

        Ok((author_subs, p_tag_subs))
    }

    pub fn get_subscriptions_for_pubkey(
        &self,
        pubkey: &str,
    ) -> Result<Vec<(String, Subscription)>, Box<dyn std::error::Error + Send + Sync>> {
        self.get_indexed_subscriptions(&self.subscriptions_by_pubkey_and_id, pubkey)
    }

    fn get_indexed_subscriptions(
        &self,
        index: &Database<Str, Str>,
        value: &str,
    ) -> Result<Vec<(String, Subscription)>, Box<dyn StdError + Send + Sync>> {
        let rtxn = self.env.read_txn()?;
        self.get_indexed_subscriptions_with_txn(&rtxn, index, value)
    }

    fn get_indexed_subscriptions_with_txn(
        &self,
        rtxn: &heed::RoTxn<'_>,
        index: &Database<Str, Str>,
        value: &str,
    ) -> Result<Vec<(String, Subscription)>, Box<dyn StdError + Send + Sync>> {
        let prefix = format!("{value}:");
        let mut subscriptions = Vec::new();
        for entry in index.prefix_iter(rtxn, &prefix)? {
            let (key, _) = entry?;
            let id = &key[prefix.len()..];
            if let Some(bytes) = self.subscriptions.get(rtxn, id)? {
                subscriptions.push((id.to_string(), Subscription::deserialize(bytes)?));
            }
        }
        Ok(subscriptions)
    }

    pub fn get_subscription(
        &self,
        pubkey: &str,
        id: &str,
    ) -> Result<Option<Subscription>, Box<dyn std::error::Error + Send + Sync>> {
        let rtxn = self.env.read_txn()?;

        // First check if this subscription belongs to the pubkey
        let index_key = format!("{}:{}", pubkey, id);
        if self
            .subscriptions_by_pubkey_and_id
            .get(&rtxn, &index_key)?
            .is_none()
        {
            return Ok(None);
        }

        match self.subscriptions.get(&rtxn, id)? {
            Some(bytes) => {
                let subscription = Subscription::deserialize(bytes)?;
                Ok(Some(subscription))
            }
            None => Ok(None),
        }
    }

    pub fn save_subscription(
        &self,
        pubkey: &str,
        id: &str,
        subscription: &Subscription,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let mut wtxn = self.env.write_txn()?;

        let mut watch_deltas: Vec<(String, Option<Subscription>, Option<Subscription>)> = Vec::new();

        // For existing subscriptions, verify ownership and clean up old indices.
        let mut replaced_subscription = None;
        if let Some(old_sub_bytes) = self.subscriptions.get(&wtxn, id)? {
            let index_key = format!("{}:{}", pubkey, id);
            if self
                .subscriptions_by_pubkey_and_id
                .get(&wtxn, &index_key)?
                .is_none()
            {
                return Err("Subscription not found or unauthorized".into());
            }

            if let Ok(old_sub) = Subscription::deserialize(old_sub_bytes) {
                self.delete_subscription_indices(&mut wtxn, pubkey, id, &old_sub)?;
                replaced_subscription = Some(old_sub);
            }
        }

        let mut stored_subscription = subscription.clone();
        normalize_web_push_subscription_list(&mut stored_subscription.web_push_subscriptions);
        normalize_push_token_list(&mut stored_subscription.fcm_tokens);
        normalize_push_token_list(&mut stored_subscription.apns_tokens);

        let claimed_web_push_endpoints =
            normalized_web_push_endpoints(&stored_subscription.web_push_subscriptions);
        let claimed_fcm_tokens = normalized_push_tokens(&stored_subscription.fcm_tokens);
        let claimed_apns_tokens = normalized_push_tokens(&stored_subscription.apns_tokens);

        if !claimed_web_push_endpoints.is_empty()
            || !claimed_fcm_tokens.is_empty()
            || !claimed_apns_tokens.is_empty()
        {
            self.evict_push_target_owners(
                &mut wtxn,
                id,
                &stored_subscription,
                &claimed_web_push_endpoints,
                &claimed_fcm_tokens,
                &claimed_apns_tokens,
                &mut watch_deltas,
            )?;
        }

        let data = stored_subscription.serialize()?;

        // Save subscription by ID in main db.
        self.subscriptions.put(&mut wtxn, id, &data)?;
        self.put_subscription_indices(&mut wtxn, pubkey, id, &stored_subscription)?;
        watch_deltas.push((
            pubkey.to_string(),
            replaced_subscription,
            Some(stored_subscription),
        ));

        debug!("Saving subscription with id: {}", id);
        let mut watch = self
            .watch_index
            .write()
            .map_err(|_| "watch index lock poisoned")?;
        wtxn.commit()?;
        for (owner, removed, added) in watch_deltas {
            if let Some(removed) = removed.as_ref() {
                watch.remove_subscription(&owner, removed);
            }
            if let Some(added) = added.as_ref() {
                watch.add_subscription(&owner, added);
            }
        }
        Ok(())
    }

    pub fn delete_subscription(
        &self,
        pubkey: &str,
        id: &str,
    ) -> Result<bool, Box<dyn std::error::Error + Send + Sync>> {
        let mut wtxn = self.env.write_txn()?;
        let index_key = format!("{pubkey}:{id}");
        // Check ownership in the same transaction that removes the record.
        if self
            .subscriptions_by_pubkey_and_id
            .get(&wtxn, &index_key)?
            .is_none()
        {
            return Ok(false);
        }
        let existing = self
            .subscriptions
            .get(&wtxn, id)?
            .map(Subscription::deserialize)
            .transpose()?;
        let existed = self.subscriptions.delete(&mut wtxn, id)?;

        if let Some(subscription) = existing.as_ref() {
            self.delete_subscription_indices(&mut wtxn, pubkey, id, subscription)?;
        } else {
            self.subscriptions_by_pubkey_and_id
                .delete(&mut wtxn, &index_key)?;
        }

        let mut watch = self
            .watch_index
            .write()
            .map_err(|_| "watch index lock poisoned")?;
        wtxn.commit()?;
        if let Some(subscription) = existing.as_ref() {
            watch.remove_subscription(pubkey, subscription);
        }
        Ok(existed)
    }

    /// Apply delivery failures to the current record without restoring an older
    /// caller filter, overwriting new targets, or recreating a deleted record.
    pub fn remove_invalid_push_targets(
        &self,
        id: &str,
        attempted: &Subscription,
        web_push_endpoints: &[String],
        fcm_tokens: &[String],
        apns_tokens: &[String],
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let mut wtxn = self.env.write_txn()?;
        let Some(bytes) = self.subscriptions.get(&wtxn, id)? else {
            return Ok(());
        };
        let current = Subscription::deserialize(bytes)?;
        if current.subscriber != attempted.subscriber {
            return Ok(());
        }

        let mut updated = current.clone();
        updated.web_push_subscriptions.retain(|target| {
            !web_push_endpoints
                .iter()
                .any(|endpoint| endpoint == target.endpoint.trim())
                || !attempted.web_push_subscriptions.iter().any(|old| {
                    old.endpoint.trim() == target.endpoint.trim()
                        && old.auth == target.auth
                        && old.p256dh == target.p256dh
                })
        });
        // Mobile tokens have no registration generation in the stored schema.
        // Changed tokens/channels are preserved; identical re-registrations are
        // indistinguishable from the target used by the failed attempt.
        if current.is_call_subscription() == attempted.is_call_subscription() {
            updated.fcm_tokens.retain(|token| {
                !fcm_tokens.iter().any(|invalid| invalid == token.trim())
                    || !attempted
                        .fcm_tokens
                        .iter()
                        .any(|old| old.trim() == token.trim())
            });
            if current.apns_topic == attempted.apns_topic
                && current.apns_environment == attempted.apns_environment
            {
                updated.apns_tokens.retain(|token| {
                    !apns_tokens.iter().any(|invalid| invalid == token.trim())
                        || !attempted
                            .apns_tokens
                            .iter()
                            .any(|old| old.trim() == token.trim())
                });
            }
        }

        if updated.web_push_subscriptions.len() == current.web_push_subscriptions.len()
            && updated.fcm_tokens.len() == current.fcm_tokens.len()
            && updated.apns_tokens.len() == current.apns_tokens.len()
        {
            return Ok(());
        }

        let deleted = updated.is_empty();
        self.delete_subscription_indices(&mut wtxn, &current.subscriber, id, &current)?;
        if deleted {
            self.subscriptions.delete(&mut wtxn, id)?;
        } else {
            self.subscriptions
                .put(&mut wtxn, id, &updated.serialize()?)?;
            self.put_subscription_indices(&mut wtxn, &updated.subscriber, id, &updated)?;
        }
        let mut watch = self
            .watch_index
            .write()
            .map_err(|_| "watch index lock poisoned")?;
        wtxn.commit()?;
        if deleted {
            watch.remove_subscription(&current.subscriber, &current);
        }
        Ok(())
    }

    fn put_subscription_indices(
        &self,
        wtxn: &mut heed::RwTxn<'_>,
        pubkey: &str,
        id: &str,
        subscription: &Subscription,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let index_key = format!("{}:{}", pubkey, id);
        self.subscriptions_by_pubkey_and_id
            .put(wtxn, &index_key, "")?;

        for filter in subscription.effective_filters() {
            // Update p-tag index
            if let Some(p_tags) = filter.tags.get("#p") {
                debug!("Found #p tags in subscription: {:?}", p_tags);
                for p_value in p_tags.iter() {
                    debug!("Processing p tag value: {}", p_value);
                    let index_key = format!("{}:{}", p_value, id);
                    self.subscriptions_by_p_tag_and_id
                        .put(wtxn, &index_key, "")?;
                    debug!("Added subscription to p tag index with key {}", index_key);
                }
            }

            // Add author indices
            if let Some(authors) = &filter.authors {
                for author in authors.iter() {
                    let index_key = format!("{}:{}", author, id);
                    self.subscriptions_by_author_and_id
                        .put(wtxn, &index_key, "")?;
                    debug!("Added subscription to author index with key {}", index_key);
                }
            }
        }

        self.put_push_target_indices(wtxn, id, subscription)?;

        Ok(())
    }

    fn delete_subscription_indices(
        &self,
        wtxn: &mut heed::RwTxn<'_>,
        pubkey: &str,
        id: &str,
        subscription: &Subscription,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let index_key = format!("{}:{}", pubkey, id);
        self.subscriptions_by_pubkey_and_id
            .delete(wtxn, &index_key)?;

        for filter in subscription.effective_filters() {
            if let Some(p_tags) = filter.tags.get("#p") {
                for p_value in p_tags.iter() {
                    let index_key = format!("{}:{}", p_value, id);
                    self.subscriptions_by_p_tag_and_id
                        .delete(wtxn, &index_key)?;
                }
            }

            if let Some(authors) = &filter.authors {
                for author in authors.iter() {
                    let index_key = format!("{}:{}", author, id);
                    self.subscriptions_by_author_and_id
                        .delete(wtxn, &index_key)?;
                }
            }
        }

        self.delete_push_target_indices(wtxn, id, subscription)?;

        Ok(())
    }

    fn push_target_database(&self, kind: PushTargetKind) -> &Database<Str, Str> {
        match kind {
            PushTargetKind::WebPush => &self.subscriptions_by_web_push_endpoint_and_id,
            PushTargetKind::Fcm => &self.subscriptions_by_fcm_token_and_id,
            PushTargetKind::Apns => &self.subscriptions_by_apns_token_and_id,
        }
    }

    fn put_push_target_indices(
        &self,
        wtxn: &mut heed::RwTxn<'_>,
        id: &str,
        subscription: &Subscription,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        for endpoint in normalized_web_push_endpoints(&subscription.web_push_subscriptions) {
            let index_key = push_target_index_key(&endpoint, id);
            self.subscriptions_by_web_push_endpoint_and_id
                .put(wtxn, &index_key, "")?;
        }

        for token in normalized_push_tokens(&subscription.fcm_tokens) {
            let index_key = push_target_index_key(&token, id);
            self.subscriptions_by_fcm_token_and_id
                .put(wtxn, &index_key, "")?;
        }

        for token in normalized_push_tokens(&subscription.apns_tokens) {
            let index_key = push_target_index_key(&token, id);
            self.subscriptions_by_apns_token_and_id
                .put(wtxn, &index_key, "")?;
        }

        Ok(())
    }

    fn delete_push_target_indices(
        &self,
        wtxn: &mut heed::RwTxn<'_>,
        id: &str,
        subscription: &Subscription,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        for endpoint in normalized_web_push_endpoints(&subscription.web_push_subscriptions) {
            let index_key = push_target_index_key(&endpoint, id);
            self.subscriptions_by_web_push_endpoint_and_id
                .delete(wtxn, &index_key)?;
        }

        for token in normalized_push_tokens(&subscription.fcm_tokens) {
            let index_key = push_target_index_key(&token, id);
            self.subscriptions_by_fcm_token_and_id
                .delete(wtxn, &index_key)?;
        }

        for token in normalized_push_tokens(&subscription.apns_tokens) {
            let index_key = push_target_index_key(&token, id);
            self.subscriptions_by_apns_token_and_id
                .delete(wtxn, &index_key)?;
        }

        Ok(())
    }

    fn subscription_ids_for_push_targets(
        &self,
        wtxn: &heed::RwTxn<'_>,
        kind: PushTargetKind,
        targets: &HashSet<String>,
    ) -> Result<HashSet<String>, Box<dyn std::error::Error + Send + Sync>> {
        let mut ids = HashSet::new();
        let db = self.push_target_database(kind);

        for target in targets {
            let prefix = push_target_index_prefix(target);
            for result in db.prefix_iter(wtxn, &prefix)? {
                let (key, _) = result?;
                if let Some(id) = key.strip_prefix(&prefix) {
                    ids.insert(id.to_string());
                }
            }
        }

        Ok(ids)
    }

    fn evict_push_target_owners(
        &self,
        wtxn: &mut heed::RwTxn<'_>,
        current_id: &str,
        current_subscription: &Subscription,
        claimed_web_push_endpoints: &HashSet<String>,
        claimed_fcm_tokens: &HashSet<String>,
        claimed_apns_tokens: &HashSet<String>,
        watch_deltas: &mut Vec<(String, Option<Subscription>, Option<Subscription>)>,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let mut touched_ids = self.subscription_ids_for_push_targets(
            wtxn,
            PushTargetKind::WebPush,
            claimed_web_push_endpoints,
        )?;
        touched_ids.extend(self.subscription_ids_for_push_targets(
            wtxn,
            PushTargetKind::Fcm,
            claimed_fcm_tokens,
        )?);
        touched_ids.extend(self.subscription_ids_for_push_targets(
            wtxn,
            PushTargetKind::Apns,
            claimed_apns_tokens,
        )?);
        touched_ids.remove(current_id);

        for other_id in touched_ids {
            let Some(bytes) = self.subscriptions.get(wtxn, &other_id)? else {
                self.delete_push_target_index_keys(
                    wtxn,
                    &other_id,
                    claimed_web_push_endpoints,
                    claimed_fcm_tokens,
                    claimed_apns_tokens,
                )?;
                continue;
            };

            let original_sub = Subscription::deserialize(bytes)?;
            // One FCM token serves both calls and messages. Keep those separate
            // filters for the same account; account switches still evict both.
            if original_sub.subscriber == current_subscription.subscriber
                && original_sub.is_call_subscription()
                    != current_subscription.is_call_subscription()
            {
                continue;
            }
            let mut other_sub = original_sub.clone();
            let mut web_push_changed =
                normalize_web_push_subscription_list(&mut other_sub.web_push_subscriptions);
            web_push_changed |= retain_web_push_endpoints_not_in_set(
                &mut other_sub.web_push_subscriptions,
                claimed_web_push_endpoints,
            );
            let mut fcm_changed = normalize_push_token_list(&mut other_sub.fcm_tokens);
            fcm_changed |= retain_tokens_not_in_set(&mut other_sub.fcm_tokens, claimed_fcm_tokens);
            let mut apns_changed = normalize_push_token_list(&mut other_sub.apns_tokens);
            apns_changed |=
                retain_tokens_not_in_set(&mut other_sub.apns_tokens, claimed_apns_tokens);

            if !web_push_changed && !fcm_changed && !apns_changed {
                self.delete_push_target_index_keys(
                    wtxn,
                    &other_id,
                    claimed_web_push_endpoints,
                    claimed_fcm_tokens,
                    claimed_apns_tokens,
                )?;
                continue;
            }

            self.delete_subscription_indices(
                wtxn,
                &original_sub.subscriber,
                &other_id,
                &original_sub,
            )?;

            if other_sub.is_empty() {
                self.subscriptions.delete(wtxn, &other_id)?;
                watch_deltas.push((original_sub.subscriber.clone(), Some(original_sub), None));
                debug!(
                    "Deleted empty subscription {} after push target moved to {}",
                    other_id, current_id
                );
            } else {
                let data = other_sub.serialize()?;
                self.subscriptions.put(wtxn, &other_id, &data)?;
                self.put_subscription_indices(wtxn, &other_sub.subscriber, &other_id, &other_sub)?;
                watch_deltas.push((
                    original_sub.subscriber.clone(),
                    Some(original_sub),
                    Some(other_sub),
                ));
                debug!(
                    "Removed moved push target from subscription {} while saving {}",
                    other_id, current_id
                );
            }
        }

        Ok(())
    }

    fn delete_push_target_index_keys(
        &self,
        wtxn: &mut heed::RwTxn<'_>,
        id: &str,
        web_push_endpoints: &HashSet<String>,
        fcm_tokens: &HashSet<String>,
        apns_tokens: &HashSet<String>,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        for endpoint in web_push_endpoints {
            let index_key = push_target_index_key(endpoint, id);
            self.subscriptions_by_web_push_endpoint_and_id
                .delete(wtxn, &index_key)?;
        }
        for token in fcm_tokens {
            let index_key = push_target_index_key(token, id);
            self.subscriptions_by_fcm_token_and_id
                .delete(wtxn, &index_key)?;
        }
        for token in apns_tokens {
            let index_key = push_target_index_key(token, id);
            self.subscriptions_by_apns_token_and_id
                .delete(wtxn, &index_key)?;
        }
        Ok(())
    }

    fn ensure_push_target_indices(&self) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        {
            let rtxn = self.env.read_txn()?;
            if self
                .metadata
                .get(&rtxn, PUSH_TARGET_INDEX_VERSION_KEY)?
                .is_some_and(|version| version == PUSH_TARGET_INDEX_VERSION)
            {
                return Ok(());
            }
        }

        self.rebuild_push_target_indices()
    }

    fn rebuild_push_target_indices(&self) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let subscriptions = {
            let rtxn = self.env.read_txn()?;
            let mut subscriptions = Vec::new();
            for result in self.subscriptions.iter(&rtxn)? {
                let (id, bytes) = result?;
                match Subscription::deserialize(bytes) {
                    Ok(subscription) => subscriptions.push((id.to_string(), subscription)),
                    Err(error) => warn!(
                        "Skipping subscription {} during push target index rebuild: {}",
                        id, error
                    ),
                }
            }
            subscriptions
        };

        let mut owner_by_web_push_endpoint = HashMap::new();
        let mut account_by_fcm_token = HashMap::new();
        let mut account_by_apns_token = HashMap::new();
        let mut owner_by_fcm_token = HashMap::new();
        let mut owner_by_call_fcm_token = HashMap::new();
        let mut owner_by_apns_token = HashMap::new();
        let mut owner_by_call_apns_token = HashMap::new();
        let mut wtxn = self.env.write_txn()?;
        self.subscriptions_by_web_push_endpoint_and_id
            .clear(&mut wtxn)?;
        self.subscriptions_by_fcm_token_and_id.clear(&mut wtxn)?;
        self.subscriptions_by_apns_token_and_id.clear(&mut wtxn)?;

        for (id, original_subscription) in subscriptions {
            let mut subscription = original_subscription.clone();
            let mut changed =
                normalize_web_push_subscription_list(&mut subscription.web_push_subscriptions);
            changed |= normalize_push_token_list(&mut subscription.fcm_tokens);
            changed |= normalize_push_token_list(&mut subscription.apns_tokens);
            changed |= retain_first_web_push_endpoint_owner(
                &mut subscription.web_push_subscriptions,
                &mut owner_by_web_push_endpoint,
                &id,
            );
            let call_subscription = subscription.is_call_subscription();
            // Channels may share a token only within the same account, including
            // when repairing indices created by an older server version.
            changed |= retain_first_push_token_owner(
                &mut subscription.fcm_tokens,
                &mut account_by_fcm_token,
                &subscription.subscriber,
            );
            changed |= retain_first_push_token_owner(
                &mut subscription.apns_tokens,
                &mut account_by_apns_token,
                &subscription.subscriber,
            );
            changed |= retain_first_push_token_owner(
                &mut subscription.fcm_tokens,
                if call_subscription {
                    &mut owner_by_call_fcm_token
                } else {
                    &mut owner_by_fcm_token
                },
                &id,
            );
            changed |= retain_first_push_token_owner(
                &mut subscription.apns_tokens,
                if call_subscription {
                    &mut owner_by_call_apns_token
                } else {
                    &mut owner_by_apns_token
                },
                &id,
            );

            if changed && subscription.is_empty() {
                self.subscriptions.delete(&mut wtxn, &id)?;
                self.delete_subscription_indices(
                    &mut wtxn,
                    &original_subscription.subscriber,
                    &id,
                    &original_subscription,
                )?;
                debug!(
                    "Deleted empty subscription {} while rebuilding push target indices",
                    id
                );
                continue;
            }

            if changed {
                let data = subscription.serialize()?;
                self.subscriptions.put(&mut wtxn, &id, &data)?;
            }

            self.put_subscription_indices(&mut wtxn, &subscription.subscriber, &id, &subscription)?;
        }

        self.metadata.put(
            &mut wtxn,
            PUSH_TARGET_INDEX_VERSION_KEY,
            PUSH_TARGET_INDEX_VERSION,
        )?;
        wtxn.commit()?;
        Ok(())
    }

    pub fn get_subscriptions_by_p_tag(
        &self,
        p_value: &str,
    ) -> Result<Vec<(String, Subscription)>, Box<dyn std::error::Error + Send + Sync>> {
        if !self.has_watched_p_tag(p_value) {
            return Ok(Vec::new());
        }
        self.get_indexed_subscriptions(&self.subscriptions_by_p_tag_and_id, p_value)
    }

    pub fn get_stats(&self) -> Result<DbStats, Box<dyn std::error::Error + Send + Sync>> {
        let rtxn = self.env.read_txn()?;
        let social_graph = if let Some(external) = &self.external_social_graph {
            external.follow_list_count()? as u64
        } else {
            self.social_graph.size_with_txn(&rtxn)? as u64
        };

        let stats = DbStats {
            subscriptions: self.subscriptions.stat(&rtxn)?.entries as u64,
            social_graph,
            profiles: self.profiles.names.stat(&rtxn)?.entries as u64,
        };

        rtxn.commit()?;
        Ok(stats)
    }

    pub fn get_subscriptions_by_author(
        &self,
        author: &str,
    ) -> Result<Vec<(String, Subscription)>, Box<dyn std::error::Error + Send + Sync>> {
        if !self.has_watched_author(author) {
            return Ok(Vec::new());
        }
        self.get_indexed_subscriptions(&self.subscriptions_by_author_and_id, author)
    }

    pub fn save_last_event_time(
        &self,
        timestamp: u64,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let mut wtxn = self.env.write_txn()?;
        let timestamp_bytes = timestamp.to_be_bytes();
        self.metadata
            .put(&mut wtxn, "last_event_time", &timestamp_bytes)?;
        wtxn.commit()?;
        Ok(())
    }

    pub fn get_last_event_time(
        &self,
    ) -> Result<Option<u64>, Box<dyn std::error::Error + Send + Sync>> {
        let rtxn = self.env.read_txn()?;
        let result = self
            .metadata
            .get(&rtxn, "last_event_time")?
            .and_then(|bytes| {
                if bytes.len() == 8 {
                    let mut array = [0u8; 8];
                    array.copy_from_slice(bytes);
                    Some(u64::from_be_bytes(array))
                } else {
                    None
                }
            });
        Ok(result)
    }

    /// Atomically claim an event so concurrent relay/API arrivals only deliver once.
    pub fn claim_event(
        &self,
        event_id: &str,
        max_events: usize,
    ) -> Result<bool, Box<dyn std::error::Error + Send + Sync>> {
        {
            let rtxn = self.env.read_txn()?;
            if self.seen_events.get(&rtxn, event_id)?.is_some() {
                return Ok(false);
            }
        }
        let mut wtxn = self.env.write_txn()?;
        if self.seen_events.get(&wtxn, event_id)?.is_some() {
            return Ok(false);
        }

        let current_count = self.seen_events.len(&wtxn)?;
        if current_count >= max_events as u64 {
            self.prune_seen_events(&mut wtxn, current_count, max_events)?;
        }

        let seen_at = current_unix_time().to_be_bytes();
        self.seen_events.put(&mut wtxn, event_id, &seen_at)?;
        wtxn.commit()?;
        Ok(true)
    }

    fn prune_seen_events(
        &self,
        wtxn: &mut heed::RwTxn<'_>,
        current_count: u64,
        max_events: usize,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let target_count = (max_events as u64 / 2).max(1);
        let to_remove = current_count.saturating_sub(target_count) as usize;
        if to_remove == 0 {
            return Ok(());
        }

        let mut entries = Vec::with_capacity(current_count as usize);
        for result in self.seen_events.iter(wtxn)? {
            let (key, value) = result?;
            entries.push((seen_event_timestamp(value), key.to_string()));
        }
        entries.sort_unstable();

        for (_, key) in entries.into_iter().take(to_remove) {
            self.seen_events.delete(wtxn, &key)?;
        }

        debug!(
            "Pruned {} seen events from duplicate tracking database",
            to_remove
        );
        Ok(())
    }

    pub fn get_seen_events_count(&self) -> Result<u64, Box<dyn std::error::Error + Send + Sync>> {
        let rtxn = self.env.read_txn()?;
        Ok(self.seen_events.len(&rtxn)?)
    }

    pub fn handle_mute_list_event(
        &self,
        event: &Event,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        if event.kind.as_u16() != 10_000 {
            return Ok(());
        }

        let created_at = event.created_at.as_secs();
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        if created_at > now.saturating_add(10 * 60) {
            return Ok(());
        }

        let recipient = event.pubkey.to_hex();
        {
            let rtxn = self.env.read_txn()?;
            if let Some(existing_created_at) =
                self.recipient_mute_list_created_at.get(&rtxn, &recipient)?
            {
                if created_at <= existing_created_at {
                    return Ok(());
                }
            }
        }

        let muted_pubkeys: HashSet<String> = event
            .tags
            .iter()
            .filter_map(|tag| {
                let is_pubkey_tag = tag
                    .single_letter_tag()
                    .is_some_and(|letter| letter.as_char() == 'p');
                if !is_pubkey_tag {
                    return None;
                }

                let pubkey = tag.content()?;
                (pubkey.len() == 64 && pubkey.chars().all(|char| char.is_ascii_hexdigit()))
                    .then(|| pubkey.to_string())
            })
            .collect();

        let mut wtxn = self.env.write_txn()?;
        self.recipient_mute_list_created_at
            .put(&mut wtxn, &recipient, &created_at)?;
        if muted_pubkeys.is_empty() {
            self.recipient_muted_pubkeys.delete(&mut wtxn, &recipient)?;
        } else {
            self.recipient_muted_pubkeys
                .put(&mut wtxn, &recipient, &muted_pubkeys)?;
        }
        wtxn.commit()?;
        Ok(())
    }

    pub fn recipient_has_muted_author(
        &self,
        recipient: &str,
        author: &str,
    ) -> Result<bool, Box<dyn std::error::Error + Send + Sync>> {
        if let Some(external_social_graph) = &self.external_social_graph {
            if external_social_graph.recipient_has_muted_author(recipient, author)? {
                return Ok(true);
            }
        }

        let rtxn = self.env.read_txn()?;
        Ok(self
            .recipient_muted_pubkeys
            .get(&rtxn, recipient)?
            .is_some_and(|muted_pubkeys| muted_pubkeys.contains(author)))
    }

    pub fn is_pubkey_in_social_graph(
        &self,
        pubkey: &str,
    ) -> Result<bool, Box<dyn std::error::Error + Send + Sync>> {
        if let Some(external_social_graph) = &self.external_social_graph {
            return external_social_graph.is_pubkey_in_graph(pubkey);
        }

        Ok(self.social_graph.get_follow_distance(pubkey)? < 1000)
    }

    pub fn refresh_social_graph(
        &self,
        source: &str,
    ) -> Result<bool, Box<dyn StdError + Send + Sync>> {
        if let Some(graph) = &self.external_social_graph {
            return graph.refresh(source, &self.social_graph_root_pubkey);
        }
        Ok(false)
    }

    pub async fn refresh_social_graph_async(
        &self,
        source: &str,
    ) -> Result<bool, Box<dyn StdError + Send + Sync>> {
        if let Some(graph) = &self.external_social_graph {
            return graph
                .refresh_async(source, &self.social_graph_root_pubkey)
                .await;
        }
        Ok(false)
    }

    pub fn is_notification_author_visible(
        &self,
        recipient: &str,
        author: &str,
    ) -> Result<bool, Box<dyn std::error::Error + Send + Sync>> {
        if self.recipient_has_muted_author(recipient, author)? {
            return Ok(false);
        }
        if let Some(external_social_graph) = &self.external_social_graph {
            return external_social_graph.is_author_visible(recipient, author);
        }
        if recipient == author
            || self.social_graph_root_pubkey == author
            || self.social_graph.is_following(recipient, author)?
        {
            return Ok(true);
        }
        if self.social_graph.get_follow_distance(author)? >= 1000 {
            return Ok(false);
        }

        let followers = self.social_graph.get_followers_by_user(author)?;
        let rtxn = self.env.read_txn()?;
        let mut muters = HashSet::new();
        for entry in self.recipient_muted_pubkeys.iter(&rtxn)? {
            let (muter, muted) = entry?;
            if muted.contains(author) {
                muters.insert(muter.to_string());
            }
        }
        drop(rtxn);

        let mut nearest_distance = 1000u32;
        let mut nearest_followers = 0usize;
        let mut nearest_muters = 0usize;
        for (opinion_users, is_mute) in [(&followers, false), (&muters, true)] {
            for opinion_user in opinion_users {
                let distance = self.social_graph.get_follow_distance(opinion_user)?;
                if distance >= 1000 {
                    continue;
                }
                if distance < nearest_distance {
                    nearest_distance = distance;
                    nearest_followers = 0;
                    nearest_muters = 0;
                }
                if distance != nearest_distance {
                    continue;
                }
                if is_mute {
                    nearest_muters += 1;
                } else {
                    nearest_followers += 1;
                }
            }
        }

        Ok(nearest_distance >= 1000 || nearest_muters.saturating_mul(3) <= nearest_followers)
    }

    pub fn should_send_push_target(
        &self,
        target_key: &str,
        now: u64,
        burst_capacity: u32,
        refill_interval_seconds: u64,
    ) -> Result<bool, Box<dyn std::error::Error + Send + Sync>> {
        if burst_capacity == 0 || refill_interval_seconds == 0 {
            return Ok(true);
        }

        let mut wtxn = self.env.write_txn()?;
        let mut state = self
            .push_target_rate_limits
            .get(&wtxn, target_key)?
            .unwrap_or(PushTargetRateLimitState {
                tokens: burst_capacity,
                last_refill_at: now,
            });

        state.tokens = state.tokens.min(burst_capacity);
        if state.last_refill_at > now {
            state.last_refill_at = now;
        }

        let elapsed = now.saturating_sub(state.last_refill_at);
        let refill_count = elapsed / refill_interval_seconds;
        if refill_count > 0 {
            let added_tokens = u32::try_from(refill_count).unwrap_or(u32::MAX);
            state.tokens = state
                .tokens
                .saturating_add(added_tokens)
                .min(burst_capacity);
            state.last_refill_at = if state.tokens == burst_capacity {
                now
            } else {
                state
                    .last_refill_at
                    .saturating_add(refill_count.saturating_mul(refill_interval_seconds))
            };
        }

        if state.tokens == 0 {
            self.push_target_rate_limits
                .put(&mut wtxn, target_key, &state)?;
            wtxn.commit()?;
            return Ok(false);
        }

        state.tokens -= 1;
        self.push_target_rate_limits
            .put(&mut wtxn, target_key, &state)?;
        wtxn.commit()?;
        Ok(true)
    }
}

fn normalized_web_push_endpoints(subscriptions: &[WebPushSubscription]) -> HashSet<String> {
    subscriptions
        .iter()
        .map(|subscription| subscription.endpoint.trim())
        .filter(|endpoint| !endpoint.is_empty())
        .map(ToOwned::to_owned)
        .collect()
}

fn normalize_web_push_subscription_list(subscriptions: &mut Vec<WebPushSubscription>) -> bool {
    let original = subscriptions.clone();
    let mut seen = HashSet::new();
    let mut normalized = Vec::with_capacity(subscriptions.len());

    for subscription in subscriptions.iter() {
        let endpoint = subscription.endpoint.trim();
        if endpoint.is_empty() || !seen.insert(endpoint.to_string()) {
            continue;
        }

        let mut normalized_subscription = subscription.clone();
        normalized_subscription.endpoint = endpoint.to_string();
        normalized.push(normalized_subscription);
    }

    let changed = original != normalized;
    if changed {
        *subscriptions = normalized;
    }
    changed
}

fn normalized_push_tokens(tokens: &[String]) -> HashSet<String> {
    tokens
        .iter()
        .map(|token| token.trim())
        .filter(|token| !token.is_empty())
        .map(ToOwned::to_owned)
        .collect()
}

fn normalize_push_token_list(tokens: &mut Vec<String>) -> bool {
    let original = tokens.clone();
    let mut seen = HashSet::new();
    let mut normalized = Vec::with_capacity(tokens.len());

    for token in tokens.iter() {
        let token = token.trim();
        if !token.is_empty() && seen.insert(token.to_string()) {
            normalized.push(token.to_string());
        }
    }

    let changed = original != normalized;
    if changed {
        *tokens = normalized;
    }
    changed
}

fn retain_web_push_endpoints_not_in_set(
    subscriptions: &mut Vec<WebPushSubscription>,
    endpoints_to_remove: &HashSet<String>,
) -> bool {
    if endpoints_to_remove.is_empty() {
        return false;
    }

    let original_len = subscriptions.len();
    subscriptions
        .retain(|subscription| !endpoints_to_remove.contains(subscription.endpoint.trim()));
    original_len != subscriptions.len()
}

fn retain_tokens_not_in_set(tokens: &mut Vec<String>, tokens_to_remove: &HashSet<String>) -> bool {
    if tokens_to_remove.is_empty() {
        return false;
    }

    let original_len = tokens.len();
    tokens.retain(|token| !tokens_to_remove.contains(token.trim()));
    original_len != tokens.len()
}

fn retain_first_web_push_endpoint_owner(
    subscriptions: &mut Vec<WebPushSubscription>,
    owner_by_endpoint: &mut HashMap<String, String>,
    id: &str,
) -> bool {
    let original = subscriptions.clone();
    subscriptions.retain(
        |subscription| match owner_by_endpoint.get(&subscription.endpoint) {
            Some(owner_id) => owner_id == id,
            None => {
                owner_by_endpoint.insert(subscription.endpoint.clone(), id.to_string());
                true
            }
        },
    );
    original != *subscriptions
}

fn retain_first_push_token_owner(
    tokens: &mut Vec<String>,
    owner_by_token: &mut HashMap<String, String>,
    id: &str,
) -> bool {
    let original = tokens.clone();
    tokens.retain(|token| match owner_by_token.get(token) {
        Some(owner_id) => owner_id == id,
        None => {
            owner_by_token.insert(token.clone(), id.to_string());
            true
        }
    });
    original != *tokens
}

fn push_target_index_prefix(target: &str) -> String {
    format!("{}:", encode_push_target_index_component(target.trim()))
}

fn push_target_index_key(target: &str, id: &str) -> String {
    format!("{}{}", push_target_index_prefix(target), id)
}

fn encode_push_target_index_component(value: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let digest = Sha256::digest(value.as_bytes());
    let mut encoded = String::with_capacity(digest.len() * 2);
    for byte in digest {
        encoded.push(HEX[(byte >> 4) as usize] as char);
        encoded.push(HEX[(byte & 0x0f) as usize] as char);
    }
    encoded
}

fn current_unix_time() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn seen_event_timestamp(value: &[u8]) -> u64 {
    if value.len() != 8 {
        return 0;
    }

    let mut bytes = [0u8; 8];
    bytes.copy_from_slice(value);
    u64::from_be_bytes(bytes)
}

pub struct DbStats {
    pub subscriptions: u64,
    pub social_graph: u64,
    pub profiles: u64,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::filter::SubscriptionFilter;
    use std::collections::BTreeMap;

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
            notification_base_url: String::new(),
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

    #[test]
    fn concurrent_event_claims_have_one_winner_and_survive_reopening(
    ) -> Result<(), Box<dyn StdError + Send + Sync>> {
        let path = std::env::temp_dir().join(format!("event-claim-{}", uuid::Uuid::new_v4()));
        let settings = test_settings(path.to_string_lossy().into_owned());
        let db = DbHandler::new(&settings)?;
        let barrier = std::sync::Barrier::new(8);
        let claims = std::thread::scope(|scope| {
            let threads: Vec<_> = (0..8)
                .map(|_| {
                    scope.spawn(|| {
                        barrier.wait();
                        db.claim_event("same-event", 100).unwrap()
                    })
                })
                .collect();
            threads
                .into_iter()
                .map(|thread| usize::from(thread.join().unwrap()))
                .sum::<usize>()
        });
        assert_eq!(claims, 1);
        assert_eq!(db.get_seen_events_count()?, 1);
        drop(db);
        let db = DbHandler::new(&settings)?;
        assert!(!db.claim_event("same-event", 100)?);
        assert!(db.claim_event("different-event", 100)?);
        assert_eq!(db.get_seen_events_count()?, 2);
        drop(db);
        std::fs::remove_dir_all(path)?;
        Ok(())
    }

    #[test]
    fn subscription_delete_requires_owner_and_cleans_all_indices(
    ) -> Result<(), Box<dyn StdError + Send + Sync>> {
        let path =
            std::env::temp_dir().join(format!("subscription-owner-{}", uuid::Uuid::new_v4()));
        let db = DbHandler::new(&test_settings(path.to_string_lossy().into_owned()))?;
        let subscription: Subscription = serde_json::from_value(serde_json::json!({
            "subscriber": "alice", "filter": {"authors": ["author"], "#p": ["recipient"]},
            "fcm_tokens": ["token"]
        }))?;
        db.save_subscription("alice", "messages", &subscription)?;
        assert!(!db.delete_subscription("bob", "messages")?);
        assert!(db.get_subscription("alice", "messages")?.is_some());
        assert_eq!(db.get_subscriptions_for_pubkey("alice")?.len(), 1);
        assert_eq!(db.get_subscriptions_by_author("author")?.len(), 1);
        assert_eq!(db.get_subscriptions_by_p_tag("recipient")?.len(), 1);
        assert!(db.delete_subscription("alice", "messages")?);
        assert!(!db.delete_subscription("alice", "messages")?);
        assert!(db.get_subscription("alice", "messages")?.is_none());
        assert!(db.get_subscriptions_for_pubkey("alice")?.is_empty());
        assert!(db.get_subscriptions_by_author("author")?.is_empty());
        assert!(db.get_subscriptions_by_p_tag("recipient")?.is_empty());
        let rtxn = db.env.read_txn()?;
        assert_eq!(db.subscriptions_by_fcm_token_and_id.len(&rtxn)?, 0);
        drop(rtxn);
        drop(db);
        std::fs::remove_dir_all(path)?;
        Ok(())
    }

    #[test]
    fn indexed_lookup_preserves_full_ids_and_reports_corrupt_records(
    ) -> Result<(), Box<dyn StdError + Send + Sync>> {
        let path =
            std::env::temp_dir().join(format!("subscription-index-{}", uuid::Uuid::new_v4()));
        let db = DbHandler::new(&test_settings(path.to_string_lossy().into_owned()))?;
        let subscription: Subscription = serde_json::from_value(serde_json::json!({
            "subscriber": "alice", "filter": {"authors": ["author"], "#p": ["recipient"]},
            "fcm_tokens": ["token"]
        }))?;
        db.save_subscription("alice", "messages:device", &subscription)?;
        assert_eq!(
            db.get_subscriptions_for_pubkey("alice")?[0].0,
            "messages:device"
        );
        assert_eq!(
            db.get_subscriptions_by_author("author")?[0].0,
            "messages:device"
        );
        assert_eq!(
            db.get_subscriptions_by_p_tag("recipient")?[0].0,
            "messages:device"
        );
        let mut wtxn = db.env.write_txn()?;
        db.subscriptions
            .put(&mut wtxn, "messages:device", b"invalid")?;
        wtxn.commit()?;
        assert!(db.get_subscriptions_for_pubkey("alice").is_err());
        assert!(db.get_subscriptions_by_author("author").is_err());
        assert!(db.get_subscriptions_by_p_tag("recipient").is_err());
        drop(db);
        std::fs::remove_dir_all(path)?;
        Ok(())
    }

    #[test]
    fn invalid_target_cleanup_keeps_refreshed_web_credentials_and_new_fcm_targets(
    ) -> Result<(), Box<dyn StdError + Send + Sync>> {
        let path = std::env::temp_dir().join(format!("push-cleanup-{}", uuid::Uuid::new_v4()));
        let db = DbHandler::new(&test_settings(path.to_string_lossy().into_owned()))?;
        let attempted: Subscription = serde_json::from_value(serde_json::json!({
            "subscriber": "alice", "filter": {"authors": ["blocked", "allowed"]},
            "web_push_subscriptions": [
                {"endpoint": "https://example.invalid/expired", "auth": "old", "p256dh": "old"},
                {"endpoint": "https://example.invalid/refreshed", "auth": "old", "p256dh": "old"}
            ],
            "fcm_tokens": ["expired-fcm"]
        }))?;
        db.save_subscription("alice", "messages", &attempted)?;
        let mut latest = attempted.clone();
        latest.filter.authors = Some(vec!["allowed".into()]);
        latest.web_push_subscriptions[1].auth = "new".into();
        latest.web_push_subscriptions[1].p256dh = "new".into();
        latest.fcm_tokens.push("new-fcm".into());
        db.save_subscription("alice", "messages", &latest)?;

        db.remove_invalid_push_targets(
            "messages",
            &attempted,
            &[
                "https://example.invalid/expired".into(),
                "https://example.invalid/refreshed".into(),
            ],
            &["expired-fcm".into(), "new-fcm".into()],
            &[],
        )?;
        latest.web_push_subscriptions.remove(0);
        latest.fcm_tokens.remove(0);
        assert_eq!(
            serde_json::to_value(db.get_subscription("alice", "messages")?)?,
            serde_json::to_value(Some(latest))?,
        );
        assert!(db.get_subscriptions_by_author("blocked")?.is_empty());
        let rtxn = db.env.read_txn()?;
        assert!(db
            .subscriptions_by_web_push_endpoint_and_id
            .get(
                &rtxn,
                &push_target_index_key("https://example.invalid/expired", "messages")
            )?
            .is_none());
        assert!(db
            .subscriptions_by_web_push_endpoint_and_id
            .get(
                &rtxn,
                &push_target_index_key("https://example.invalid/refreshed", "messages")
            )?
            .is_some());
        assert!(db
            .subscriptions_by_fcm_token_and_id
            .get(&rtxn, &push_target_index_key("expired-fcm", "messages"))?
            .is_none());
        assert!(db
            .subscriptions_by_fcm_token_and_id
            .get(&rtxn, &push_target_index_key("new-fcm", "messages"))?
            .is_some());
        drop(rtxn);
        drop(db);
        std::fs::remove_dir_all(path)?;
        Ok(())
    }

    #[test]
    fn invalid_target_cleanup_cannot_modify_recreated_subscription_for_another_account(
    ) -> Result<(), Box<dyn StdError + Send + Sync>> {
        let path = std::env::temp_dir().join(format!("push-cleanup-{}", uuid::Uuid::new_v4()));
        let db = DbHandler::new(&test_settings(path.to_string_lossy().into_owned()))?;
        let attempted: Subscription = serde_json::from_value(serde_json::json!({
            "subscriber": "alice", "filter": {"kinds": [1060]}, "fcm_tokens": ["token"]
        }))?;
        db.save_subscription("alice", "messages", &attempted)?;
        db.delete_subscription("alice", "messages")?;
        let mut current = attempted.clone();
        current.subscriber = "bob".into();
        db.save_subscription("bob", "messages", &current)?;
        db.remove_invalid_push_targets("messages", &attempted, &[], &["token".into()], &[])?;
        assert_eq!(
            serde_json::to_value(db.get_subscription("bob", "messages")?)?,
            serde_json::to_value(Some(current))?,
        );
        drop(db);
        std::fs::remove_dir_all(path)?;
        Ok(())
    }

    #[test]
    fn call_and_message_tokens_coexist_but_account_switch_revokes_both(
    ) -> Result<(), Box<dyn StdError + Send + Sync>> {
        let unique = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
        let path = std::env::temp_dir().join(format!("call-push-token-{unique}"));
        let settings = test_settings(path.to_string_lossy().into());
        let db = DbHandler::new(&settings)?;
        let message: Subscription = serde_json::from_value(serde_json::json!({
            "subscriber":"alice", "filter":{"kinds":[1060]}, "fcm_tokens":["shared-token"]
        }))?;
        let mut call = message.clone();
        call.filter.kinds = Some(vec![21111]);
        db.save_subscription("alice", "messages", &message)?;
        db.save_subscription("alice", "calls", &call)?;
        assert!(db.get_subscription("alice", "messages")?.is_some());
        assert!(db.get_subscription("alice", "calls")?.is_some());
        db.save_subscription("alice", "messages", &message)?;
        assert!(db.get_subscription("alice", "calls")?.is_some());
        db.rebuild_push_target_indices()?;
        assert!(db.get_subscription("alice", "messages")?.is_some());
        assert!(db.get_subscription("alice", "calls")?.is_some());
        drop(db);
        let db = DbHandler::new(&settings)?;
        assert!(db.get_subscription("alice", "messages")?.is_some());
        assert!(db.get_subscription("alice", "calls")?.is_some());
        call.subscriber = "bob".into();
        db.save_subscription("bob", "new-account", &call)?;
        assert!(db.get_subscription("alice", "messages")?.is_none());
        assert!(db.get_subscription("alice", "calls")?.is_none());
        drop(db);
        std::fs::remove_dir_all(path)?;
        Ok(())
    }

    #[test]
    fn save_subscription_indexes_extra_filters() -> Result<(), Box<dyn StdError + Send + Sync>> {
        let unique = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
        let db_path = std::env::temp_dir()
            .join(format!("nostr-notification-server-test-{unique}"))
            .to_string_lossy()
            .to_string();
        let settings = test_settings(db_path.clone());
        let db = DbHandler::new(&settings)?;

        let author = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_string();
        let invite_recipient =
            "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".to_string();
        let mut invite_tags = BTreeMap::new();
        invite_tags.insert("#p".to_string(), vec![invite_recipient.clone()]);

        let subscription = Subscription {
            webhooks: Vec::new(),
            web_push_subscriptions: Vec::new(),
            fcm_tokens: vec!["token".to_string()],
            apns_tokens: Vec::new(),
            apns_topic: None,
            apns_environment: None,
            background_authors: Vec::new(),
            social_graph_filter: false,
            filter: filter(
                Some(vec![author.clone()]),
                Some(vec![1060]),
                BTreeMap::new(),
            ),
            filters: vec![filter(None, Some(vec![1059]), invite_tags)],
            subscriber: "subscriber".to_string(),
        };

        db.save_subscription("subscriber", "subscription", &subscription)?;

        assert_eq!(db.get_subscriptions_by_author(&author)?.len(), 1);
        assert_eq!(db.get_subscriptions_by_p_tag(&invite_recipient)?.len(), 1);

        fs::remove_dir_all(db_path).ok();
        Ok(())
    }

    #[test]
    fn configured_external_graph_failure_is_fatal() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let db_path = std::env::temp_dir()
            .join(format!("nostr-notification-server-test-{unique}"))
            .to_string_lossy()
            .to_string();
        let mut settings = test_settings(db_path.clone());
        settings.social_graph_snapshot_path = Some(
            std::env::temp_dir()
                .join(format!("missing-social-graph-{unique}"))
                .to_string_lossy()
                .to_string(),
        );

        let result = DbHandler::new(&settings);
        assert!(
            result.is_err(),
            "configured graph failures must fail closed"
        );

        fs::remove_dir_all(db_path).ok();
    }

    #[test]
    fn configured_external_graph_is_authoritative_over_local_state(
    ) -> Result<(), Box<dyn StdError + Send + Sync>> {
        let unique = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
        let db_path = std::env::temp_dir().join(format!("nostr-notification-server-test-{unique}"));
        let settings = test_settings(db_path.to_string_lossy().to_string());
        let settings_root = settings.social_graph_root_pubkey.clone();
        let mut db = DbHandler::new(&settings)?;
        let mut binary = vec![2, 1];
        for index in (0..settings_root.len()).step_by(2) {
            binary.push(u8::from_str_radix(&settings_root[index..index + 2], 16)?);
        }
        binary.extend([1, 0, 0]);
        db.external_social_graph = Some(ExternalSocialGraph::from_social_graph_binary(
            &settings_root,
            &binary,
        )?);
        let locally_known = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        db.social_graph
            .add_follower(&settings_root, locally_known)?;

        assert!(!db.is_pubkey_in_social_graph(locally_known)?);
        assert!(!db.is_notification_author_visible(&settings_root, locally_known)?);

        drop(db);
        fs::remove_dir_all(db_path).ok();
        Ok(())
    }

    #[test]
    fn local_policy_never_globally_overmutes_configured_root(
    ) -> Result<(), Box<dyn StdError + Send + Sync>> {
        let unique = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
        let db_path = std::env::temp_dir()
            .join(format!("nostr-notification-server-test-{unique}"))
            .to_string_lossy()
            .to_string();
        let settings = test_settings(db_path.clone());
        let db = DbHandler::new(&settings)?;
        let root = db.social_graph.get_root()?;
        let muter_keys = nostr_sdk::Keys::generate();
        let muter = muter_keys.public_key().to_hex();
        let recipient = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        db.social_graph.add_follower(&root, &muter)?;
        db.social_graph.add_follower(&root, recipient)?;
        let mute_event = nostr_sdk::EventBuilder::new(nostr_sdk::Kind::from(10_000), "")
            .tags([nostr_sdk::Tag::public_key(nostr_sdk::PublicKey::from_hex(
                &root,
            )?)])
            .sign_with_keys(&muter_keys)?;
        db.handle_mute_list_event(&mute_event)?;

        assert!(db.is_notification_author_visible(recipient, &root)?);

        drop(db);
        fs::remove_dir_all(db_path).ok();
        Ok(())
    }

    #[test]
    fn watch_index_tracks_saves_updates_evictions_deletes_and_reopen(
    ) -> Result<(), Box<dyn StdError + Send + Sync>> {
        let path = std::env::temp_dir().join(format!("watch-index-{}", uuid::Uuid::new_v4()));
        let settings = test_settings(path.to_string_lossy().into_owned());
        let db = DbHandler::new(&settings)?;

        let author_a = "11".repeat(32);
        let author_b = "22".repeat(32);
        let p_tag_a = "33".repeat(32);
        let p_tag_b = "44".repeat(32);
        let alice = "aa".repeat(32);
        let bob = "bb".repeat(32);

        assert!(!db.has_subscriber(&alice));
        assert!(!db.has_watched_author(&author_a));
        assert!(!db.has_watched_p_tag(&p_tag_a));

        let mut tags = BTreeMap::new();
        tags.insert("#p".into(), vec![p_tag_a.clone()]);
        let mut sub_alice = Subscription {
            webhooks: Vec::new(),
            web_push_subscriptions: Vec::new(),
            fcm_tokens: vec!["shared-token".into()],
            apns_tokens: Vec::new(),
            apns_topic: None,
            apns_environment: None,
            background_authors: Vec::new(),
            social_graph_filter: false,
            filter: filter(Some(vec![author_a.clone()]), Some(vec![1]), tags),
            filters: Vec::new(),
            subscriber: alice.clone(),
        };
        db.save_subscription(&alice, "sub-1", &sub_alice)?;
        assert!(db.has_subscriber(&alice));
        assert!(db.has_watched_author(&author_a));
        assert!(db.has_watched_p_tag(&p_tag_a));

        // Updating changes watched keys without leaking stale entries.
        sub_alice.filter.authors = Some(vec![author_b.clone()]);
        sub_alice.filter.tags.insert("#p".into(), vec![p_tag_b.clone()]);
        db.save_subscription(&alice, "sub-1", &sub_alice)?;
        assert!(!db.has_watched_author(&author_a));
        assert!(!db.has_watched_p_tag(&p_tag_a));
        assert!(db.has_watched_author(&author_b));
        assert!(db.has_watched_p_tag(&p_tag_b));

        // Reopening rebuilds identical watch index state.
        drop(db);
        let db = DbHandler::new(&settings)?;
        assert!(db.has_subscriber(&alice));
        assert!(db.has_watched_author(&author_b));
        assert!(db.has_watched_p_tag(&p_tag_b));

        // Account switch evicting alice's only token clears alice's watched keys.
        let sub_bob = Subscription {
            webhooks: Vec::new(),
            web_push_subscriptions: Vec::new(),
            fcm_tokens: vec!["shared-token".into()],
            apns_tokens: Vec::new(),
            apns_topic: None,
            apns_environment: None,
            background_authors: Vec::new(),
            social_graph_filter: false,
            filter: filter(Some(vec![author_a.clone()]), Some(vec![1]), BTreeMap::new()),
            filters: Vec::new(),
            subscriber: bob.clone(),
        };
        db.save_subscription(&bob, "sub-2", &sub_bob)?;
        assert!(!db.has_subscriber(&alice));
        assert!(!db.has_watched_author(&author_b));
        assert!(!db.has_watched_p_tag(&p_tag_b));
        assert!(db.has_subscriber(&bob));
        assert!(db.has_watched_author(&author_a));

        // Removing bob's only invalid push target clears bob's watched keys.
        db.remove_invalid_push_targets("sub-2", &sub_bob, &[], &["shared-token".into()], &[])?;
        assert!(!db.has_subscriber(&bob));
        assert!(!db.has_watched_author(&author_a));

        drop(db);
        fs::remove_dir_all(path).ok();
        Ok(())
    }
}
