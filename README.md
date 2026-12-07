# Arbitrage Lab — Rust V0.1

Read-only Base mainnet research. No wallet, signer, transaction submission, deployed contract or live trading.

## Run

Install stable Rust, then:

```sh
cargo test
export BASE_RPC_URL=https://mainnet.base.org
cargo run --release -- 5 500000
cargo run --release -- 5 500000 5 > observations.jsonl
```

Arguments: assumed loan fee in basis points, assumed combined other costs in micro-USDC, optional polling interval in seconds. Example costs are **hypothetical**; verify the actual lender premium, liquidity, gas, L1 data and inclusion costs before interpreting any net result. Use a dedicated RPC for sustained collection. Keep credentials outside Git.

## Current scope
- USDC/WETH round trips between Uniswap V2 and Aerodrome volatile pools.
- Factory discovery and token/liquidity checks. Both trade directions and five sizes.
- Block-pinned calls, block hash recheck, checked integer arithmetic, JSONL output.
- Consecutive duplicate block suppression within one run; durable deduplication and reorg reconciliation still required.
- RPC method allowlist prohibits transaction submission.
- Sequential blocking RPC polling is a correctness-first prototype, not a low-latency production searcher. No WebSocket yet.

Results are quote estimates, not atomic simulations, executable opportunities or realized profit. Cost inputs and candidate counts must not be presented as evidence of earnings.

## Evidence roadmap
1. Compile/test and verify live RPC/pools; record coverage and failures.
2. Add async Rust data pipeline, WebSocket events and verified pool discovery, including concentrated liquidity.
3. Read lender liquidity and premium at observation block; estimate actual execution costs.
4. Implement exact atomic simulation on Anvil fork, then forward replay with realistic latency and competition; no look-ahead.
5. Collect seven consecutive days; deduplicate opportunities across block updates and replay, distinguish candidate/atomic/latency-adjusted estimates and actual profits.
6. Build dashboard and evaluate whether expected profit exceeds all operational costs. Live trading requires separate approval and security review.

## Contract references
- https://developers.uniswap.org/docs/protocols/v2/deployments
- https://github.com/aerodrome-finance/contracts
- https://docs.base.org/
- https://developers.circle.com/stablecoins/usdc-contract-addresses
