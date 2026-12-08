use anyhow::{anyhow, bail, ensure, Context, Result};
use arbitrage_lab::{net, v2_out};
use reqwest::Client;
use futures_util::{stream, StreamExt, TryStreamExt};
use tokio::sync::{Mutex, Semaphore};
use tokio::time::Instant as AsyncInstant;
use serde_json::{json, Value};
use sha3::{Digest, Keccak256};
use std::{env, time::{Duration, Instant}};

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

struct Rpc { url: String, client: Client, permits: Semaphore, next_request: Mutex<AsyncInstant>, spacing: Duration }
impl Rpc {
    async fn request(&self, method: &str, params: Value) -> Result<Value> {
        ensure!(matches!(method, "eth_chainId" | "eth_getBlockByNumber" | "eth_call"), "read-only RPC");
        for attempt in 0..=4u32 {
            let _permit = self.permits.acquire().await.context("RPC limiter closed")?;
            {
                let mut next = self.next_request.lock().await;
                tokio::time::sleep_until(*next).await;
                *next = AsyncInstant::now() + self.spacing;
            }
            // Never print provider URLs or credentials.
            let response = self.client.post(&self.url).json(&json!({"jsonrpc":"2.0","id":1,"method":method,"params":params}))
                .send().await.map_err(|_| anyhow!("RPC transport failure"));
            match response {
                Ok(response) => {
                    let status=response.status();
                    if status.as_u16()==429 || status.is_server_error() {
                        if attempt==4 { bail!("RPC HTTP status {status} after retries"); }
                        let delay=response.headers().get("retry-after").and_then(|v|v.to_str().ok()).and_then(|v|v.parse::<u64>().ok()).unwrap_or(0);
                        // Respect numeric Retry-After; fail rather than retry earlier if excessively long.
                        ensure!(delay<=60,"RPC requested extended cooldown");
                        let mut next=self.next_request.lock().await;
                        *next=(*next).max(AsyncInstant::now()+Duration::from_secs(delay.max(1u64<<attempt)));
                        continue;
                    }
                    ensure!(status.is_success(),"RPC HTTP status {status}");
                    let v:Value=response.json().await.map_err(|_|anyhow!("invalid RPC JSON"))?;
                    ensure!(v["id"]==json!(1) && v.get("error").is_none(),"RPC rejected {method}");
                    return v.get("result").cloned().context("missing RPC result");
                }
                Err(e) => {
                    if attempt==4 { return Err(e); }
                    let mut next=self.next_request.lock().await;
                    *next=(*next).max(AsyncInstant::now()+Duration::from_secs(1u64<<attempt));
                }
            }
        }
        bail!("RPC retry budget exhausted")
    }
    async fn call(&self, target: &str, block: &str, sig: &str, args: &[String]) -> Result<String> {
        let v = self.request("eth_call", json!([{"to":target,"data":calldata(sig,args)},block])).await?;
        Ok(v.as_str().context("non-string call result")?.to_owned())
    }
}
type Lender = (u128, Option<bool>, Option<u128>, Option<String>);
async fn lender(rpc: &Rpc, block: &str, assumed_fee: Option<u128>) -> Result<Lender> {
    if let Some(fee) = assumed_fee { return Ok((fee,None,None,None)); }
    let (pool,data) = tokio::try_join!(
        rpc.call(AAVE_PROVIDER,block,"getPool()",&[]),
        rpc.call(AAVE_PROVIDER,block,"getPoolDataProvider()",&[])
    )?;
    let (pool,data) = (address(&pool)?,address(&data)?);
    ensure!(pool != ZERO && data != ZERO,"missing Aave contracts");
    let args = [addr_word(USDC)];
    let (fee,enabled,a_token) = tokio::try_join!(
        rpc.call(&pool,block,"FLASHLOAN_PREMIUM_TOTAL()",&[]),
        rpc.call(&data,block,"getFlashLoanEnabled(address)",&args),
        rpc.call(&data,block,"getReserveTokensAddresses(address)",&args)
    )?;
    let fee=number(&fee,0)?;
    let enabled=number(&enabled,0)?;
    let a_token=address(&a_token)?;
    ensure!(enabled<=1 && a_token!=ZERO,"invalid reserve");
    let balance=number(&rpc.call(USDC,block,"balanceOf(address)",&[addr_word(&a_token)]).await?,0)?;
    Ok((fee,Some(enabled==1),Some(balance),Some(pool)))
}
async fn pools(rpc: &Rpc, block: &str, token: &str) -> Result<Option<(String,String)>> {
    let args = [addr_word(USDC),addr_word(token)];
    let aargs=[args[0].clone(),args[1].clone(),num_word(0)];
    let (uni,aero)=tokio::try_join!(
        rpc.call(UNI,block,"getPair(address,address)",&args),
        rpc.call(AERO,block,"getPool(address,address,bool)",&aargs)
    )?;
    let (uni,aero)=(address(&uni)?,address(&aero)?);
    if uni==ZERO || aero==ZERO {return Ok(None);}
    ensure!(uni!=aero,"duplicate pool");
    Ok(Some((uni,aero)))
}
async fn reserves(rpc: &Rpc, block: &str, pool: &str, token: &str) -> Result<(u128,u128)> {
    let (t0,t1,raw)=tokio::try_join!(
        rpc.call(pool,block,"token0()",&[]),
        rpc.call(pool,block,"token1()",&[]),
        rpc.call(pool,block,"getReserves()",&[])
    )?;
    let (t0,t1)=(address(&t0)?,address(&t1)?);
    ensure!((t0==USDC && t1==token)||(t0==token && t1==USDC),"unexpected tokens");
    let (r0,r1)=(number(&raw,0)?,number(&raw,1)?);
    ensure!(r0>0 && r1>0,"empty pool");
    Ok(if t0==USDC {(r0,r1)} else {(r1,r0)})
}
async fn aero_quote(rpc:&Rpc, block:&str, pool:&str, amount:u128, token:&str)->Result<u128>{
    if amount==0 {return Ok(0);}
    number(&rpc.call(pool,block,"getAmountOut(uint256,address)",&[num_word(amount),addr_word(token)]).await?,0)
}
fn concurrency_limit(value:&str)->Result<usize>{
    let n:usize=value.parse()?;
    ensure!((1..=16).contains(&n),"RPC concurrency must be 1..16");
    Ok(n)
}
fn quote_tokens(input:&str)->Result<Vec<String>>{
    let mut tokens=Vec::new();
    for token in input.split(',').map(|s|s.trim().to_ascii_lowercase()){
        ensure!(token.len()==42 && token.starts_with("0x") && token[2..].bytes().all(|b|b.is_ascii_hexdigit()),"invalid token address");
        ensure!(token!=USDC && token!=ZERO,"invalid quote token");
        if !tokens.contains(&token){tokens.push(token);}
        ensure!(tokens.len()<=32,"maximum 32 configured tokens");
    }
    Ok(tokens)
}
async fn snapshot(rpc:&Rpc, assumed_fee:Option<u128>, cost:u128, previous:&str, tokens:&[String])->Result<Vec<Value>>{
    let start=Instant::now();
    ensure!(rpc.request("eth_chainId",json!([])).await?==json!("0x2105"),"expected Base mainnet");
    let b=rpc.request("eth_getBlockByNumber",json!(["latest",false])).await?;
    let block=b["number"].as_str().context("missing height")?;
    let hash=b["hash"].as_str().context("missing hash")?;
    let timestamp=b["timestamp"].as_str().context("missing block timestamp")?;
    if hash==previous {return Ok(Vec::new());}
    let (fee,lender_enabled,lender_balance,lender_pool)=lender(rpc,block,assumed_fee).await?;
    ensure!(fee<=10000,"invalid loan premium");
    let mut rows=Vec::new();
    for token in tokens {
    let Some((uni,aero))=pools(rpc,block,token).await? else {
        eprintln!("no matching pool pair at block {block}: {token}");
        continue;
    };
    let ((ru,rw),_)=tokio::try_join!(reserves(rpc,block,&uni,token),reserves(rpc,block,&aero,token))?;
    let aero_ref=&aero;
    let mut quotes:Vec<(u128,u128,u128)>=stream::iter([100u128,500,1000,5000,10000])
        .map(|size| async move {
            let amount=size*1_000_000;
            let uni_first=v2_out(amount,ru,rw)?;
            let (aero_first,uni_aero)=tokio::try_join!(
                aero_quote(rpc,block,aero_ref,amount,USDC),
                aero_quote(rpc,block,aero_ref,uni_first,token)
            )?;
            let aero_uni=if aero_first==0 {0} else {v2_out(aero_first,rw,ru)?};
            Ok::<_,anyhow::Error>((amount,uni_aero,aero_uni))
        }).buffer_unordered(5).try_collect().await?;
    quotes.sort_unstable_by_key(|q|q.0);
    for (amount,uni_aero,aero_uni) in quotes {
        for (route,returned) in [("uni-aero",uni_aero),("aero-uni",aero_uni)] {
            let estimate=net(amount,returned,fee,cost)?;
            rows.push(json!({"chain_id":8453,"block":block,"block_hash":hash,"block_timestamp":timestamp,"route":route,
                "uni_pool":uni,"aero_pool":aero,"quote_token":token,"amount_micro_usdc":amount.to_string(),
                "returned_micro_usdc":returned.to_string(),"loan_fee_bps":fee.to_string(),"loan_fee_source":if assumed_fee.is_some(){"assumed"}else{"aave_onchain"},
                "aave_pool":lender_pool,"aave_flash_enabled":lender_enabled,
                "aave_reserve_token_balance_micro_usdc":lender_balance.map(|v|v.to_string()),
                "passes_basic_lender_screen":lender_enabled.zip(lender_balance).map(|(e,b)|e && b>=amount),
                "assumed_other_cost_micro_usdc":cost.to_string(),"modeled_net_micro_usdc":estimate.to_string(),
                "positive_estimate":estimate>0,"execution_verified":false,"kind":"quote_only_not_execution"}));
        }
    }
    }
    ensure!(!rows.is_empty(),"no matching configured pools");
    let check=rpc.request("eth_getBlockByNumber",json!([block,false])).await?;
    ensure!(check["hash"]==json!(hash),"block changed during sampling");
    let latency=start.elapsed().as_millis().to_string();
    for row in &mut rows {row["sample_latency_ms"]=json!(latency);}
    Ok(rows)
}
#[tokio::main]
async fn main()->Result<()>{
    let args:Vec<String>=env::args().skip(1).collect();
    if args.len()!=2 && args.len()!=3 {
        bail!("usage: arbitrage-lab <auto|assumed-loan-fee-bps> <assumed-all-other-cost-micro-USDC> [poll-seconds]");
    }
    let fee:Option<u128>=if args[0]=="auto" {None} else {Some(args[0].parse()?)};
    if let Some(f)=fee {ensure!(f<=10000,"invalid fee");}
    let cost:u128=args[1].parse()?;
    let interval=args.get(2).map(|s|s.parse::<u64>()).transpose()?;
    if let Some(s)=interval {ensure!(s>=2,"minimum poll interval 2 seconds");}
    let limit=concurrency_limit(&env::var("RPC_MAX_IN_FLIGHT").unwrap_or_else(|_|"4".to_owned()))?;
    let spacing_ms:u64=env::var("RPC_MIN_INTERVAL_MS").unwrap_or_else(|_|"300".into()).parse()?;
    ensure!(spacing_ms<=10000,"RPC_MIN_INTERVAL_MS must be 0..10000");
    let rpc=Rpc{url:env::var("BASE_RPC_URL").context("set BASE_RPC_URL")?,client:Client::builder().timeout(Duration::from_secs(12)).build()?,permits:Semaphore::new(limit),next_request:Mutex::new(AsyncInstant::now()),spacing:Duration::from_millis(spacing_ms)};
    let tokens=quote_tokens(&env::var("BASE_QUOTE_TOKENS").unwrap_or_else(|_|WETH.to_owned()))?;
    let mut previous=String::new();
    loop {
        match snapshot(&rpc,fee,cost,&previous,&tokens).await {
            Ok(rows) if !rows.is_empty()=>{
                let hash=rows[0]["block_hash"].as_str().context("missing hash")?;
                for row in &rows {println!("{row}");}
                previous=hash.to_owned();
            }
            Ok(_)=>{},
            Err(e)=>{if interval.is_none(){return Err(e);} eprintln!("sample failed: {e}");}
        }
        match interval {Some(s)=>tokio::time::sleep(Duration::from_secs(s)).await,None=>break}
    }
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test] fn abi_selector() {assert_eq!(calldata("token0()",&[]),"0x0dfe1681");}
    #[test] fn concurrency_bounds(){assert_eq!(concurrency_limit("4").unwrap(),4);assert!(concurrency_limit("0").is_err());assert!(concurrency_limit("17").is_err());}
    #[test] fn token_config(){assert_eq!(quote_tokens(&format!("{WETH},{WETH}")).unwrap(),vec![WETH.to_owned()]);assert!(quote_tokens(USDC).is_err());assert!(quote_tokens("invalid").is_err());assert!(quote_tokens(ZERO).is_err());}
    #[test] fn invalid_word() {assert!(number("0x",0).is_err());}
}
