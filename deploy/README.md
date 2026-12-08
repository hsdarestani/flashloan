# Linux collector deployment

Read-only research service. No private keys, wallet, signing or broadcasting. Target Ubuntu 24.04 with systemd. The unit is prepared but has not been installed or validated on a remote host.

## Prerequisites
- Dedicated VPS or isolated VM, suggested 4 vCPU, 8 GB RAM, 80 GB disk (initial collector can be smaller).
- Stable Rust and build prerequisites; build from a reviewed commit with successful CI. Do not deploy from an unverified moving branch.
- Base RPC with documented request allowance and preferably a dedicated endpoint. Credentials stay in the root-owned environment file, never in the repository.
- Persistent, capacity-limited journald storage configured for the host. Plan export/retention before a seven-day study.

## Installation
From the checked-out, approved commit, as a non-root build user:

```sh
cargo test --all-targets
cargo build --release
sudo install -d -m 0755 /opt/arbitrage-lab/bin
sudo install -m 0755 target/release/arbitrage-lab /opt/arbitrage-lab/bin/arbitrage-lab
sudo install -d -m 0700 /etc/arbitrage-lab
sudo install -m 0600 -o root -g root deploy/collector.env.example /etc/arbitrage-lab/collector.env
sudoedit /etc/arbitrage-lab/collector.env
sudo install -m 0644 deploy/arbitrage-lab.service /etc/systemd/system/arbitrage-lab.service
sudo systemd-analyze verify /etc/systemd/system/arbitrage-lab.service
sudo systemctl daemon-reload
sudo systemctl enable --now arbitrage-lab.service
```

Check service and recent observations:
```sh
sudo systemctl status arbitrage-lab.service
sudo journalctl -u arbitrage-lab.service -n 50 -o cat
sudo journalctl -u arbitrage-lab.service --since '24 hours ago' -o cat > collector-24h.log
```
The journal includes both JSON observations and diagnostics. Do not interpret repeated quote rows as independent profit. The collector does not yet provide durable opportunity deduplication, coverage tracking, or seven-day evidence completeness. Verify disk retention, sample gaps, RPC limits, clock sync, service restart recovery, and observation export before starting the study.

Stop safely: `sudo systemctl disable --now arbitrage-lab.service`. Keep the old binary for rollback and do not overwrite existing credentials when upgrading.
