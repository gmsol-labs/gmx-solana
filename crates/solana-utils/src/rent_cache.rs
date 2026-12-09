use std::{
    collections::HashMap,
    sync::Mutex,
    time::{Duration, Instant},
};

/// How long a cached rent-exempt minimum is trusted.
///
/// The minimum only changes when the cluster's rent parameters change, which is rare. The expiry
/// bounds how long a long-lived client could keep using a stale value after such a change.
pub(crate) const RENT_EXEMPT_TTL: Duration = Duration::from_secs(600);

/// Rent-exempt minimum balances by account data length.
pub(crate) struct RentCache {
    ttl: Duration,
    entries: Mutex<HashMap<usize, (u64, Instant)>>,
}

impl Default for RentCache {
    fn default() -> Self {
        Self::with_ttl(RENT_EXEMPT_TTL)
    }
}

impl RentCache {
    pub(crate) fn with_ttl(ttl: Duration) -> Self {
        Self {
            ttl,
            entries: Default::default(),
        }
    }

    /// The cached minimum for `data_len`, unless it is missing or expired.
    pub(crate) fn get(&self, data_len: usize) -> Option<u64> {
        let entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        entries
            .get(&data_len)
            .filter(|(_, stored)| stored.elapsed() < self.ttl)
            .map(|(lamports, _)| *lamports)
    }

    pub(crate) fn insert(&self, data_len: usize, lamports: u64) {
        let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        entries.insert(data_len, (lamports, Instant::now()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn returns_what_was_stored_per_length() {
        let cache = RentCache::default();
        assert_eq!(cache.get(338), None);
        cache.insert(338, 10);
        cache.insert(339, 11);
        assert_eq!(cache.get(338), Some(10));
        assert_eq!(cache.get(339), Some(11));
        cache.insert(338, 12);
        assert_eq!(cache.get(338), Some(12));
    }

    #[test]
    fn expired_entries_are_not_returned() {
        let cache = RentCache::with_ttl(Duration::ZERO);
        cache.insert(338, 10);
        assert_eq!(cache.get(338), None);
    }
}

#[cfg(all(test, client))]
mod config_tests {
    use std::{
        io::{BufRead, BufReader, Read, Write},
        net::TcpListener,
        sync::{
            atomic::{AtomicBool, AtomicUsize, Ordering},
            Arc,
        },
    };

    use solana_sdk::commitment_config::CommitmentConfig;

    use crate::{cluster::Cluster, transaction_builder::Config};

    /// JSON-RPC on localhost: counts requests, answers `data_len * 10`, or an error while `fail`.
    struct Rpc {
        url: String,
        requests: Arc<AtomicUsize>,
        fail: Arc<AtomicBool>,
    }

    fn serve() -> Rpc {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let requests = Arc::new(AtomicUsize::new(0));
        let fail = Arc::new(AtomicBool::new(false));
        let (counter, failing) = (requests.clone(), fail.clone());
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let (counter, failing) = (counter.clone(), failing.clone());
                std::thread::spawn(move || {
                    let mut reader = BufReader::new(stream.unwrap());
                    loop {
                        let mut length = 0;
                        loop {
                            let mut line = String::new();
                            if reader.read_line(&mut line).unwrap_or(0) == 0 {
                                return;
                            }
                            if line == "\r\n" {
                                break;
                            }
                            if let Some((name, value)) = line.split_once(':') {
                                if name.eq_ignore_ascii_case("content-length") {
                                    length = value.trim().parse().unwrap();
                                }
                            }
                        }
                        let mut body = vec![0; length];
                        reader.read_exact(&mut body).unwrap();
                        counter.fetch_add(1, Ordering::SeqCst);
                        let request: serde_json::Value = serde_json::from_slice(&body).unwrap();
                        let response = if failing.load(Ordering::SeqCst) {
                            serde_json::json!({
                                "jsonrpc": "2.0",
                                "error": {"code": -32000, "message": "unavailable"},
                                "id": request["id"],
                            })
                        } else {
                            let data_len = request["params"][0].as_u64().unwrap();
                            serde_json::json!({
                                "jsonrpc": "2.0",
                                "result": data_len * 10,
                                "id": request["id"],
                            })
                        }
                        .to_string();
                        let reply = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{response}",
                            response.len()
                        );
                        reader.get_mut().write_all(reply.as_bytes()).unwrap();
                    }
                });
            }
        });
        Rpc {
            url,
            requests,
            fail,
        }
    }

    fn config(rpc: &Rpc) -> Config<()> {
        Config::new(
            rpc.url.parse::<Cluster>().unwrap(),
            (),
            CommitmentConfig::confirmed(),
        )
    }

    #[tokio::test]
    async fn reads_once_per_data_length_and_returns_the_cluster_value() {
        let rpc = serve();
        let config = config(&rpc);
        for _ in 0..3 {
            assert_eq!(
                config
                    .minimum_balance_for_rent_exemption(100)
                    .await
                    .unwrap(),
                1_000
            );
        }
        assert_eq!(
            config
                .minimum_balance_for_rent_exemption(200)
                .await
                .unwrap(),
            2_000
        );
        assert_eq!(rpc.requests.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn clones_share_the_cache() {
        let rpc = serve();
        let config = config(&rpc);
        let clone = config.clone();
        config
            .minimum_balance_for_rent_exemption(100)
            .await
            .unwrap();
        clone.minimum_balance_for_rent_exemption(100).await.unwrap();
        assert_eq!(rpc.requests.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn changing_the_cluster_or_options_drops_the_cache() {
        let rpc = serve();
        let config = config(&rpc);
        config
            .minimum_balance_for_rent_exemption(100)
            .await
            .unwrap();

        let config = config.set_options(CommitmentConfig::finalized());
        config
            .minimum_balance_for_rent_exemption(100)
            .await
            .unwrap();
        assert_eq!(rpc.requests.load(Ordering::SeqCst), 2);

        let other = serve();
        let config = config.set_cluster(&other.url).unwrap();
        config
            .minimum_balance_for_rent_exemption(100)
            .await
            .unwrap();
        assert_eq!(rpc.requests.load(Ordering::SeqCst), 2);
        assert_eq!(other.requests.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn failures_are_returned_and_not_cached() {
        let rpc = serve();
        let config = config(&rpc);
        rpc.fail.store(true, Ordering::SeqCst);
        assert!(config
            .minimum_balance_for_rent_exemption(100)
            .await
            .is_err());
        rpc.fail.store(false, Ordering::SeqCst);
        assert_eq!(
            config
                .minimum_balance_for_rent_exemption(100)
                .await
                .unwrap(),
            1_000
        );
        assert_eq!(rpc.requests.load(Ordering::SeqCst), 2);
    }
}
