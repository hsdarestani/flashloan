# Arbitrage Lab — Rust V0.5 preview

Read-only Base mainnet research. No wallet, signer, transaction submission, deployed contract or live trading.

## Run

Install stable Rust, then:

```sh
cargo test
export BASE_RPC_URL=https://mainnet.base.org
cargo run --release -- auto 500000
cargo run --release -- auto 500000 5 > observations.jsonl
```

Arguments: `auto` reads the Aave flash premium at the quote block (or supply an explicitly assumed fee in basis points), assumed combined other costs in micro-USDC, optional polling interval in seconds. Auto mode resolves Aave contracts via the official Base addresses provider and records the flash-enabled flag and USDC balance of the reserve aToken. The basic lender screen is not proof of available flash liquidity or execution; protocol restrictions, virtual balances, paused reserves and all actual execution costs still require atomic simulation. Example costs are **hypothetical**; verify the actual lender premium, liquidity, gas, L1 data and inclusion costs before interpreting any net result. Use a dedicated RPC for sustained collection. Keep credentials outside Git.

## Current scope
- USDC round trips against configurable token addresses between Uniswap V2 and Aerodrome volatile pools. Default WETH; set BASE_QUOTE_TOKENS to a comma-separated allowlist of up to 32 reviewed Base token addresses. Factories discover matching pools at the observation block; missing pairs are logged and skipped. A failed RPC rejects the snapshot; missing and empty pools are logged and skipped. Coverage of additional tokens must be measured by the live CI smoke test.
- Factory discovery and token/liquidity checks. Both trade directions and five sizes.
- Block-pinned calls, block hash recheck, checked integer arithmetic, JSONL output.
- Multicall3 aggregates contract reads at the same block, in chunks of at most 64 calls. `RPC_READ_MODE=multicall` is the new default; `RPC_READ_MODE=direct` retains independent reads for parity checks. `BASE_OBSERVATION_BLOCK=0x...` selects an explicit height for one-shot sampling. Both modes are read-only.
- Consecutive duplicate block suppression within one run; durable deduplication and reorg reconciliation still required.
- RPC method allowlist prohibits transaction submission.
- Tokio async HTTP polling, parallel independent RPC calls and bounded in-flight concurrency. Set `RPC_MAX_IN_FLIGHT` (1–16, default 4; lower it for rate-limited RPCs). Repeated latest hashes skip expensive quote calls. Shared request pacing via RPC_MIN_INTERVAL_MS (default 300 ms) and bounded exponential retries address HTTP 429/5xx and transport failures. Numeric Retry-After is respected for delays up to 60 seconds; longer cooldowns are rejected. No WebSocket yet; not a production low-latency searcher.

Results are quote estimates, not atomic simulations, executable opportunities or realized profit. Cost inputs and candidate counts must not be presented as evidence of earnings.

## Server deployment
See [deploy/README.md](deploy/README.md) for a hardened systemd service and configuration. The previous V0.4 collector was installed on the BeOnMeet server as an isolated service; V0.5 with optimized V3 quotes passed CI and was installed on BeOnMeet; the first verified server snapshot had 18 pools and 150 quote rows. The new V3/Aerodrome extension is not deployed.

## Experimental Uniswap V3 coverage

Set `BASE_ENABLE_V3=1` for opt-in Uniswap V3 research. The normal collector mode remains unchanged by default. Factory discovery checks four fee tiers (100, 500, 3000, 10000 millionths, equivalent to 1, 5, 30 and 100 bps), verifies token addresses and pool fee, and screens active liquidity. For each existing V2/Aerodrome matched token, the engine quotes V2/V3 round trips in both directions. QuoterV2 is invoked via eth_call only; no transaction submission is supported. Quote failures and coverage are logged separately.

V3 rows have a distinct kind (`v3_quote_only_not_execution`) and must not be mixed into older two-DEX audit counts. The V3 quoter gas field is the quoter estimate for one leg, not actual execution cost. A quote may not prove complete fill or atomic execution. The cost model is still assumed; validate through atomic simulation. Set `BASE_ENABLE_V3_AERO=1` together with `BASE_ENABLE_V3=1` to opt in to experimental V3/Aerodrome round trips in both directions. The engine reuses block-pinned first-leg amounts and records second-leg quotes separately as `v3_aero_quote_only_not_execution`. No real transactions are sent. Cross-venue rows are supported by the Rust evidence analyzer. This extension requires separate live CI validation and a guarded rollout. V3/V3 routes, additional tokens lacking the legacy matching pair, and Slipstream remain future work.

## Cost sensitivity report

```sh
cargo run --release --bin evidence_report < observations.jsonl
```

The Rust analyzer recomputes each modeled net using integer arithmetic, rejects inconsistent rows, deduplicates quotes, excludes conflicting observed block heights and groups alternative sizes by pool pair, direction and block. It reports positive estimates under assumed other costs of 0, 0.05, 0.10, 0.25, 0.50 and 1.00 USDC. Only quotes with on-chain premium and a passed basic lender screen enter the sensitivity calculation. Different blocks can still describe the same economic opportunity; this is not a trade count, actual gas measurement or atomic simulation. Input must contain quote JSONL only, with at most one million unique records.

## Independent pool inventory

```sh
cargo run --release -- --inventory 2000 > inventory.json
```

Scans recent USDC pair creation events emitted by the official Uniswap V3 factory, using 500-block chunks and a 100-block head delay. The lookback is bounded to 10,000 blocks per invocation. Candidate pool addresses are independently checked against the factory mapping at the end of the range and the anchor hash is rechecked. This delay is not proof of finality; the scan is only a recent creation inventory, not all existing pools. Candidate tokens are unapproved for quoting and no token transfers, swaps, or trading are performed. Liquidity and token safety require separate review. CI verifies the bounded range and report schema; zero newly created pools is a valid result.

## Existing-pool inventory for configured assets

```sh
cargo run --release -- --inventory-configured 0x4200000000000000000000000000000000000006,0xcbb7c0000ab88b473b1f5afd9ef808440eed33bf,0xd9aaec86b65d86f6a7b5b1b0c42ffa531710b6ca,0x60a3e35cc302bfa44cb288bc5a4f316fdb1adb42
```

This one-shot inventory checks seven factory slots per configured token: Uniswap V2, four Uniswap V3 fee tiers, and Aerodrome stable and volatile. Existing pools are discovered independently of their creation dates. Token ordering, V3 fee and Aerodrome stability flags are checked at a single block; reserves or active liquidity are screened for nonzero values. A nonzero screen does not imply usable liquidity or execution feasibility. All rows remain inventory-only. The EURC address is documented by Circle at https://developers.circle.com/stablecoins/eurc-contract-addresses. Live CI jobs run sequentially within a workflow and the log inventory uses slower request pacing to respect the public endpoint. A provider quota error still fails the test; no synthetic inventory is substituted.

## Observation consistency

`BASE_HEAD_LAG_BLOCKS` is an optional integer from 0 to 100 (default 0). When sampling latest, the collector may pin observations to a block behind the current head; it verifies the returned height and hash and records the configured lag in every row. Explicit fixed block selection and a nonzero lag are mutually exclusive. CI uses an eight-block lag for quote smoke checks to reduce transient missing-state failures across public RPC nodes. This is a research stability setting, not a latency improvement or guarantee of finality; older samples are less useful for timely execution. Missing-block messages receive bounded retries, whereas unclassified -32001 errors and contract reverts remain failures.

## Expanded inventory and common-unit balance screen

The inventory CI now checks seven configured assets (WETH, cbBTC, USDbC, EURC, cbETH, wstETH and weETH) across 49 possible factory slots. The three additional underlying token addresses are documented in the Aave Base V3 market governance data: https://governance.aave.com/t/direct-to-aip-reserve-factor-updates-across-aave-v3-and-v2-markets/26249.

Every discovered pool's USDC balance is read at the same pinned block. A coarse 1,000 USDC balance screen requires nonzero liquidity as well; this is neither total value locked nor executable depth. In particular, concentrated liquidity can be out of range. Candidates remain inventory-only until separately reviewed and integrated into the quote engine. Historical log scanning remains subject to RPC provider limits.

## Experimental Aerodrome stable routes

Set `BASE_ENABLE_STABLE=1` to opt in to four new quote-only paths: V2/stable and volatile/stable in both directions. Existing matched V2/volatile markets are required. Stable quotes use the native pool getAmountOut method, with token, reserve and stable-flag checks; the constant-product formula is used only for the V2 leg. Distinct pool addresses and the pinned block hash are verified. Failed quote groups are excluded and reported, not substituted with fabricated estimates. CI exercises EURC with the evidence analyzer. This mode is off by default and has not been deployed. Independent leg quotes are not proof of atomic execution.

## Evidence roadmap
1. Compile/test and verify live RPC/pools; record coverage and failures.
2. Async HTTP pipeline and bounded concurrency implemented. Add WebSocket events and verified pool discovery, including concentrated liquidity.
3. Aave fee and preliminary reserve screen implemented; verify live RPC compatibility, virtual liquidity and actual execution costs.
4. Implement exact atomic simulation on Anvil fork, then forward replay with realistic latency and competition; no look-ahead.
5. Collect seven consecutive days; deduplicate opportunities across block updates and replay, distinguish candidate/atomic/latency-adjusted estimates and actual profits.
6. Build dashboard and evaluate whether expected profit exceeds all operational costs. Live trading requires separate approval and security review.

## Live smoke check
CI samples Base using the public RPC and checks ten quote-only rows in multicall mode. A separate parity test compares direct and multicall results on the exact same block, excluding latency and read-mode metadata. An expanded smoke test requests WETH, cbBTC and USDbC; actual matched and nonempty pool counts are reported, not assumed. Latency is diagnostic and a single comparison is not a robust benchmark. The dashboard HTTPS check verifies the current timestamped snapshot, not an automatic data feed. Public endpoint failures are possible. The per-block rows represent alternative sizes and directions, not ten independent opportunities; do not sum them.

## Contract references
- https://developers.uniswap.org/docs/protocols/v2/deployments
- https://github.com/aerodrome-finance/contracts
- https://docs.base.org/
- https://github.com/aave-dao/aave-address-book/blob/main/src/AaveV3Base.sol
- https://aave.com/docs/aave-v3/smart-contracts/pool
- https://developers.circle.com/stablecoins/usdc-contract-addresses
- https://www.multicall3.com/abi
- https://developers.uniswap.org/docs/protocols/v3/deployments/v3-base-deployments
- https://github.com/Uniswap/v3-periphery/blob/main/contracts/interfaces/IQuoterV2.sol
- https://www.coinbase.com/cbbtc
- https://www.circle.com/blog/usdc-now-available-natively-on-base
