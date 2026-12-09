use anyhow::{bail,ensure,Context,Result};
use serde_json::{json,Value};
use std::{collections::{BTreeMap,BTreeSet},env,fs};

#[derive(Clone,Debug,PartialEq,Eq)]
struct Pool { token:String, venue:String, screened:bool }
fn addr(v:&Value,key:&str)->Result<String>{
    let s=v[key].as_str().with_context(||format!("missing {key}"))?;
    ensure!(s.len()==42 && s.starts_with("0x") && s[2..].bytes().all(|b|b.is_ascii_hexdigit()) && s[2..].bytes().any(|b|b!=b'0'),"invalid address");
    Ok(s.to_ascii_lowercase())
}
fn inspect(inputs:&[Value])->Result<Value>{
    let mut pools:BTreeMap<String,Pool>=BTreeMap::new();
    let mut anchors=BTreeSet::new();
    let mut heights=BTreeMap::new();
    let mut sources=0;
    for input in inputs{
        ensure!(input["chain_id"]==json!(8453) && input["inventory_only"]==json!(true) && input["factory_mapping_verified"]==json!(true)
            && input["execution_verified"]==json!(false) && input["actual_trades"]==json!(0),"expected validated Base inventory");
        let block=input["block"].as_str().context("missing block")?;
        let height=u64::from_str_radix(block.strip_prefix("0x").context("invalid block")?,16)?;
        let hash=input["block_hash"].as_str().context("missing hash")?.to_ascii_lowercase();
        ensure!(hash.len()==66 && hash.starts_with("0x") && hash[2..].bytes().all(|b|b.is_ascii_hexdigit()),"invalid block hash");
        if let Some(old)=heights.insert(height,hash.clone()){ensure!(old==hash,"conflicting inventory hashes at same height");}
        anchors.insert((height,hash));sources+=1;
        let rows=input["pools"].as_array().context("missing pools")?;
        ensure!(rows.len()<=10_000 && input["distinct_pools"].as_u64()==Some(rows.len() as u64),"invalid pool count");
        let mut local=BTreeSet::new();
        let mut screened_count=0;
        for row in rows{
            ensure!(row["inventory_only"]==json!(true) && row["approved_for_quotes"]==json!(false),"unexpected admission status");
            let pool=addr(row,"pool")?;let token=addr(row,"quote_token")?;
            ensure!(pool!=token && token!="0x833589fcd6edb6e08f4c7c32d4f71b54bda02913","invalid USDC pair");
            ensure!(local.insert(pool.clone()),"duplicate pool within inventory");
            let venue=match row["venue"].as_str(){
                Some(s @ ("uniswap_v2"|"uniswap_v3"|"aerodrome_stable"|"aerodrome_volatile"))=>s,
                None if row["deployed_factory"].is_string() && row["tick_spacing"].is_string()=>"slipstream",
                _=>bail!("unknown pool venue"),
            };
            let balance:u128=row["usdc_balance_micro"].as_str().context("missing balance")?.parse()?;
            let active=row["nonzero_liquidity_screen"].as_bool().context("missing liquidity screen")?;
            let screened=row["balance_screen_1000_usdc"].as_bool().context("missing balance screen")?;
            ensure!(screened==(active && balance>=1_000_000_000),"inconsistent balance screen");
            screened_count+=screened as usize;
            let info=Pool{token,venue:venue.to_owned(),screened};
            // Repeated addresses across snapshots cannot establish a single simultaneous state.
            // Conservatively retain the pool only if every supplied observation passes the screen.
            if let Some(old)=pools.get_mut(&pool){
                ensure!(old.token==info.token && old.venue==info.venue,"conflicting pool identity");
                old.screened &= info.screened;
            }else{pools.insert(pool,info);}
        }
        ensure!(input["pools_passing_1000_usdc_balance_screen"].as_u64()==Some(screened_count as u64),"inconsistent screened pool count");
        ensure!(pools.len()<=10_000,"combined inventory too large");
    }
    ensure!(sources>0,"at least one inventory required");
    let mut assets:BTreeMap<String,BTreeMap<String,usize>>=BTreeMap::new();
    for p in pools.values().filter(|p|p.screened){
        *assets.entry(p.token.clone()).or_default().entry(p.venue.clone()).or_default()+=1;
    }
    let mut by_asset=Vec::new();let mut pairs=0;let mut cross_pairs=0;
    for (token,venues) in assets{
        let n:usize=venues.values().sum();
        let total=n*n.saturating_sub(1)/2;
        let same:usize=venues.values().map(|&v|v*v.saturating_sub(1)/2).sum();
        pairs+=total;cross_pairs+=total-same;
        by_asset.push(json!({"quote_token":token,"screened_pools":n,"venues":venues,
            "unordered_distinct_pool_pairs":total,"cross_venue_pairs":total-same,"same_venue_pairs":same,
            "directional_comparison_count":2*total}));
    }
    Ok(json!({"chain_id":8453,"inventory_sources":sources,"distinct_snapshot_anchors":anchors.len(),
        "same_block_snapshot":anchors.len()==1,"distinct_pool_addresses":pools.len(),
        "screened_pool_addresses":pools.values().filter(|p|p.screened).count(),
        "unordered_distinct_pool_pairs":pairs,"cross_venue_pairs":cross_pairs,"same_venue_pairs":pairs-cross_pairs,
        "directional_comparison_count":2*pairs,"by_asset":by_asset,"execution_verified":false,"actual_trades":0,
        "note":"Structural coverage only: not quoted, not independent profitable opportunities, not a simultaneous liquidity claim if anchors differ. USDC-centered inventory cannot establish triangular token-to-token routes."}))
}
fn main()->Result<()>{
    let paths:Vec<_>=env::args().skip(1).collect();
    ensure!((1..=16).contains(&paths.len()),"usage: inventory_report <inventory.json> [more inventories]");
    let inputs=paths.iter().map(|p|->Result<Value>{
        ensure!(fs::metadata(p)?.len()<=16_000_000,"inventory file too large");
        Ok(serde_json::from_slice(&fs::read(p)?)?)
    }).collect::<Result<Vec<_>>>()?;
    println!("{}",serde_json::to_string_pretty(&inspect(&inputs)?)?);Ok(())
}
#[cfg(test)]
mod tests{
    use super::*;
    fn address(n:usize)->String{format!("0x{n:040x}")}
    fn pool(n:usize,t:usize,venue:&str,screen:bool)->Value{
        json!({"pool":address(n),"quote_token":address(t),"venue":venue,"inventory_only":true,
            "approved_for_quotes":false,"usdc_balance_micro":if screen{"1000000000"}else{"1"},
            "nonzero_liquidity_screen":true,"balance_screen_1000_usdc":screen})
    }
    fn inv(rows:Vec<Value>,height:u64,hash:char)->Value{
        json!({"chain_id":8453,"inventory_only":true,"factory_mapping_verified":true,"execution_verified":false,
            "actual_trades":0,"block":format!("0x{height:x}"),"block_hash":format!("0x{}",hash.to_string().repeat(64)),
            "distinct_pools":rows.len(),"pools_passing_1000_usdc_balance_screen":rows.iter().filter(|p|p["balance_screen_1000_usdc"]==json!(true)).count(),"pools":rows})
    }
    #[test]fn groups_by_token_and_excludes_low_balance(){
        let a=inv(vec![pool(1,9,"uniswap_v2",true),pool(2,9,"uniswap_v3",true),pool(3,9,"uniswap_v3",true),
            pool(4,9,"aerodrome_stable",false),pool(5,8,"uniswap_v2",true)],1,'a');
        let r=inspect(&[a]).unwrap();
        assert_eq!(r["unordered_distinct_pool_pairs"],3);assert_eq!(r["cross_venue_pairs"],2);
        assert_eq!(r["same_venue_pairs"],1);assert_eq!(r["directional_comparison_count"],6);
        assert_eq!(r["screened_pool_addresses"],4);
    }
    #[test]fn different_anchors_and_conservative_duplicates(){
        let a=inv(vec![pool(1,9,"uniswap_v2",true),pool(2,9,"uniswap_v3",true)],1,'a');
        let b=inv(vec![pool(1,9,"uniswap_v2",false)],2,'b');
        let r=inspect(&[a,b]).unwrap();
        assert_eq!(r["same_block_snapshot"],false);assert_eq!(r["distinct_pool_addresses"],2);
        assert_eq!(r["screened_pool_addresses"],1);assert_eq!(r["directional_comparison_count"],0);
    }
    #[test]fn rejects_conflicting_block_hashes(){
        assert!(inspect(&[inv(vec![],1,'a'),inv(vec![],1,'b')]).is_err());
    }
    #[test]fn rejects_bad_screen(){
        let mut p=pool(1,9,"uniswap_v2",true);p["usdc_balance_micro"]=json!("1");
        assert!(inspect(&[inv(vec![p],1,'a')]).is_err());
    }
}
