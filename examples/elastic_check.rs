//! Resize a real Strata server: `elastic_check <host:port> <unit> <gpu,...> <MiB|restore>`.
//! Drain the server yourself first; see `vramd::elastic`.

use std::time::Duration;

use anyhow::{Context, Result};
use vramd::config::Hook;
use vramd::{elastic, probe};

#[tokio::main]
async fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [backend, unit, gpu, target] = &args[..] else {
        anyhow::bail!("usage: elastic_check <host:port> <unit> <gpu,...> <MiB|restore>");
    };
    let gpus: Vec<u32> = gpu.split(',').map(str::parse).collect::<Result<_, _>>()?;
    let measure = || async {
        let snap = probe::snapshot().await?;
        let own = |group: &str| group.split('/').any(|part| part == unit);
        elastic::measure(&snap, own, &gpus).context("cannot measure the server")
    };
    let hook = |body: &str| Hook::Http {
        path: "/v1/vram".into(),
        method: "POST".into(),
        body: body.into(),
    };
    let limit = Duration::from_secs(30);
    println!("before: {:?}", measure().await?);
    let (body, target) = match target.as_str() {
        "restore" => ("{\"reserve_mib\":null}", None),
        mib => ("{\"reserve_mib\":{free_mib}}", Some(mib.parse()?)),
    };
    let max = target.map_or(0, |t| t + vramd::sched::RESIZE_MARGIN_MIB);
    let size = elastic::resize((backend, None), &hook(body), target, max, limit, measure).await;
    println!("result: {size:?}");
    println!("after: {:?}", measure().await?);
    size.map(|_| ())
}
