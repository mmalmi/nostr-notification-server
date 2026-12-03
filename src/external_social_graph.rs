use heed::byteorder::BigEndian;
use heed::types::{SerdeBincode, Str, U32};
use heed::{Database, Env, EnvFlags, EnvOpenOptions, Error as HeedError, RoTxn};
use std::collections::{HashMap, VecDeque};
use std::error::Error;
use std::fmt;
use std::io::{self, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};

mod named_snapshot;
use named_snapshot::{Generation, NamedSnapshot};
use std::thread;
use std::time::Duration;

const DEFAULT_MAP_SIZE: usize = 4 * 1024 * 1024 * 1024;
const MAX_DBS: u32 = 16;
const OPEN_RETRY_ATTEMPTS: usize = 40;
const OPEN_RETRY_DELAY_MS: u64 = 250;
const HTTP_SNAPSHOT_TIMEOUT: Duration = Duration::from_secs(30);
const SOCIAL_GRAPH_BINARY_FORMAT_VERSION: u64 = 2;
const UNKNOWN_FOLLOW_DISTANCE: u16 = 1000;

const STR_TO_UNIQUE_ID_DB: &str = "str_to_unique_id";
const FOLLOW_DISTANCE_BY_USER_DB: &str = "follow_distance_by_user";
const FOLLOWED_BY_USER_DB: &str = "followed_by_user";
const FOLLOWERS_BY_USER_DB: &str = "followers_by_user";
const MUTED_BY_USER_DB: &str = "muted_by_user";
const USER_MUTED_BY_DB: &str = "user_muted_by";
const OVERMUTE_THRESHOLD: usize = 3;

pub struct ExternalSocialGraph {
    policy: RwLock<VisibilityPolicy>,
    named: Option<(Arc<NamedSnapshot>, Mutex<Generation>)>,
}

struct CsrEdges {
    offsets: Vec<u32>,
    targets: Vec<u32>,
    non_empty_owners: usize,
}

impl CsrEdges {
    fn from_spans(
        node_count: usize,
        owner_spans: &[(u32, u32)],
        flat_buf: &[u32],
    ) -> Result<Self, Box<dyn Error + Send + Sync>> {
        let mut total_edges = 0usize;
        let mut non_empty_owners = 0usize;
        for &(_, len) in owner_spans.iter().take(node_count) {
            if len > 0 {
                non_empty_owners += 1;
                total_edges = total_edges
                    .checked_add(len as usize)
                    .ok_or("social graph edge count overflow")?;
            }
        }
        u32::try_from(total_edges).map_err(|_| "social graph edge count exceeds u32")?;

        let mut offsets = Vec::with_capacity(node_count + 1);
        let mut targets = Vec::with_capacity(total_edges);
        offsets.push(0);
        for owner in 0..node_count {
            let (start, len) = owner_spans.get(owner).copied().unwrap_or((0, 0));
            if len > 0 {
                let start = start as usize;
                let end = start + len as usize;
                targets.extend_from_slice(&flat_buf[start..end]);
            }
            offsets.push(targets.len() as u32);
        }

        Ok(Self {
            offsets,
            targets,
            non_empty_owners,
        })
    }

    #[inline]
    fn targets(&self, owner: u32) -> &[u32] {
        let index = owner as usize;
        let Some(&start) = self.offsets.get(index) else {
            return &[];
        };
        let Some(&end) = self.offsets.get(index + 1) else {
            return &[];
        };
        &self.targets[start as usize..end as usize]
    }

    #[inline]
    fn contains(&self, owner: u32, target: u32) -> bool {
        self.targets(owner).binary_search(&target).is_ok()
    }
}

struct DenseIdMapper {
    raw_to_dense: HashMap<u32, u32>,
    next_dense: u32,
}

impl DenseIdMapper {
    fn with_capacity(capacity: usize) -> Self {
        Self {
            raw_to_dense: HashMap::with_capacity(capacity),
            next_dense: 0,
        }
    }

    #[inline]
    fn get_or_insert(&mut self, raw_id: u32) -> Result<u32, Box<dyn Error + Send + Sync>> {
        if let Some(&dense) = self.raw_to_dense.get(&raw_id) {
            return Ok(dense);
        }
        let dense = self.next_dense;
        self.next_dense = self
            .next_dense
            .checked_add(1)
            .ok_or("social graph node count exceeds u32")?;
        self.raw_to_dense.insert(raw_id, dense);
        Ok(dense)
    }

    fn len(&self) -> usize {
        self.next_dense as usize
    }
}

enum NodeKey {
    Pubkey([u8; 32]),
    Other(String),
}

struct VisibilityPolicy {
    pubkey_to_id: HashMap<[u8; 32], u32>,
    other_node_to_id: HashMap<String, u32>,
    follow_distance_by_user: Vec<u16>,
    followed_by_user: CsrEdges,
    muted_by_user: CsrEdges,
    overmuted_users: Vec<u64>,
}

#[derive(Debug)]
struct ExternalSocialGraphOpenError {
    step: String,
    source: Box<dyn Error + Send + Sync>,
}

impl ExternalSocialGraphOpenError {
    fn boxed(
        step: impl Into<String>,
        source: impl Error + Send + Sync + 'static,
    ) -> Box<dyn Error + Send + Sync> {
        Box::new(Self {
            step: step.into(),
            source: Box::new(source),
        })
    }

    fn boxed_source(
        step: impl Into<String>,
        source: Box<dyn Error + Send + Sync>,
    ) -> Box<dyn Error + Send + Sync> {
        Box::new(Self {
            step: step.into(),
            source,
        })
    }
}

impl fmt::Display for ExternalSocialGraphOpenError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}: {}", self.step, self.source)
    }
}

impl Error for ExternalSocialGraphOpenError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        Some(self.source.as_ref())
    }
}

impl ExternalSocialGraph {
    pub fn open(source: &str, root_pubkey: &str) -> Result<Self, Box<dyn Error + Send + Sync>> {
        Self::open_with_cache_dir(source, root_pubkey, None)
    }

    pub fn open_with_cache_dir(
        source: &str,
        root_pubkey: &str,
        cache_dir: Option<PathBuf>,
    ) -> Result<Self, Box<dyn Error + Send + Sync>> {
        if source.starts_with("htree://") {
            return Self::open_named(NamedSnapshot::from_env(source, cache_dir)?, root_pubkey);
        }
        if source.starts_with("http://") {
            return Self::from_social_graph_url(source, root_pubkey);
        }
        if source.starts_with("https://") {
            return Err(
                "https social graph snapshots are not supported; use an internal http URL".into(),
            );
        }

        let path = Path::new(source);
        if !path.exists() {
            return Err(format!("social graph path does not exist: {}", path.display()).into());
        }

        open_read_only_graph_with_retries(path, root_pubkey)
    }

    fn open_named(
        named: NamedSnapshot,
        root_pubkey: &str,
    ) -> Result<Self, Box<dyn Error + Send + Sync>> {
        let (generation, bytes) = named.fetch(None)?;
        let bytes = bytes.ok_or("initial Hashtree graph contains no data")?;
        let mut graph = Self::from_social_graph_binary(root_pubkey, &bytes)?;
        drop(bytes);
        graph.named = Some((Arc::new(named), Mutex::new(generation)));
        Ok(graph)
    }

    fn from_env(env: Env, root_pubkey: &str) -> Result<Self, Box<dyn Error + Send + Sync>> {
        let rtxn = env.read_txn().map_err(|error| {
            let info = env.info();
            ExternalSocialGraphOpenError::boxed(
                format!(
                    "open read transaction (readers {}/{}, map {} bytes)",
                    info.number_of_readers, info.maximum_number_of_readers, info.map_size
                ),
                error,
            )
        })?;
        let str_to_unique_id =
            open_required_database::<Str, U32<BigEndian>>(&env, &rtxn, STR_TO_UNIQUE_ID_DB)
                .map_err(|error| {
                    ExternalSocialGraphOpenError::boxed_source(
                        format!("open {STR_TO_UNIQUE_ID_DB} database"),
                        error,
                    )
                })?;
        let _follow_distance_by_user = open_required_database::<U32<BigEndian>, U32<BigEndian>>(
            &env,
            &rtxn,
            FOLLOW_DISTANCE_BY_USER_DB,
        )
        .map_err(|error| {
            ExternalSocialGraphOpenError::boxed_source(
                format!("open {FOLLOW_DISTANCE_BY_USER_DB} database"),
                error,
            )
        })?;
        let followed_by_user = open_required_database::<U32<BigEndian>, SerdeBincode<Vec<u32>>>(
            &env,
            &rtxn,
            FOLLOWED_BY_USER_DB,
        )
        .map_err(|error| {
            ExternalSocialGraphOpenError::boxed_source(
                format!("open {FOLLOWED_BY_USER_DB} database"),
                error,
            )
        })?;
        let _followers_by_user = open_required_database::<U32<BigEndian>, SerdeBincode<Vec<u32>>>(
            &env,
            &rtxn,
            FOLLOWERS_BY_USER_DB,
        )
        .map_err(|error| {
            ExternalSocialGraphOpenError::boxed_source(
                format!("open {FOLLOWERS_BY_USER_DB} database"),
                error,
            )
        })?;
        let muted_by_user = open_required_database::<U32<BigEndian>, SerdeBincode<Vec<u32>>>(
            &env,
            &rtxn,
            MUTED_BY_USER_DB,
        )
        .map_err(|error| {
            ExternalSocialGraphOpenError::boxed_source(
                format!("open {MUTED_BY_USER_DB} database"),
                error,
            )
        })?;
        let _user_muted_by = open_required_database::<U32<BigEndian>, SerdeBincode<Vec<u32>>>(
            &env,
            &rtxn,
            USER_MUTED_BY_DB,
        )
        .map_err(|error| {
            ExternalSocialGraphOpenError::boxed_source(
                format!("open {USER_MUTED_BY_DB} database"),
                error,
            )
        })?;

        let root_id = str_to_unique_id
            .get(&rtxn, root_pubkey)?
            .ok_or("external social graph does not contain the configured root")?;
        if _follow_distance_by_user.get(&rtxn, &root_id)? != Some(0) {
            return Err("external social graph root does not match the configured root".into());
        }

        let estimated_nodes = str_to_unique_id.stat(&rtxn)?.entries;
        let mut mapper = DenseIdMapper::with_capacity(estimated_nodes);
        let mut pubkey_to_id = HashMap::new();
        let mut other_node_to_id = HashMap::new();
        for entry in str_to_unique_id.iter(&rtxn)? {
            let (pubkey, raw_id) = entry?;
            let dense_id = mapper.get_or_insert(raw_id)?;
            if let Some(bytes) = parse_hex_32(pubkey) {
                pubkey_to_id.insert(bytes, dense_id);
            } else {
                other_node_to_id.insert(pubkey.to_string(), dense_id);
            }
        }
        let (followed_spans, followed_buf) =
            collect_csr_spans(&followed_by_user, &rtxn, &mut mapper)?;
        let (muted_spans, muted_buf) = collect_csr_spans(&muted_by_user, &rtxn, &mut mapper)?;
        drop(rtxn);
        let node_count = mapper.len();
        drop(mapper);

        let followed_by_user = CsrEdges::from_spans(node_count, &followed_spans, &followed_buf)?;
        drop(followed_spans);
        drop(followed_buf);
        let muted_by_user = CsrEdges::from_spans(node_count, &muted_spans, &muted_buf)?;
        drop(muted_spans);
        drop(muted_buf);

        Ok(Self {
            named: None,
            policy: VisibilityPolicy::new(
                root_pubkey,
                node_count,
                pubkey_to_id,
                other_node_to_id,
                followed_by_user,
                muted_by_user,
            )?
            .into(),
        })
    }

    pub fn follow_list_count(&self) -> Result<usize, Box<dyn Error + Send + Sync>> {
        Ok(self
            .policy
            .read()
            .map_err(|_| "graph policy lock poisoned")?
            .followed_by_user
            .non_empty_owners)
    }

    pub fn is_pubkey_in_graph(&self, pubkey: &str) -> Result<bool, Box<dyn Error + Send + Sync>> {
        Ok(self
            .policy
            .read()
            .map_err(|_| "graph policy lock poisoned")?
            .is_pubkey_in_graph(pubkey))
    }

    pub fn recipient_has_muted_author(
        &self,
        recipient: &str,
        author: &str,
    ) -> Result<bool, Box<dyn Error + Send + Sync>> {
        Ok(self
            .policy
            .read()
            .map_err(|_| "graph policy lock poisoned")?
            .recipient_has_muted_author(recipient, author))
    }

    pub fn is_author_visible(
        &self,
        recipient: &str,
        author: &str,
    ) -> Result<bool, Box<dyn Error + Send + Sync>> {
        Ok(self
            .policy
            .read()
            .map_err(|_| "graph policy lock poisoned")?
            .is_author_visible(recipient, author))
    }

    pub fn refresh(
        &self,
        source: &str,
        root_pubkey: &str,
    ) -> Result<bool, Box<dyn Error + Send + Sync>> {
        // Fetch and fully compute the next policy before replacing the active
        // snapshot. Readers never observe a partially rebuilt graph.
        if let Some((named, installed)) = &self.named {
            let mut current = installed
                .lock()
                .map_err(|_| "graph generation lock poisoned")?;
            let (generation, bytes) = named.fetch(Some(&current))?;
            let updated = if let Some(bytes) = bytes {
                let policy = parse_social_graph_binary(root_pubkey, &bytes)?;
                drop(bytes);
                let old = std::mem::replace(
                    &mut *self
                        .policy
                        .write()
                        .map_err(|_| "graph policy lock poisoned")?,
                    policy,
                );
                drop(old);
                true
            } else {
                false
            };
            *current = generation;
            return Ok(updated);
        }
        let replacement = Self::open(source, root_pubkey)?;
        let policy = replacement
            .policy
            .into_inner()
            .map_err(|_| "graph policy lock poisoned")?;
        let old = std::mem::replace(
            &mut *self
                .policy
                .write()
                .map_err(|_| "graph policy lock poisoned")?,
            policy,
        );
        drop(old);
        Ok(true)
    }

    pub async fn refresh_async(
        &self,
        source: &str,
        root_pubkey: &str,
    ) -> Result<bool, Box<dyn Error + Send + Sync>> {
        if let Some((named, installed)) = &self.named {
            let previous = installed
                .lock()
                .map_err(|_| "graph generation lock poisoned")?
                .clone();
            let (generation, bytes) = named.fetch_async(Some(&previous)).await?;
            let updated = if let Some(bytes) = bytes {
                let root = root_pubkey.to_owned();
                let policy =
                    tokio::task::spawn_blocking(move || parse_social_graph_binary(&root, &bytes))
                        .await??;
                let old = std::mem::replace(
                    &mut *self
                        .policy
                        .write()
                        .map_err(|_| "graph policy lock poisoned")?,
                    policy,
                );
                drop(old);
                true
            } else {
                false
            };
            *installed
                .lock()
                .map_err(|_| "graph generation lock poisoned")? = generation;
            return Ok(updated);
        }
        let source = source.to_owned();
        let root = root_pubkey.to_owned();
        let policy = tokio::task::spawn_blocking(move || -> Result<VisibilityPolicy, Box<dyn Error + Send + Sync>> {
            let replacement = Self::open(&source, &root)?;
            replacement
                .policy
                .into_inner()
                .map_err(|_| "graph policy lock poisoned".into())
        })
        .await??;
        let old = std::mem::replace(
            &mut *self
                .policy
                .write()
                .map_err(|_| "graph policy lock poisoned")?,
            policy,
        );
        drop(old);
        Ok(true)
    }

    fn from_social_graph_url(
        url: &str,
        root_pubkey: &str,
    ) -> Result<Self, Box<dyn Error + Send + Sync>> {
        let bytes = fetch_http_snapshot(url)?;
        Self::from_social_graph_binary(root_pubkey, &bytes)
    }

    pub(crate) fn from_social_graph_binary(
        root_pubkey: &str,
        data: &[u8],
    ) -> Result<Self, Box<dyn Error + Send + Sync>> {
        let snapshot = parse_social_graph_binary(root_pubkey, data)?;
        Ok(Self {
            policy: snapshot.into(),
            named: None,
        })
    }
}

impl VisibilityPolicy {
    fn new(
        root_pubkey: &str,
        node_count: usize,
        pubkey_to_id: HashMap<[u8; 32], u32>,
        other_node_to_id: HashMap<String, u32>,
        followed_by_user: CsrEdges,
        muted_by_user: CsrEdges,
    ) -> Result<Self, Box<dyn Error + Send + Sync>> {
        let root_id = lookup_node_id(&pubkey_to_id, &other_node_to_id, root_pubkey)
            .ok_or("social graph does not contain the configured root")?;
        let follow_distance_by_user =
            calculate_follow_distances(root_id, node_count, &followed_by_user);
        let overmuted_users = calculate_overmuted_users(
            root_id,
            node_count,
            &follow_distance_by_user,
            &followed_by_user,
            &muted_by_user,
        );

        Ok(Self {
            pubkey_to_id,
            other_node_to_id,
            follow_distance_by_user,
            followed_by_user,
            muted_by_user,
            overmuted_users,
        })
    }

    #[inline]
    fn node_id(&self, pubkey: &str) -> Option<u32> {
        lookup_node_id(&self.pubkey_to_id, &self.other_node_to_id, pubkey)
    }

    #[inline]
    fn is_overmuted(&self, node_id: u32) -> bool {
        let index = node_id as usize;
        self.overmuted_users
            .get(index >> 6)
            .is_some_and(|word| (word & (1u64 << (index & 63))) != 0)
    }

    fn is_pubkey_in_graph(&self, pubkey: &str) -> bool {
        self.node_id(pubkey)
            .and_then(|pubkey_id| self.follow_distance_by_user.get(pubkey_id as usize))
            .is_some_and(|&distance| distance < UNKNOWN_FOLLOW_DISTANCE)
    }

    fn recipient_has_muted_author(&self, recipient: &str, author: &str) -> bool {
        let Some(recipient_id) = self.node_id(recipient) else {
            return false;
        };
        let Some(author_id) = self.node_id(author) else {
            return false;
        };

        self.muted_by_user.contains(recipient_id, author_id)
    }

    fn is_author_visible(&self, recipient: &str, author: &str) -> bool {
        let author_id = self.node_id(author);
        let recipient_id = self.node_id(recipient);

        if let (Some(recipient_id), Some(author_id)) = (recipient_id, author_id) {
            if self.muted_by_user.contains(recipient_id, author_id) {
                return false;
            }
        }
        if recipient == author {
            return true;
        }

        let Some(author_id) = author_id else {
            return false;
        };
        if let Some(recipient_id) = recipient_id {
            if self.followed_by_user.contains(recipient_id, author_id) {
                return true;
            }
        }

        self.follow_distance_by_user
            .get(author_id as usize)
            .is_some_and(|&distance| distance < UNKNOWN_FOLLOW_DISTANCE)
            && !self.is_overmuted(author_id)
    }
}

#[inline]
fn lookup_node_id(
    pubkey_to_id: &HashMap<[u8; 32], u32>,
    other_node_to_id: &HashMap<String, u32>,
    pubkey: &str,
) -> Option<u32> {
    if let Some(bytes) = parse_hex_32(pubkey) {
        if let Some(&id) = pubkey_to_id.get(&bytes) {
            return Some(id);
        }
    }
    if !other_node_to_id.is_empty() {
        return other_node_to_id.get(pubkey).copied();
    }
    None
}

fn collect_csr_spans(
    database: &Database<U32<BigEndian>, SerdeBincode<Vec<u32>>>,
    rtxn: &RoTxn<'_>,
    mapper: &mut DenseIdMapper,
) -> Result<(Vec<(u32, u32)>, Vec<u32>), Box<dyn Error + Send + Sync>> {
    let mut owner_spans: Vec<(u32, u32)> = vec![(0, 0); mapper.len()];
    let mut flat_buf: Vec<u32> = Vec::new();
    for entry in database.iter(rtxn)? {
        let (raw_owner, raw_targets) = entry?;
        let owner = mapper.get_or_insert(raw_owner)?;
        let start = flat_buf.len();
        flat_buf.reserve(raw_targets.len());
        for raw_target in raw_targets {
            flat_buf.push(mapper.get_or_insert(raw_target)?);
        }
        let slice = &mut flat_buf[start..];
        slice.sort_unstable();
        let deduped_len = dedup_sorted_slice(slice);
        flat_buf.truncate(start + deduped_len);
        let owner_idx = owner as usize;
        if owner_spans.len() <= owner_idx {
            owner_spans.resize(owner_idx + 1, (0, 0));
        }
        owner_spans[owner_idx] = (
            u32::try_from(start).map_err(|_| "social graph edge offset exceeds u32")?,
            u32::try_from(deduped_len).map_err(|_| "social graph owner degree exceeds u32")?,
        );
    }
    Ok((owner_spans, flat_buf))
}

fn dedup_sorted_slice(slice: &mut [u32]) -> usize {
    if slice.len() <= 1 {
        return slice.len();
    }
    let mut write = 1usize;
    for read in 1..slice.len() {
        if slice[read] != slice[write - 1] {
            slice[write] = slice[read];
            write += 1;
        }
    }
    write
}

fn calculate_overmuted_users(
    root_id: u32,
    node_count: usize,
    follow_distance_by_user: &[u16],
    followed_by_user: &CsrEdges,
    muted_by_user: &CsrEdges,
) -> Vec<u64> {
    let mut nearest_distance = vec![UNKNOWN_FOLLOW_DISTANCE; node_count];
    let mut nearest_followers = vec![0u32; node_count];
    let mut nearest_muters = vec![0u32; node_count];

    for (owner, &distance) in follow_distance_by_user.iter().enumerate() {
        if distance >= UNKNOWN_FOLLOW_DISTANCE {
            continue;
        }
        for &target in followed_by_user.targets(owner as u32) {
            let t = target as usize;
            let best = nearest_distance[t];
            if distance < best {
                nearest_distance[t] = distance;
                nearest_followers[t] = 1;
                nearest_muters[t] = 0;
            } else if distance == best {
                nearest_followers[t] = nearest_followers[t].saturating_add(1);
            }
        }
    }

    for (owner, &distance) in follow_distance_by_user.iter().enumerate() {
        if distance >= UNKNOWN_FOLLOW_DISTANCE {
            continue;
        }
        for &target in muted_by_user.targets(owner as u32) {
            let t = target as usize;
            let best = nearest_distance[t];
            if distance < best {
                nearest_distance[t] = distance;
                nearest_followers[t] = 0;
                nearest_muters[t] = 1;
            } else if distance == best {
                nearest_muters[t] = nearest_muters[t].saturating_add(1);
            }
        }
    }

    let mut overmuted = vec![0u64; node_count.div_ceil(64)];
    let root_idx = root_id as usize;
    for target in 0..node_count {
        if target == root_idx {
            continue;
        }
        if nearest_distance[target] < UNKNOWN_FOLLOW_DISTANCE
            && (nearest_muters[target] as usize).saturating_mul(OVERMUTE_THRESHOLD)
                > (nearest_followers[target] as usize)
        {
            overmuted[target >> 6] |= 1u64 << (target & 63);
        }
    }
    overmuted
}

fn open_read_only_graph_with_retries(
    path: &Path,
    root_pubkey: &str,
) -> Result<ExternalSocialGraph, Box<dyn Error + Send + Sync>> {
    for attempt in 0..=OPEN_RETRY_ATTEMPTS {
        match open_read_only_graph(path, root_pubkey) {
            Ok(graph) => return Ok(graph),
            Err(error)
                if is_temporary_resource_error(error.as_ref()) && attempt < OPEN_RETRY_ATTEMPTS =>
            {
                thread::sleep(Duration::from_millis(OPEN_RETRY_DELAY_MS));
            }
            Err(error) => return Err(error),
        }
    }

    open_read_only_graph(path, root_pubkey)
}

fn open_read_only_graph(
    path: &Path,
    root_pubkey: &str,
) -> Result<ExternalSocialGraph, Box<dyn Error + Send + Sync>> {
    let env = open_read_only_env(path)
        .map_err(|error| ExternalSocialGraphOpenError::boxed("open read-only LMDB env", error))?;
    env.clear_stale_readers().map_err(|error| {
        let info = env.info();
        ExternalSocialGraphOpenError::boxed(
            format!(
                "clear stale readers (readers {}/{}, map {} bytes)",
                info.number_of_readers, info.maximum_number_of_readers, info.map_size
            ),
            error,
        )
    })?;
    ExternalSocialGraph::from_env(env, root_pubkey)
}

fn open_read_only_env(path: &Path) -> Result<Env, HeedError> {
    let mut options = EnvOpenOptions::new();
    options.map_size(DEFAULT_MAP_SIZE).max_dbs(MAX_DBS);
    unsafe {
        options.flags(EnvFlags::READ_ONLY);
        options.open(path)
    }
}

fn is_temporary_resource_error(error: &(dyn Error + 'static)) -> bool {
    if let Some(heed_error) = error.downcast_ref::<HeedError>() {
        if matches!(
            heed_error,
            HeedError::Io(io_error)
                if io_error.kind() == io::ErrorKind::WouldBlock
                    || io_error.raw_os_error() == Some(11)
        ) {
            return true;
        }
    }

    if let Some(io_error) = error.downcast_ref::<io::Error>() {
        if io_error.kind() == io::ErrorKind::WouldBlock || io_error.raw_os_error() == Some(11) {
            return true;
        }
    }

    error.source().is_some_and(is_temporary_resource_error)
}

fn open_required_database<KC, DC>(
    env: &Env,
    rtxn: &RoTxn,
    name: &'static str,
) -> Result<Database<KC, DC>, Box<dyn Error + Send + Sync>>
where
    KC: heed::BytesEncode<'static> + heed::BytesDecode<'static> + 'static,
    DC: heed::BytesEncode<'static> + heed::BytesDecode<'static> + 'static,
{
    env.open_database(rtxn, Some(name))?.ok_or_else(|| {
        format!("required database missing from external social graph: {name}").into()
    })
}

fn parse_social_graph_binary(
    root_pubkey: &str,
    data: &[u8],
) -> Result<VisibilityPolicy, Box<dyn Error + Send + Sync>> {
    let mut offset = 0usize;
    let version = read_varint(data, &mut offset)?;
    if !matches!(version, SOCIAL_GRAPH_BINARY_FORMAT_VERSION | 3 | 4) {
        return Err(format!("unsupported social graph binary version: {version}").into());
    }

    let ids_count = usize::try_from(read_varint(data, &mut offset)?)
        .map_err(|_| "social graph ids count does not fit in memory")?;
    if ids_count > data.len().saturating_sub(offset) {
        return Err("social graph count exceeds remaining input".into());
    }
    let mut mapper = DenseIdMapper::with_capacity(ids_count);
    let mut pubkey_to_id = HashMap::with_capacity(ids_count);
    let mut other_node_to_id = HashMap::new();
    for _ in 0..ids_count {
        let (node_key, raw_id) = read_graph_node(version, data, &mut offset)?;
        let dense_id = mapper.get_or_insert(raw_id)?;
        match node_key {
            NodeKey::Pubkey(bytes) => {
                pubkey_to_id.insert(bytes, dense_id);
            }
            NodeKey::Other(value) => {
                other_node_to_id.insert(value, dense_id);
            }
        }
    }

    let (followed_spans, followed_buf) = parse_edge_lists(version, data, &mut offset, &mut mapper)?;
    let (muted_spans, muted_buf) = parse_edge_lists(version, data, &mut offset, &mut mapper)?;

    if offset != data.len() {
        return Err("social graph binary has trailing bytes".into());
    }

    let node_count = mapper.len();
    drop(mapper);

    let followed_by_user = CsrEdges::from_spans(node_count, &followed_spans, &followed_buf)?;
    drop(followed_spans);
    drop(followed_buf);
    let muted_by_user = CsrEdges::from_spans(node_count, &muted_spans, &muted_buf)?;
    drop(muted_spans);
    drop(muted_buf);

    VisibilityPolicy::new(
        root_pubkey,
        node_count,
        pubkey_to_id,
        other_node_to_id,
        followed_by_user,
        muted_by_user,
    )
}

fn parse_edge_lists(
    version: u64,
    data: &[u8],
    offset: &mut usize,
    mapper: &mut DenseIdMapper,
) -> Result<(Vec<(u32, u32)>, Vec<u32>), Box<dyn Error + Send + Sync>> {
    let list_count = usize::try_from(read_varint(data, offset)?)
        .map_err(|_| "social graph edge list count does not fit in memory")?;
    if list_count > data.len().saturating_sub(*offset) {
        return Err("social graph count exceeds remaining input".into());
    }
    let mut owner_spans: Vec<(u32, u32)> = vec![(0, 0); mapper.len()];
    let mut flat_buf: Vec<u32> = Vec::new();
    for _ in 0..list_count {
        let raw_owner = u32::try_from(read_varint(data, offset)?)
            .map_err(|_| "social graph owner id exceeds u32")?;
        let owner = mapper.get_or_insert(raw_owner)?;
        let _created_at = read_varint(data, offset)?;
        if version >= 4 {
            let flag = read_bytes(data, offset, 1)?[0];
            if flag > 2 {
                return Err("invalid social graph revision flag".into());
            }
            if flag != 0 {
                read_bytes(data, offset, 32)?;
            }
        }
        let target_count = usize::try_from(read_varint(data, offset)?)
            .map_err(|_| "social graph target count does not fit in memory")?;
        if target_count > data.len().saturating_sub(*offset) {
            return Err("social graph count exceeds remaining input".into());
        }
        let start = flat_buf.len();
        flat_buf.reserve(target_count);
        for _ in 0..target_count {
            let raw_target = u32::try_from(read_varint(data, offset)?)
                .map_err(|_| "social graph target id exceeds u32")?;
            flat_buf.push(mapper.get_or_insert(raw_target)?);
        }
        let slice = &mut flat_buf[start..];
        slice.sort_unstable();
        let deduped_len = dedup_sorted_slice(slice);
        flat_buf.truncate(start + deduped_len);

        let owner_idx = owner as usize;
        if owner_spans.len() <= owner_idx {
            owner_spans.resize(owner_idx + 1, (0, 0));
        }
        owner_spans[owner_idx] = (
            u32::try_from(start).map_err(|_| "social graph edge offset exceeds u32")?,
            u32::try_from(deduped_len).map_err(|_| "social graph owner degree exceeds u32")?,
        );
    }
    Ok((owner_spans, flat_buf))
}

fn read_graph_node(
    version: u64,
    data: &[u8],
    offset: &mut usize,
) -> Result<(NodeKey, u32), Box<dyn Error + Send + Sync>> {
    if version == SOCIAL_GRAPH_BINARY_FORMAT_VERSION {
        let mut pubkey = [0u8; 32];
        pubkey.copy_from_slice(read_bytes(data, offset, 32)?);
        let id =
            u32::try_from(read_varint(data, offset)?).map_err(|_| "social graph id exceeds u32")?;
        return Ok((NodeKey::Pubkey(pubkey), id));
    }
    let id =
        u32::try_from(read_varint(data, offset)?).map_err(|_| "social graph id exceeds u32")?;
    let node_key = match read_varint(data, offset)? {
        0 => {
            let mut pubkey = [0u8; 32];
            pubkey.copy_from_slice(read_bytes(data, offset, 32)?);
            NodeKey::Pubkey(pubkey)
        }
        1 => NodeKey::Other(uuid::Uuid::from_slice(read_bytes(data, offset, 16)?)?.to_string()),
        2 => {
            let length = usize::try_from(read_varint(data, offset)?)
                .map_err(|_| "social graph node length exceeds usize")?;
            let value = std::str::from_utf8(read_bytes(data, offset, length)?)?;
            if value.trim().is_empty() {
                return Err("social graph contains an empty node".into());
            }
            if let Some(bytes) = parse_hex_32(value) {
                NodeKey::Pubkey(bytes)
            } else {
                NodeKey::Other(value.to_owned())
            }
        }
        kind => return Err(format!("unsupported social graph node type: {kind}").into()),
    };
    Ok((node_key, id))
}

fn calculate_follow_distances(
    root_id: u32,
    node_count: usize,
    followed_by_user: &CsrEdges,
) -> Vec<u16> {
    let mut distances = vec![UNKNOWN_FOLLOW_DISTANCE; node_count];
    if (root_id as usize) >= node_count {
        return distances;
    }
    distances[root_id as usize] = 0;

    let mut queue = VecDeque::with_capacity(node_count.min(65_536));
    queue.push_back(root_id);
    while let Some(user) = queue.pop_front() {
        let distance = distances[user as usize];
        let next_distance = distance.saturating_add(1);
        if next_distance >= UNKNOWN_FOLLOW_DISTANCE {
            continue;
        }
        for &followed_user in followed_by_user.targets(user) {
            let idx = followed_user as usize;
            if distances[idx] != UNKNOWN_FOLLOW_DISTANCE {
                continue;
            }
            distances[idx] = next_distance;
            queue.push_back(followed_user);
        }
    }

    distances
}

fn fetch_http_snapshot(url: &str) -> Result<Vec<u8>, Box<dyn Error + Send + Sync>> {
    let (host, port, path) = parse_http_url(url)?;
    let address = (host.as_str(), port)
        .to_socket_addrs()?
        .next()
        .ok_or("social graph snapshot host did not resolve")?;
    let mut stream = TcpStream::connect_timeout(&address, HTTP_SNAPSHOT_TIMEOUT)?;
    stream.set_read_timeout(Some(HTTP_SNAPSHOT_TIMEOUT))?;
    stream.set_write_timeout(Some(HTTP_SNAPSHOT_TIMEOUT))?;

    let host_header = if port == 80 {
        host.clone()
    } else {
        format!("{host}:{port}")
    };
    let request = format!(
        "GET {path} HTTP/1.1\r\nHost: {host_header}\r\nAccept: application/octet-stream\r\nConnection: close\r\n\r\n"
    );
    stream.write_all(request.as_bytes())?;

    let mut response = Vec::new();
    stream.read_to_end(&mut response)?;
    let header_end = response
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .ok_or("social graph snapshot response is missing headers")?;
    let headers = String::from_utf8_lossy(&response[..header_end]);
    let status = headers
        .lines()
        .next()
        .ok_or("social graph snapshot response is empty")?;
    if !status.contains(" 200 ") {
        return Err(format!("social graph snapshot request failed: {status}").into());
    }

    let body = &response[header_end + 4..];
    if headers
        .to_ascii_lowercase()
        .lines()
        .any(|line| line.trim() == "transfer-encoding: chunked")
    {
        decode_chunked_body(body)
    } else {
        Ok(body.to_vec())
    }
}

fn parse_http_url(url: &str) -> Result<(String, u16, String), Box<dyn Error + Send + Sync>> {
    let rest = url
        .strip_prefix("http://")
        .ok_or("only http social graph snapshot URLs are supported")?;
    let (authority, path) = rest
        .split_once('/')
        .map(|(authority, path)| (authority, format!("/{path}")))
        .unwrap_or((rest, "/".to_string()));
    if authority.is_empty() {
        return Err("social graph snapshot URL is missing a host".into());
    }

    let (host, port) = match authority.rsplit_once(':') {
        Some((host, port)) if !host.is_empty() => (host.to_string(), port.parse()?),
        _ => (authority.to_string(), 80),
    };

    Ok((host, port, path))
}

fn decode_chunked_body(body: &[u8]) -> Result<Vec<u8>, Box<dyn Error + Send + Sync>> {
    let mut offset = 0usize;
    let mut decoded = Vec::new();
    loop {
        let line_end = find_crlf(body, offset).ok_or("invalid chunked social graph response")?;
        let line = std::str::from_utf8(&body[offset..line_end])?;
        let size_text = line.split(';').next().unwrap_or(line).trim();
        let size = usize::from_str_radix(size_text, 16)?;
        offset = line_end + 2;
        if size == 0 {
            return Ok(decoded);
        }
        let end = offset
            .checked_add(size)
            .ok_or("chunked social graph response is too large")?;
        if end + 2 > body.len() || &body[end..end + 2] != b"\r\n" {
            return Err("invalid chunked social graph response body".into());
        }
        decoded.extend_from_slice(&body[offset..end]);
        offset = end + 2;
    }
}

fn find_crlf(bytes: &[u8], start: usize) -> Option<usize> {
    bytes
        .get(start..)?
        .windows(2)
        .position(|window| window == b"\r\n")
        .map(|position| start + position)
}

fn read_varint(data: &[u8], offset: &mut usize) -> Result<u64, Box<dyn Error + Send + Sync>> {
    let mut value = 0u64;
    let mut shift = 0u32;
    loop {
        if shift >= 64 {
            return Err("social graph varint is too large".into());
        }
        let byte = *data
            .get(*offset)
            .ok_or("unexpected end of social graph binary")?;
        *offset += 1;
        value |= u64::from(byte & 0x7f) << shift;
        if byte & 0x80 == 0 {
            return Ok(value);
        }
        shift += 7;
    }
}

fn read_bytes<'a>(
    data: &'a [u8],
    offset: &mut usize,
    len: usize,
) -> Result<&'a [u8], Box<dyn Error + Send + Sync>> {
    let end = offset
        .checked_add(len)
        .ok_or("social graph binary offset overflow")?;
    if end > data.len() {
        return Err("unexpected end of social graph binary".into());
    }
    let slice = &data[*offset..end];
    *offset = end;
    Ok(slice)
}

#[inline]
fn parse_hex_32(input: &str) -> Option<[u8; 32]> {
    let bytes = input.as_bytes();
    if bytes.len() != 64 {
        return None;
    }
    let mut output = [0u8; 32];
    for (index, chunk) in bytes.chunks_exact(2).enumerate() {
        let hi = hex_nibble(chunk[0])?;
        let lo = hex_nibble(chunk[1])?;
        output[index] = (hi << 4) | lo;
    }
    Some(output)
}

#[inline]
fn hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;
    use std::fs;
    use uuid::Uuid;

    fn test_invert_edges(edges_by_owner: &HashMap<u32, HashSet<u32>>) -> HashMap<u32, HashSet<u32>> {
        let mut owners_by_target: HashMap<u32, HashSet<u32>> = HashMap::new();
        for (owner, targets) in edges_by_owner {
            for target in targets {
                owners_by_target.entry(*target).or_default().insert(*owner);
            }
        }
        owners_by_target
    }

    fn test_follow_distances(
        root_id: u32,
        followed_by_user: &HashMap<u32, HashSet<u32>>,
    ) -> HashMap<u32, u32> {
        let mut distances: HashMap<u32, u32> = HashMap::new();
        distances.insert(root_id, 0);
        let mut queue = VecDeque::from([root_id]);
        while let Some(user) = queue.pop_front() {
            let Some(distance) = distances.get(&user).copied() else {
                continue;
            };
            let Some(followed_users) = followed_by_user.get(&user) else {
                continue;
            };
            let next_distance = distance.saturating_add(1);
            for followed_user in followed_users {
                if distances.contains_key(followed_user) {
                    continue;
                }
                distances.insert(*followed_user, next_distance);
                queue.push_back(*followed_user);
            }
        }
        distances
    }

    #[test]
    fn version_four_revisions_keep_notification_visibility_rules() {
        let root = repeated_hex(1);
        let friend = repeated_hex(2);
        let muted = repeated_hex(3);
        let mut bytes = vec![4, 3];
        for (index, key) in [&root, &friend, &muted].iter().enumerate() {
            bytes.extend([(index + 1) as u8, 0]);
            for offset in (0..key.len()).step_by(2) {
                bytes.push(u8::from_str_radix(&key[offset..offset + 2], 16).unwrap());
            }
        }
        bytes.extend([1, 1, 100, 2]);
        bytes.extend([7; 32]);
        bytes.extend([1, 2]);
        bytes.extend([1, 1, 100, 1]);
        bytes.extend([8; 32]);
        bytes.extend([1, 3]);
        let graph = ExternalSocialGraph::from_social_graph_binary(&root, &bytes).unwrap();
        assert!(graph.is_author_visible(&root, &friend).unwrap());
        assert!(!graph.is_author_visible(&root, &muted).unwrap());
        let revision_flag = 2 + 3 * 34 + 3;
        bytes[revision_flag] = 3;
        assert!(ExternalSocialGraph::from_social_graph_binary(&root, &bytes).is_err());
    }

    #[test]
    fn version_three_snapshot_keeps_notification_visibility_rules() {
        let root = repeated_hex(1);
        let friend = repeated_hex(2);
        let muted = repeated_hex(3);
        let legacy = binary_snapshot(
            &[&root, &friend, &muted],
            &[(1, &[2]), (2, &[3])],
            &[(1, &[3])],
        );
        let mut current = vec![3, 5];
        for (index, pubkey) in [&root, &friend, &muted].iter().enumerate() {
            current.extend([(index + 1) as u8, 0]);
            for offset in (0..pubkey.len()).step_by(2) {
                current.push(u8::from_str_radix(&pubkey[offset..offset + 2], 16).unwrap());
            }
        }
        current.extend([4, 1]);
        current.extend(Uuid::nil().as_bytes());
        current.extend([5, 2, 6]);
        current.extend(b"entity");
        current.extend_from_slice(&legacy[2 + 3 * 33..]);
        let graph = ExternalSocialGraph::from_social_graph_binary(&root, &current).unwrap();
        assert!(graph.is_author_visible(&root, &friend).unwrap());
        assert!(!graph.is_author_visible(&root, &muted).unwrap());
        assert!(!graph.is_author_visible(&root, &repeated_hex(9)).unwrap());

        let mut invalid = current.clone();
        invalid[3] = 9;
        assert!(ExternalSocialGraph::from_social_graph_binary(&root, &invalid).is_err());
        assert!(ExternalSocialGraph::from_social_graph_binary(&root, &current[..12]).is_err());
    }

    #[test]
    fn refresh_updates_visibility_and_keeps_complete_policy_on_failure() {
        let root = "11".repeat(32);
        let friend = "22".repeat(32);
        let sender = "33".repeat(32);
        let initial = binary_snapshot(&[&root, &friend, &sender], &[(1, &[2]), (2, &[3])], &[]);
        let muted = binary_snapshot(
            &[&root, &friend, &sender],
            &[(1, &[2]), (2, &[3])],
            &[(1, &[3])],
        );
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/social-graph", listener.local_addr().unwrap());
        let server = thread::spawn(move || {
            for body in [initial, muted, vec![255]] {
                let (mut stream, _) = listener.accept().unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                let mut request = Vec::new();
                let mut byte = [0];
                while !request.ends_with(b"\r\n\r\n") {
                    stream.read_exact(&mut byte).unwrap();
                    request.push(byte[0]);
                }
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                )
                .unwrap();
                stream.write_all(&body).unwrap();
            }
        });
        let graph = ExternalSocialGraph::open(&url, &root).unwrap();
        assert!(graph.is_author_visible(&root, &sender).unwrap());
        graph.refresh(&url, &root).unwrap();
        assert!(!graph.is_author_visible(&root, &sender).unwrap());
        assert!(graph.is_author_visible(&root, &friend).unwrap());
        assert!(graph.refresh(&url, &root).is_err());
        assert!(!graph.is_author_visible(&root, &sender).unwrap());
        assert!(graph.is_author_visible(&root, &friend).unwrap());
        server.join().unwrap();
    }

    const TEST_MAP_SIZE: usize = 128 * 1024 * 1024;

    #[test]
    fn reads_follow_distances_and_mute_lists_from_snapshot() {
        let path =
            std::env::temp_dir().join(format!("nns-external-social-graph-test-{}", Uuid::new_v4()));
        fs::create_dir_all(&path).unwrap();

        let env = write_lmdb_snapshot(
            &path,
            &[
                ("recipient", 1),
                ("allowed", 2),
                ("muted", 3),
                ("distant", 4),
            ],
            1,
            &[(1, &[2]), (2, &[3])],
            &[(1, &[3])],
        );

        let graph = ExternalSocialGraph::from_env(env, "recipient").unwrap();

        assert!(graph.is_pubkey_in_graph("allowed").unwrap());
        assert!(graph.is_pubkey_in_graph("muted").unwrap());
        assert!(!graph.is_pubkey_in_graph("distant").unwrap());
        assert!(!graph.is_pubkey_in_graph("missing").unwrap());

        assert!(graph
            .recipient_has_muted_author("recipient", "muted")
            .unwrap());
        assert!(!graph
            .recipient_has_muted_author("recipient", "allowed")
            .unwrap());
        assert!(!graph
            .recipient_has_muted_author("missing", "muted")
            .unwrap());
        assert!(graph.is_author_visible("recipient", "allowed").unwrap());
        assert!(!graph.is_author_visible("recipient", "muted").unwrap());

        drop(graph);
        fs::remove_dir_all(path).unwrap();
    }

    #[test]
    fn lmdb_snapshot_precomputes_overmute_visibility() {
        let path =
            std::env::temp_dir().join(format!("nns-external-visibility-test-{}", Uuid::new_v4()));
        fs::create_dir_all(&path).unwrap();
        let env = write_lmdb_snapshot(
            &path,
            &[("root", 1), ("follower", 2), ("muter", 3), ("target", 4)],
            1,
            &[(1, &[2, 3]), (2, &[4])],
            &[(3, &[4])],
        );

        let graph = ExternalSocialGraph::from_env(env, "root").unwrap();
        assert!(!graph.is_author_visible("root", "target").unwrap());

        drop(graph);
        fs::remove_dir_all(path).unwrap();
    }

    #[test]
    fn reads_follow_distances_and_mute_lists_from_binary_snapshot() {
        let root = repeated_hex(1);
        let allowed = repeated_hex(2);
        let muted = repeated_hex(3);
        let distant = repeated_hex(4);
        let recipient = repeated_hex(5);

        let mut bytes = Vec::new();
        write_varint_for_test(&mut bytes, SOCIAL_GRAPH_BINARY_FORMAT_VERSION);
        write_varint_for_test(&mut bytes, 5);
        push_id_for_test(&mut bytes, &root, 1);
        push_id_for_test(&mut bytes, &allowed, 2);
        push_id_for_test(&mut bytes, &muted, 3);
        push_id_for_test(&mut bytes, &distant, 4);
        push_id_for_test(&mut bytes, &recipient, 5);

        write_varint_for_test(&mut bytes, 1);
        write_varint_for_test(&mut bytes, 1);
        write_varint_for_test(&mut bytes, 0);
        write_varint_for_test(&mut bytes, 2);
        write_varint_for_test(&mut bytes, 2);
        write_varint_for_test(&mut bytes, 3);

        write_varint_for_test(&mut bytes, 1);
        write_varint_for_test(&mut bytes, 5);
        write_varint_for_test(&mut bytes, 0);
        write_varint_for_test(&mut bytes, 1);
        write_varint_for_test(&mut bytes, 3);

        let graph = ExternalSocialGraph::from_social_graph_binary(&root, &bytes).unwrap();

        assert!(graph.is_pubkey_in_graph(&allowed).unwrap());
        assert!(graph.is_pubkey_in_graph(&muted).unwrap());
        assert!(!graph.is_pubkey_in_graph(&distant).unwrap());
        assert!(!graph.is_pubkey_in_graph(&repeated_hex(6)).unwrap());

        assert!(graph
            .recipient_has_muted_author(&recipient, &muted)
            .unwrap());
        assert!(!graph
            .recipient_has_muted_author(&recipient, &allowed)
            .unwrap());
        assert!(!graph
            .recipient_has_muted_author(&repeated_hex(6), &muted)
            .unwrap());
    }

    #[test]
    fn blocks_one_near_muter_against_one_near_follower() {
        let root = repeated_hex(1);
        let follower = repeated_hex(2);
        let muter = repeated_hex(3);
        let target = repeated_hex(4);
        let bytes = binary_snapshot(
            &[&root, &follower, &muter, &target],
            &[(1, &[2, 3]), (2, &[4])],
            &[(3, &[4])],
        );
        let graph = ExternalSocialGraph::from_social_graph_binary(&root, &bytes).unwrap();

        assert!(!graph.is_author_visible(&root, &target).unwrap());
    }

    #[test]
    fn blocks_unknown_authors() {
        let root = repeated_hex(1);
        let known = repeated_hex(2);
        let unreachable = repeated_hex(3);
        let missing = repeated_hex(4);
        let bytes = binary_snapshot(&[&root, &known, &unreachable], &[(1, &[2])], &[]);
        let graph = ExternalSocialGraph::from_social_graph_binary(&root, &bytes).unwrap();

        assert!(graph.is_author_visible(&root, &known).unwrap());
        assert!(!graph.is_author_visible(&root, &unreachable).unwrap());
        assert!(!graph.is_author_visible(&root, &missing).unwrap());
    }

    #[test]
    fn preserves_self_and_direct_follows_unless_directly_muted() {
        let root = repeated_hex(1);
        let followed = repeated_hex(2);
        let bytes = binary_snapshot(&[&root, &followed], &[(1, &[2])], &[]);
        let graph = ExternalSocialGraph::from_social_graph_binary(&root, &bytes).unwrap();

        assert!(graph.is_author_visible(&root, &root).unwrap());
        assert!(graph.is_author_visible(&root, &followed).unwrap());

        let muted_bytes = binary_snapshot(&[&root, &followed], &[(1, &[2])], &[(1, &[2])]);
        let muted_graph =
            ExternalSocialGraph::from_social_graph_binary(&root, &muted_bytes).unwrap();
        assert!(!muted_graph.is_author_visible(&root, &followed).unwrap());
    }

    #[test]
    fn recipient_direct_follow_bypasses_global_overmute() {
        let root = repeated_hex(1);
        let follower = repeated_hex(2);
        let muter = repeated_hex(3);
        let target = repeated_hex(4);
        let recipient = repeated_hex(5);
        let bytes = binary_snapshot(
            &[&root, &follower, &muter, &target, &recipient],
            &[(1, &[2, 3, 5]), (2, &[4]), (5, &[4])],
            &[(3, &[4])],
        );
        let graph = ExternalSocialGraph::from_social_graph_binary(&root, &bytes).unwrap();

        assert!(!graph.is_author_visible(&root, &target).unwrap());
        assert!(graph.is_author_visible(&recipient, &target).unwrap());
    }

    #[test]
    fn configured_root_is_never_globally_overmuted() {
        let root = repeated_hex(1);
        let muter = repeated_hex(2);
        let recipient = repeated_hex(3);
        let bytes = binary_snapshot(&[&root, &muter, &recipient], &[(1, &[2, 3])], &[(2, &[1])]);
        let graph = ExternalSocialGraph::from_social_graph_binary(&root, &bytes).unwrap();

        assert!(graph.is_author_visible(&recipient, &root).unwrap());
    }

    #[test]
    fn ignores_farther_mutes_when_a_nearer_follow_opinion_exists() {
        let root = repeated_hex(1);
        let near_follower = repeated_hex(2);
        let bridge = repeated_hex(3);
        let far_muter = repeated_hex(4);
        let target = repeated_hex(5);
        let bytes = binary_snapshot(
            &[&root, &near_follower, &bridge, &far_muter, &target],
            &[(1, &[2, 3]), (2, &[5]), (3, &[4])],
            &[(4, &[5])],
        );
        let graph = ExternalSocialGraph::from_social_graph_binary(&root, &bytes).unwrap();

        assert!(graph.is_author_visible(&root, &target).unwrap());
    }

    #[test]
    fn sparse_ids_duplicate_edges_and_simultaneous_follow_and_mute_match_policy() {
        let root = repeated_hex(1);
        let friend = repeated_hex(2);
        let muter_and_follower = repeated_hex(3);
        let target = repeated_hex(4);
        let replaced_friend = repeated_hex(5);

        let mut bytes = Vec::new();
        write_varint_for_test(&mut bytes, SOCIAL_GRAPH_BINARY_FORMAT_VERSION);
        write_varint_for_test(&mut bytes, 5);
        push_id_for_test(&mut bytes, &root, 10_000);
        push_id_for_test(&mut bytes, &friend, 500_000);
        push_id_for_test(&mut bytes, &muter_and_follower, 1_500_000);
        push_id_for_test(&mut bytes, &target, 3_126_696);
        push_id_for_test(&mut bytes, &replaced_friend, 2_000_000);

        // 4 follow lists, including a later overwrite for root (10_000) and duplicate targets.
        write_varint_for_test(&mut bytes, 4);
        // Initial root list (should be overwritten by the second root entry)
        write_varint_for_test(&mut bytes, 10_000);
        write_varint_for_test(&mut bytes, 1);
        write_varint_for_test(&mut bytes, 1);
        write_varint_for_test(&mut bytes, 2_000_000);
        // Overwriting root list with duplicate targets
        write_varint_for_test(&mut bytes, 10_000);
        write_varint_for_test(&mut bytes, 2);
        write_varint_for_test(&mut bytes, 3);
        write_varint_for_test(&mut bytes, 500_000);
        write_varint_for_test(&mut bytes, 500_000);
        write_varint_for_test(&mut bytes, 1_500_000);
        // friend follows target twice (deduplicated -> 1 follower)
        write_varint_for_test(&mut bytes, 500_000);
        write_varint_for_test(&mut bytes, 2);
        write_varint_for_test(&mut bytes, 2);
        write_varint_for_test(&mut bytes, 3_126_696);
        write_varint_for_test(&mut bytes, 3_126_696);
        // muter_and_follower ALSO follows target (total nearest followers = 2)
        write_varint_for_test(&mut bytes, 1_500_000);
        write_varint_for_test(&mut bytes, 2);
        write_varint_for_test(&mut bytes, 1);
        write_varint_for_test(&mut bytes, 3_126_696);

        // 1 mute list: muter_and_follower mutes target twice (deduplicated -> 1 muter).
        // nearest_muters (1) * 3 = 3 > nearest_followers (2) => overmuted!
        write_varint_for_test(&mut bytes, 1);
        write_varint_for_test(&mut bytes, 1_500_000);
        write_varint_for_test(&mut bytes, 2);
        write_varint_for_test(&mut bytes, 2);
        write_varint_for_test(&mut bytes, 3_126_696);
        write_varint_for_test(&mut bytes, 3_126_696);

        let graph = ExternalSocialGraph::from_social_graph_binary(&root, &bytes).unwrap();
        assert!(graph.is_pubkey_in_graph(&friend).unwrap());
        assert!(graph.is_pubkey_in_graph(&target).unwrap());
        assert!(
            !graph.is_pubkey_in_graph(&replaced_friend).unwrap(),
            "later follow list for the same owner must replace the earlier list"
        );
        assert!(
            !graph.is_author_visible(&root, &target).unwrap(),
            "1 nearest muter vs 2 nearest followers must overmute (1 * 3 > 2)"
        );
        assert!(
            graph.is_author_visible(&friend, &target).unwrap(),
            "direct follow must still bypass global overmute"
        );
        assert_eq!(graph.follow_list_count().unwrap(), 3);
    }

    fn write_lmdb_snapshot(
        path: &Path,
        pubkeys: &[(&str, u32)],
        root_id: u32,
        follows: &[(u32, &[u32])],
        mutes: &[(u32, &[u32])],
    ) -> Env {
        let env = unsafe {
            EnvOpenOptions::new()
                .map_size(TEST_MAP_SIZE)
                .max_dbs(MAX_DBS)
                .open(path)
                .unwrap()
        };
        let followed_sets: HashMap<u32, HashSet<u32>> = follows
            .iter()
            .map(|(owner, targets)| (*owner, targets.iter().copied().collect()))
            .collect();
        let muted_sets: HashMap<u32, HashSet<u32>> = mutes
            .iter()
            .map(|(owner, targets)| (*owner, targets.iter().copied().collect()))
            .collect();
        let followers = test_invert_edges(&followed_sets);
        let muters = test_invert_edges(&muted_sets);
        let distances = test_follow_distances(root_id, &followed_sets);

        {
            let mut wtxn = env.write_txn().unwrap();
            let str_to_unique_id = env
                .create_database::<Str, U32<BigEndian>>(&mut wtxn, Some(STR_TO_UNIQUE_ID_DB))
                .unwrap();
            let follow_distance_by_user = env
                .create_database::<U32<BigEndian>, U32<BigEndian>>(
                    &mut wtxn,
                    Some(FOLLOW_DISTANCE_BY_USER_DB),
                )
                .unwrap();
            let followed_by_user = env
                .create_database::<U32<BigEndian>, SerdeBincode<Vec<u32>>>(
                    &mut wtxn,
                    Some(FOLLOWED_BY_USER_DB),
                )
                .unwrap();
            let followers_by_user = env
                .create_database::<U32<BigEndian>, SerdeBincode<Vec<u32>>>(
                    &mut wtxn,
                    Some(FOLLOWERS_BY_USER_DB),
                )
                .unwrap();
            let muted_by_user = env
                .create_database::<U32<BigEndian>, SerdeBincode<Vec<u32>>>(
                    &mut wtxn,
                    Some(MUTED_BY_USER_DB),
                )
                .unwrap();
            let user_muted_by = env
                .create_database::<U32<BigEndian>, SerdeBincode<Vec<u32>>>(
                    &mut wtxn,
                    Some(USER_MUTED_BY_DB),
                )
                .unwrap();

            for (pubkey, id) in pubkeys {
                str_to_unique_id.put(&mut wtxn, pubkey, id).unwrap();
            }
            for (id, distance) in distances {
                follow_distance_by_user
                    .put(&mut wtxn, &id, &distance)
                    .unwrap();
            }
            for (owner, targets) in &followed_sets {
                followed_by_user
                    .put(&mut wtxn, owner, &targets.iter().copied().collect())
                    .unwrap();
            }
            for (target, owners) in &followers {
                followers_by_user
                    .put(&mut wtxn, target, &owners.iter().copied().collect())
                    .unwrap();
            }
            for (owner, targets) in &muted_sets {
                muted_by_user
                    .put(&mut wtxn, owner, &targets.iter().copied().collect())
                    .unwrap();
            }
            for (target, owners) in &muters {
                user_muted_by
                    .put(&mut wtxn, target, &owners.iter().copied().collect())
                    .unwrap();
            }
            wtxn.commit().unwrap();
        }
        env
    }

    fn repeated_hex(byte: u8) -> String {
        (0..32).map(|_| format!("{byte:02x}")).collect()
    }

    fn push_id_for_test(bytes: &mut Vec<u8>, pubkey: &str, id: u64) {
        for index in (0..pubkey.len()).step_by(2) {
            bytes.push(u8::from_str_radix(&pubkey[index..index + 2], 16).unwrap());
        }
        write_varint_for_test(bytes, id);
    }

    fn binary_snapshot(
        pubkeys: &[&str],
        follows: &[(u64, &[u64])],
        mutes: &[(u64, &[u64])],
    ) -> Vec<u8> {
        let mut bytes = Vec::new();
        write_varint_for_test(&mut bytes, SOCIAL_GRAPH_BINARY_FORMAT_VERSION);
        write_varint_for_test(&mut bytes, pubkeys.len() as u64);
        for (index, pubkey) in pubkeys.iter().enumerate() {
            push_id_for_test(&mut bytes, pubkey, (index + 1) as u64);
        }

        write_varint_for_test(&mut bytes, follows.len() as u64);
        for (owner, followed) in follows {
            write_varint_for_test(&mut bytes, *owner);
            write_varint_for_test(&mut bytes, 0);
            write_varint_for_test(&mut bytes, followed.len() as u64);
            for target in *followed {
                write_varint_for_test(&mut bytes, *target);
            }
        }

        write_varint_for_test(&mut bytes, mutes.len() as u64);
        for (owner, muted) in mutes {
            write_varint_for_test(&mut bytes, *owner);
            write_varint_for_test(&mut bytes, 0);
            write_varint_for_test(&mut bytes, muted.len() as u64);
            for target in *muted {
                write_varint_for_test(&mut bytes, *target);
            }
        }
        bytes
    }

    fn write_varint_for_test(bytes: &mut Vec<u8>, mut value: u64) {
        while value >= 0x80 {
            bytes.push(((value as u8) & 0x7f) | 0x80);
            value >>= 7;
        }
        bytes.push((value & 0x7f) as u8);
    }
}
