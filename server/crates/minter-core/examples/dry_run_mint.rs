//! Dry-run harness for the OpenSea mint pipeline.
//!
//! Exercises the real path — vault unlock, SIWE auth, per-wallet phase
//! availability, nonce, balance, phase barrier, worker — with `dry_run: true`,
//! which stops each worker before it signs. Nothing is broadcast and no funds
//! move. It does make live calls to OpenSea and the configured RPC.
//!
//! The vault password is read from the environment, never from argv, so it
//! stays out of shell history and process listings.
//!
//! Run from the repo root:
//!
//! ```text
//!   VAULT_PASSWORD='…' cargo run -p minter-core --example dry_run_mint -- \
//!       --slug <collection-slug> --wallets 5
//! ```
//!
//! Options: `--wallets N` (default 5), `--quantity N` (default 1),
//! `--phase N` (0-based stage index; default = auto-pick),
//! `--at <unix|RFC3339>` (schedule, to exercise the phase barrier),
//! `--wallet 0xabc…` (repeatable; overrides `--wallets`).

use std::sync::Arc;

use minter_core::api::{MintOptions, Session};
use minter_core::progress::{MintReporter, StdoutReporter};

struct Args {
    slug: String,
    wallets: usize,
    quantity: u32,
    phase: Option<usize>,
    at_time: Option<String>,
    explicit: Vec<String>,
}

fn parse_args() -> Result<Args, String> {
    let mut a = Args {
        slug: String::new(),
        wallets: 5,
        quantity: 1,
        phase: None,
        at_time: None,
        explicit: Vec::new(),
    };
    let argv: Vec<String> = std::env::args().skip(1).collect();
    let mut i = 0;
    while i < argv.len() {
        let key = argv[i].as_str();
        let value = || {
            argv.get(i + 1)
                .cloned()
                .ok_or_else(|| format!("{key} needs a value"))
        };
        match key {
            "--slug" => {
                a.slug = value()?;
                i += 2;
            }
            "--wallets" => {
                a.wallets = value()?.parse().map_err(|_| "--wallets must be a number")?;
                i += 2;
            }
            "--quantity" => {
                a.quantity = value()?.parse().map_err(|_| "--quantity must be a number")?;
                i += 2;
            }
            "--phase" => {
                a.phase = Some(value()?.parse().map_err(|_| "--phase must be a number")?);
                i += 2;
            }
            "--at" => {
                a.at_time = Some(value()?);
                i += 2;
            }
            "--wallet" => {
                a.explicit.push(value()?);
                i += 2;
            }
            other => return Err(format!("unknown argument: {other}")),
        }
    }
    if a.slug.trim().is_empty() {
        return Err("--slug is required".into());
    }
    Ok(a)
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args = match parse_args() {
        Ok(a) => a,
        Err(e) => {
            eprintln!("error: {e}");
            eprintln!(
                "\nusage: VAULT_PASSWORD='…' cargo run -p minter-core --example dry_run_mint -- \\\n         --slug <collection-slug> [--wallets 5] [--quantity 1] [--phase N] [--at <unix|RFC3339>]"
            );
            std::process::exit(2);
        }
    };

    let password = std::env::var("VAULT_PASSWORD").map_err(|_| {
        anyhow::anyhow!("set VAULT_PASSWORD in the environment (it is never read from argv)")
    })?;

    let mut session = Session::default_paths();
    if !session.vault_exists() {
        anyhow::bail!("no keys.vault in the current directory — run from the repo root");
    }
    let n = session.unlock(&password)?;
    println!("Vault unlocked: {n} wallet(s)");
    if !session.rpc_configured() {
        anyhow::bail!("no RPC configured (config.json / .env)");
    }

    // Pick the subset to dry-run. Explicit --wallet wins; otherwise the first N.
    let addresses: Vec<String> = if !args.explicit.is_empty() {
        args.explicit.clone()
    } else {
        session
            .signers
            .iter()
            .take(args.wallets)
            .map(|s| format!("{:?}", s.address()))
            .collect()
    };
    if addresses.is_empty() {
        anyhow::bail!("no wallets selected");
    }
    println!("Dry-run wallets ({}):", addresses.len());
    for (i, a) in addresses.iter().enumerate() {
        println!("  {}. {a}", i + 1);
    }

    let opts = MintOptions {
        slug: args.slug.clone(),
        quantity: args.quantity,
        // The whole point of this harness — the worker stops before signing.
        dry_run: true,
        auto_phase: args.phase.is_none(),
        phase_index: args.phase,
        at_time: args.at_time.clone(),
        wallet_addresses: Some(addresses),
        ..MintOptions::default()
    };

    println!(
        "\nStarting DRY RUN: slug={} quantity={} phase={} at={}\n",
        opts.slug,
        opts.quantity,
        opts.phase_index
            .map(|p| p.to_string())
            .unwrap_or_else(|| "auto".into()),
        opts.at_time.clone().unwrap_or_else(|| "phase start".into()),
    );

    let reporter: Arc<dyn MintReporter> = Arc::new(StdoutReporter { quiet: false });
    // `confirm` is only consulted for live runs; a dry run never gates on it.
    let summary = session.run_opensea_mint(opts, "", reporter).await?;

    println!("\n--- SUMMARY ---");
    println!("collection : {} ({})", summary.slug, summary.chain);
    println!("phase      : {}", summary.phase);
    println!("dry_run    : {}", summary.dry_run);
    println!("elapsed    : {} ms", summary.elapsed_ms);
    println!(
        "outcome    : {} ok / {} failed / {} total",
        summary.confirmed,
        summary.failed,
        summary.results.len()
    );
    for r in &summary.results {
        println!(
            "  {:?}  {:<12} {}",
            r.address,
            r.status.to_string(),
            r.error.clone().unwrap_or_default()
        );
    }
    if let Some(p) = &summary.export_json {
        println!("export json: {p}");
    }
    Ok(())
}
