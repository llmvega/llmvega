//! One suite, run against each backend, so they stay interchangeable.

use std::{sync::Arc, time::Duration};

use lv_cache::{
    AzureAuth, AzureTarget, CacheBackend, DiskCache, MemoryCache, RedisCache, RedisTarget, RedisTls, azure_cache,
    azure_create_container,
};

const HOUR: Duration = Duration::from_secs(3600);

async fn behaves_like_a_cache(cache: Arc<dyn CacheBackend>) {
    let name = cache.name();
    cache.ping().await.unwrap();
    cache.delete_prefix("").await.unwrap();

    // Writes, reads, replaces.
    assert_eq!(cache.get("team-a/one").await.unwrap(), None, "{name}");
    cache.put("team-a/one", b"first".to_vec(), HOUR).await.unwrap();
    assert_eq!(cache.get("team-a/one").await.unwrap().as_deref(), Some(&b"first"[..]), "{name}");
    cache.put("team-a/one", b"second".to_vec(), HOUR).await.unwrap();
    assert_eq!(cache.get("team-a/one").await.unwrap().as_deref(), Some(&b"second"[..]), "{name}");

    // Any bytes at all, and nothing at all.
    let binary: Vec<u8> = (0..=255).collect();
    cache.put("team-a/binary", binary.clone(), HOUR).await.unwrap();
    assert_eq!(cache.get("team-a/binary").await.unwrap(), Some(binary), "{name}");
    cache.put("team-a/empty", vec![], HOUR).await.unwrap();
    assert_eq!(cache.get("team-a/empty").await.unwrap(), Some(vec![]), "{name}");

    // One goes.
    assert!(cache.delete("team-a/empty").await.unwrap(), "{name}");
    assert!(!cache.delete("team-a/empty").await.unwrap(), "{name}");
    assert_eq!(cache.get("team-a/empty").await.unwrap(), None, "{name}");

    // A namespace goes, with those under it, and not one whose name merely starts the same.
    cache.put("team-a.sub/one", b"x".to_vec(), HOUR).await.unwrap();
    cache.put("team-ab/one", b"x".to_vec(), HOUR).await.unwrap();
    cache.put("team-b/one", b"x".to_vec(), HOUR).await.unwrap();
    assert!(cache.delete_prefix("team-a").await.unwrap() >= 3, "{name}");
    assert_eq!(cache.get("team-a/one").await.unwrap(), None, "{name}");
    assert_eq!(cache.get("team-a.sub/one").await.unwrap(), None, "{name}");
    assert!(cache.get("team-ab/one").await.unwrap().is_some(), "{name}");
    assert!(cache.get("team-b/one").await.unwrap().is_some(), "{name}");

    // Everything goes.
    cache.delete_prefix("").await.unwrap();
    assert_eq!(cache.get("team-ab/one").await.unwrap(), None, "{name}");
    assert_eq!(cache.get("team-b/one").await.unwrap(), None, "{name}");

    // An entry lasts as long as it was told to, not as long as the others.
    // Long enough for a round trip to a remote store on a busy machine, short enough to wait out.
    cache.put("team-a/brief", b"x".to_vec(), Duration::from_millis(500)).await.unwrap();
    cache.put("team-a/long", b"x".to_vec(), HOUR).await.unwrap();
    assert!(cache.get("team-a/brief").await.unwrap().is_some(), "{name}");
    tokio::time::sleep(Duration::from_millis(1100)).await;
    assert_eq!(cache.get("team-a/brief").await.unwrap(), None, "{name}");
    assert!(cache.get("team-a/long").await.unwrap().is_some(), "{name}");

    // Housekeeping leaves what is still good.
    cache.maintain().await.unwrap();
    assert!(cache.get("team-a/long").await.unwrap().is_some(), "{name}");
    cache.delete_prefix("").await.unwrap();
}

fn temporary_directory(name: &str) -> std::path::PathBuf {
    let directory = std::env::temp_dir().join(format!("lv-cache-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&directory);
    directory
}

#[tokio::test]
async fn memory_behaves_like_a_cache() {
    behaves_like_a_cache(Arc::new(MemoryCache::new(10_000_000))).await;
}

#[tokio::test]
async fn disk_behaves_like_a_cache() {
    let directory = temporary_directory("suite");
    behaves_like_a_cache(Arc::new(DiskCache::new(&directory, 10_000_000))).await;
    let _ = std::fs::remove_dir_all(&directory);
}

#[tokio::test]
async fn redis_behaves_like_a_cache() {
    let Ok(url) = std::env::var("LV_TEST_REDIS_URL") else {
        eprintln!("skipping: LV_TEST_REDIS_URL is not set");
        return;
    };
    let connection = lv_router::redis_connection(&url).await.unwrap();
    let namespace = format!("cachetest{}", std::process::id());
    behaves_like_a_cache(Arc::new(RedisCache::new(connection, &namespace))).await;
}

#[tokio::test]
async fn redis_flushing_leaves_everything_else_alone() {
    let Ok(url) = std::env::var("LV_TEST_REDIS_URL") else {
        eprintln!("skipping: LV_TEST_REDIS_URL is not set");
        return;
    };
    let connection = lv_router::redis_connection(&url).await.unwrap();
    let namespace = format!("cacheother{}", std::process::id());
    let cache = RedisCache::new(connection.clone(), &namespace);
    let other = format!("{namespace}:rl:counter");
    let mut direct = connection.clone();
    let _: () = redis::cmd("SET").arg(&other).arg("1").query_async(&mut direct).await.unwrap();
    cache.put("team-a/one", b"x".to_vec(), HOUR).await.unwrap();
    assert_eq!(cache.delete_prefix("").await.unwrap(), 1);
    let kept: Option<String> = redis::cmd("GET").arg(&other).query_async(&mut direct).await.unwrap();
    assert_eq!(kept.as_deref(), Some("1"));
    let _: () = redis::cmd("DEL").arg(&other).query_async(&mut direct).await.unwrap();
}

#[tokio::test]
async fn redis_info_says_nothing_about_the_machine() {
    let Ok(url) = std::env::var("LV_TEST_REDIS_URL") else {
        eprintln!("skipping: LV_TEST_REDIS_URL is not set");
        return;
    };
    let connection = lv_router::redis_connection(&url).await.unwrap();
    let info = RedisCache::new(connection, "cacheinfo").info().await.unwrap().unwrap();
    assert!(info.get("used_memory").is_some(), "{info}");
    let text = info.to_string();
    for private in ["executable", "config_file", "tcp_port", "process_id", "os"] {
        assert!(!text.contains(private), "{private} in {text}");
    }
}

#[tokio::test]
async fn disk_refuses_keys_that_leave_its_directory() {
    let directory = temporary_directory("escape");
    let cache = DiskCache::new(directory.join("cache"), 10_000_000);
    std::fs::create_dir_all(&directory).unwrap();
    let outside = directory.join("outside");
    std::fs::write(&outside, b"mine").unwrap();
    for key in ["../outside", "a/../../outside", "/etc/passwd", "..\\outside"] {
        assert!(cache.get(key).await.is_err(), "{key}");
        assert!(cache.put(key, b"x".to_vec(), HOUR).await.is_err(), "{key}");
        assert!(cache.delete(key).await.is_err(), "{key}");
    }
    assert!(cache.delete_prefix("..").await.is_err());
    assert_eq!(std::fs::read(&outside).unwrap(), b"mine");
    let _ = std::fs::remove_dir_all(&directory);
}

#[tokio::test]
async fn disk_clears_what_has_expired_and_then_the_oldest_past_its_limit() {
    let directory = temporary_directory("maintain");
    let cache = DiskCache::new(&directory, 2500);
    let kilobyte = vec![7u8; 1000];
    cache.put("team-a/expired", kilobyte.clone(), Duration::from_millis(1)).await.unwrap();
    cache.put("team-a/oldest", kilobyte.clone(), HOUR).await.unwrap();
    tokio::time::sleep(Duration::from_millis(1100)).await;
    cache.put("team-a/middle", kilobyte.clone(), HOUR).await.unwrap();
    tokio::time::sleep(Duration::from_millis(1100)).await;
    cache.put("team-a/newest", kilobyte.clone(), HOUR).await.unwrap();
    cache.maintain().await.unwrap();
    let on_disk = |name: &str| directory.join("team-a").join(name).exists();
    assert!(!on_disk("expired"), "expired goes, leaving 3000 bytes");
    assert!(!on_disk("oldest"), "over the limit, so the oldest goes");
    assert!(on_disk("middle") && on_disk("newest"));
    let _ = std::fs::remove_dir_all(&directory);
}

#[cfg(unix)]
#[tokio::test]
async fn disk_entries_are_readable_only_by_this_user() {
    use std::os::unix::fs::PermissionsExt;
    let directory = temporary_directory("private");
    let cache = DiskCache::new(&directory, 10_000_000);
    cache.put("team-a/one", b"x".to_vec(), HOUR).await.unwrap();
    let mode = std::fs::metadata(directory.join("team-a/one")).unwrap().permissions().mode();
    assert_eq!(mode & 0o077, 0, "{mode:o}");
    let _ = std::fs::remove_dir_all(&directory);
}

#[tokio::test]
async fn memory_gives_up_old_entries_at_its_limit() {
    let cache = MemoryCache::new(10_000);
    for i in 0..100 {
        cache.put(&format!("team-a/{i}"), vec![0; 1000], HOUR).await.unwrap();
    }
    let mut kept = 0;
    tokio::time::sleep(Duration::from_millis(100)).await;
    for i in 0..100 {
        kept += u32::from(cache.get(&format!("team-a/{i}")).await.unwrap().is_some());
    }
    assert!(kept <= 20, "kept {kept} of 100 at a limit of about 10");
}

fn listed(variable: &str) -> Option<Vec<String>> {
    let value = std::env::var(variable).ok()?;
    Some(value.split(',').map(str::to_string).collect())
}

/// The sentinel topology from `scripts/redis-topologies.sh`: the suite, then a failover in the middle
/// of use. One test, so that the failover does not land in the middle of the suite.
#[tokio::test]
async fn sentinel_behaves_like_a_cache_and_follows_the_master_through_a_failover() {
    let Some(sentinels) = listed("LV_TEST_REDIS_SENTINELS") else {
        eprintln!("skipping: LV_TEST_REDIS_SENTINELS is not set (scripts/redis-topologies.sh up)");
        return;
    };
    let target = |master: &str| RedisTarget::Sentinel {
        sentinels: sentinels.clone(),
        master: master.to_string(),
        username: None,
        password: None,
        tls: false,
    };
    let namespace = format!("sentinel{}", std::process::id());
    let cache = Arc::new(RedisCache::connect(&target("mymaster"), &RedisTls::default(), &namespace).await.unwrap());
    behaves_like_a_cache(cache.clone()).await;

    // A master no sentinel knows of is a failure at start, not later.
    assert!(RedisCache::connect(&target("nobody"), &RedisTls::default(), &namespace).await.is_err());

    // The sentinels move the master; the cache carries on with the new one.
    let master_by = |sentinel: String| async move {
        let client = redis::Client::open(sentinel.as_str()).unwrap();
        let mut sentinel = client.get_multiplexed_async_connection().await.unwrap();
        let address: Vec<String> = redis::cmd("SENTINEL")
            .arg("get-master-addr-by-name")
            .arg("mymaster")
            .query_async(&mut sentinel)
            .await
            .unwrap();
        address.join(":")
    };
    let role_of = |address: String| async move {
        let client = redis::Client::open(format!("redis://{address}")).unwrap();
        let mut server = client.get_multiplexed_async_connection().await.unwrap();
        let info: String = redis::cmd("INFO").arg("replication").query_async(&mut server).await.unwrap();
        info.lines().find_map(|l| l.strip_prefix("role:")).unwrap_or_default().trim().to_string()
    };
    cache.put("team-a/before", b"x".to_vec(), HOUR).await.unwrap();
    let before = master_by(sentinels[0].clone()).await;
    let client = redis::Client::open(sentinels[0].as_str()).unwrap();
    let mut sentinel = client.get_multiplexed_async_connection().await.unwrap();
    let _: () = redis::cmd("SENTINEL").arg("FAILOVER").arg("mymaster").query_async(&mut sentinel).await.unwrap();
    // Settled: every sentinel names the new master and the old one has become its replica. Until
    // then the old master still takes writes, which would let a cache that never asks again pass.
    let mut after = None;
    for _ in 0..200 {
        let mut named = Vec::new();
        for s in &sentinels {
            named.push(master_by(s.clone()).await);
        }
        let agreed = named.iter().all(|n| *n == named[0]) && named[0] != before;
        if agreed && role_of(before.clone()).await == "slave" && role_of(named[0].clone()).await == "master" {
            after = Some(named[0].clone());
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let after = after.expect("the failover never settled");
    // The cache's connection is still to the old master, which now refuses writes or has dropped
    // it. One write must still succeed: the cache asks the sentinels again and tries once more.
    cache.put("team-a/after", b"y".to_vec(), HOUR).await.expect("the write after a failover went nowhere");
    assert_eq!(cache.get("team-a/after").await.unwrap().as_deref(), Some(&b"y"[..]));
    // And it went to the new master itself.
    let mut new_master =
        redis::Client::open(format!("redis://{after}")).unwrap().get_multiplexed_async_connection().await.unwrap();
    let stored: Option<Vec<u8>> =
        redis::cmd("GET").arg(format!("{namespace}:cache:team-a/after")).query_async(&mut new_master).await.unwrap();
    assert_eq!(stored.as_deref(), Some(&b"y"[..]));
    // Every later call keeps using the new master, not the old one each time and then the new.
    for i in 0..5 {
        cache.put(&format!("team-a/later{i}"), b"z".to_vec(), HOUR).await.unwrap();
    }
    cache.delete_prefix("").await.unwrap();
}

#[tokio::test]
async fn cluster_behaves_like_a_cache_across_its_masters() {
    let Some(nodes) = listed("LV_TEST_REDIS_CLUSTER") else {
        eprintln!("skipping: LV_TEST_REDIS_CLUSTER is not set (scripts/redis-topologies.sh up)");
        return;
    };
    let namespace = format!("cluster{}", std::process::id());
    let target = RedisTarget::Cluster { nodes: nodes.clone() };
    let cache = Arc::new(RedisCache::connect(&target, &RedisTls::default(), &namespace).await.unwrap());
    behaves_like_a_cache(cache.clone()).await;

    // Enough entries to land on every master, all of which a namespace's removal finds.
    for i in 0..200 {
        cache.put(&format!("team-a/{i}"), b"x".to_vec(), HOUR).await.unwrap();
    }
    cache.put("team-b/kept", b"x".to_vec(), HOUR).await.unwrap();
    let mut holding = 0;
    for node in &nodes {
        let mut one = redis::Client::open(node.as_str()).unwrap().get_multiplexed_async_connection().await.unwrap();
        let keys: Vec<String> =
            redis::cmd("KEYS").arg(format!("{namespace}:cache:team-a/*")).query_async(&mut one).await.unwrap();
        holding += usize::from(!keys.is_empty());
    }
    assert_eq!(holding, nodes.len(), "every master holds some");
    assert_eq!(cache.delete_prefix("team-a").await.unwrap(), 200);
    assert_eq!(cache.get("team-a/7").await.unwrap(), None);
    assert!(cache.get("team-b/kept").await.unwrap().is_some());

    let info = cache.info().await.unwrap().unwrap();
    assert_eq!(info["cluster_masters"], nodes.len(), "{info}");
    let mode = info.get("redis_mode").or(info.get("server_mode"));
    assert_eq!(mode, Some(&serde_json::json!("cluster")), "{info}");
    cache.delete_prefix("").await.unwrap();
}

#[tokio::test]
async fn tls_is_checked_against_the_authority_given() {
    let (Ok(url), Ok(ca)) = (std::env::var("LV_TEST_REDIS_TLS"), std::env::var("LV_TEST_REDIS_TLS_CA")) else {
        eprintln!("skipping: LV_TEST_REDIS_TLS is not set (scripts/redis-topologies.sh up)");
        return;
    };
    let target = RedisTarget::Standalone { url: url.clone() };
    let namespace = format!("tls{}", std::process::id());
    let trusted = RedisTls { ca_pem: Some(std::fs::read(&ca).unwrap()) };
    let cache = Arc::new(RedisCache::connect(&target, &trusted, &namespace).await.unwrap());
    behaves_like_a_cache(cache).await;
    // Without it, a certificate from an authority nobody trusts is refused.
    assert!(RedisCache::connect(&target, &RedisTls::default(), &namespace).await.is_err());
    // And a plain connection to a server that speaks only TLS goes nowhere.
    let plain = RedisTarget::Standalone { url: url.replace("rediss://", "redis://") };
    assert!(RedisCache::connect(&plain, &trusted, &namespace).await.is_err());
}

struct Azure {
    endpoint: String,
    account: String,
    key: String,
}

fn azure() -> Option<Azure> {
    Some(Azure {
        endpoint: std::env::var("LV_TEST_AZURE_ENDPOINT").ok()?,
        account: std::env::var("LV_TEST_AZURE_ACCOUNT").ok()?,
        key: std::env::var("LV_TEST_AZURE_KEY").ok()?,
    })
}

impl Azure {
    fn target(&self, container: &str, auth: AzureAuth) -> AzureTarget {
        AzureTarget {
            account: self.account.clone(),
            container: container.to_string(),
            endpoint: Some(self.endpoint.clone()),
            auth,
            prefix: "cache".into(),
        }
    }

    fn keyed(&self, container: &str) -> AzureTarget {
        self.target(container, AzureAuth::SharedKey(self.key.clone()))
    }

    /// An account shared access signature for blobs, made as the service documents it, so that the
    /// backend is tried with a signature it did not make itself.
    fn signature(&self, permissions: &str) -> String {
        use base64::Engine;
        use hmac::Mac;
        let expiry = (chrono::Utc::now() + chrono::Duration::hours(1)).format("%Y-%m-%dT%H:%M:%SZ").to_string();
        let version = "2021-08-06";
        let to_sign = format!("{}\n{permissions}\nb\nco\n\n{expiry}\n\nhttp,https\n{version}\n\n", self.account);
        let key = base64::engine::general_purpose::STANDARD.decode(&self.key).unwrap();
        let mut mac = hmac::Hmac::<sha2::Sha256>::new_from_slice(&key).unwrap();
        mac.update(to_sign.as_bytes());
        let sig = base64::engine::general_purpose::STANDARD.encode(mac.finalize().into_bytes());
        let sig: String = sig
            .bytes()
            .map(|b| match b {
                b'+' => "%2B".to_string(),
                b'/' => "%2F".to_string(),
                b'=' => "%3D".to_string(),
                b => (b as char).to_string(),
            })
            .collect();
        format!("sv={version}&ss=b&srt=co&sp={permissions}&se={expiry}&spr=http,https&sig={sig}")
    }
}

async fn container(azure: &Azure, name: &str) -> String {
    let name = format!("{name}{}", std::process::id());
    azure_create_container(&azure.keyed(&name)).await.unwrap();
    name
}

#[tokio::test]
async fn azure_behaves_like_a_cache() {
    let Some(azure) = azure() else {
        eprintln!("skipping: LV_TEST_AZURE_ENDPOINT is not set (scripts/object-stores.sh up)");
        return;
    };
    let name = container(&azure, "suite").await;
    behaves_like_a_cache(azure_cache(&azure.keyed(&name), 10_000_000, HOUR).unwrap()).await;
}

#[tokio::test]
async fn azure_takes_a_shared_access_signature_and_refuses_what_it_does_not_allow() {
    let Some(azure) = azure() else {
        eprintln!("skipping: LV_TEST_AZURE_ENDPOINT is not set (scripts/object-stores.sh up)");
        return;
    };
    let name = container(&azure, "sas").await;
    let signed = azure_cache(&azure.target(&name, AzureAuth::Sas(azure.signature("rwdl"))), 10_000_000, HOUR).unwrap();
    behaves_like_a_cache(signed).await;

    // Read-only: reads go, writes do not.
    let read_only = azure_cache(&azure.target(&name, AzureAuth::Sas(azure.signature("rl"))), 10_000_000, HOUR).unwrap();
    assert_eq!(read_only.get("team-a/none").await.unwrap(), None);
    assert!(read_only.put("team-a/one", b"x".to_vec(), HOUR).await.is_err());

    // A key that is not the account's is refused, and the failure gives nothing away.
    let wrong = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, b"not the key");
    let refused = azure_cache(&azure.target(&name, AzureAuth::SharedKey(wrong)), 10_000_000, HOUR).unwrap();
    let error = refused.ping().await.unwrap_err().to_string();
    assert!(error.contains("403"), "{error}");
    assert!(!error.contains("127.0.0.1") && !error.contains(&azure.account), "{error}");
    // As is a container that is not there.
    let missing = azure_cache(&azure.keyed("not-there"), 10_000_000, HOUR).unwrap();
    assert!(missing.ping().await.is_err());
}

#[tokio::test]
async fn azure_housekeeping_clears_what_has_expired_and_then_the_oldest_past_its_limit() {
    let Some(azure) = azure() else {
        eprintln!("skipping: LV_TEST_AZURE_ENDPOINT is not set (scripts/object-stores.sh up)");
        return;
    };
    let name = container(&azure, "keep").await;
    let cache = azure_cache(&azure.keyed(&name), 2500, HOUR).unwrap();
    let kilobyte = vec![7u8; 1000];
    cache.put("team-a/oldest", kilobyte.clone(), HOUR).await.unwrap();
    tokio::time::sleep(Duration::from_millis(1100)).await;
    cache.put("team-a/middle", kilobyte.clone(), HOUR).await.unwrap();
    tokio::time::sleep(Duration::from_millis(1100)).await;
    // The newest, so that only its expiry can be why it goes: by age the oldest would go first.
    cache.put("team-a/expired", kilobyte.clone(), Duration::from_millis(1)).await.unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    cache.maintain().await.unwrap();
    // Looked at through another cache on the same container, which no read of its own has tidied.
    let other = azure_cache(&azure.keyed(&name), 2500, HOUR).unwrap();
    let there = async |key: &str| other.delete(key).await.unwrap();
    assert!(!there("team-a/expired").await, "expired goes, leaving 2000 bytes");
    assert!(there("team-a/oldest").await && there("team-a/middle").await, "within the limit, so nothing else goes");

    // Past the limit with nothing expired, the oldest goes first.
    let name = container(&azure, "full").await;
    let cache = azure_cache(&azure.keyed(&name), 2500, HOUR).unwrap();
    cache.put("team-a/oldest", kilobyte.clone(), HOUR).await.unwrap();
    tokio::time::sleep(Duration::from_millis(1100)).await;
    cache.put("team-a/middle", kilobyte.clone(), HOUR).await.unwrap();
    tokio::time::sleep(Duration::from_millis(1100)).await;
    cache.put("team-a/newest", kilobyte.clone(), HOUR).await.unwrap();
    cache.maintain().await.unwrap();
    let other = azure_cache(&azure.keyed(&name), 2500, HOUR).unwrap();
    let there = async |key: &str| other.delete(key).await.unwrap();
    assert!(!there("team-a/oldest").await, "3000 bytes over a 2500 limit, so the oldest goes");
    assert!(there("team-a/middle").await && there("team-a/newest").await);
}

/// More than a listing gives at once, so that removal has to go page by page.
#[tokio::test]
async fn azure_lists_past_one_page() {
    let Some(azure) = azure() else {
        eprintln!("skipping: LV_TEST_AZURE_ENDPOINT is not set (scripts/object-stores.sh up)");
        return;
    };
    let name = container(&azure, "pages").await;
    let cache = azure_cache(&azure.keyed(&name), 1 << 30, HOUR).unwrap();
    let keys: Vec<String> = (0..1100).map(|i| format!("team-a/{i}")).collect();
    use futures::StreamExt;
    let written: Vec<_> =
        futures::stream::iter(&keys).map(|key| cache.put(key, vec![1], HOUR)).buffer_unordered(32).collect().await;
    for one in written {
        one.unwrap();
    }
    assert_eq!(cache.delete_prefix("team-a").await.unwrap(), 1100);
}
