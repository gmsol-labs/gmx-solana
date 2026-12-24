# External programs

## `pyth-push-oracle-v3.so`

The Pyth push oracle built for sBPF v3. The `gt_exchange` tests deploy it through the upgradeable loader, which rejects the sBPF v0 file `pyth-push-oracle.so`. The genesis accounts still use `pyth-push-oracle.so`.

- Source: <https://github.com/pyth-network/pyth-crosschain> at `d24a0d83df48cd46596bedc57eb3118233d4bcf7`, `target_chains/solana/programs/pyth-push-oracle`
- Build, in that directory, with `cargo-build-sbf` 4.5.0: `cargo-build-sbf --tools-version v1.57 --arch v3 -- --locked`
- SHA-256: `b33cb525e0cbbc09e334f6fa4e055c648322addb118549c0dfce7eae5f82b4ac`
