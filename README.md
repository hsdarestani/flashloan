# Arbitrage Lab — Rust V0.4.1 preview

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
See [deploy/README.md](deploy/README.md) for a hardened systemd service and configuration. The previous V0.4 collector was installed on the BeOnMeet server as an isolated service; V0.4.1 requires its own CI and guarded rollout.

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
- https://www.coinbase.com/cbbtc
- https://www.circle.com/blog/usdc-now-available-natively-on-base
