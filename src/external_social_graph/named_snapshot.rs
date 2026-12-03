use async_trait::async_trait;
use hashtree_core::{to_hex, Cid, Hash, HashTree, HashTreeConfig, Store, StoreError};
use hashtree_resolver::nostr::{NostrResolverConfig, NostrRootResolver};
use hashtree_resolver::RootResolver;
use nostr_sdk::prelude::{FromBech32, PublicKey};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use std::{env, error::Error, fs, io, thread};
use tokio::sync::Semaphore;
use tokio::task::JoinSet;
use url::Url;

type Result<T> = std::result::Result<T, Box<dyn Error + Send + Sync>>;

const MAX_GRAPH_BYTES: u64 = 256 * 1024 * 1024;
const MAX_MANIFEST_BYTES: u64 = 64 * 1024;
const MAX_BLOCK_BYTES: usize = 8 * 1024 * 1024;
const NAME_WINDOW: Duration = Duration::from_secs(5);
const REFRESH_TIMEOUT: Duration = Duration::from_secs(300);
const PREFETCH_CONCURRENCY: usize = 6;
const GRAPH_FILE: &str = "social-graph.bin";

#[derive(Clone)]
pub(super) struct Generation {
    cid: Cid,
    completed_at: u64,
    generated_at: u64,
    scoring_root: String,
    graph: FileDigest,
}

#[derive(Deserialize)]
struct Manifest {
    version: u32,
    root: String,
    graph_completed_at: u64,
    graph_since: u64,
    generated_at: u64,
    files: BTreeMap<String, FileDigest>,
}

#[derive(Clone, Deserialize, PartialEq)]
struct FileDigest {
    size: u64,
    sha256: String,
}

pub(super) struct NamedSnapshot {
    name: String,
    directory: String,
    relays: Vec<String>,
    endpoint: Url,
    cache_dir: Option<PathBuf>,
}

impl NamedSnapshot {
    pub(super) fn from_env(source: &str, cache_dir: Option<PathBuf>) -> Result<Self> {
        let mut snapshot = Self::new(
            source,
            &env::var("NNS_HASHTREE_RELAYS")?,
            &env::var("NNS_HASHTREE_BLOSSOM_URL")?,
        )?;
        snapshot.cache_dir = cache_dir;
        Ok(snapshot)
    }

    fn new(source: &str, relays: &str, blossom: &str) -> Result<Self> {
        let path = source
            .strip_prefix("htree://")
            .ok_or("expected a Hashtree URI")?
            .trim_end_matches('/');
        let (publisher, path) = path.split_once('/').ok_or("missing published tree name")?;
        PublicKey::from_bech32(publisher)?;
        if path
            .split('/')
            .any(|part| matches!(part, "" | "." | "..") || part.contains(['?', '#', '%', '\\']))
        {
            return Err("invalid Hashtree graph path".into());
        }
        let (tree, directory) = path.split_once('/').unwrap_or((path, ""));
        let relays = relays
            .split(',')
            .map(str::trim)
            .map(|relay| {
                let url = Url::parse(relay)?;
                if !matches!(url.scheme(), "ws" | "wss") || !url.has_host() {
                    return Err("expected ws or wss Hashtree name relay".into());
                }
                Ok(relay.to_owned())
            })
            .collect::<Result<Vec<_>>>()?;
        let mut endpoint = Url::parse(blossom)?;
        if !matches!(endpoint.scheme(), "https" | "http")
            || !endpoint.has_host()
            || endpoint.query().is_some()
            || endpoint.fragment().is_some()
            || !endpoint.username().is_empty()
            || endpoint.password().is_some()
        {
            return Err("expected HTTP(S) Blossom read endpoint".into());
        }
        if !endpoint.path().ends_with('/') {
            endpoint
                .path_segments_mut()
                .map_err(|_| "invalid Blossom path")?
                .push("");
        }
        Ok(Self {
            name: format!("{publisher}/{tree}"),
            directory: directory.to_owned(),
            relays,
            endpoint,
            cache_dir: None,
        })
    }

    pub(super) fn fetch(
        &self,
        previous: Option<&Generation>,
    ) -> Result<(Generation, Option<Vec<u8>>)> {
        // The same synchronous database API is used outside Tokio and on startup.
        thread::scope(|scope| {
            scope
                .spawn(|| {
                    tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()?
                        .block_on(self.fetch_async(previous))
                })
                .join()
                .map_err(|_| io::Error::other("Hashtree reader thread stopped"))?
        })
    }

    pub(super) async fn fetch_async(
        &self,
        previous: Option<&Generation>,
    ) -> Result<(Generation, Option<Vec<u8>>)> {
        tokio::time::timeout(REFRESH_TIMEOUT, self.fetch_generation(previous)).await?
    }

    async fn fetch_generation(
        &self,
        previous: Option<&Generation>,
    ) -> Result<(Generation, Option<Vec<u8>>)> {
        let resolver = NostrRootResolver::new(NostrResolverConfig {
            relays: self.relays.clone(),
            ..Default::default()
        })
        .await?;
        let result = resolver.resolve_open(&self.name, NAME_WINDOW).await;
        resolver.stop().await?;
        let cid = result?;
        if let Some(current) = previous.filter(|current| current.cid == cid) {
            return Ok((current.clone(), None));
        }
        // Build the HTTP client inside the active Tokio runtime (only when a new
        // snapshot CID actually needs downloading) so connection drivers never
        // cross between startup and main runtimes.
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .read_timeout(Duration::from_secs(20))
            .timeout(Duration::from_secs(60))
            .build()?;
        if let Some(cache_dir) = &self.cache_dir {
            let _ = fs::create_dir_all(cache_dir);
        }
        let reader = Arc::new(BlossomReader {
            endpoint: self.endpoint.clone(),
            http,
            cache_dir: self.cache_dir.clone(),
            accessed_blocks: Mutex::new(HashSet::new()),
        });
        let tree = HashTree::new(HashTreeConfig::new(reader.clone()));
        let root = if self.directory.is_empty() {
            cid.clone()
        } else {
            tree.resolve_path(&cid, &self.directory)
                .await?
                .ok_or("missing graph directory")?
        };
        let manifest =
            read_member(&tree, &reader, &root, "manifest.json", MAX_MANIFEST_BYTES, false).await?;
        let manifest: Manifest = serde_json::from_slice(&manifest)?;
        let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
        let entry = manifest.validate(previous, now)?;
        let data = if previous.is_some_and(|old| &old.graph == entry) {
            None
        } else {
            let bytes = read_member(
                &tree,
                &reader,
                &root,
                GRAPH_FILE,
                entry.size,
                self.cache_dir.is_some(),
            )
            .await?;
            if bytes.len() as u64 != entry.size || to_hex(&Sha256::digest(&bytes)) != entry.sha256 {
                return Err("graph size or digest differs from signed tree manifest".into());
            }
            reader.prune_unused_cache_blocks();
            Some(bytes)
        };
        Ok((
            Generation {
                cid,
                graph: entry.clone(),
                completed_at: manifest.graph_completed_at,
                generated_at: manifest.generated_at,
                scoring_root: manifest.root,
            },
            data,
        ))
    }
}

impl Manifest {
    fn validate(&self, previous: Option<&Generation>, now: u64) -> Result<&FileDigest> {
        let hex = |s: &str| {
            s.len() == 64
                && s.bytes()
                    .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
        };
        if self.version != 1
            || !hex(&self.root)
            || self.graph_completed_at == 0
            || self.graph_since > self.graph_completed_at
            || self.graph_completed_at > self.generated_at
            || self.generated_at > now.saturating_add(300)
        {
            return Err("invalid graph manifest".into());
        }
        if previous.is_some_and(|old| {
            old.scoring_root != self.root
                || self.graph_completed_at < old.completed_at
                || self.generated_at < old.generated_at
        }) {
            return Err("graph generation moved backwards or changed scoring root".into());
        }
        let graph = self
            .files
            .get(GRAPH_FILE)
            .ok_or("graph binary missing from manifest")?;
        if graph.size == 0 || graph.size > MAX_GRAPH_BYTES || !hex(&graph.sha256) {
            return Err("invalid graph manifest entry".into());
        }
        Ok(graph)
    }
}

async fn read_member(
    tree: &HashTree<BlossomReader>,
    reader: &Arc<BlossomReader>,
    root: &Cid,
    name: &str,
    limit: u64,
    prefetch: bool,
) -> Result<Vec<u8>> {
    let file = tree
        .resolve_path(root, name)
        .await?
        .ok_or_else(|| format!("missing {name} in graph tree"))?;
    if prefetch {
        prefetch_tree_chunks(tree, reader, &file).await?;
    }
    tree.get(&file, Some(limit))
        .await?
        .ok_or_else(|| format!("missing {name} content").into())
}

async fn prefetch_tree_chunks(
    tree: &HashTree<BlossomReader>,
    reader: &Arc<BlossomReader>,
    file: &Cid,
) -> Result<()> {
    let Ok(Some(node)) = tree.get_tree_node_by_cid(file).await else {
        return Ok(());
    };
    if node.links.len() <= 1 {
        return Ok(());
    }
    let semaphore = Arc::new(Semaphore::new(PREFETCH_CONCURRENCY));
    let mut tasks = JoinSet::new();
    for link in node.links {
        let permit = semaphore.clone().acquire_owned().await?;
        let reader = reader.clone();
        let hash = link.hash;
        tasks.spawn(async move {
            let _permit = permit;
            reader.get(&hash).await.map(|_| ())
        });
    }
    while let Some(result) = tasks.join_next().await {
        result??;
    }
    Ok(())
}

struct BlossomReader {
    endpoint: Url,
    http: reqwest::Client,
    cache_dir: Option<PathBuf>,
    accessed_blocks: Mutex<HashSet<String>>,
}

#[async_trait]
impl Store for BlossomReader {
    async fn get(&self, hash: &Hash) -> std::result::Result<Option<Vec<u8>>, StoreError> {
        let hex_hash = to_hex(hash);
        if let Ok(mut accessed) = self.accessed_blocks.lock() {
            accessed.insert(hex_hash.clone());
        }
        if let Some(cached) = self.read_cached_block(hash, &hex_hash).await {
            return Ok(Some(cached));
        }

        let url = self
            .endpoint
            .join(&format!("{hex_hash}.bin"))
            .map_err(|e| StoreError::Other(e.to_string()))?;
        let mut last_error = None;
        for attempt in 0..3u32 {
            if attempt > 0 {
                tokio::time::sleep(Duration::from_millis(250 * u64::from(attempt))).await;
            }
            match self.fetch_block_once(hash, &url).await {
                Ok(Some(data)) => {
                    self.write_cached_block(&hex_hash, &data).await;
                    return Ok(Some(data));
                }
                Ok(None) => return Ok(None),
                Err((error, retryable)) if retryable && attempt < 2 => {
                    last_error = Some(error);
                }
                Err((error, _)) => return Err(error),
            }
        }
        Err(last_error.unwrap_or_else(|| StoreError::Other("Hashtree block fetch failed".into())))
    }
    async fn has(&self, hash: &Hash) -> std::result::Result<bool, StoreError> {
        Ok(self.get(hash).await?.is_some())
    }
    async fn put(&self, _: Hash, _: Vec<u8>) -> std::result::Result<bool, StoreError> {
        Err(StoreError::Other("read-only".into()))
    }
    async fn delete(&self, _: &Hash) -> std::result::Result<bool, StoreError> {
        Err(StoreError::Other("read-only".into()))
    }
}

impl BlossomReader {
    async fn read_cached_block(&self, hash: &Hash, hex_hash: &str) -> Option<Vec<u8>> {
        let cache_dir = self.cache_dir.as_ref()?;
        let path = cache_dir.join(format!("{hex_hash}.bin"));
        let data = tokio::fs::read(&path).await.ok()?;
        if data.len() > MAX_BLOCK_BYTES || !hashtree_core::verify(hash, &data) {
            let _ = tokio::fs::remove_file(&path).await;
            return None;
        }
        Some(data)
    }

    async fn write_cached_block(&self, hex_hash: &str, data: &[u8]) {
        let Some(cache_dir) = &self.cache_dir else {
            return;
        };
        let final_path = cache_dir.join(format!("{hex_hash}.bin"));
        let tmp_path = cache_dir.join(format!("{hex_hash}.bin.tmp-{}", std::process::id()));
        if tokio::fs::write(&tmp_path, data).await.is_ok() {
            if tokio::fs::rename(&tmp_path, &final_path).await.is_err() {
                let _ = tokio::fs::remove_file(&tmp_path).await;
            }
        }
    }

    fn prune_unused_cache_blocks(&self) {
        let Some(cache_dir) = &self.cache_dir else {
            return;
        };
        let Ok(accessed) = self.accessed_blocks.lock() else {
            return;
        };
        if accessed.is_empty() {
            return;
        }
        prune_cache_dir(cache_dir, &accessed);
    }

    async fn fetch_block_once(
        &self,
        hash: &Hash,
        url: &Url,
    ) -> std::result::Result<Option<Vec<u8>>, (StoreError, bool)> {
        let reqwest_err = |e: reqwest::Error| {
            let retryable = e.is_timeout()
                || e.is_connect()
                || e.is_body()
                || e.is_decode()
                || e.status()
                    .is_some_and(|s| s.is_server_error() || s == reqwest::StatusCode::TOO_MANY_REQUESTS);
            (StoreError::Other(e.without_url().to_string()), retryable)
        };
        let mut response = self.http.get(url.clone()).send().await.map_err(reqwest_err)?;
        if response.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        response.error_for_status_ref().map_err(reqwest_err)?;
        if response
            .content_length()
            .is_some_and(|len| len > MAX_BLOCK_BYTES as u64)
        {
            return Err((StoreError::Other("oversize Hashtree block".into()), false));
        }
        let mut data = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(reqwest_err)? {
            if chunk.len() > MAX_BLOCK_BYTES - data.len() {
                return Err((StoreError::Other("oversize Hashtree block".into()), false));
            }
            data.extend_from_slice(&chunk);
        }
        if !hashtree_core::verify(hash, &data) {
            return Err((
                StoreError::Other("invalid Hashtree block digest".into()),
                false,
            ));
        }
        Ok(Some(data))
    }
}

fn prune_cache_dir(cache_dir: &Path, keep_hashes: &HashSet<String>) {
    let Ok(entries) = fs::read_dir(cache_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if let Some(hex) = name.strip_suffix(".bin") {
            if !keep_hashes.contains(hex) {
                let _ = fs::remove_file(&path);
            }
        } else if name.contains(".bin.tmp-") {
            let _ = fs::remove_file(&path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::external_social_graph::ExternalSocialGraph;
    use futures_util::{SinkExt, StreamExt};
    use hashtree_core::{DirEntry, MemoryStore};
    use nostr_sdk::prelude::{EventBuilder, Keys, Kind, Tag, ToBech32};
    use serde_json::{json, Value};
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        RwLock,
    };
    use tokio::{
        io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
        net::TcpListener,
    };
    use tokio_tungstenite::{accept_async, tungstenite::Message};

    async fn publish(
        store: Arc<MemoryStore>,
        keys: &Keys,
        graph: &[u8],
        completed: u64,
        wrong_digest: bool,
    ) -> Value {
        let tree = HashTree::new(HashTreeConfig::new(store));
        let (binary, len) = tree.put(graph).await.unwrap();
        let digest = if wrong_digest {
            "0".repeat(64)
        } else {
            to_hex(&Sha256::digest(graph))
        };
        let manifest = serde_json::to_vec(&json!({"version":1,"root":"ab".repeat(32),
            "graph_completed_at":completed,"graph_since":completed-1,"generated_at":completed,
            "files":{GRAPH_FILE:{"size":len, "sha256": digest}}}))
        .unwrap();
        let (metadata, size) = tree.put(&manifest).await.unwrap();
        let root = tree
            .put_directory(vec![
                DirEntry::from_cid("manifest.json", &metadata).with_size(size),
                DirEntry::from_cid(GRAPH_FILE, &binary).with_size(len),
            ])
            .await
            .unwrap();
        let hash = to_hex(&root.hash);
        let key = root.key.unwrap().to_hex();
        let event = EventBuilder::new(Kind::Custom(30064), "")
            .tag(Tag::parse(["d", "social-graph"]).unwrap())
            .tag(Tag::parse(["l", "hashtree"]).unwrap())
            .tag(Tag::parse(["hash", hash.as_str()]).unwrap())
            .tag(Tag::parse(["key", key.as_str()]).unwrap())
            .sign_with_keys(keys)
            .unwrap();
        serde_json::to_value(event).unwrap()
    }

    fn graph(friend: u8) -> Vec<u8> {
        // Two typed v3 pubkeys, one follow from owner 1 to owner 2, no mutes.
        let mut bytes = vec![3, 2, 1, 0];
        bytes.extend([1; 32]);
        bytes.extend([2, 0]);
        bytes.extend([friend; 32]);
        bytes.extend([1, 1, 1, 1, 2, 0]);
        bytes
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn signed_tree_refresh_reuses_content_and_preserves_policy_after_failure() {
        let store = Arc::new(MemoryStore::new());
        let signer = Keys::generate();
        let current = Arc::new(RwLock::new(
            publish(store.clone(), &signer, &graph(2), 5, false).await,
        ));
        let relay = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let relays = format!("ws://{}", relay.local_addr().unwrap());
        let latest = current.clone();
        let relay_task = tokio::spawn(async move {
            while let Ok((tcp, _)) = relay.accept().await {
                let latest = latest.clone();
                tokio::spawn(async move {
                    let mut ws = accept_async(tcp).await.unwrap();
                    while let Some(Ok(msg)) = ws.next().await {
                        let Ok(text) = msg.to_text() else { continue };
                        let Ok(frame) = serde_json::from_str::<Value>(text) else {
                            continue;
                        };
                        if frame[0] == "REQ" {
                            let event = latest.read().unwrap().clone();
                            let _ = ws
                                .send(Message::text(json!(["EVENT", frame[1], event]).to_string()))
                                .await;
                            let _ = ws
                                .send(Message::text(json!(["EOSE", frame[1]]).to_string()))
                                .await;
                        }
                    }
                });
            }
        });
        let http = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", http.local_addr().unwrap());
        let gets = Arc::new(AtomicUsize::new(0));
        let counter = gets.clone();
        let reader = store.clone();
        let http_task = tokio::spawn(async move {
            while let Ok((tcp, _)) = http.accept().await {
                let mut io = BufReader::new(tcp);
                let mut line = String::new();
                io.read_line(&mut line).await.unwrap();
                let path = line.split_whitespace().nth(1).unwrap().to_string();
                loop {
                    line.clear();
                    if io.read_line(&mut line).await.unwrap() == 0 || line == "\r\n" {
                        break;
                    }
                }
                let Some(hex) = path.strip_prefix('/').and_then(|p| p.strip_suffix(".bin")) else {
                    continue;
                };
                let hash = hashtree_core::from_hex(hex).unwrap();
                let data = reader.get(&hash).await.unwrap().unwrap();
                counter.fetch_add(1, Ordering::SeqCst);
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    data.len()
                );
                io.get_mut().write_all(head.as_bytes()).await.unwrap();
                io.get_mut().write_all(&data).await.unwrap();
            }
        });
        let uri = format!(
            "htree://{}/social-graph",
            signer.public_key().to_bech32().unwrap()
        );
        let cache_dir =
            std::env::temp_dir().join(format!("nns-hashtree-cache-{}", uuid::Uuid::new_v4()));
        let mut source = NamedSnapshot::new(&uri, &relays, &origin).unwrap();
        source.cache_dir = Some(cache_dir.clone());
        let root = "01".repeat(32);
        let friend = "02".repeat(32);
        let next = "03".repeat(32);
        let policy = ExternalSocialGraph::open_named(source, &root).unwrap();
        assert!(policy.is_pubkey_in_graph(&friend).unwrap());
        let initial = gets.load(Ordering::SeqCst);
        assert!(initial > 0);
        // Reopening with the same verified disk cache must make zero Blossom GETs.
        let mut cached_source = NamedSnapshot::new(&uri, &relays, &origin).unwrap();
        cached_source.cache_dir = Some(cache_dir.clone());
        let cached_policy = ExternalSocialGraph::open_named(cached_source, &root).unwrap();
        assert!(cached_policy.is_pubkey_in_graph(&friend).unwrap());
        assert_eq!(gets.load(Ordering::SeqCst), initial);
        drop(cached_policy);

        // Corrupting a cached block must fail verification and self-heal from Blossom.
        let any_cached = fs::read_dir(&cache_dir)
            .unwrap()
            .flatten()
            .find(|entry| entry.file_name().to_string_lossy().ends_with(".bin"))
            .unwrap()
            .path();
        fs::write(&any_cached, b"corrupted").unwrap();
        let mut healed_source = NamedSnapshot::new(&uri, &relays, &origin).unwrap();
        healed_source.cache_dir = Some(cache_dir.clone());
        let healed_policy = ExternalSocialGraph::open_named(healed_source, &root).unwrap();
        assert!(healed_policy.is_pubkey_in_graph(&friend).unwrap());
        assert!(gets.load(Ordering::SeqCst) > initial);
        drop(healed_policy);

        let after_heal = gets.load(Ordering::SeqCst);
        assert!(!policy.refresh(&uri, &root).unwrap());
        assert_eq!(gets.load(Ordering::SeqCst), after_heal);
        assert!(!policy.refresh_async(&uri, &root).await.unwrap());
        assert_eq!(gets.load(Ordering::SeqCst), after_heal);
        let replace = |event| {
            *current.write().unwrap() = event;
        };
        replace(publish(store.clone(), &signer, &graph(3), 6, true).await);
        assert!(policy.refresh(&uri, &root).is_err());
        assert!(policy.is_pubkey_in_graph(&friend).unwrap());
        replace(publish(store.clone(), &signer, &graph(3), 7, false).await);
        assert!(policy.refresh_async(&uri, &root).await.unwrap());
        assert!(policy.is_pubkey_in_graph(&next).unwrap());
        assert!(!policy.is_pubkey_in_graph(&friend).unwrap());
        replace(publish(store, &signer, &graph(2), 5, false).await);
        assert!(policy.refresh(&uri, &root).is_err());
        assert!(policy.is_pubkey_in_graph(&next).unwrap());
        relay_task.abort();
        http_task.abort();
        let _ = fs::remove_dir_all(cache_dir);
    }
}
