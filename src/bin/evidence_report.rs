use anyhow::{bail,ensure,Context,Result};
use arbitrage_lab::net;
use serde_json::{json,Value};
use std::{collections::{BTreeMap,BTreeSet},io::{self,BufRead}};

#[derive(Debug,Clone,PartialEq,Eq)]
struct Quote {
    height:u64, hash:String, token:String, pool_a:String, pool_b:String, route:String,
    amount:u128, returned:u128, bps:u128, cost:u128, eligible:bool,
}
fn field<'a>(v:&'a Value,k:&str)->Result<&'a str>{
    v.get(k).and_then(Value::as_str).with_context(||format!("missing field {k}"))
}
fn address(v:&Value,k:&str)->Result<String>{
    let s=field(v,k)?;
    ensure!(s.len()==42 && s.starts_with("0x") && s[2..].bytes().all(|b|b.is_ascii_hexdigit()),"invalid pool or token address");
    Ok(s.to_ascii_lowercase())
}
fn parse(v:&Value)->Result<Quote>{
    ensure!(v["chain_id"]==json!(8453) && v["execution_verified"]==json!(false),"not a Base quote-only record");
    let kind=field(v,"kind")?;
    let route=field(v,"route")?;
    let (first,other)=match (kind,route){
        ("quote_only_not_execution","uni-aero"|"aero-uni")=>("uni_pool","aero_pool"),
        ("v3_quote_only_not_execution","univ3-univ2"|"univ2-univ3")=>("uni_pool","uni_v3_pool"),
        ("v3_aero_quote_only_not_execution","univ3-aero"|"aero-univ3")=>("aero_pool","uni_v3_pool"),
        ("stable_quote_only_not_execution","uni-stable"|"stable-uni")=>("uni_pool","stable_pool"),
        ("stable_quote_only_not_execution","volatile-stable"|"stable-volatile")=>("aero_pool","stable_pool"),
        ("slipstream_quote_only_not_execution","uni-slipstream"|"slipstream-uni")=>("uni_pool","slipstream_pool"),
        ("slipstream_aero_quote_only_not_execution","slipstream-aero"|"aero-slipstream")=>("aero_pool","slipstream_pool"),
        _=>bail!("unsupported quote kind or route")
    };
    let hash=field(v,"block_hash")?;
    ensure!(hash.len()==66 && hash.starts_with("0x") && hash[2..].bytes().all(|b|b.is_ascii_hexdigit()),"invalid block hash");
    let height=u64::from_str_radix(field(v,"block")?.strip_prefix("0x").context("invalid height")?,16)?;
    let q=Quote{height,hash:hash.to_ascii_lowercase(),token:address(v,"quote_token")?,
        pool_a:address(v,first)?,pool_b:address(v,other)?,route:route.to_owned(),
        amount:field(v,"amount_micro_usdc")?.parse()?,returned:field(v,"returned_micro_usdc")?.parse()?,
        bps:field(v,"loan_fee_bps")?.parse()?,cost:field(v,"assumed_other_cost_micro_usdc")?.parse()?,
        eligible:v["passes_basic_lender_screen"]==json!(true) && v["loan_fee_source"]==json!("aave_onchain")};
    ensure!(q.amount>0 && q.pool_a!=q.pool_b,"invalid trade size or duplicate pools");
    let modeled:i128=field(v,"modeled_net_micro_usdc")?.parse()?;
    ensure!(net(q.amount,q.returned,q.bps,q.cost)?==modeled,"inconsistent net estimate");
    Ok(q)
}

type Key=(String,String,String,String,String,u128);
type Group=(String,String,String,String,String);
const COSTS:[u128;6]=[0,50_000,100_000,250_000,500_000,1_000_000];

#[derive(Default)]
struct Breakdown {
    quote_rows:usize,
    block_routes:usize,
    positive_before_costs:usize,
    positive_after_50c:usize,
    best_headroom:Option<i128>,
}
impl Breakdown{
    fn add_group(&mut self,headroom:i128){
        self.block_routes+=1;
        self.positive_before_costs+=(headroom>0) as usize;
        self.positive_after_50c+=(headroom>500_000) as usize;
        self.best_headroom=Some(self.best_headroom.map_or(headroom,|v|v.max(headroom)));
    }
    fn report(&self)->Value{
        json!({"eligible_quote_rows":self.quote_rows,
            "distinct_block_route_groups":self.block_routes,
            "positive_groups_before_other_costs":self.positive_before_costs,
            "positive_groups_after_50c":self.positive_after_50c,
            "best_before_other_costs_micro_usdc":self.best_headroom.map(|v|v.to_string())})
    }
}

fn analyze(input:impl BufRead)->Result<Value>{
    let mut rows:BTreeMap<Key,Quote>=BTreeMap::new();
    let mut hashes:BTreeMap<u64,BTreeSet<String>>=BTreeMap::new();
    let mut duplicates=0;
    for (i,line) in input.lines().enumerate(){
        let line=line?;
        if line.trim().is_empty(){continue;}
        let v:Value=serde_json::from_str(&line).with_context(||format!("invalid JSON on line {}",i+1))?;
        let q=parse(&v).with_context(||format!("invalid quote on line {}",i+1))?;
        hashes.entry(q.height).or_default().insert(q.hash.clone());
        let key=(q.hash.clone(),q.token.clone(),q.pool_a.clone(),q.pool_b.clone(),q.route.clone(),q.amount);
        if let Some(old)=rows.get(&key){
            ensure!(old==&q,"conflicting duplicate quote on line {}",i+1);
            duplicates+=1;
        }else{rows.insert(key,q);}
        ensure!(rows.len()<=1_000_000,"maximum one million unique rows per report");
    }
    let conflicts:BTreeSet<_>=hashes.iter().filter(|(_,hs)|hs.len()>1).map(|(h,_)|*h).collect();
    let mut groups:BTreeMap<Group,i128>=BTreeMap::new();
    let mut eligible=0;let mut excluded=0;
    let mut lender_excluded=0;
    let mut by_asset:BTreeMap<String,Breakdown>=BTreeMap::new();
    let mut by_route:BTreeMap<String,Breakdown>=BTreeMap::new();
    let mut best=None::<i128>;
    for q in rows.values(){
        if conflicts.contains(&q.height){excluded+=1;continue;}
        if !q.eligible{lender_excluded+=1;continue;}
        eligible+=1;
        by_asset.entry(q.token.clone()).or_default().quote_rows+=1;
        by_route.entry(q.route.clone()).or_default().quote_rows+=1;
        let headroom=net(q.amount,q.returned,q.bps,0)?;
        best=Some(best.map_or(headroom,|n|n.max(headroom)));
        let key=(q.hash.clone(),q.token.clone(),q.pool_a.clone(),q.pool_b.clone(),q.route.clone());
        groups.entry(key).and_modify(|v|*v=(*v).max(headroom)).or_insert(headroom);
    }
    for ((_,token,_,_,route),&headroom) in &groups{
        by_asset.entry(token.clone()).or_default().add_group(headroom);
        by_route.entry(route.clone()).or_default().add_group(headroom);
    }
    let asset_breakdown:Vec<_>=by_asset.into_iter().map(|(asset,stats)|json!({"quote_token":asset,"metrics":stats.report()})).collect();
    let route_breakdown:Vec<_>=by_route.into_iter().map(|(route,stats)|json!({"route":route,"metrics":stats.report()})).collect();
    let scenarios:Vec<_>=COSTS.iter().map(|&cost|{
        let positive=groups.values().filter(|&&gross|gross>cost as i128).count();
        let best_net=best.map(|gross|(gross-cost as i128).to_string());
        json!({"assumed_other_cost_micro_usdc":cost.to_string(),"positive_block_route_groups":positive,"best_modeled_net_micro_usdc":best_net})
    }).collect();
    Ok(json!({"unique_rows":rows.len(),"duplicate_rows":duplicates,"conflicting_heights":conflicts.len(),"excluded_rows":excluded,
        "eligible_rows":eligible,"distinct_block_route_groups":groups.len(),"best_before_other_costs_micro_usdc":best.map(|v|v.to_string()),
        "cost_scenarios":scenarios,"asset_breakdown":asset_breakdown,"route_breakdown":route_breakdown,
        "lender_excluded_rows":lender_excluded,"execution_verified":false,"actual_trades":0,
        "note":"Each block-route group uses its best sampled size; groups across blocks may represent the same opportunity. Costs are hypothetical, not gas estimates. Conflicting hashes are excluded, but canonicality is not independently verified."}))
}
fn main()->Result<()>{
    let report=analyze(io::stdin().lock())?;
    println!("{}",serde_json::to_string_pretty(&report)?);
    Ok(())
}
#[cfg(test)]
mod tests{
    use super::*;
    fn row(amount:u128,returned:u128,hash:&str)->Value{
        json!({"chain_id":8453,"execution_verified":false,"kind":"quote_only_not_execution","route":"uni-aero",
            "block":"0x1","block_hash":hash,"quote_token":format!("0x{}","1".repeat(40)),
            "uni_pool":format!("0x{}","2".repeat(40)),"aero_pool":format!("0x{}","3".repeat(40)),
            "amount_micro_usdc":amount.to_string(),"returned_micro_usdc":returned.to_string(),"loan_fee_bps":"5",
            "assumed_other_cost_micro_usdc":"500000","loan_fee_source":"aave_onchain","passes_basic_lender_screen":true,
            "modeled_net_micro_usdc":net(amount,returned,5,500000).unwrap().to_string()})
    }
    fn hash(n:&str)->String{format!("0x{}",n.repeat(64))}
    fn run(rows:&[Value])->Result<Value>{
        let input=rows.iter().map(Value::to_string).collect::<Vec<_>>().join("\n");
        analyze(input.as_bytes())
    }
    #[test]fn groups_sizes_and_dedup(){
        let a=row(1_000_000,1_100_500,&hash("a"));
        let b=row(2_000_000,2_201_000,&hash("a"));
        let r=run(&[a.clone(),a,b]).unwrap();
        assert_eq!(r["unique_rows"],2);assert_eq!(r["duplicate_rows"],1);
        assert_eq!(r["distinct_block_route_groups"],1);
        assert_eq!(r["best_before_other_costs_micro_usdc"],"200000");
        assert_eq!(r["cost_scenarios"][2]["positive_block_route_groups"],1);
        assert_eq!(r["cost_scenarios"][3]["positive_block_route_groups"],0);
    }
    #[test]fn breakdown_counts_groups_not_sample_sizes(){
        let a=row(1_000_000,1_100_500,&hash("a"));
        let b=row(2_000_000,2_501_000,&hash("a"));
        let mut c=row(1_000_000,1_600_500,&hash("a"));
        c["quote_token"]=json!(format!("0x{}","4".repeat(40)));
        c["route"]=json!("aero-uni");
        let mut d=row(3_000_000,4_000_000,&hash("a"));
        d["passes_basic_lender_screen"]=json!(false);
        let r=run(&[a.clone(),a,b,c,d]).unwrap();
        assert_eq!(r["eligible_rows"],3);
        assert_eq!(r["lender_excluded_rows"],1);
        assert_eq!(r["distinct_block_route_groups"],2);
        let routes=r["route_breakdown"].as_array().unwrap();
        assert_eq!(routes.len(),2);
        let uni=routes.iter().find(|r|r["route"]=="uni-aero").unwrap();
        assert_eq!(uni["metrics"]["eligible_quote_rows"],2);
        assert_eq!(uni["metrics"]["distinct_block_route_groups"],1);
        assert_eq!(uni["metrics"]["positive_groups_after_50c"],0);
        assert_eq!(uni["metrics"]["best_before_other_costs_micro_usdc"],"500000");
        let aero=routes.iter().find(|r|r["route"]=="aero-uni").unwrap();
        assert_eq!(aero["metrics"]["positive_groups_after_50c"],1);
        assert_eq!(r["asset_breakdown"].as_array().unwrap().len(),2);
    }
    #[test]fn excludes_conflicting_blocks(){
        let r=run(&[row(1_000_000,1_100_500,&hash("a")),row(1_000_000,1_100_500,&hash("b"))]).unwrap();
        assert_eq!(r["conflicting_heights"],1);assert_eq!(r["eligible_rows"],0);
    }
    #[test]fn rejects_inconsistent_estimate(){
        let mut r=row(1_000_000,1_100_500,&hash("a"));r["modeled_net_micro_usdc"]=json!("999999");
        assert!(run(&[r]).is_err());
    }
    #[test]fn cross_venue_schema(){
        let mut r=row(1_000_000,1_100_500,&hash("a"));
        r["kind"]=json!("v3_aero_quote_only_not_execution");r["route"]=json!("aero-univ3");
        r["uni_v3_pool"]=json!(format!("0x{}","4".repeat(40)));
        r.as_object_mut().unwrap().remove("uni_pool");
        assert_eq!(run(&[r]).unwrap()["eligible_rows"],1);
    }
    #[test]fn slipstream_aero_schema(){
        let mut r=row(1_000_000,1_100_500,&hash("a"));
        r["kind"]=json!("slipstream_aero_quote_only_not_execution");
        r["route"]=json!("aero-slipstream");
        r["slipstream_pool"]=json!(format!("0x{}","6".repeat(40)));
        r.as_object_mut().unwrap().remove("uni_pool");
        let report=run(&[r]).unwrap();
        assert_eq!(report["eligible_rows"],1);
        assert_eq!(report["route_breakdown"][0]["route"],"aero-slipstream");
    }
    #[test]fn slipstream_pool_schema(){
        let mut r=row(1_000_000,1_100_500,&hash("a"));
        r["kind"]=json!("slipstream_quote_only_not_execution");
        r["route"]=json!("slipstream-uni");
        r["slipstream_pool"]=json!(format!("0x{}","6".repeat(40)));
        r.as_object_mut().unwrap().remove("aero_pool");
        let report=run(&[r]).unwrap();
        assert_eq!(report["eligible_rows"],1);
        assert_eq!(report["route_breakdown"][0]["route"],"slipstream-uni");
    }
    #[test]fn stable_pool_schema(){
        let mut r=row(1_000_000,1_100_500,&hash("a"));
        r["kind"]=json!("stable_quote_only_not_execution");
        r["route"]=json!("stable-volatile");
        r["stable_pool"]=json!(format!("0x{}","5".repeat(40)));
        r.as_object_mut().unwrap().remove("uni_pool");
        let report=run(&[r]).unwrap();
        assert_eq!(report["eligible_rows"],1);
        assert_eq!(report["route_breakdown"][0]["route"],"stable-volatile");
    }
    #[test]fn excludes_assumed_lender_fee(){
        let mut r=row(1_000_000,1_100_500,&hash("a"));r["loan_fee_source"]=json!("assumed");
        assert_eq!(run(&[r]).unwrap()["eligible_rows"],0);
    }
}
