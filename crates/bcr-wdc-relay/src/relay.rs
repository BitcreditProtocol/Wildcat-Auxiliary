use std::{
    collections::{HashMap, HashSet},
    fmt::Debug,
    future::Future,
    pin::Pin,
    sync::Arc,
};

use anyhow::Result;
use clap::Parser;
use deadpool_postgres::Pool;
use nostr::{
    event::{Event, Kind},
    message::MachineReadablePrefix,
    nips::nip73::{ExternalContentId, Nip73Tag},
    types::{RelayUrl, Url},
};
use nostr_database::NostrDatabase;
use nostr_postgres_db::*;
use nostr_sdk::local_relay::{
    LocalRelay, LocalRelayBuilder, LocalRelayBuilderNip42, WritePolicy, WritePolicyResult,
};
use time::Duration;
use tokio::sync::Mutex;
use tracing::info;

use crate::push::{
    device_store::DeviceStoreApi,
    fcm::{FcmSender, HttpFcmClient, ServiceAccount},
    queue::{LogSender, PushQueue, PushSender, PushingDatabase, spawn_worker},
};
use crate::rate_limit::{PRUNE_INTERVAL, SlidingWindow};

const BCR_NOSTR_CHAIN_PREFIX: &str = "bitcredit";

pub async fn init(
    config: &RelayConfig,
    pool: Pool,
    devices: Arc<dyn DeviceStoreApi>,
) -> Result<LocalRelay> {
    let relay = builder(config, pool, devices).await?.build();
    relay.run().await?;

    info!(
        "LocalRelay URL={}, external host_url={}, external relay_url={}, listen_address={}",
        relay.url().await,
        config.host_url,
        config.relay_url,
        config.listen_address,
    );

    Ok(relay)
}

async fn builder(
    config: &RelayConfig,
    pool: Pool,
    devices: Arc<dyn DeviceStoreApi>,
) -> Result<LocalRelayBuilder> {
    let dba = push_database(config, pool, devices).await?;
    Ok(LocalRelay::builder()
        .nip42(auth_mode(config))
        .database(dba)
        .queries_per_minute(config.queries_per_minute)
        .messages_per_minute(config.messages_per_minute)
        .max_filter_limit(config.max_filter_limit)
        .rate_limit(nostr_sdk::local_relay::RateLimit {
            max_reqs: config.nostr_rate_limit_max_reqs,
            notes_per_minute: config.nostr_rate_limit_notes_per_minute,
        })
        .write_policy(block_rate_limiter(config)))
}

fn auth_mode(config: &RelayConfig) -> LocalRelayBuilderNip42 {
    LocalRelayBuilderNip42::read_and_write().relay_url(config.relay_url.to_owned())
}

fn block_rate_limiter(config: &RelayConfig) -> BlockRateLimiter<NostrRateLimiter> {
    let limiter = Arc::new(Mutex::new(NostrRateLimiter::new(
        config.chain_rate_limit,
        Duration::seconds(config.chain_rate_limit_window as i64),
    )));
    BlockRateLimiter::new(
        limiter.clone(),
        HashSet::from_iter([
            "bill".to_owned(),
            "identity".to_owned(),
            "company".to_owned(),
        ]),
    )
}

async fn database(pool: Pool) -> Result<NostrPostgres> {
    Ok(NostrPostgres::from_pool(pool).await?)
}

async fn push_database(
    config: &RelayConfig,
    pool: Pool,
    devices: Arc<dyn DeviceStoreApi>,
) -> Result<PushingDatabase> {
    let inner: Arc<dyn NostrDatabase> = Arc::new(database(pool).await?);
    let (queue, jobs) = PushQueue::new();
    let sender: Arc<dyn PushSender> = match &config.fcm_credentials_file {
        Some(path) => Arc::new(FcmSender::new(
            Arc::new(HttpFcmClient::new(
                reqwest::Client::builder()
                    .timeout(std::time::Duration::from_secs(config.fcm_timeout_seconds))
                    .redirect(reqwest::redirect::Policy::none())
                    .build()?,
                ServiceAccount::from_file(path)?,
                &config.fcm_base_url,
            )?),
            devices.clone(),
        )),
        None => Arc::new(LogSender),
    };
    spawn_worker(jobs, inner.clone(), sender);
    Ok(PushingDatabase::new(
        inner,
        devices,
        queue,
        config.relay_url.to_string(),
    ))
}

#[derive(Debug, Clone, Parser)]
pub struct RelayConfig {
    #[arg(default_value_t = String::from("localhost:8080"), long, env = "LISTEN_ADDRESS")]
    pub listen_address: String,
    #[arg(default_value_t = Url::parse("http://localhost:8080").unwrap(), long, env = "HOST_URL")]
    pub host_url: Url,
    #[arg(default_value_t = RelayUrl::parse("ws://localhost:8080").unwrap(), long, env = "RELAY_URL")]
    pub relay_url: RelayUrl,

    #[arg(default_value_t = String::from("postgres"), long, env = "DB_USER")]
    pub db_user: String,
    #[arg(default_value_t = String::from("password"), long, env = "DB_PASSWORD")]
    pub db_password: String,
    #[arg(default_value_t = String::from(""), long, env = "DB_NAME")]
    pub db_name: String,
    #[arg(default_value_t = String::from("localhost"), long, env = "DB_HOST")]
    pub db_host: String,
    #[arg(default_value_t = 12, long, env = "BLOCKCHAIN_RATE_LIMIT")]
    pub chain_rate_limit: usize,
    #[arg(
        default_value_t = 120,
        long,
        env = "BLOCKCHAIN_RATE_LIMIT_WINDOW_SECONDS"
    )]
    pub chain_rate_limit_window: usize,
    #[arg(default_value_t = 10_000_000, long, env = "MAX_FILE_SIZE_BYTES")]
    pub max_file_size_bytes: usize,
    #[arg(default_value_t = 30, long, env = "MIRROR_TIMEOUT_SECONDS")]
    pub mirror_timeout_seconds: u64,
    #[arg(default_value_t = 1_200, long, env = "QUERIES_PER_MINUTE")]
    pub queries_per_minute: u32,
    #[arg(default_value_t = 6_000, long, env = "MESSAGES_PER_MINUTE")]
    pub messages_per_minute: u32,
    #[arg(default_value_t = 500, long, env = "MAX_FILTER_LIMIT")]
    pub max_filter_limit: usize,
    #[arg(default_value_t = 500, long, env = "NOSTR_RATE_LIMIT_MAX_REQS")]
    pub nostr_rate_limit_max_reqs: usize,
    #[arg(default_value_t = 60, long, env = "NOSTR_RATE_LIMIT_NOTES_PER_MINUTE")]
    pub nostr_rate_limit_notes_per_minute: u32,
    #[arg(long, env = "FCM_CREDENTIALS_FILE")]
    pub fcm_credentials_file: Option<std::path::PathBuf>,
    #[arg(default_value_t = String::from("https://fcm.googleapis.com"), long, env = "FCM_BASE_URL")]
    pub fcm_base_url: String,
    #[arg(default_value_t = 10, long, env = "FCM_TIMEOUT_SECONDS")]
    pub fcm_timeout_seconds: u64,
}

impl RelayConfig {
    pub fn db_connection_string(&self) -> String {
        let db_name = if self.db_name.is_empty() {
            "".to_string()
        } else {
            format!("/{}", self.db_name)
        };
        format!(
            "postgres://{}:{}@{}?host={}",
            self.db_user, self.db_password, db_name, self.db_host
        )
    }
}

#[derive(Clone, Debug)]
pub struct BlockRateLimiter<T: NostrRateLimiterApi> {
    limiter: Arc<Mutex<T>>,
    chains: HashSet<String>,
}

impl<T: NostrRateLimiterApi> BlockRateLimiter<T> {
    pub fn new(limiter: Arc<Mutex<T>>, chains: HashSet<String>) -> Self {
        Self { chains, limiter }
    }
}

impl<T: NostrRateLimiterApi> WritePolicy for BlockRateLimiter<T> {
    fn admit_event<'a>(
        &'a self,
        event: &'a Event,
        addr: &'a std::net::SocketAddr,
    ) -> Pin<Box<dyn Future<Output = WritePolicyResult> + Send + 'a>> {
        Box::pin(async move {
            match event.kind {
                Kind::TextNote => {
                    if let Some(chain_key) = bcr_chain_key(event, &self.chains)
                        && !self.limiter.lock().await.allowed(
                            format!("{}:{chain_key}", addr).as_str(),
                            time::OffsetDateTime::now_utc(),
                        )
                    {
                        info!("Rate limit rejected BCR public chain block: {chain_key}");
                        WritePolicyResult::reject(
                            MachineReadablePrefix::RateLimited,
                            format!("Rate limit exceeded for BCR chain event {chain_key}"),
                        )
                    } else {
                        WritePolicyResult::Accept
                    }
                }
                Kind::GiftWrap => {
                    info!(
                        "Received gift wrap DM event {} from author: {}",
                        event.id, event.pubkey
                    );
                    WritePolicyResult::Accept
                }
                _ => WritePolicyResult::Accept,
            }
        })
    }
}

pub trait NostrRateLimiterApi: Send + Sync + Debug {
    fn allowed(&mut self, key: &str, now: time::OffsetDateTime) -> bool;
}

#[derive(Debug)]
struct NostrRateLimiter {
    keys: HashMap<String, SlidingWindow>,
    window: Duration,
    last_prune: time::OffsetDateTime,
    limit: usize,
}

impl NostrRateLimiter {
    pub fn new(limit: usize, window: Duration) -> Self {
        Self {
            keys: HashMap::new(),
            window,
            last_prune: time::OffsetDateTime::now_utc(),
            limit,
        }
    }

    pub fn check(&mut self, key: &str, now: time::OffsetDateTime) -> bool {
        self.prune(now);
        self.keys
            .entry(key.to_string())
            .or_insert_with(|| SlidingWindow::new(self.limit, self.window))
            .allow(now)
    }

    pub fn prune(&mut self, now: time::OffsetDateTime) {
        if now - self.last_prune < PRUNE_INTERVAL {
            return;
        }
        self.last_prune = now;

        // only keep recent entries
        self.keys.retain(|_, win| win.retain(now));
    }
}

impl NostrRateLimiterApi for NostrRateLimiter {
    fn allowed(&mut self, key: &str, now: time::OffsetDateTime) -> bool {
        self.check(key, now)
    }
}

/// Check if the event is a BCR chain event of one of the specified chains and if so, return the
/// rate limit key for the event.
fn bcr_chain_key(event: &Event, chains: &HashSet<String>) -> Option<String> {
    event
        .tags
        .iter()
        .filter(|tag| tag.kind() == "i")
        .filter_map(|tag| Nip73Tag::try_from(tag).ok())
        .find_map(|tag| match tag {
            Nip73Tag::ExternalContent {
                content:
                    ExternalContentId::BlockchainAddress {
                        chain,
                        chain_id,
                        address,
                        ..
                    },
                ..
            } if chain_id.is_some()
                && chain == BCR_NOSTR_CHAIN_PREFIX
                && chains.contains(chain_id.as_ref().unwrap()) =>
            {
                info!(
                    "Received BCR public chain block for chain: {} id: {address}",
                    chain_id.as_ref().unwrap(),
                );
                chain_id.as_ref().map(|id| format!("{id}:{address}"))
            }
            _ => None,
        })
}

#[cfg(test)]
mod tests {
    use std::{
        net::{IpAddr, Ipv4Addr, SocketAddr},
        time::Duration as StdDuration,
    };

    use super::*;
    use nostr::{
        event::{EventBuilder, FinalizeEvent, Tag},
        filter::Filter,
        key::Keys,
    };
    use nostr_sdk::prelude::{Client, SignerAuthenticator};

    #[test]
    fn test_rate_limiter_allows_within_limit() {
        let mut limiter = NostrRateLimiter::new(3, Duration::seconds(60));
        let now = time::OffsetDateTime::from_unix_timestamp(1_700_000_000).unwrap();
        let key = "test-key";

        assert!(limiter.allowed(key, now));
        assert!(limiter.allowed(key, now));
        assert!(limiter.allowed(key, now));
    }

    #[test]
    fn test_rate_limiter_blocks_over_limit() {
        let mut limiter = NostrRateLimiter::new(2, Duration::seconds(60));
        let now = time::OffsetDateTime::from_unix_timestamp(1_700_000_000).unwrap();
        let key = "test-key";

        assert!(limiter.allowed(key, now));
        assert!(limiter.allowed(key, now));
        assert!(!limiter.allowed(key, now));
    }

    #[test]
    fn test_rate_limiter_resets_after_window() {
        let mut limiter = NostrRateLimiter::new(2, Duration::seconds(10));
        let now = time::OffsetDateTime::from_unix_timestamp(1_700_000_000).unwrap();
        let key = "test-key";

        assert!(limiter.allowed(key, now));
        assert!(limiter.allowed(key, now));
        assert!(!limiter.allowed(key, now));

        // Move time forward past window
        let later = now + Duration::seconds(11);
        assert!(limiter.allowed(key, later));
        assert!(limiter.allowed(key, later));
        assert!(!limiter.allowed(key, later));
    }

    pub fn tag_content(id: &str, blockchain: &str) -> ExternalContentId {
        ExternalContentId::BlockchainAddress {
            chain: BCR_NOSTR_CHAIN_PREFIX.to_string(),
            address: id.to_string(),
            chain_id: Some(blockchain.to_string()),
        }
    }

    pub fn bcr_nostr_tag(id: &str, blockchain: &str) -> Tag {
        Nip73Tag::ExternalContent {
            content: tag_content(id, blockchain),
            hint: None,
        }
        .into()
    }
    // Create a test BCR chain event
    fn create_bcr_chain_event(chain_id: &str, address: &str) -> Event {
        let keys = Keys::generate();
        EventBuilder::new(Kind::TextNote, "This is a test BCR chain event")
            .tag(bcr_nostr_tag(address, chain_id))
            .finalize(&keys)
            .unwrap()
    }

    // Create a test non-BCR event
    fn create_non_bcr_event() -> Event {
        let keys = Keys::generate();
        EventBuilder::new(Kind::TextNote, "This is a regular event")
            .finalize(&keys)
            .unwrap()
    }

    #[tokio::test]
    async fn test_local_relay_nip42_round_trip() {
        let relay = LocalRelay::builder()
            .nip42(LocalRelayBuilderNip42::read_and_write())
            .build();
        let relay_url = relay.url().await;

        relay.run().await.unwrap();
        let keys = Keys::generate();
        let client = Client::builder()
            .authenticator(SignerAuthenticator::new(keys.clone()))
            .build();

        client.add_relay(relay_url).await.unwrap();
        client.connect().await;

        let event = EventBuilder::new(Kind::TextNote, "relay integration test")
            .tag(bcr_nostr_tag("addr-integration-test", "bill"))
            .finalize(&keys)
            .unwrap();
        client.send_event(&event).await.unwrap();

        let filter = Filter::new().author(keys.public_key()).kind(Kind::TextNote);
        let events = client
            .fetch_events(filter)
            .timeout(StdDuration::from_secs(5))
            .await
            .unwrap();

        assert_eq!(events.len(), 1);
        assert!(
            events.iter().any(|stored| stored.id == event.id),
            "published event was not returned by the relay"
        );

        relay.shutdown();
    }

    #[tokio::test]
    async fn test_bcr_chain_key_extraction() {
        // Test chain ID and address extraction
        let chains = HashSet::from_iter([
            "bill".to_string(),
            "identity".to_string(),
            "company".to_string(),
        ]);

        // Test with valid BCR chain event
        let event = create_bcr_chain_event("bill", "addr123");
        let key = bcr_chain_key(&event, &chains);
        assert_eq!(key, Some("bill:addr123".to_string()));

        // Test with unsupported chain ID
        let event = create_bcr_chain_event("unsupported", "addr123");
        let key = bcr_chain_key(&event, &chains);
        assert_eq!(key, None);

        // Test with non-BCR event
        let event = create_non_bcr_event();
        let key = bcr_chain_key(&event, &chains);
        assert_eq!(key, None);
    }

    #[tokio::test]
    async fn test_block_rate_limiter_admit_event() {
        // Create a rate limiter with 2 requests per 10 seconds
        let limiter = Arc::new(Mutex::new(NostrRateLimiter::new(2, Duration::seconds(10))));

        let chains = HashSet::from_iter(["bill".to_string(), "identity".to_string()]);
        let block_limiter = BlockRateLimiter::new(limiter, chains);

        // Create test socket address
        let socket = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1)), 8080);

        // Test with BCR chain event
        let event1 = create_bcr_chain_event("bill", "addr123");
        let event2 = create_bcr_chain_event("bill", "addr123");
        let event3 = create_bcr_chain_event("bill", "addr123");

        // First two should be accepted
        let result1 = block_limiter.admit_event(&event1, &socket).await;
        assert!(result1.is_accept());

        let result2 = block_limiter.admit_event(&event2, &socket).await;
        assert!(result2.is_accept());

        // Third should be rejected due to rate limit
        let result3 = block_limiter.admit_event(&event3, &socket).await;
        assert!(result3.is_reject());

        // Test with different address should be accepted (different rate limit key)
        let event_diff_addr = create_bcr_chain_event("bill", "addr456");
        let result_diff_addr = block_limiter.admit_event(&event_diff_addr, &socket).await;
        assert!(result_diff_addr.is_accept());

        // Test with non-BCR event should always be accepted
        let non_bcr_event = create_non_bcr_event();
        let non_bcr_result = block_limiter.admit_event(&non_bcr_event, &socket).await;
        assert!(non_bcr_result.is_accept());
    }

    #[tokio::test]
    async fn test_block_rate_limiter_different_ip_addresses() {
        // Create a rate limiter with 2 requests per minute
        let limiter = Arc::new(Mutex::new(NostrRateLimiter::new(2, Duration::seconds(60))));

        let chains = HashSet::from_iter(["bill".to_string()]);
        let block_limiter = BlockRateLimiter::new(limiter, chains);

        // Create different socket addresses
        let socket1 = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1)), 8080);
        let socket2 = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, 0, 2)), 8080);

        // Create BCR chain event
        let event = create_bcr_chain_event("bill", "addr123");

        // First two events from socket1 should be accepted
        assert!(
            block_limiter
                .admit_event(&event, &socket1)
                .await
                .is_accept(),
        );
        assert!(
            block_limiter
                .admit_event(&event, &socket1)
                .await
                .is_accept(),
        );

        // Third should be rejected due to rate limit
        assert!(
            block_limiter
                .admit_event(&event, &socket1)
                .await
                .is_reject(),
        );

        // But same event from socket2 should be accepted (different IP)
        assert!(
            block_limiter
                .admit_event(&event, &socket2)
                .await
                .is_accept(),
        );
    }
}
