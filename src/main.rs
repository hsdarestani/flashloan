use anyhow::{anyhow, bail, ensure, Context, Result};
use arbitrage_lab::{net, v2_out};
use reqwest::blocking::Client;
use serde_json::{json, Value};
use sha3::{Digest, Keccak256};
use std::{env, thread, time::{Duration, Instant}};

const USDC: &str = "0x833589fcd6edb6e08f4c7c32d4f71b54bda02913";
const WETH: &str = "0x4200000000000000000000000000000000000006";
const UNI: &str = "0x8909dc15e40173ff4699343b6eb8132c65e18ec6";
const AERO: &str = "0x420dd381b31aef6683db6b902084cb0ffece40da";
const AAVE_PROVIDER: &str = "0xe20fcbdbffc4dd138ce8b2e6fbb6cb49777ad64d";
const ZERO: &str = "0x0000000000000000000000000000000000000000";

fn addr_word(s: &str) -> String { format!("{:0>64}", &s[2..]) }
fn num_word(n: u128) -> String { format!("{n:064x}") }
fn calldata(sig: &str, args: &[String]) -> String {
    format!("0x{}{}", hex::encode(&Keccak256::digest(sig.as_bytes())[..4]), args.concat())
}
fn word(s: &str, i: usize) -> Result<&str> {
    ensure!(s.starts_with("0x") && s.is_ascii(), "invalid ABI hex");
    s.get(2 + i*64..2 + (i+1)*64).context("short ABI response")
}
fn number(s: &str, i: usize) -> Result<u128> { Ok(u128::from_str_radix(word(s, i)?, 16)?) }
fn address(s: &str) -> Result<String> {
    let w = word(s, 0)?;
    ensure!(w[..24].bytes().all(|b| b == b'0') && w.bytes().all(|b| b.is_ascii_hexdigit()), "invalid address");
    Ok(format!("0x{}", w[24..].to_ascii_lowercase()))
}

struct Rpc { url: String, client: Client }
impl Rpc {
    fn request(&self, method: &str, params: Value) -> Result<Value> {
        ensure!(matches!(method, "eth_chainId" | "eth_getBlockByNumber" | "eth_call"), "read-only RPC");
        // Do not leak credentials in reqwest error messages.
        let response = self.client.post(&self.url).json(&json!({"jsonrpc":"2.0","id":1,"method":method,"params":params}))
            .send().map_err(|_| anyhow!("RPC transport failure"))?;
        ensure!(response.status().is_success(), "RPC HTTP status {}", response.status());
        let v: Value = response.json().map_err(|_| anyhow!("invalid RPC JSON"))?;
        ensure!(v["id"] == json!(1) && v.get("error").is_none(), "RPC rejected {method}");
        v.get("result").cloned().context("missing RPC result")
    }
    fn call(&self, target: &str, block: &str, sig: &str, args: &[String]) -> Result<String> {
        let v = self.request("eth_call", json!([{"to":target,"data":calldata(sig,args)},block]))?;
        Ok(v.as_str().context("non-string call result")?.to_owned())
    }
}
fn snapshot(rpc: &Rpc, assumed_fee: Option<u128>, cost: u128) -> Result<Vec<Value>> {
    let start = Instant::now();
    ensure!(rpc.request("eth_chainId", json!([]))? == json!("0x2105"), "expected Base mainnet");
    let b = rpc.request("eth_getBlockByNumber", json!(["latest",false]))?;
    let block = b["number"].as_str().context("missing height")?;
    let hash = b["hash"].as_str().context("missing hash")?;
    let (fee, lender_enabled, lender_balance, lender_pool) = match assumed_fee {
        Some(fee) => (fee, None, None, None),
        None => {
            let pool = address(&rpc.call(AAVE_PROVIDER,block,"getPool()",&[])?)?;
            let data = address(&rpc.call(AAVE_PROVIDER,block,"getPoolDataProvider()",&[])?)?;
            ensure!(pool != ZERO && data != ZERO,"missing Aave contracts");
            let fee = number(&rpc.call(&pool,block,"FLASHLOAN_PREMIUM_TOTAL()",&[])?,0)?;
            let enabled = number(&rpc.call(&data,block,"getFlashLoanEnabled(address)",&[addr_word(USDC)])?,0)?;
            ensure!(enabled <= 1,"invalid Aave enabled flag");
            let a_token = address(&rpc.call(&data,block,"getReserveTokensAddresses(address)",&[addr_word(USDC)])?)?;
            ensure!(a_token != ZERO,"missing USDC reserve");
            let balance = number(&rpc.call(USDC,block,"balanceOf(address)",&[addr_word(&a_token)])?,0)?;
            (fee,Some(enabled==1),Some(balance),Some(pool))
        }
    };
    ensure!(fee<=10000,"invalid loan premium");
    let args = [addr_word(USDC), addr_word(WETH)];
    let uni = address(&rpc.call(UNI, block, "getPair(address,address)", &args)?)?;
    let aero = address(&rpc.call(AERO, block, "getPool(address,address,bool)", &[args[0].clone(),args[1].clone(),num_word(0)])?)?;
    ensure!(uni != ZERO && aero != ZERO && uni != aero, "missing or duplicate pool");
    let mut reserves = (0,0);
    for pool in [&uni,&aero] {
        let t0 = address(&rpc.call(pool,block,"token0()",&[])?)?;
        let t1 = address(&rpc.call(pool,block,"token1()",&[])?)?;
        ensure!((t0 == USDC && t1 == WETH)||(t0 == WETH && t1 == USDC),"unexpected tokens");
        let raw = rpc.call(pool,block,"getReserves()",&[])?;
        let r0=number(&raw,0)?; let r1=number(&raw,1)?;
        ensure!(r0>0 && r1>0,"empty pool");
        if pool == &uni { reserves=if t0==USDC {(r0,r1)} else {(r1,r0)}; }
    }
    let (ru,rw)=reserves;
    let aq = |amount, token: &str| -> Result<u128> {
        if amount == 0 { return Ok(0); }
        number(&rpc.call(&aero,block,"getAmountOut(uint256,address)", &[num_word(amount),addr_word(token)])?,0)
    };
    let mut rows = Vec::new();
    for size in [100u128,500,1000,5000,10000] {
        let amount=size*1_000_000;
        let w=aq(amount,USDC)?;
        let other=if w==0 {0} else {v2_out(w,rw,ru)?};
        for (route,returned) in [("uni-aero",aq(v2_out(amount,ru,rw)?,WETH)?),("aero-uni",other)] {
            let estimate=net(amount,returned,fee,cost)?;
            rows.push(json!({"chain_id":8453,"block":block,"block_hash":hash,"route":route,
                "uni_pool":uni,"aero_pool":aero,"amount_micro_usdc":amount.to_string(),
                "returned_micro_usdc":returned.to_string(),"loan_fee_bps":fee.to_string(),"loan_fee_source":if assumed_fee.is_some(){"assumed"}else{"aave_onchain"},
                "aave_pool":lender_pool,"aave_flash_enabled":lender_enabled,
                "aave_reserve_token_balance_micro_usdc":lender_balance.map(|v|v.to_string()),
                "passes_basic_lender_screen":lender_enabled.zip(lender_balance).map(|(e,b)|e && b>=amount),
                "assumed_other_cost_micro_usdc":cost.to_string(),"modeled_net_micro_usdc":estimate.to_string(),
                "positive_estimate":estimate>0,"execution_verified":false,"kind":"quote_only_not_execution"}));
        }
    }
    let check=rpc.request("eth_getBlockByNumber",json!([block,false]))?;
    ensure!(check["hash"]==json!(hash),"block changed during sampling");
    let latency=start.elapsed().as_millis().to_string();
    for row in &mut rows {row["sample_latency_ms"]=json!(latency);}
    Ok(rows)
}
fn main() -> Result<()> {
    let args: Vec<String>=env::args().skip(1).collect();
    if args.len()!=2 && args.len()!=3 {
        bail!("usage: arbitrage-lab <auto|assumed-loan-fee-bps> <assumed-all-other-cost-micro-USDC> [poll-seconds]");
    }
    let fee:Option<u128>=if args[0]=="auto" {None} else {Some(args[0].parse()?)};
    if let Some(f)=fee {ensure!(f<=10000,"invalid fee");}
    let cost:u128=args[1].parse()?;
    let interval=args.get(2).map(|s|s.parse::<u64>()).transpose()?;
    if let Some(s)=interval {ensure!(s>=2,"minimum poll interval 2 seconds");}
    let rpc=Rpc{url:env::var("BASE_RPC_URL").context("set BASE_RPC_URL")?,client:Client::builder().timeout(Duration::from_secs(12)).build()?};
    let mut previous=String::new();
    loop {
        match snapshot(&rpc,fee,cost) {
            Ok(rows) => {
                let hash=rows[0]["block_hash"].as_str().context("missing hash")?;
                if hash!=previous { for row in &rows {println!("{row}");} previous=hash.to_owned(); }
            }
            Err(e) => {if interval.is_none(){return Err(e);} eprintln!("sample failed: {e}");}
        }
        match interval {Some(s)=>thread::sleep(Duration::from_secs(s)),None=>break}
    }
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test] fn abi_selector() {assert_eq!(calldata("token0()",&[]),"0x0dfe1681");}
    #[test] fn invalid_word() {assert!(number("0x",0).is_err());}
}
