use anyhow::{anyhow, bail, ensure, Context, Result};
use arbitrage_lab::{net, v2_out};
use reqwest::Client;
use futures_util::{stream, StreamExt, TryStreamExt};
use ethabi::{ParamType, Token};
use std::str::FromStr;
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
const MULTICALL: &str = "0xca11bde05977b3631167028862be2a173976ca11";
// Official Base mainnet deployments: developers.uniswap.org/docs/protocols/v3/deployments/v3-base-deployments
const UNI_V3_FACTORY:&str="0x33128a8fc17869897dce68ed026d694621f6fdfd";
const UNI_V3_QUOTER:&str="0x3d4e44eb1374240ce5f1b871ab261cd16335b76a";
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

type ReadCall = (String, String);
fn read_call(target:&str,sig:&str,args:&[String])->ReadCall {
    (target.to_owned(),calldata(sig,args))
}
fn encode_multicall(calls:&[ReadCall])->Result<String>{
    ensure!(!calls.is_empty() && calls.len()<=64,"invalid multicall size");
    let values=calls.iter().map(|(target,data)|{
        Ok::<Token,anyhow::Error>(Token::Tuple(vec![
            Token::Address(ethabi::Address::from_str(target)?),
            Token::Bool(false),
            Token::Bytes(hex::decode(data.strip_prefix("0x").context("missing calldata prefix")?)?)
        ]))
    }).collect::<Result<Vec<_>>>()?;
    let selector=Keccak256::digest(b"aggregate3((address,bool,bytes)[])");
    Ok(format!("0x{}{}",hex::encode(&selector[..4]),hex::encode(ethabi::encode(&[Token::Array(values)]))))
}
fn decode_multicall(raw:&str, expected:usize)->Result<Vec<String>>{
    let bytes=hex::decode(raw.strip_prefix("0x").context("invalid multicall hex")?)?;
    let decoded=ethabi::decode(&[ParamType::Array(Box::new(ParamType::Tuple(vec![ParamType::Bool,ParamType::Bytes])))],&bytes)?;
    let Some(Token::Array(items))=decoded.into_iter().next() else {bail!("invalid multicall response")};
    ensure!(items.len()==expected,"multicall result count mismatch");
    items.into_iter().map(|item|{
        let Token::Tuple(v)=item else {bail!("invalid multicall item")};
        match v.as_slice(){
            [Token::Bool(true),Token::Bytes(data)]=>Ok(format!("0x{}",hex::encode(data))),
            _=>bail!("multicall subcall failed")
        }
    }).collect()
}
fn retryable_rpc_error(error:&Value)->bool{
    let code=error["code"].as_i64();
    let message=error["message"].as_str().unwrap_or("").to_ascii_lowercase();
    // Do not retry contract reverts or invalid arguments, even if a provider
    // uses a generic server error code. Provider text is never logged.
    if message.contains("revert") || message.contains("invalid argument") || message.contains("invalid params"){return false;}
    matches!(code,Some(-32005)|Some(429)|Some(-32603)) ||
        ["rate limit","too many requests","temporarily unavailable","request limit exceeded","server overloaded","header not found","block not found","unknown block","block is not available","state is not available"].iter().any(|m|message.contains(*m))
}
struct Rpc { url: String, client: Client, permits: Semaphore, next_request: Mutex<AsyncInstant>, spacing: Duration, multicall: bool }
impl Rpc {
    async fn request(&self, method: &str, params: Value) -> Result<Value> {
        ensure!(matches!(method, "eth_chainId" | "eth_getBlockByNumber" | "eth_call" | "eth_getLogs"), "read-only RPC");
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
                    ensure!(v["id"]==json!(1),"RPC response ID mismatch");
                    if let Some(error)=v.get("error"){
                        let code=error["code"].as_i64().unwrap_or(0);
                        if attempt<4 && retryable_rpc_error(error){
                            let mut next=self.next_request.lock().await;
                            *next=(*next).max(AsyncInstant::now()+Duration::from_secs(2u64<<attempt));
                            eprintln!("RPC transient error: {method}, code {code}, retry {}",attempt+1);
                            continue;
                        }
                        bail!("RPC rejected {method}, code {code}");
                    }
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
    async fn call_data(&self,target:&str,block:&str,data:&str)->Result<String>{
        let v=self.request("eth_call",json!([{"to":target,"data":data},block])).await?;
        Ok(v.as_str().context("non-string call result")?.to_owned())
    }
    async fn many(&self,block:&str,calls:&[ReadCall])->Result<Vec<String>>{
        if calls.is_empty(){return Ok(Vec::new());}
        if !self.multicall{
            return stream::iter(calls.iter()).map(|(target,data)|self.call_data(target,block,data))
                .buffered(16).try_collect().await;
        }
        let mut results=Vec::with_capacity(calls.len());
        for chunk in calls.chunks(64){
            let data=encode_multicall(chunk)?;
            let raw=self.call_data(MULTICALL,block,&data).await?;
            results.extend(decode_multicall(&raw,chunk.len())?);
        }
        Ok(results)
    }
}
type Lender = (u128, Option<bool>, Option<u128>, Option<String>);
async fn lender(rpc:&Rpc,block:&str,assumed_fee:Option<u128>)->Result<Lender>{
    if let Some(fee)=assumed_fee{return Ok((fee,None,None,None));}
    let first=rpc.many(block,&[
        read_call(AAVE_PROVIDER,"getPool()",&[]),
        read_call(AAVE_PROVIDER,"getPoolDataProvider()",&[])
    ]).await?;
    let (pool,data)=(address(&first[0])?,address(&first[1])?);
    ensure!(pool!=ZERO && data!=ZERO,"missing Aave contracts");
    let args=[addr_word(USDC)];
    let second=rpc.many(block,&[
        read_call(&pool,"FLASHLOAN_PREMIUM_TOTAL()",&[]),
        read_call(&data,"getFlashLoanEnabled(address)",&args),
        read_call(&data,"getReserveTokensAddresses(address)",&args)
    ]).await?;
    let (fee,enabled,a_token)=(number(&second[0],0)?,number(&second[1],0)?,address(&second[2])?);
    ensure!(enabled<=1 && a_token!=ZERO,"invalid reserve");
    let balance=rpc.many(block,&[read_call(USDC,"balanceOf(address)",&[addr_word(&a_token)])]).await?;
    Ok((fee,Some(enabled==1),Some(number(&balance[0],0)?),Some(pool)))
}
async fn pools(rpc:&Rpc,block:&str,tokens:&[String])->Result<Vec<(String,String,String)>>{
    let mut calls=Vec::new();
    for token in tokens{
        let args=[addr_word(USDC),addr_word(token)];
        calls.push(read_call(UNI,"getPair(address,address)",&args));
        calls.push(read_call(AERO,"getPool(address,address,bool)",&[args[0].clone(),args[1].clone(),num_word(0)]));
    }
    let raw=rpc.many(block,&calls).await?;
    let mut found=Vec::new();
    for (token,pair) in tokens.iter().zip(raw.chunks_exact(2)){
        let (uni,aero)=(address(&pair[0])?,address(&pair[1])?);
        if uni==ZERO || aero==ZERO{
            eprintln!("no matching pool pair at block {block}: {token}");
            continue;
        }
        ensure!(uni!=aero,"duplicate pool");
        found.push((token.clone(),uni,aero));
    }
    Ok(found)
}
fn reserve_calls(pool:&str)->Vec<ReadCall>{
    vec![read_call(pool,"token0()",&[]),read_call(pool,"token1()",&[]),read_call(pool,"getReserves()",&[])]
}
fn parse_reserves(raw:&[String],token:&str)->Result<(u128,u128)>{
    ensure!(raw.len()==3,"invalid reserve response count");
    let (t0,t1)=(address(&raw[0])?,address(&raw[1])?);
    ensure!((t0==USDC && t1==token)||(t0==token && t1==USDC),"unexpected tokens");
    let (r0,r1)=(number(&raw[2],0)?,number(&raw[2],1)?);
    Ok(if t0==USDC{(r0,r1)}else{(r1,r0)})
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
type Market = (String,String,String,u128,u128);
const V3_TIERS:[u128;4]=[100,500,3000,10000];

fn v3_quote_call(input:&str,output:&str,amount:u128,tier:u128)->ReadCall{
    read_call(UNI_V3_QUOTER,"quoteExactInputSingle((address,address,uint256,uint24,uint160))",
        &[addr_word(input),addr_word(output),num_word(amount),num_word(tier),num_word(0)])
}
fn parse_v3_quote(raw:&str)->Result<(u128,u128)>{
    ensure!(raw.len()==258,"unexpected QuoterV2 result length");
    // sqrtPriceX96 may be wider than u128; do not decode it as an amount.
    let amount=number(raw,0)?;
    let gas=number(raw,3)?;
    ensure!(amount>0 && gas>0,"empty V3 quote");
    Ok((amount,gas))
}
async fn v3_rows(rpc:&Rpc,block:&str,markets:&[Market],base_rows:&[Value],enable_cross:bool)->Result<Vec<Value>>{
    let mut discovery=Vec::new();
    for (token,_,_,_,_) in markets{
        for tier in V3_TIERS{
            discovery.push(read_call(UNI_V3_FACTORY,"getPool(address,address,uint24)",&[addr_word(USDC),addr_word(token),num_word(tier)]));
        }
    }
    let raw=rpc.many(block,&discovery).await?;
    let mut out=Vec::new();
    let mut missing=0;let mut inactive=0;let mut quote_failures=0;
    let mut found=Vec::new();
    let mut metadata=Vec::new();
    for (idx,market) in markets.iter().enumerate(){
        let (_,uni,_,_,_)=market;
        for (j,tier) in V3_TIERS.iter().copied().enumerate(){
            let pool=address(&raw[idx*V3_TIERS.len()+j])?;
            if pool==ZERO{missing+=1;continue;}
            ensure!(pool!=*uni,"duplicate V2/V3 pool");
            metadata.extend([
                read_call(&pool,"token0()",&[]),read_call(&pool,"token1()",&[]),
                read_call(&pool,"fee()",&[]),read_call(&pool,"liquidity()",&[])
            ]);
            found.push((idx,tier,pool));
        }
    }
    let discovered=found.len();
    let info=rpc.many(block,&metadata).await?;
    let mut jobs=Vec::new();
    for ((idx,tier,pool),fields) in found.into_iter().zip(info.chunks_exact(4)){
        let (token,_,_,ru,rw)=&markets[idx];
        let (a,b)=(address(&fields[0])?,address(&fields[1])?);
        ensure!((a==USDC && b==*token)||(a==*token && b==USDC),"unexpected V3 pool tokens");
        ensure!(number(&fields[2],0)?==tier,"unexpected V3 pool fee");
        if number(&fields[3],0)?==0{inactive+=1;continue;}
        for base in base_rows.iter().filter(|r|r["quote_token"]==json!(token) && r["route"]==json!("uni-aero")){
            let amount:u128=base["amount_micro_usdc"].as_str().context("missing amount")?.parse()?;
            let fee:u128=base["loan_fee_bps"].as_str().context("missing premium")?.parse()?;
            let cost:u128=base["assumed_other_cost_micro_usdc"].as_str().context("missing costs")?.parse()?;
            let uni_first=v2_out(amount,*ru,*rw)?;
            if uni_first==0{quote_failures+=1;continue;}
            jobs.push((base.clone(),pool.clone(),tier,amount,fee,cost,*ru,*rw,
                v3_quote_call(USDC,token,amount,tier),v3_quote_call(token,USDC,uni_first,tier)));
        }
    }
    // Quoter calls can be computationally expensive. Limit each aggregate to eight
    // calls, and isolate failures instead of discarding other valid quotes.
    let mut cross_jobs=Vec::new();
    for batch in jobs.chunks(4){
        let calls:Vec<_>=batch.iter().flat_map(|job|[job.8.clone(),job.9.clone()]).collect();
        let results=match rpc.many(block,&calls).await{
            Ok(values)=>values.into_iter().map(Some).collect::<Vec<_>>(),
            Err(e)=>{
                eprintln!("V3 quote batch failed {block}: {e}; batch excluded");
                vec![None;calls.len()]
            }
        };
        for (job,pair) in batch.iter().zip(results.chunks_exact(2)){
            let (base,pool,tier,amount,fee,cost,ru,rw,_,_)=job;
            let parsed=(||->Result<_>{
                let (mid,gas_first)=parse_v3_quote(pair[0].as_deref().context("missing first quote")?)?;
                let v3_first=v2_out(mid,*rw,*ru)?;
                let (v2_first,gas_second)=parse_v3_quote(pair[1].as_deref().context("missing second quote")?)?;
                Ok((v3_first,gas_first,v2_first,gas_second,mid))
            })();
            let (v3_first,gas_first,v2_first,gas_second,mid)=match parsed{Ok(v)=>v,Err(e)=>{quote_failures+=1;eprintln!("V3 invalid quote group {block} {pool} {tier}: {e}");continue;}};
            if enable_cross{
                let token=base["quote_token"].as_str().context("missing token")?;
                let aero=base["aero_pool"].as_str().context("missing Aerodrome pool")?;
                ensure!(aero!=pool,"duplicate V3/Aerodrome pool");
                let aero_mid:u128=base["aero_first_out_raw"].as_str().context("missing Aerodrome first leg")?.parse()?;
                if aero_mid>0 && mid>0{
                    cross_jobs.push((base.clone(),pool.clone(),*tier,*amount,*fee,*cost,gas_first,
                        read_call(aero,"getAmountOut(uint256,address)",&[num_word(mid),addr_word(token)]),
                        v3_quote_call(token,USDC,aero_mid,*tier)));
                }
            }
            for (route,returned,gas) in [("univ3-univ2",v3_first,gas_first),("univ2-univ3",v2_first,gas_second)]{
                let estimate=net(*amount,returned,*fee,*cost)?;
                let mut row=base.clone();
                row.as_object_mut().context("invalid base row")?.remove("aero_pool");
                row["route"]=json!(route);
                row["kind"]=json!("v3_quote_only_not_execution");
                row["uni_v3_pool"]=json!(pool);
                row["v3_fee_hundredths_bps"]=json!(tier);
                row["v3_quoter_gas_units"]=json!(gas.to_string());
                row["returned_micro_usdc"]=json!(returned.to_string());
                row["modeled_net_micro_usdc"]=json!(estimate.to_string());
                row["positive_estimate"]=json!(estimate>0);
                row["execution_verified"]=json!(false);
                out.push(row);
            }
        }
    }
    let mut cross_rows=0;
    let mut cross_failed_groups=0;
    for batch in cross_jobs.chunks(4){
        let calls:Vec<_>=batch.iter().flat_map(|job|[job.7.clone(),job.8.clone()]).collect();
        let results=match rpc.many(block,&calls).await{
            Ok(values)=>values,
            Err(e)=>{cross_failed_groups+=batch.len();eprintln!("V3/Aerodrome batch excluded {block}: {e}");continue;}
        };
        for (job,pair) in batch.iter().zip(results.chunks_exact(2)){
            let (base,pool,tier,amount,fee,cost,gas_first,_,_)=job;
            let parsed=(||->Result<_>{Ok((number(&pair[0],0)?,parse_v3_quote(&pair[1])?))})();
            let (v3_first,(aero_first,gas_second))=match parsed{Ok(v)=>v,Err(e)=>{cross_failed_groups+=1;eprintln!("V3/Aerodrome quote excluded {block}: {e}");continue;}};
            for (route,returned,gas) in [("univ3-aero",v3_first,*gas_first),("aero-univ3",aero_first,gas_second)]{
                let estimate=net(*amount,returned,*fee,*cost)?;
                let mut row=base.clone();
                row.as_object_mut().context("invalid base row")?.remove("uni_pool");
                row["route"]=json!(route);
                row["kind"]=json!("v3_aero_quote_only_not_execution");
                row["uni_v3_pool"]=json!(pool);
                row["v3_fee_hundredths_bps"]=json!(tier);
                row["v3_quoter_gas_units"]=json!(gas.to_string());
                row["returned_micro_usdc"]=json!(returned.to_string());
                row["modeled_net_micro_usdc"]=json!(estimate.to_string());
                row["positive_estimate"]=json!(estimate>0);
                row["execution_verified"]=json!(false);
                out.push(row);cross_rows+=1;
            }
        }
    }
    if enable_cross{eprintln!("V3_AERO_COVERAGE {}",json!({"block":block,"quote_rows":cross_rows,"failed_groups":cross_failed_groups}));}
    eprintln!("V3_COVERAGE {}",json!({"block":block,"discovered_pools":discovered,"missing_pools":missing,"inactive_pools":inactive,"failed_quote_groups":quote_failures,"quote_rows":out.len()-cross_rows}));
    Ok(out)
}

// Experimental stable-pool paths. Use the pool's native quote function
// rather than applying a constant-product formula to a stable invariant.
async fn stable_rows(rpc:&Rpc,block:&str,markets:&[Market],base_rows:&[Value])->Result<Vec<Value>>{
    let discovery:Vec<_>=markets.iter().map(|(token,_,_,_,_)|
        read_call(AERO,"getPool(address,address,bool)",&[addr_word(USDC),addr_word(token),num_word(1)])).collect();
    let raw=rpc.many(block,&discovery).await?;
    let mut found=Vec::new();let mut metadata=Vec::new();
    for (i,pool) in raw.iter().enumerate(){
        let pool=address(pool)?;
        if pool==ZERO{continue;}
        ensure!(pool!=markets[i].1 && pool!=markets[i].2,"duplicate stable pool");
        metadata.extend(reserve_calls(&pool));metadata.push(read_call(&pool,"stable()",&[]));
        found.push((i,pool));
    }
    let raw=rpc.many(block,&metadata).await?;
    let mut jobs=Vec::new();let mut inactive=0;let mut failed=0;let mut out=Vec::new();
    let discovered=found.len();
    for ((i,pool),fields) in found.into_iter().zip(raw.chunks_exact(4)){
        let (token,_,volatile,ru,rw)=&markets[i];
        let (r0,r1)=parse_reserves(&fields[..3],token)?;
        ensure!(number(&fields[3],0)?==1,"unexpected stable flag");
        if r0==0||r1==0{inactive+=1;continue;}
        for base in base_rows.iter().filter(|r|r["quote_token"]==json!(token) && r["route"]==json!("uni-aero")){
            let amount:u128=base["amount_micro_usdc"].as_str().context("missing amount")?.parse()?;
            let first=v2_out(amount,*ru,*rw)?;
            let volatile_first:u128=base["aero_first_out_raw"].as_str().context("missing volatile quote")?.parse()?;
            if first==0||volatile_first==0{failed+=1;continue;}
            jobs.push((base.clone(),pool.clone(),volatile.clone(),token.clone(),*ru,*rw,
                read_call(&pool,"getAmountOut(uint256,address)",&[num_word(amount),addr_word(USDC)]),
                read_call(&pool,"getAmountOut(uint256,address)",&[num_word(first),addr_word(token)]),
                read_call(&pool,"getAmountOut(uint256,address)",&[num_word(volatile_first),addr_word(token)])));
        }
    }
    for batch in jobs.chunks(4){
        let calls:Vec<_>=batch.iter().flat_map(|j|[j.6.clone(),j.7.clone(),j.8.clone()]).collect();
        let raw=match rpc.many(block,&calls).await{Ok(v)=>v,Err(e)=>{failed+=batch.len();eprintln!("stable quote batch excluded: {e}");continue;}};
        for (job,values) in batch.iter().zip(raw.chunks_exact(3)){
            let (base,pool,volatile,token,ru,rw,_,_,_)=job;
            let parsed=(||->Result<_>{Ok((number(&values[0],0)?,number(&values[1],0)?,number(&values[2],0)?))})();
            let (stable_first,uni_stable,volatile_stable)=match parsed{Ok(v)=>v,Err(_)=>{failed+=1;continue;}};
            if stable_first==0{failed+=1;continue;}
            let last=match rpc.many(block,&[read_call(volatile,"getAmountOut(uint256,address)",&[num_word(stable_first),addr_word(token)])]).await{
                Ok(v)=>match number(&v[0],0){Ok(n)=>n,Err(_)=>{failed+=1;continue;}},
                Err(e)=>{failed+=1;eprintln!("stable/volatile quote excluded: {e}");continue;}
            };
            let stable_uni=v2_out(stable_first,*rw,*ru)?;
            let amount:u128=base["amount_micro_usdc"].as_str().context("missing amount")?.parse()?;
            let fee:u128=base["loan_fee_bps"].as_str().context("missing premium")?.parse()?;
            let cost:u128=base["assumed_other_cost_micro_usdc"].as_str().context("missing costs")?.parse()?;
            for (route,returned,is_uni) in [("uni-stable",uni_stable,true),("stable-uni",stable_uni,true),
                ("volatile-stable",volatile_stable,false),("stable-volatile",last,false)]{
                let estimate=net(amount,returned,fee,cost)?;
                let mut row=base.clone();
                row.as_object_mut().context("invalid base row")?.remove(if is_uni{"aero_pool"}else{"uni_pool"});
                row["stable_pool"]=json!(pool);row["route"]=json!(route);
                row["kind"]=json!("stable_quote_only_not_execution");
                row["returned_micro_usdc"]=json!(returned.to_string());
                row["modeled_net_micro_usdc"]=json!(estimate.to_string());row["positive_estimate"]=json!(estimate>0);
                out.push(row);
            }
        }
    }
    eprintln!("STABLE_COVERAGE {}",json!({"block":block,"discovered_pools":discovered,"inactive_pools":inactive,"failed_groups":failed,"quote_rows":out.len()}));
    Ok(out)
}

// Each Quoter is paired with its own factory; verify this relationship on chain.
// Sources: https://github.com/aerodrome-finance/slipstream (deployments, IQuoterV2).
const SLIPSTREAM_QUOTERS:[&str;3]=[
    "0x254cf9e1e6e233aa1ac962cb9b05b2cfeaae15b0",
    "0x3d4c22254f86f64b7ec90ab8f7aec1fbfd271c6c",
    "0x514c8b5f54112481e28028f1166bd78501089259"
];
fn slipstream_quote_call(quoter:&str,input:&str,output:&str,amount:u128,spacing:u128)->ReadCall{
    read_call(quoter,"quoteExactInputSingle((address,address,uint256,int24,uint160))",
        &[addr_word(input),addr_word(output),num_word(amount),num_word(spacing),num_word(0)])
}
async fn slipstream_rows(rpc:&Rpc,block:&str,hash:&str,markets:&[Market],base_rows:&[Value],enable_cross:bool)->Result<Vec<Value>>{
    let tokens:Vec<_>=markets.iter().map(|m|m.0.clone()).collect();
    let inventory=slipstream_inventory_at(rpc,&tokens,block,hash).await?;
    let calls:Vec<_>=SLIPSTREAM_QUOTERS.iter().map(|q|read_call(q,"factory()",&[])).collect();
    let raw=rpc.many(block,&calls).await?;
    ensure!(raw.len()==SLIPSTREAM_FACTORIES.len(),"quoter factory count mismatch");
    for (factory,raw) in SLIPSTREAM_FACTORIES.iter().zip(raw.iter()){
        ensure!(address(raw)?==*factory,"Slipstream quoter factory mismatch");
    }
    let mut jobs=Vec::new();let mut considered=0;let mut failed=0;
    for pool in inventory["pools"].as_array().context("missing Slipstream pools")?{
        if pool["balance_screen_1000_usdc"]!=json!(true){continue;}
        let token=pool["quote_token"].as_str().context("missing token")?;
        let pool_address=pool["pool"].as_str().context("missing pool")?;
        let factory=pool["deployed_factory"].as_str().context("missing deployment factory")?;
        let generation=SLIPSTREAM_FACTORIES.iter().position(|f|*f==factory).context("unknown deployment factory")?;
        let quoter=SLIPSTREAM_QUOTERS[generation];
        let spacing:u128=pool["tick_spacing"].as_str().context("missing spacing")?.parse()?;
        let (_,uni,_,ru,rw)=markets.iter().find(|m|m.0==token).context("missing matched market")?;
        ensure!(uni!=pool_address,"duplicate V2 and Slipstream pool");
        considered+=1;
        for base in base_rows.iter().filter(|r|r["quote_token"]==json!(token) && r["route"]==json!("uni-aero")){
            let amount:u128=base["amount_micro_usdc"].as_str().context("missing amount")?.parse()?;
            let first=v2_out(amount,*ru,*rw)?;
            if first==0{failed+=1;continue;}
            jobs.push((base.clone(),pool_address.to_owned(),factory.to_owned(),quoter,spacing,*ru,*rw,
                slipstream_quote_call(quoter,USDC,token,amount,spacing),
                slipstream_quote_call(quoter,token,USDC,first,spacing)));
        }
    }
    let mut out=Vec::new();let mut cross_jobs=Vec::new();
    for batch in jobs.chunks(4){
        let calls:Vec<_>=batch.iter().flat_map(|j|[j.7.clone(),j.8.clone()]).collect();
        let raw=match rpc.many(block,&calls).await{
            Ok(v)=>v,Err(e)=>{failed+=batch.len();eprintln!("Slipstream quote batch excluded: {e}");continue;}
        };
        for (job,pair) in batch.iter().zip(raw.chunks_exact(2)){
            let (base,pool,factory,quoter,spacing,ru,rw,_,_)=job;
            let parsed=(||->Result<_>{
                let (mid,gas_first)=parse_v3_quote(&pair[0])?;
                let (returned,gas_second)=parse_v3_quote(&pair[1])?;
                Ok((v2_out(mid,*rw,*ru)?,gas_first,returned,gas_second,mid))
            })();
            let (slip_uni,gas_first,uni_slip,gas_second,mid)=match parsed{Ok(v)=>v,Err(e)=>{failed+=1;eprintln!("Slipstream quote excluded: {e}");continue;}};
            let amount:u128=base["amount_micro_usdc"].as_str().context("missing amount")?.parse()?;
            let fee:u128=base["loan_fee_bps"].as_str().context("missing premium")?.parse()?;
            let cost:u128=base["assumed_other_cost_micro_usdc"].as_str().context("missing costs")?.parse()?;
            if enable_cross{
                let aero=base["aero_pool"].as_str().context("missing Aerodrome pool")?;
                let token=base["quote_token"].as_str().context("missing token")?;
                ensure!(aero!=pool,"duplicate Slipstream and volatile pool");
                let aero_mid:u128=base["aero_first_out_raw"].as_str().context("missing first leg")?.parse()?;
                if aero_mid>0 && mid>0{
                    cross_jobs.push((base.clone(),pool.clone(),factory.clone(),*quoter,*spacing,gas_first,
                        read_call(aero,"getAmountOut(uint256,address)",&[num_word(mid),addr_word(token)]),
                        slipstream_quote_call(quoter,token,USDC,aero_mid,*spacing)));
                }
            }
            for (route,returned,gas) in [("slipstream-uni",slip_uni,gas_first),("uni-slipstream",uni_slip,gas_second)]{
                let estimate=net(amount,returned,fee,cost)?;
                let mut row=base.clone();row.as_object_mut().context("invalid base row")?.remove("aero_pool");
                row["kind"]=json!("slipstream_quote_only_not_execution");row["route"]=json!(route);
                row["slipstream_pool"]=json!(pool);row["slipstream_factory"]=json!(factory);
                row["slipstream_quoter"]=json!(quoter);row["slipstream_tick_spacing"]=json!(spacing.to_string());
                row["slipstream_quoter_gas_units"]=json!(gas.to_string());
                row["returned_micro_usdc"]=json!(returned.to_string());row["modeled_net_micro_usdc"]=json!(estimate.to_string());
                row["positive_estimate"]=json!(estimate>0);out.push(row);
            }
        }
    }
    let base_count=out.len();
    let mut cross_failed=0;
    for batch in cross_jobs.chunks(4){
        let calls:Vec<_>=batch.iter().flat_map(|j|[j.6.clone(),j.7.clone()]).collect();
        let raw=match rpc.many(block,&calls).await{
            Ok(v)=>v,Err(e)=>{cross_failed+=batch.len();eprintln!("Slipstream/volatile batch excluded: {e}");continue;}
        };
        for (job,pair) in batch.iter().zip(raw.chunks_exact(2)){
            let (base,pool,factory,quoter,spacing,gas_first,_,_)=job;
            let parsed=(||->Result<_>{Ok((number(&pair[0],0)?,parse_v3_quote(&pair[1])?))})();
            let (slip_aero,(aero_slip,gas_second))=match parsed{Ok(v)=>v,Err(e)=>{cross_failed+=1;eprintln!("Slipstream/volatile quote excluded: {e}");continue;}};
            let amount:u128=base["amount_micro_usdc"].as_str().context("missing amount")?.parse()?;
            let fee:u128=base["loan_fee_bps"].as_str().context("missing premium")?.parse()?;
            let cost:u128=base["assumed_other_cost_micro_usdc"].as_str().context("missing costs")?.parse()?;
            for (route,returned,gas) in [("slipstream-aero",slip_aero,*gas_first),("aero-slipstream",aero_slip,gas_second)]{
                let estimate=net(amount,returned,fee,cost)?;
                let mut row=base.clone();row.as_object_mut().context("invalid base row")?.remove("uni_pool");
                row["kind"]=json!("slipstream_aero_quote_only_not_execution");row["route"]=json!(route);
                row["slipstream_pool"]=json!(pool);row["slipstream_factory"]=json!(factory);
                row["slipstream_quoter"]=json!(quoter);row["slipstream_tick_spacing"]=json!(spacing.to_string());
                row["slipstream_quoter_gas_units"]=json!(gas.to_string());
                row["returned_micro_usdc"]=json!(returned.to_string());row["modeled_net_micro_usdc"]=json!(estimate.to_string());
                row["positive_estimate"]=json!(estimate>0);out.push(row);
            }
        }
    }
    if enable_cross{eprintln!("SLIPSTREAM_AERO_COVERAGE {}",json!({"block":block,"quote_rows":out.len()-base_count,"failed_groups":cross_failed}));}
    eprintln!("SLIPSTREAM_COVERAGE {}",json!({"block":block,"screened_pools":considered,"failed_groups":failed,"quote_rows":base_count}));
    Ok(out)
}

async fn snapshot(rpc:&Rpc,assumed_fee:Option<u128>,cost:u128,previous:&str,tokens:&[String],block_selector:&str,enable_v3:bool,enable_cross:bool,head_lag:u64,enable_stable:bool,enable_slipstream:bool,enable_slipstream_cross:bool)->Result<Vec<Value>>{
    let start=Instant::now();
    ensure!(rpc.request("eth_chainId",json!([])).await?==json!("0x2105"),"expected Base mainnet");
    let head=rpc.request("eth_getBlockByNumber",json!([block_selector,false])).await?;
    let head_height=quantity(head["number"].as_str().context("missing head height")?)?;
    let b=if block_selector=="latest" && head_lag>0{
        let selected=lagged_height(head_height,head_lag)?;
        rpc.request("eth_getBlockByNumber",json!([format!("0x{selected:x}"),false])).await?
    }else{head};
    let selected_height=quantity(b["number"].as_str().context("missing selected height")?)?;
    ensure!(selected_height==lagged_height(head_height,head_lag)?,"RPC returned wrong block height");
    let block=b["number"].as_str().context("missing height")?;
    let hash=b["hash"].as_str().context("missing hash")?;
    let timestamp=b["timestamp"].as_str().context("missing block timestamp")?;
    if hash==previous{return Ok(Vec::new());}
    let ((fee,lender_enabled,lender_balance,lender_pool),found)=tokio::try_join!(
        lender(rpc,block,assumed_fee),pools(rpc,block,tokens)
    )?;
    ensure!(fee<=10000,"invalid loan premium");
    let calls:Vec<_>=found.iter().flat_map(|(_,uni,aero)|{
        let mut v=reserve_calls(uni);v.extend(reserve_calls(aero));v
    }).collect();
    let raw=rpc.many(block,&calls).await?;
    let mut markets=Vec::new();
    for ((token,uni,aero),r) in found.into_iter().zip(raw.chunks_exact(6)){
        let (ru,rw)=parse_reserves(&r[..3],&token)?;
        let (au,aw)=parse_reserves(&r[3..],&token)?;
        if [ru,rw,au,aw].contains(&0){
            eprintln!("empty pool pair at block {block}: {token}");
            continue;
        }
        markets.push((token,uni,aero,ru,rw));
    }
    let mut jobs=Vec::new();
    let mut quote_calls=Vec::new();
    for (i,(token,_,aero,ru,rw)) in markets.iter().enumerate(){
        for size in [100u128,500,1000,5000,10000]{
            let amount=size*1_000_000;
            let uni_first=v2_out(amount,*ru,*rw)?;
            let index=quote_calls.len();
            quote_calls.push(read_call(aero,"getAmountOut(uint256,address)",&[num_word(amount),addr_word(USDC)]));
            let second=if uni_first==0{None}else{
                quote_calls.push(read_call(aero,"getAmountOut(uint256,address)",&[num_word(uni_first),addr_word(token)]));
                Some(index+1)
            };
            jobs.push((i,amount,index,second));
        }
    }
    let quotes=rpc.many(block,&quote_calls).await?;
    let mut rows=Vec::new();
    for (i,amount,first,second) in jobs{
        let (token,uni,aero,ru,rw)=&markets[i];
        let aero_first=number(&quotes[first],0)?;
        let uni_aero=match second{Some(index)=>number(&quotes[index],0)?,None=>0};
        let aero_uni=if aero_first==0{0}else{v2_out(aero_first,*rw,*ru)?};
        for (route,returned) in [("uni-aero",uni_aero),("aero-uni",aero_uni)]{
            let estimate=net(amount,returned,fee,cost)?;
            rows.push(json!({"chain_id":8453,"block":block,"block_hash":hash,"block_timestamp":timestamp,"route":route,
                "uni_pool":uni,"aero_pool":aero,"quote_token":token,"amount_micro_usdc":amount.to_string(),"aero_first_out_raw":aero_first.to_string(),
                "returned_micro_usdc":returned.to_string(),"loan_fee_bps":fee.to_string(),"loan_fee_source":if assumed_fee.is_some(){"assumed"}else{"aave_onchain"},
                "aave_pool":lender_pool,"aave_flash_enabled":lender_enabled,
                "aave_reserve_token_balance_micro_usdc":lender_balance.map(|v|v.to_string()),
                "passes_basic_lender_screen":lender_enabled.zip(lender_balance).map(|(e,b)|e && b>=amount),
                "assumed_other_cost_micro_usdc":cost.to_string(),"modeled_net_micro_usdc":estimate.to_string(),
                "positive_estimate":estimate>0,"execution_verified":false,"kind":"quote_only_not_execution"}));
        }
    }
    ensure!(!rows.is_empty(),"no matching configured pools");
    if enable_v3{
        let v3=v3_rows(rpc,block,&markets,&rows,enable_cross).await?;
        rows.extend(v3);
    }
    if enable_stable{
        let stable=stable_rows(rpc,block,&markets,&rows).await?;
        rows.extend(stable);
    }
    if enable_slipstream{
        let slip=slipstream_rows(rpc,block,hash,&markets,&rows,enable_slipstream_cross).await?;
        rows.extend(slip);
    }
    let check=rpc.request("eth_getBlockByNumber",json!([block,false])).await?;
    ensure!(check["hash"]==json!(hash),"block changed during sampling");
    let latency=start.elapsed().as_millis().to_string();
    for row in &mut rows{
        row["sample_latency_ms"]=json!(latency);
        row["read_mode"]=json!(if rpc.multicall{"multicall"}else{"direct"});
        row["configured_head_lag_blocks"]=json!(head_lag);
    }
    Ok(rows)
}
// Inventory is deliberately separate from quote selection: unknown tokens are
// recorded as candidates only. It never calls token methods or executes swaps.
const POOL_CREATED:&str="PoolCreated(address,address,uint24,int24,address)";
fn lagged_height(head:u64,lag:u64)->Result<u64>{
    ensure!(lag<=100,"head lag exceeds 100 blocks");
    head.checked_sub(lag).context("head lower than configured lag")
}
fn quantity(raw:&str)->Result<u64>{
    let value=raw.strip_prefix("0x").context("missing quantity prefix")?;
    ensure!(!value.is_empty(),"empty quantity");
    Ok(u64::from_str_radix(value,16)?)
}
fn parse_pool_created(log:&Value,signature:&str,from:u64,to:u64)->Result<Value>{
    ensure!(log["address"].as_str().map(|s|s.eq_ignore_ascii_case(UNI_V3_FACTORY))==Some(true),"unexpected event emitter");
    ensure!(log["removed"]==json!(false),"removed or unconfirmed log");
    let topics=log["topics"].as_array().context("missing event topics")?;
    ensure!(topics.len()==4 && topics[0].as_str()==Some(signature),"wrong event signature");
    let token0=address(topics[1].as_str().context("missing token0")?)?;
    let token1=address(topics[2].as_str().context("missing token1")?)?;
    ensure!(token0<token1 && (token0==USDC || token1==USDC),"invalid or non-USDC pair");
    let tier=number(topics[3].as_str().context("missing fee")?,0)?;
    ensure!(tier<1_000_000,"invalid pool fee");
    let data=log["data"].as_str().context("missing event data")?;
    ensure!(data.len()==130,"incorrect event data length");
    let spacing=number(data,0)?;
    ensure!(spacing>0 && spacing<=8_388_607,"invalid tick spacing");
    let pool=address(&format!("0x{}",word(data,1)?))?;
    ensure!(pool!=ZERO,"zero pool");
    let block=quantity(log["blockNumber"].as_str().context("missing event height")?)?;
    ensure!((from..=to).contains(&block),"event outside requested interval");
    let hash=log["blockHash"].as_str().context("missing block hash")?;
    ensure!(hash.len()==66 && hash.starts_with("0x") && hash[2..].bytes().all(|b|b.is_ascii_hexdigit()),"invalid event block hash");
    Ok(json!({"pool":pool,"token0":token0,"token1":token1,"fee_hundredths_bps":tier.to_string(),
        "tick_spacing":spacing.to_string(),"created_block":block,"created_block_hash":hash,
        "inventory_only":true,"approved_for_quotes":false}))
}
async fn inventory(rpc:&Rpc,lookback:u64)->Result<Value>{
    use std::collections::{BTreeMap,BTreeSet};
    ensure!((1..=10_000).contains(&lookback),"inventory lookback must be 1..10000 blocks");
    ensure!(rpc.request("eth_chainId",json!([])).await?==json!("0x2105"),"expected Base mainnet");
    let head=rpc.request("eth_getBlockByNumber",json!(["latest",false])).await?;
    let height=quantity(head["number"].as_str().context("missing head")?)?;
    let end=height.checked_sub(100).context("head too low")?;
    let begin=end.checked_add(1).and_then(|v|v.checked_sub(lookback)).context("invalid lookback")?;
    let end_tag=format!("0x{end:x}");
    let anchor=rpc.request("eth_getBlockByNumber",json!([end_tag,false])).await?;
    let hash=anchor["hash"].as_str().context("missing range anchor")?;
    let sig=format!("0x{}",hex::encode(Keccak256::digest(POOL_CREATED.as_bytes())));
    let usdc=format!("0x{}",addr_word(USDC));
    let mut pools=BTreeMap::new();
    let mut cursor=begin;
    while cursor<=end{
        let last=end.min(cursor+499);
        for topics in [json!([sig,usdc]),json!([sig,null,usdc])]{
            let filter=json!({"address":UNI_V3_FACTORY,"fromBlock":format!("0x{cursor:x}"),"toBlock":format!("0x{last:x}"),"topics":topics});
            let result=rpc.request("eth_getLogs",json!([filter])).await?;
            for log in result.as_array().context("invalid log response")?{
                let row=parse_pool_created(log,&sig,cursor,last)?;
                let pool=row["pool"].as_str().context("missing pool")?.to_owned();
                if let Some(old)=pools.insert(pool,row.clone()){ensure!(old==row,"conflicting pool creation logs");}
                ensure!(pools.len()<=10_000,"inventory result limit exceeded");
            }
        }
        cursor=last+1;
    }
    let rows:Vec<_>=pools.into_values().collect();
    let calls=rows.iter().map(|r|->Result<ReadCall>{
        let a=r["token0"].as_str().context("missing token0")?;
        let b=r["token1"].as_str().context("missing token1")?;
        let fee:u128=r["fee_hundredths_bps"].as_str().context("missing fee")?.parse()?;
        Ok(read_call(UNI_V3_FACTORY,"getPool(address,address,uint24)",&[addr_word(a),addr_word(b),num_word(fee)]))
    }).collect::<Result<Vec<_>>>()?;
    let verified=rpc.many(&end_tag,&calls).await?;
    for (r,raw) in rows.iter().zip(verified.iter()){
        ensure!(address(raw)?==r["pool"].as_str().context("missing pool")?,"factory mapping disagrees with event");
    }
    let check=rpc.request("eth_getBlockByNumber",json!([end_tag,false])).await?;
    ensure!(check["hash"]==json!(hash),"inventory anchor changed");
    let tokens:BTreeSet<_>=rows.iter().map(|r|if r["token0"]==json!(USDC){r["token1"].as_str().unwrap()}else{r["token0"].as_str().unwrap()}).collect();
    Ok(json!({"chain_id":8453,"from_block":begin,"to_block":end,"anchor_hash":hash,"head_delay_blocks":100,
        "created_usdc_pools":rows.len(),"distinct_candidate_tokens":tokens.len(),"factory_mapping_verified":true,
        "inventory_only":true,"execution_verified":false,"actual_trades":0,"pools":rows,
        "note":"Only pool creations within the scanned interval, not all existing pools. No liquidity, token safety, profitability or finality is established."}))
}
// Inspect existing pools regardless of when they were created.
async fn configured_inventory(rpc:&Rpc,tokens:&[String])->Result<Value>{
    use std::collections::BTreeSet;
    ensure!(rpc.request("eth_chainId",json!([])).await?==json!("0x2105"),"expected Base mainnet");
    let head=rpc.request("eth_getBlockByNumber",json!(["latest",false])).await?;
    let height=quantity(head["number"].as_str().context("missing head")?)?;
    let block=format!("0x{:x}",height.checked_sub(100).context("head too low")?);
    let anchor=rpc.request("eth_getBlockByNumber",json!([block,false])).await?;
    let hash=anchor["hash"].as_str().context("missing block hash")?;
    let mut discovery=Vec::new();let mut specs=Vec::new();
    for token in tokens{
        let args=[addr_word(USDC),addr_word(token)];
        discovery.push(read_call(UNI,"getPair(address,address)",&args));
        specs.push((token.clone(),"uniswap_v2",None));
        for stable in [false,true]{
            discovery.push(read_call(AERO,"getPool(address,address,bool)",&[args[0].clone(),args[1].clone(),num_word(stable as u128)]));
            specs.push((token.clone(),if stable{"aerodrome_stable"}else{"aerodrome_volatile"},None));
        }
        for tier in V3_TIERS{
            discovery.push(read_call(UNI_V3_FACTORY,"getPool(address,address,uint24)",&[args[0].clone(),args[1].clone(),num_word(tier)]));
            specs.push((token.clone(),"uniswap_v3",Some(tier)));
        }
    }
    let results=rpc.many(&block,&discovery).await?;
    let mut seen=BTreeSet::new();let mut found=Vec::new();let mut metadata=Vec::new();
    for ((token,venue,tier),raw) in specs.into_iter().zip(results.iter()){
        let pool=address(raw)?;
        if pool==ZERO{continue;}
        ensure!(seen.insert(pool.clone()),"duplicate factory pool");
        metadata.extend([read_call(&pool,"token0()",&[]),read_call(&pool,"token1()",&[])]);
        if venue=="uniswap_v3"{
            metadata.extend([read_call(&pool,"fee()",&[]),read_call(&pool,"liquidity()",&[])]);
        }else{
            metadata.push(read_call(&pool,"getReserves()",&[]));
            if venue.starts_with("aerodrome"){metadata.push(read_call(&pool,"stable()",&[]));}
        }
        found.push((token,venue,tier,pool));
    }
    let raw=rpc.many(&block,&metadata).await?;
    let mut cursor=0;let mut rows=Vec::new();
    for (token,venue,tier,pool) in found{
        let a=address(&raw[cursor])?;let b=address(&raw[cursor+1])?;
        ensure!((a==USDC && b==token)||(b==USDC && a==token),"pool token mismatch");
        let (active,metric)=if let Some(fee)=tier{
            ensure!(number(&raw[cursor+2],0)?==fee,"pool fee mismatch");
            let liquidity=number(&raw[cursor+3],0)?;
            cursor+=4;
            (liquidity>0,json!({"active_liquidity_raw":liquidity.to_string()}))
        }else{
            let r0=number(&raw[cursor+2],0)?;let r1=number(&raw[cursor+2],1)?;
            if venue.starts_with("aerodrome"){
                let stable=number(&raw[cursor+3],0)?;
                ensure!(stable==if venue=="aerodrome_stable"{1}else{0},"pool stability mismatch");
                cursor+=4;
            }else{cursor+=3;}
            let (usdc,other)=if a==USDC{(r0,r1)}else{(r1,r0)};
            (usdc>0&&other>0,json!({"usdc_reserve_raw":usdc.to_string(),"other_reserve_raw":other.to_string()}))
        };
        rows.push(json!({"pool":pool,"venue":venue,"quote_token":token,"fee_hundredths_bps":tier.map(|n|n.to_string()),
            "nonzero_liquidity_screen":active,"liquidity":metric,"inventory_only":true,"approved_for_quotes":false}));
    }
    ensure!(cursor==raw.len(),"pool metadata count mismatch");
    let balances:Vec<_>=rows.iter().map(|r|->Result<ReadCall>{
        let pool=r["pool"].as_str().context("missing pool")?;
        Ok(read_call(USDC,"balanceOf(address)",&[addr_word(pool)]))
    }).collect::<Result<Vec<_>>>()?;
    let raw_balances=rpc.many(&block,&balances).await?;
    ensure!(raw_balances.len()==rows.len(),"USDC balance count mismatch");
    for (row,raw) in rows.iter_mut().zip(raw_balances.iter()){
        let balance=number(raw,0)?;
        row["usdc_balance_micro"]=json!(balance.to_string());
        row["balance_screen_1000_usdc"]=json!(balance>=1_000_000_000 && row["nonzero_liquidity_screen"]==json!(true));
    }
    let balance_screen=rows.iter().filter(|r|r["balance_screen_1000_usdc"]==json!(true)).count();
    let check=rpc.request("eth_getBlockByNumber",json!([block,false])).await?;
    ensure!(check["hash"]==json!(hash),"inventory anchor changed");
    let active=rows.iter().filter(|r|r["nonzero_liquidity_screen"]==json!(true)).count();
    Ok(json!({"chain_id":8453,"block":block,"block_hash":hash,"requested_tokens":tokens.len(),"factory_slots_checked":tokens.len()*7,
        "distinct_pools":rows.len(),"nonzero_liquidity_pools":active,"pools_passing_1000_usdc_balance_screen":balance_screen,"factory_mapping_verified":true,
        "inventory_only":true,"execution_verified":false,"actual_trades":0,"pools":rows,
        "note":"USDC balance is a coarse screen, not executable liquidity or TVL; V3 balances may be outside the active price range. Inventory only; no automatic quote admission."}))
}

// Official Base Slipstream factory deployments (Aerodrome upstream README).
const SLIPSTREAM_FACTORIES:[&str;3]=[
    "0x5e7bb104d84c7cb9b682aac2f3d509f5f406809a",
    "0xade65c38cd4849adba595a4323a8c7ddfe89716a",
    "0xf8f2eb4940cfe7d13603dddd87f123820fc061ef"
];
fn parse_tick_spacings(raw:&str)->Result<Vec<u128>>{
    let bytes=hex::decode(raw.strip_prefix("0x").context("invalid spacing hex")?)?;
    let decoded=ethabi::decode(&[ParamType::Array(Box::new(ParamType::Int(24)))],&bytes)?;
    let Some(Token::Array(items))=decoded.into_iter().next() else{bail!("invalid spacing array")};
    ensure!(!items.is_empty() && items.len()<=32,"invalid spacing count");
    let mut out=Vec::new();
    for item in items{
        let Token::Int(n)=item else{bail!("invalid spacing item")};
        ensure!(!n.is_zero() && n<=8_388_607u64.into(),"invalid positive tick spacing");
        let v=n.low_u64() as u128;
        ensure!(!out.contains(&v),"duplicate tick spacing");
        out.push(v);
    }
    out.sort_unstable();Ok(out)
}
async fn slipstream_inventory(rpc:&Rpc,tokens:&[String])->Result<Value>{
    ensure!(rpc.request("eth_chainId",json!([])).await?==json!("0x2105"),"expected Base mainnet");
    let head=rpc.request("eth_getBlockByNumber",json!(["latest",false])).await?;
    let height=quantity(head["number"].as_str().context("missing head")?)?;
    let block=format!("0x{:x}",height.checked_sub(100).context("head too low")?);
    let anchor=rpc.request("eth_getBlockByNumber",json!([block,false])).await?;
    let hash=anchor["hash"].as_str().context("missing block hash")?;
    slipstream_inventory_at(rpc,tokens,&block,hash).await
}
async fn slipstream_inventory_at(rpc:&Rpc,tokens:&[String],block:&str,hash:&str)->Result<Value>{
    use std::collections::{BTreeMap,BTreeSet};
    let calls:Vec<_>=SLIPSTREAM_FACTORIES.iter().map(|f|read_call(f,"tickSpacings()",&[])).collect();
    let raw=rpc.many(&block,&calls).await?;
    let mut calls=Vec::new();let mut specs=Vec::new();let mut factory_report=Vec::new();
    for (factory,raw) in SLIPSTREAM_FACTORIES.iter().zip(raw.iter()){
        let spacings=parse_tick_spacings(raw)?;
        factory_report.push(json!({"factory":factory,"tick_spacings":spacings}));
        for token in tokens{
            for &spacing in &spacings{
                calls.push(read_call(factory,"getPool(address,address,int24)",&[addr_word(USDC),addr_word(token),num_word(spacing)]));
                specs.push((*factory,token.clone(),spacing));
            }
        }
    }
    let slots=specs.len();
    let raw=rpc.many(&block,&calls).await?;
    let mut found:BTreeMap<String,(String,u128,BTreeSet<String>)>=BTreeMap::new();
    for ((factory,token,spacing),value) in specs.into_iter().zip(raw.iter()){
        let pool=address(value)?;
        if pool==ZERO{continue;}
        let entry=found.entry(pool).or_insert_with(||(token.clone(),spacing,BTreeSet::new()));
        ensure!(entry.0==token && entry.1==spacing,"conflicting factory mappings");
        entry.2.insert(factory.to_owned());
    }
    let mut metadata=Vec::new();
    for pool in found.keys(){
        metadata.extend([read_call(pool,"token0()",&[]),read_call(pool,"token1()",&[]),read_call(pool,"tickSpacing()",&[]),read_call(pool,"liquidity()",&[]),read_call(USDC,"balanceOf(address)",&[addr_word(pool)]),read_call(pool,"factory()",&[])]);
    }
    let raw=rpc.many(&block,&metadata).await?;
    let mut rows=Vec::new();
    for ((pool,(token,spacing,factories)),fields) in found.into_iter().zip(raw.chunks_exact(6)){
        let a=address(&fields[0])?;let b=address(&fields[1])?;
        ensure!((a==USDC && b==token)||(b==USDC && a==token),"Slipstream pool token mismatch");
        ensure!(number(&fields[2],0)?==spacing,"Slipstream pool spacing mismatch");
        let liquidity=number(&fields[3],0)?;
        let balance=number(&fields[4],0)?;
        let deployed_factory=address(&fields[5])?;
        ensure!(factories.contains(&deployed_factory),"pool deployment factory does not match discovered mappings");
        rows.push(json!({"pool":pool,"quote_token":token,"tick_spacing":spacing.to_string(),"factories":factories,"deployed_factory":deployed_factory,
            "active_liquidity_raw":liquidity.to_string(),"usdc_balance_micro":balance.to_string(),
            "nonzero_liquidity_screen":liquidity>0,"balance_screen_1000_usdc":liquidity>0 && balance>=1_000_000_000,
            "inventory_only":true,"approved_for_quotes":false}));
    }
    let check=rpc.request("eth_getBlockByNumber",json!([block,false])).await?;
    ensure!(check["hash"]==json!(hash),"inventory anchor changed");
    Ok(json!({"chain_id":8453,"block":block,"block_hash":hash,"requested_tokens":tokens.len(),"factory_slots_checked":slots,
        "factories":factory_report,"distinct_pools":rows.len(),"nonzero_liquidity_pools":rows.iter().filter(|r|r["nonzero_liquidity_screen"]==json!(true)).count(),
        "pools_passing_1000_usdc_balance_screen":rows.iter().filter(|r|r["balance_screen_1000_usdc"]==json!(true)).count(),
        "factory_mapping_verified":true,"inventory_only":true,"execution_verified":false,"actual_trades":0,"pools":rows,
        "note":"Tick spacing is not a fixed fee. Balances are not executable depth. Inventory only."}))
}

// Structural triangle inventory only: no quote, execution, or admission.
fn triangle_pairs(tokens:&[String])->Result<Vec<(String,String)>>{
    ensure!((2..=4).contains(&tokens.len()),"triangle inventory requires 2..4 non-USDC tokens");
    let mut assets=tokens.to_vec();assets.push(USDC.to_owned());assets.sort();assets.dedup();
    ensure!(assets.len()==tokens.len()+1,"duplicate asset");
    let mut pairs=Vec::new();
    for i in 0..assets.len(){for j in i+1..assets.len(){pairs.push((assets[i].clone(),assets[j].clone()));}}
    Ok(pairs)
}
async fn triangle_inventory(rpc:&Rpc,tokens:&[String])->Result<Value>{
    use std::collections::{BTreeMap,BTreeSet};
    let pairs=triangle_pairs(tokens)?;
    ensure!(rpc.request("eth_chainId",json!([])).await?==json!("0x2105"),"expected Base mainnet");
    let head=rpc.request("eth_getBlockByNumber",json!(["latest",false])).await?;
    let height=quantity(head["number"].as_str().context("missing head")?)?;
    let block=format!("0x{:x}",height.checked_sub(100).context("head too low")?);
    let anchor=rpc.request("eth_getBlockByNumber",json!([block,false])).await?;
    ensure!(quantity(anchor["number"].as_str().context("missing height")?)?==height-100,"wrong block height");
    let hash=anchor["hash"].as_str().context("missing hash")?;
    let mut calls=Vec::new();let mut specs=Vec::new();
    for (a,b) in &pairs{
        let args=[addr_word(a),addr_word(b)];
        calls.push(read_call(UNI,"getPair(address,address)",&args));
        specs.push((a.clone(),b.clone(),"uniswap_v2",None));
        for stable in [false,true]{
            calls.push(read_call(AERO,"getPool(address,address,bool)",&[args[0].clone(),args[1].clone(),num_word(stable as u128)]));
            specs.push((a.clone(),b.clone(),if stable{"aerodrome_stable"}else{"aerodrome_volatile"},None));
        }
        for tier in V3_TIERS{
            calls.push(read_call(UNI_V3_FACTORY,"getPool(address,address,uint24)",&[args[0].clone(),args[1].clone(),num_word(tier)]));
            specs.push((a.clone(),b.clone(),"uniswap_v3",Some(tier)));
        }
    }
    let raw=rpc.many(&block,&calls).await?;
    ensure!(raw.len()==specs.len(),"discovery count mismatch");
    let mut seen=BTreeSet::new();let mut found=Vec::new();let mut meta=Vec::new();
    for ((a,b,venue,tier),raw) in specs.into_iter().zip(raw.iter()){
        let pool=address(raw)?;
        if pool==ZERO{continue;}
        ensure!(seen.insert(pool.clone()),"duplicate pool address");
        meta.extend([read_call(&pool,"token0()",&[]),read_call(&pool,"token1()",&[])]);
        if tier.is_some(){meta.extend([read_call(&pool,"fee()",&[]),read_call(&pool,"liquidity()",&[])]);}
        else{
            meta.push(read_call(&pool,"getReserves()",&[]));
            if venue.starts_with("aerodrome"){meta.push(read_call(&pool,"stable()",&[]));}
        }
        found.push((a,b,venue,tier,pool));
    }
    let raw=rpc.many(&block,&meta).await?;
    let mut cursor=0;let mut rows=Vec::new();
    let mut edge_counts:BTreeMap<(String,String),usize>=BTreeMap::new();
    for (a,b,venue,tier,pool) in found{
        let t0=address(&raw[cursor])?;let t1=address(&raw[cursor+1])?;
        ensure!((t0==a&&t1==b)||(t0==b&&t1==a),"pool pair mismatch");
        let (active,metric)=if let Some(fee)=tier{
            ensure!(number(&raw[cursor+2],0)?==fee,"fee mismatch");
            let liquidity=number(&raw[cursor+3],0)?;cursor+=4;
            (liquidity>0,json!({"active_liquidity_raw":liquidity.to_string()}))
        }else{
            let r0=number(&raw[cursor+2],0)?;let r1=number(&raw[cursor+2],1)?;
            if venue.starts_with("aerodrome"){
                ensure!(number(&raw[cursor+3],0)?==if venue=="aerodrome_stable"{1}else{0},"stable flag mismatch");cursor+=4;
            }else{cursor+=3;}
            (r0>0&&r1>0,json!({"reserve0_raw":r0.to_string(),"reserve1_raw":r1.to_string()}))
        };
        if active{*edge_counts.entry((a.clone(),b.clone())).or_default()+=1;}
        rows.push(json!({"pool":pool,"token0":t0,"token1":t1,"venue":venue,"fee_hundredths_bps":tier.map(|n|n.to_string()),
            "nonzero_liquidity_screen":active,"liquidity":metric,"inventory_only":true,"approved_for_quotes":false}));
    }
    ensure!(cursor==raw.len(),"metadata count mismatch");
    let edge=|a:&str,b:&str|{
        let key=if a<b{(a.to_owned(),b.to_owned())}else{(b.to_owned(),a.to_owned())};
        edge_counts.get(&key).copied().unwrap_or(0)
    };
    let mut triangles=Vec::new();
    for i in 0..tokens.len(){for j in i+1..tokens.len(){
        let a=&tokens[i];let b=&tokens[j];
        let counts=[edge(USDC,a),edge(a,b),edge(b,USDC)];
        if counts.iter().all(|&n|n>0){
            triangles.push(json!({"token_a":a,"token_b":b,"nonzero_pool_counts":counts,"structural_pool_triplets":counts.iter().product::<usize>()}));
        }
    }}
    let check=rpc.request("eth_getBlockByNumber",json!([block,false])).await?;
    ensure!(check["hash"]==json!(hash),"inventory anchor changed");
    Ok(json!({"chain_id":8453,"block":block,"block_hash":hash,"requested_non_usdc_tokens":tokens.len(),
        "token_pairs_checked":pairs.len(),"factory_slots_checked":pairs.len()*7,"distinct_pools":rows.len(),
        "nonzero_liquidity_pools":rows.iter().filter(|r|r["nonzero_liquidity_screen"]==json!(true)).count(),
        "non_usdc_pools":rows.iter().filter(|r|r["token0"]!=json!(USDC)&&r["token1"]!=json!(USDC)).count(),
        "structural_triangles":triangles,"factory_mapping_verified":true,"inventory_only":true,"actual_trades":0,
        "execution_verified":false,"pools":rows,"note":"Nonzero liquidity is not executable depth. Structural triangles only, no quotes or profit evidence. Slipstream not included in this initial inventory."}))
}

fn build_rpc()->Result<Rpc>{
    let limit=concurrency_limit(&env::var("RPC_MAX_IN_FLIGHT").unwrap_or_else(|_|"4".to_owned()))?;
    let spacing_ms:u64=env::var("RPC_MIN_INTERVAL_MS").unwrap_or_else(|_|"300".into()).parse()?;
    ensure!(spacing_ms<=10000,"RPC_MIN_INTERVAL_MS must be 0..10000");
    let mode=env::var("RPC_READ_MODE").unwrap_or_else(|_|"multicall".into());
    ensure!(matches!(mode.as_str(),"multicall"|"direct"),"RPC_READ_MODE must be multicall or direct");
    Ok(Rpc{url:env::var("BASE_RPC_URL").context("set BASE_RPC_URL")?,client:Client::builder().timeout(Duration::from_secs(12)).build()?,permits:Semaphore::new(limit),next_request:Mutex::new(AsyncInstant::now()),spacing:Duration::from_millis(spacing_ms),multicall:mode=="multicall"})
}

#[tokio::main]
async fn main()->Result<()>{
    let args:Vec<String>=env::args().skip(1).collect();
    if args.first().map(String::as_str)==Some("--inventory-triangles"){
        ensure!(args.len()==2,"usage: arbitrage-lab --inventory-triangles <2..4 comma-separated non-USDC tokens>");
        let tokens=quote_tokens(&args[1])?;
        let rpc=build_rpc()?;
        println!("{}",serde_json::to_string_pretty(&triangle_inventory(&rpc,&tokens).await?)?);
        return Ok(());
    }
    if args.first().map(String::as_str)==Some("--inventory-slipstream"){
        ensure!(args.len()==2,"usage: arbitrage-lab --inventory-slipstream <comma-separated-token-addresses>");
        let tokens=quote_tokens(&args[1])?;
        let rpc=build_rpc()?;
        println!("{}",serde_json::to_string_pretty(&slipstream_inventory(&rpc,&tokens).await?)?);
        return Ok(());
    }
    if args.first().map(String::as_str)==Some("--inventory-configured"){
        ensure!(args.len()==2,"usage: arbitrage-lab --inventory-configured <comma-separated-token-addresses>");
        let tokens=quote_tokens(&args[1])?;
        let rpc=build_rpc()?;
        println!("{}",serde_json::to_string_pretty(&configured_inventory(&rpc,&tokens).await?)?);
        return Ok(());
    }
    if args.first().map(String::as_str)==Some("--inventory"){
        ensure!(args.len()==2,"usage: arbitrage-lab --inventory <lookback-blocks>");
        let rpc=build_rpc()?;
        println!("{}",serde_json::to_string_pretty(&inventory(&rpc,args[1].parse()?).await?)?);
        return Ok(());
    }
    if args.len()!=2 && args.len()!=3 {
        bail!("usage: arbitrage-lab <auto|assumed-loan-fee-bps> <assumed-all-other-cost-micro-USDC> [poll-seconds]");
    }
    let fee:Option<u128>=if args[0]=="auto" {None} else {Some(args[0].parse()?)};
    if let Some(f)=fee {ensure!(f<=10000,"invalid fee");}
    let cost:u128=args[1].parse()?;
    let interval=args.get(2).map(|s|s.parse::<u64>()).transpose()?;
    if let Some(s)=interval {ensure!(s>=2,"minimum poll interval 2 seconds");}
    let block_selector=env::var("BASE_OBSERVATION_BLOCK").unwrap_or_else(|_|"latest".into());
    let head_lag:u64=env::var("BASE_HEAD_LAG_BLOCKS").unwrap_or_else(|_|"0".into()).parse()?;
    ensure!(head_lag<=100,"BASE_HEAD_LAG_BLOCKS must be 0..100");
    ensure!(block_selector=="latest" || head_lag==0,"fixed block and head lag are mutually exclusive");
    if block_selector!="latest"{
        let hex=block_selector.strip_prefix("0x").context("block must be a hex quantity")?;
        ensure!(!hex.is_empty() && u64::from_str_radix(hex,16).is_ok(),"invalid block height");
        ensure!(interval.is_none(),"fixed block requires a single sample");
    }
    let rpc=build_rpc()?;
    let tokens=quote_tokens(&env::var("BASE_QUOTE_TOKENS").unwrap_or_else(|_|WETH.to_owned()))?;
    let enable_v3=match env::var("BASE_ENABLE_V3").unwrap_or_else(|_|"0".into()).as_str(){
        "0"=>false,"1"=>true,_=>bail!("BASE_ENABLE_V3 must be 0 or 1")
    };
    let enable_cross=match env::var("BASE_ENABLE_V3_AERO").unwrap_or_else(|_|"0".into()).as_str(){
        "0"=>false,"1"=>true,_=>bail!("BASE_ENABLE_V3_AERO must be 0 or 1")
    };
    ensure!(!enable_cross || enable_v3,"V3/Aerodrome requires BASE_ENABLE_V3=1");
    let enable_stable=match env::var("BASE_ENABLE_STABLE").unwrap_or_else(|_|"0".into()).as_str(){
        "0"=>false,"1"=>true,_=>bail!("BASE_ENABLE_STABLE must be 0 or 1")
    };
    let enable_slipstream=match env::var("BASE_ENABLE_SLIPSTREAM").unwrap_or_else(|_|"0".into()).as_str(){
        "0"=>false,"1"=>true,_=>bail!("BASE_ENABLE_SLIPSTREAM must be 0 or 1")
    };
    let enable_slipstream_cross=match env::var("BASE_ENABLE_SLIPSTREAM_AERO").unwrap_or_else(|_|"0".into()).as_str(){
        "0"=>false,"1"=>true,_=>bail!("BASE_ENABLE_SLIPSTREAM_AERO must be 0 or 1")
    };
    ensure!(!enable_slipstream_cross || enable_slipstream,"Slipstream/Aerodrome requires BASE_ENABLE_SLIPSTREAM=1");
    let mut previous=String::new();
    loop {
        match snapshot(&rpc,fee,cost,&previous,&tokens,&block_selector,enable_v3,enable_cross,head_lag,enable_stable,enable_slipstream,enable_slipstream_cross).await {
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
    #[test] fn multicall_encoding(){let call=read_call(UNI,"token0()",&[]);let encoded=encode_multicall(&[call]).unwrap();assert!(encoded.starts_with("0x82ad56cb"));}
    #[test] fn multicall_decoding(){let payload=ethabi::encode(&[Token::Array(vec![Token::Tuple(vec![Token::Bool(true),Token::Bytes(vec![1,2])])])]);let raw=format!("0x{}",hex::encode(payload));assert_eq!(decode_multicall(&raw,1).unwrap(),vec!["0x0102"]);assert!(decode_multicall(&raw,2).is_err());}
    #[test] fn failed_subcall(){let payload=ethabi::encode(&[Token::Array(vec![Token::Tuple(vec![Token::Bool(false),Token::Bytes(vec![])])])]);assert!(decode_multicall(&format!("0x{}",hex::encode(payload)),1).is_err());}
    #[test] fn v3_quoter_selector_and_arguments(){let (_,data)=v3_quote_call(USDC,WETH,100_000_000,500);assert!(data.starts_with("0xc6a5026a"));assert_eq!(data.len(),10+5*64);assert_eq!(&data[10+3*64..10+4*64],num_word(500));}
    #[test] fn v3_quote_decoder(){let raw=format!("0x{}{}{}{}",num_word(123),num_word(1),num_word(2),num_word(80000));assert_eq!(parse_v3_quote(&raw).unwrap(),(123,80000));assert!(parse_v3_quote("0x").is_err());}
    #[test] fn inventory_event_parser(){
        let sig=format!("0x{}",hex::encode(Keccak256::digest(POOL_CREATED.as_bytes())));
        let pool="0x1111111111111111111111111111111111111111";
        let log=json!({"address":UNI_V3_FACTORY,"removed":false,"topics":[sig,format!("0x{}",addr_word(WETH)),format!("0x{}",addr_word(USDC)),format!("0x{}",num_word(500))],
            "data":format!("0x{}{}",num_word(10),addr_word(pool)),"blockNumber":"0x10","blockHash":format!("0x{}","a".repeat(64))});
        let row=parse_pool_created(&log,&sig,15,20).unwrap();assert_eq!(row["pool"],pool);assert_eq!(row["approved_for_quotes"],false);
        assert!(parse_pool_created(&log,&sig,17,20).is_err());
        let mut removed=log;removed["removed"]=json!(true);assert!(parse_pool_created(&removed,&sig,15,20).is_err());
    }
    #[test] fn rpc_retry_classification(){
        assert!(retryable_rpc_error(&json!({"code":-32005,"message":"limit exceeded"})));
        assert!(retryable_rpc_error(&json!({"code":-32000,"message":"Too many requests"})));
        assert!(!retryable_rpc_error(&json!({"code":-32000,"message":"execution reverted"})));
        assert!(!retryable_rpc_error(&json!({"code":-32602,"message":"invalid params"})));
        assert!(!retryable_rpc_error(&json!({"code":-32000,"message":"unclassified error"})));
    }
    #[test] fn head_lag_bounds(){
        assert_eq!(lagged_height(1000,8).unwrap(),992);
        assert!(lagged_height(1,8).is_err());
        assert!(lagged_height(1000,101).is_err());
        assert!(retryable_rpc_error(&json!({"code":-32001,"message":"header not found"})));
        assert!(!retryable_rpc_error(&json!({"code":-32001,"message":"unknown resource"})));
    }
    #[test] fn slipstream_tick_spacing_decode(){
        let encode=|items:Vec<Token>|format!("0x{}",hex::encode(ethabi::encode(&[Token::Array(items)])));
        assert_eq!(parse_tick_spacings(&encode(vec![Token::Int(100u64.into()),Token::Int(1u64.into())])).unwrap(),vec![1,100]);
        assert!(parse_tick_spacings(&encode(vec![Token::Int(0u64.into())])).is_err());
        assert!(parse_tick_spacings(&encode(vec![Token::Int(1u64.into()),Token::Int(1u64.into())])).is_err());
    }
    #[test] fn triangle_pair_bounds_and_uniqueness(){
        let tokens=quote_tokens(&format!("{WETH},0xcbb7c0000ab88b473b1f5afd9ef808440eed33bf")).unwrap();
        let pairs=triangle_pairs(&tokens).unwrap();
        assert_eq!(pairs.len(),3);
        assert!(pairs.iter().all(|(a,b)|a<b));
        assert_eq!(pairs.iter().filter(|(a,b)|a==USDC||b==USDC).count(),2);
        assert!(triangle_pairs(&[WETH.to_owned()]).is_err());
    }
    #[test] fn invalid_word() {assert!(number("0x",0).is_err());}
}
