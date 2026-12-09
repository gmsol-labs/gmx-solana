use std::{
    collections::{hash_map::Entry, HashMap},
    ops::Deref,
};

use either::Either;
use gmsol_solana_utils::bundle_builder::BundleOptions;
use gmsol_utils::oracle::PriceProviderKind;
use pythnet_sdk::wire::v1::AccumulatorUpdateData;
use solana_sdk::{pubkey::Pubkey, signature::Keypair, signer::Signer};
use time::OffsetDateTime;

use crate::client::{
    feeds_parser::FeedAddressMap,
    pull_oracle::{FeedIds, PostPullOraclePrices, PriceUpdateInstructions, PullOracle},
};

use super::{
    hermes::{BinaryPriceUpdate, EncodingType, Hermes},
    utils, PythPullOracle, PythReceiverOps, WormholeOps, VAA_SPLIT_INDEX,
};

/// Pyth Pull Oracle.
pub struct PythPullOracleWithHermes<'a, C> {
    gmsol: &'a crate::Client<C>,
    hermes: &'a Hermes,
    oracle: &'a PythPullOracle<C>,
}

/// Price updates.
pub struct PriceUpdates {
    num_feeds: Option<usize>,
    updates: Vec<BinaryPriceUpdate>,
}

impl From<Vec<BinaryPriceUpdate>> for PriceUpdates {
    fn from(value: Vec<BinaryPriceUpdate>) -> Self {
        Self {
            num_feeds: None,
            updates: value,
        }
    }
}

impl<'a, C> PythPullOracleWithHermes<'a, C> {
    /// Create from parts.
    pub fn from_parts(
        gmsol: &'a crate::Client<C>,
        hermes: &'a Hermes,
        oracle: &'a PythPullOracle<C>,
    ) -> Self {
        Self {
            gmsol,
            hermes,
            oracle,
        }
    }
}

impl<C> PullOracle for PythPullOracleWithHermes<'_, C> {
    type PriceUpdates = PriceUpdates;

    async fn fetch_price_updates(
        &self,
        feed_ids: &FeedIds,
        after: Option<OffsetDateTime>,
    ) -> crate::Result<Self::PriceUpdates> {
        let feed_ids = utils::extract_pyth_feed_ids(feed_ids)?;
        if feed_ids.is_empty() {
            return Ok(PriceUpdates {
                num_feeds: Some(0),
                updates: vec![],
            });
        }
        let update = self
            .hermes
            .latest_price_updates(&feed_ids, Some(EncodingType::Base64))
            .await?;
        if let Some(after) = after {
            let min_ts = update
                .min_timestamp()
                .ok_or_else(|| crate::Error::custom("empty price updates"))?;
            let min_ts =
                OffsetDateTime::from_unix_timestamp(min_ts).map_err(crate::Error::custom)?;
            if min_ts < after {
                return Err(crate::Error::custom(format!(
                    "price updates are too old, min_ts={min_ts}, required={after}"
                )));
            }
        }
        Ok(PriceUpdates {
            num_feeds: Some(feed_ids.len()),
            updates: vec![update.binary],
        })
    }
}

impl<C> PullOracle for &PythPullOracleWithHermes<'_, C> {
    type PriceUpdates = PriceUpdates;

    async fn fetch_price_updates(
        &self,
        feed_ids: &FeedIds,
        after: Option<OffsetDateTime>,
    ) -> crate::Result<Self::PriceUpdates> {
        (*self).fetch_price_updates(feed_ids, after).await
    }
}

impl<'a, C: Deref<Target = impl Signer> + Clone> PostPullOraclePrices<'a, C>
    for PythPullOracleWithHermes<'a, C>
{
    async fn fetch_price_update_instructions(
        &self,
        price_updates: &Self::PriceUpdates,
        options: BundleOptions,
    ) -> crate::Result<(
        PriceUpdateInstructions<'a, C>,
        HashMap<PriceProviderKind, FeedAddressMap>,
    )> {
        let mut ixns = PriceUpdateInstructions::new(self.gmsol, options);

        let PriceUpdates { updates, num_feeds } = price_updates;

        if updates.is_empty() {
            return Ok((ixns, Default::default()));
        }

        let mut prices = HashMap::with_capacity(num_feeds.unwrap_or(0));

        let wormhole = &self.oracle.wormhole;
        let pyth = &self.oracle.pyth;

        let datas = updates
            .iter()
            .flat_map(
                |update| match utils::parse_accumulator_update_datas(update) {
                    Ok(datas) => Either::Left(datas.into_iter().map(Ok)),
                    Err(err) => Either::Right(std::iter::once(Err(err))),
                },
            )
            .collect::<crate::Result<Vec<AccumulatorUpdateData>>>()?;

        // Merge by ids.
        let mut updates = HashMap::<_, _>::default();
        for data in datas.iter() {
            let proof = &data.proof;
            for update in utils::get_merkle_price_updates(proof) {
                let feed_id = utils::parse_feed_id(update)?;
                updates.insert(feed_id, (proof, update));
            }
        }

        // Write vaas.
        let mut encoded_vaas = HashMap::<_, _>::default();
        let mut vaas = HashMap::<_, _>::default();
        for (proof, _) in updates.values() {
            let vaa = utils::get_vaa_buffer(proof);
            if let Entry::Vacant(entry) = vaas.entry(vaa) {
                let guardian_set_index = utils::get_guardian_set_index(proof)?;

                let mut pubkey: Pubkey;
                loop {
                    let keypair = Keypair::new();
                    pubkey = keypair.pubkey();
                    match encoded_vaas.entry(pubkey) {
                        Entry::Vacant(entry) => {
                            entry.insert(keypair);
                            break;
                        }
                        Entry::Occupied(_) => continue,
                    }
                }

                entry.insert((pubkey, guardian_set_index));
            }
        }

        for (vaa, (pubkey, guardian_set_index)) in vaas.iter() {
            let draft_vaa = encoded_vaas.remove(pubkey).expect("must exist");
            let create = wormhole
                .create_encoded_vaa(draft_vaa, vaa.len() as u64)
                .await?;
            let draft_vaa = pubkey;
            // The split exists because a VAA can exceed what one transaction can carry, which is
            // not a property of every VAA: the length scales with the guardian signature count,
            // and Hermes currently serves 292-byte VAAs at 3 signatures (measured 2026-09-07, by
            // then on guardian set 1). The set index does not enter the length, the signature
            // count does, so a rotation alone leaves this untouched. Slicing at a fixed index
            // panics on anything shorter than it, so only split when there is something to split.
            let split = (vaa.len() > VAA_SPLIT_INDEX).then_some(VAA_SPLIT_INDEX);
            let write_1 =
                wormhole.write_encoded_vaa(draft_vaa, 0, &vaa[0..split.unwrap_or(vaa.len())]);
            let write_2 =
                split.map(|at| wormhole.write_encoded_vaa(draft_vaa, at as u32, &vaa[at..]));
            let verify = wormhole.verify_encoded_vaa_v1(draft_vaa, *guardian_set_index);
            ixns.try_push_post(create.clear_output())
                .map_err(|(_, err)| err)?;
            ixns.try_push_post(write_1).map_err(|(_, err)| err)?;
            if let Some(write_2) = write_2 {
                ixns.try_push_post(write_2).map_err(|(_, err)| err)?;
            }
            ixns.try_push_post(verify).map_err(|(_, err)| err)?;
            let close_encoded_vaa = wormhole.close_encoded_vaa(draft_vaa);
            ixns.try_push_close(close_encoded_vaa)
                .map_err(|(_, err)| err)?;
            ixns.push_temporary_account(*draft_vaa);
        }

        // Post price updates.
        let (post, close) = ixns.split_mut();
        {
            let mut post = post.push_parallel();
            let mut close = close.push_parallel();
            for (feed_id, (proof, update)) in updates {
                let price_update = Keypair::new();
                let vaa = utils::get_vaa_buffer(proof);
                let Some((encoded_vaa, _)) = vaas.get(vaa) else {
                    continue;
                };
                let (post_price_update, price_update) = pyth
                    .post_price_update(price_update, update, encoded_vaa)?
                    .swap_output(());
                prices.insert(Pubkey::new_from_array(feed_id.to_bytes()), price_update);
                post.add(post_price_update);
                close.add(pyth.reclaim_rent(&price_update));
            }
        }
        for price_update in prices.values() {
            ixns.push_temporary_account(*price_update);
        }
        Ok((ixns, HashMap::from([(PriceProviderKind::Pyth, prices)])))
    }
}

impl<'r, 'a, C: Deref<Target = impl Signer> + Clone> PostPullOraclePrices<'a, C>
    for &'r PythPullOracleWithHermes<'a, C>
where
    'r: 'a,
{
    async fn fetch_price_update_instructions(
        &self,
        price_updates: &Self::PriceUpdates,
        options: BundleOptions,
    ) -> crate::Result<(
        PriceUpdateInstructions<'a, C>,
        HashMap<PriceProviderKind, FeedAddressMap>,
    )> {
        (*self)
            .fetch_price_update_instructions(price_updates, options)
            .await
    }
}

#[cfg(test)]
mod tests {
    use std::{
        io::{BufRead, BufReader, Write},
        net::TcpListener,
        sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        },
    };

    use base64::{engine::general_purpose::STANDARD, Engine};
    use pythnet_sdk::{
        accumulators::merkle::MerklePath,
        messages::PriceFeedMessage,
        wire::{
            to_vec,
            v1::{MerklePriceUpdate, Proof},
        },
    };

    use super::*;
    use crate::client::pyth::pull_oracle::utils::PRICE_FEED_MESSAGE_VARIANT;

    /// Serves JSON-RPC on localhost, answering every request with `result: 1_000_000`, and counts
    /// the requests. `fetch_price_update_instructions` only asks for the rent-exempt balance.
    fn serve_rent_rpc() -> (String, Arc<AtomicUsize>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let requests = Arc::new(AtomicUsize::new(0));
        let counter = requests.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut reader = BufReader::new(stream.unwrap());
                // One connection carries several requests (keep-alive).
                while let Some(body) = read_http_body(&mut reader) {
                    counter.fetch_add(1, Ordering::SeqCst);
                    let request: serde_json::Value = serde_json::from_slice(&body).unwrap();
                    let response = serde_json::json!({
                        "jsonrpc": "2.0",
                        "result": 1_000_000,
                        "id": request["id"],
                    })
                    .to_string();
                    let reply = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{response}",
                        response.len()
                    );
                    reader.get_mut().write_all(reply.as_bytes()).unwrap();
                }
            }
        });
        (url, requests)
    }

    /// Reads one HTTP request and returns its body, or `None` when the connection closes.
    fn read_http_body(reader: &mut impl BufRead) -> Option<Vec<u8>> {
        let mut content_length = 0;
        loop {
            let mut line = String::new();
            if reader.read_line(&mut line).ok()? == 0 {
                return None;
            }
            if line == "\r\n" {
                break;
            }
            if let Some((name, value)) = line.split_once(':') {
                if name.eq_ignore_ascii_case("content-length") {
                    content_length = value.trim().parse().ok()?;
                }
            }
        }
        let mut body = vec![0; content_length];
        reader.read_exact(&mut body).ok()?;
        Some(body)
    }

    /// A price feed message for `feed_id`, as Hermes puts it in a Merkle price update.
    fn price_update(feed_id: [u8; 32]) -> MerklePriceUpdate {
        let message = PriceFeedMessage {
            feed_id,
            price: 100,
            conf: 1,
            exponent: -2,
            publish_time: 1,
            prev_publish_time: 0,
            ema_price: 100,
            ema_conf: 1,
        };
        let mut bytes = vec![PRICE_FEED_MESSAGE_VARIANT];
        bytes.extend(to_vec::<_, byteorder::BE>(&message).unwrap());
        MerklePriceUpdate {
            message: bytes.into(),
            proof: MerklePath::default(),
        }
    }

    /// Two feeds proven by one VAA: Pyth creates one encoded VAA and two price update accounts.
    #[tokio::test]
    async fn records_encoded_vaa_and_price_update_accounts() {
        let cluster = serve_rent_rpc().0.parse().unwrap();
        let client = crate::Client::new(cluster, Arc::new(Keypair::new())).unwrap();
        let hermes = Hermes::default();
        let pyth = PythPullOracle::try_new(&client).unwrap();
        let oracle = PythPullOracleWithHermes::from_parts(&client, &hermes, &pyth);

        // Version 1, guardian set 0; the rest of the VAA is not parsed by the SDK.
        let mut vaa = vec![1, 0, 0, 0, 0];
        vaa.resize(100, 0);
        let data = AccumulatorUpdateData::new(Proof::WormholeMerkle {
            vaa: vaa.into(),
            updates: vec![price_update([1; 32]), price_update([2; 32])],
        });
        let encoded = STANDARD.encode(to_vec::<_, byteorder::BE>(&data).unwrap());
        let updates = PriceUpdates::from(vec![BinaryPriceUpdate {
            encoding: EncodingType::Base64,
            data: vec![encoded],
        }]);

        let (ixns, feeds) = oracle
            .fetch_price_update_instructions(&updates, Default::default())
            .await
            .unwrap();

        let price_updates = &feeds[&PriceProviderKind::Pyth];
        let recorded = ixns.temporary_accounts();
        assert_eq!(price_updates.len(), 2);
        assert_eq!(recorded.len(), 3, "one encoded VAA and two price updates");
        assert!(price_updates.values().all(|p| recorded.contains(p)));
        let encoded_vaa = recorded
            .iter()
            .find(|account| !price_updates.values().any(|p| p == *account));
        assert!(encoded_vaa.is_some());
    }

    /// An accumulator update whose VAA is `len` bytes (`fill` makes VAAs of equal length differ).
    fn update_with_vaa(len: usize, fill: u8, feed: u8) -> BinaryPriceUpdate {
        let mut vaa = vec![1, 0, 0, 0, 0];
        vaa.resize(len, fill);
        let data = AccumulatorUpdateData::new(Proof::WormholeMerkle {
            vaa: vaa.into(),
            updates: vec![price_update([feed; 32])],
        });
        BinaryPriceUpdate {
            encoding: EncodingType::Base64,
            data: vec![STANDARD.encode(to_vec::<_, byteorder::BE>(&data).unwrap())],
        }
    }

    /// The rent-exempt minimum depends only on the account size, so it is read once per size and
    /// reused by later builds from the same client, such as the second `EstimateFee` pass.
    #[tokio::test]
    async fn reads_rent_exemption_once_per_account_size() {
        let (url, rent_requests) = serve_rent_rpc();
        let client = crate::Client::new(url.parse().unwrap(), Arc::new(Keypair::new())).unwrap();
        let hermes = Hermes::default();
        let pyth = PythPullOracle::try_new(&client).unwrap();
        let oracle = PythPullOracleWithHermes::from_parts(&client, &hermes, &pyth);

        // Three distinct VAAs, two of them with the same length.
        let updates = PriceUpdates::from(vec![
            update_with_vaa(100, 1, 1),
            update_with_vaa(100, 2, 2),
            update_with_vaa(120, 3, 3),
        ]);
        for _ in 0..2 {
            let (ixns, _) = oracle
                .fetch_price_update_instructions(&updates, Default::default())
                .await
                .unwrap();
            // Three VAAs and three price updates, as before.
            assert_eq!(ixns.temporary_accounts().len(), 6);
        }
        assert_eq!(rent_requests.load(Ordering::SeqCst), 2, "one per size");
    }

    /// The posted accounts carry the cluster's rent-exempt minimum, cached or not.
    #[tokio::test]
    async fn encoded_vaa_creation_uses_the_rent_exempt_minimum() {
        let (url, _) = serve_rent_rpc();
        let client = crate::Client::new(url.parse().unwrap(), Arc::new(Keypair::new())).unwrap();
        let wormhole =
            client.program(crate::client::pyth::pull_oracle::wormhole::WORMHOLE_PROGRAM_ID);
        let lamports_of = |create: &gmsol_solana_utils::transaction_builder::TransactionBuilder<
            Arc<Keypair>,
            Pubkey,
        >| {
            let instructions = create.instructions_with_options(true, None, None);
            let data = &instructions[0].data;
            u64::from_le_bytes(data[4..12].try_into().unwrap())
        };
        for _ in 0..2 {
            let create = wormhole
                .create_encoded_vaa(Keypair::new(), 100)
                .await
                .unwrap();
            assert_eq!(lamports_of(&create), 1_000_000);
        }
    }

    /// An empty update list posts nothing, so it builds no bundles and no RPC clients.
    #[tokio::test]
    async fn empty_updates_allocate_no_bundles_and_call_no_rpc() {
        let (url, rent_requests) = serve_rent_rpc();
        let client = crate::Client::new(url.parse().unwrap(), Arc::new(Keypair::new())).unwrap();
        let hermes = Hermes::default();
        let pyth = PythPullOracle::try_new(&client).unwrap();
        let oracle = PythPullOracleWithHermes::from_parts(&client, &hermes, &pyth);

        let (ixns, feeds) = oracle
            .fetch_price_update_instructions(&PriceUpdates::from(vec![]), Default::default())
            .await
            .unwrap();

        assert!(ixns.is_unallocated());
        assert!(ixns.temporary_accounts().is_empty());
        assert!(feeds.is_empty());
        assert_eq!(rent_requests.load(Ordering::SeqCst), 0);
        let (post, close) = ixns.split();
        assert!(post.is_empty() && close.is_empty());
    }

    /// A local JSON-RPC server that answers every request with `1_000_000`; one thread per
    /// connection so fresh clients do not queue behind each other.
    fn bench_server() -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                std::thread::spawn(move || {
                    let mut reader = BufReader::new(stream.unwrap());
                    while let Some(body) = read_http_body(&mut reader) {
                        let request: serde_json::Value = serde_json::from_slice(&body).unwrap();
                        let response = serde_json::json!({
                            "jsonrpc": "2.0",
                            "result": 1_000_000,
                            "id": request["id"],
                        })
                        .to_string();
                        let reply = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{response}",
                            response.len()
                        );
                        if reader.get_mut().write_all(reply.as_bytes()).is_err() {
                            return;
                        }
                    }
                });
            }
        });
        url
    }

    fn bench_update(len: usize, fill: u8, feed: u8) -> BinaryPriceUpdate {
        let mut vaa = vec![1, 0, 0, 0, 0];
        vaa.resize(len, fill);
        let data = AccumulatorUpdateData::new(Proof::WormholeMerkle {
            vaa: vaa.into(),
            updates: vec![price_update([feed; 32])],
        });
        BinaryPriceUpdate {
            encoding: EncodingType::Base64,
            data: vec![STANDARD.encode(to_vec::<_, byteorder::BE>(&data).unwrap())],
        }
    }

    fn bench_report(name: &str, samples: &mut [std::time::Duration]) {
        samples.sort();
        let mean = samples.iter().sum::<std::time::Duration>() / samples.len() as u32;
        println!(
            "{name:<28} n={:<4} mean={mean:>10.3?} p50={:>10.3?} p95={:>10.3?}",
            samples.len(),
            samples[samples.len() / 2],
            samples[samples.len() * 95 / 100],
        );
    }

    /// INF-171 measurement. Run with
    /// `cargo test -p gmsol-sdk --all-features --release --lib -- --ignored --nocapture pyth_build_bench`
    /// before and after a change; the numbers are only comparable on the same machine.
    ///
    /// Builds the Pyth price update instructions the way one pass of a V1 order build does:
    /// once with nothing to post, and once with `VAAS` distinct VAAs of one size. Two passes per
    /// attempt are measured together, since fee estimation builds twice.
    #[tokio::test]
    #[ignore = "benchmark: run with --release --ignored --nocapture"]
    async fn pyth_build_bench() {
        const VAAS: u8 = 6;
        let iterations: usize = std::env::var("BENCH_ITERS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(200);
        let client =
            crate::Client::new(bench_server().parse().unwrap(), Arc::new(Keypair::new())).unwrap();
        let hermes = Hermes::default();
        let pyth = PythPullOracle::try_new(&client).unwrap();
        let oracle = PythPullOracleWithHermes::from_parts(&client, &hermes, &pyth);
        let empty = PriceUpdates::from(vec![]);
        let full = PriceUpdates::from(
            (0..VAAS)
                .map(|i| bench_update(100, i, i))
                .collect::<Vec<_>>(),
        );

        let (mut empty_samples, mut full_samples) = (vec![], vec![]);
        for round in 0..20 + iterations {
            let started = std::time::Instant::now();
            for _ in 0..2 {
                let built = oracle
                    .fetch_price_update_instructions(&empty, Default::default())
                    .await
                    .unwrap();
                std::hint::black_box(built);
            }
            let empty_elapsed = started.elapsed();
            let started = std::time::Instant::now();
            for _ in 0..2 {
                let built = oracle
                    .fetch_price_update_instructions(&full, Default::default())
                    .await
                    .unwrap();
                std::hint::black_box(built);
            }
            let full_elapsed = started.elapsed();
            if round >= 20 {
                empty_samples.push(empty_elapsed);
                full_samples.push(full_elapsed);
            }
        }
        println!("\npyth_build_bench: two passes per sample, {VAAS} VAAs of one size");
        bench_report("empty updates, 2 passes", &mut empty_samples);
        bench_report("6 VAAs, 2 passes", &mut full_samples);
    }

    /// INF-171 measurement of the RPC transport. Run with
    /// `cargo test -p gmsol-sdk --all-features --release --lib -- --ignored --nocapture rpc_transport_bench`.
    ///
    /// Compares, in one binary, what the SDK did before (a new `RpcClient` for every bundle and
    /// every program read) with what it does now (the client's shared `RpcClient`):
    /// building the four bundle builders of one V1 build, and 20 reads against a local server.
    /// Only connection setup is measured, not network latency or TLS, which add to the old path
    /// on a real endpoint.
    #[tokio::test]
    #[ignore = "benchmark: run with --release --ignored --nocapture"]
    async fn rpc_transport_bench() {
        use gmsol_solana_utils::bundle_builder::{
            BundleBuilder, BundleOptions, CreateBundleOptions,
        };

        const BUNDLES: usize = 4;
        const READS: usize = 20;
        let iterations: usize = std::env::var("BENCH_ITERS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(200);

        for (label, url) in [
            ("http ", bench_server()),
            ("https", "https://rpc.bench.invalid".to_string()),
        ] {
            let client =
                crate::Client::new(url.parse().unwrap(), Arc::new(Keypair::new())).unwrap();
            let (mut before, mut after) = (vec![], vec![]);
            for round in 0..20 + iterations {
                let started = std::time::Instant::now();
                for _ in 0..BUNDLES {
                    std::hint::black_box(BundleBuilder::<Arc<Keypair>>::new_with_options(
                        CreateBundleOptions {
                            cluster: client.cluster().clone(),
                            commitment: client.commitment(),
                            options: BundleOptions::default(),
                        },
                    ));
                }
                let old = started.elapsed();
                let started = std::time::Instant::now();
                for _ in 0..BUNDLES {
                    std::hint::black_box(client.bundle_with_options(BundleOptions::default()));
                }
                let new = started.elapsed();
                if round >= 20 {
                    before.push(old);
                    after.push(new);
                }
            }
            println!("\nrpc_transport_bench {label}: {BUNDLES} bundle builders");
            bench_report("new client per bundle", &mut before);
            bench_report("shared client", &mut after);
        }

        let client =
            crate::Client::new(bench_server().parse().unwrap(), Arc::new(Keypair::new())).unwrap();
        let program = client.store_program();
        let (mut before, mut after) = (vec![], vec![]);
        for round in 0..5 + iterations / 4 {
            let started = std::time::Instant::now();
            for _ in 0..READS {
                program
                    .rpc()
                    .get_minimum_balance_for_rent_exemption(0)
                    .await
                    .unwrap();
            }
            let old = started.elapsed();
            let started = std::time::Instant::now();
            for _ in 0..READS {
                program
                    .shared_rpc()
                    .get_minimum_balance_for_rent_exemption(0)
                    .await
                    .unwrap();
            }
            let new = started.elapsed();
            if round >= 5 {
                before.push(old);
                after.push(new);
            }
        }
        println!("\nrpc_transport_bench http : {READS} reads from one program");
        bench_report("new client per read", &mut before);
        bench_report("shared client", &mut after);
    }
}
