//! `bhai pair` and `bhai devices`: pairing a phone's own key with this machine, approved
//! here by matching a 6-digit code, and listing or revoking what was paired.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, bail};
use serde_json::{Value, json};
use tokio::io::AsyncBufReadExt as _;

use crate::config::Config;
use crate::machine;

fn home() -> Result<PathBuf> {
    Ok(PathBuf::from(
        std::env::var_os("HOME").context("bhai pair needs HOME")?,
    ))
}

/// The daemon's address, starting one for the configured relay when none runs.
async fn daemon(home: &std::path::Path, config: &Config) -> Result<machine::Running> {
    if let Some(running) = machine::running(home) {
        return Ok(running);
    }
    let Some(relay) = machine::relay_of(config).transpose()? else {
        bail!("no relay configured: set [remote] relay in ~/.config/bhai/config.toml");
    };
    machine::ensure(&relay);
    let until = Instant::now() + Duration::from_secs(10);
    while Instant::now() < until {
        if let Some(running) = machine::running(home) {
            return Ok(running);
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    bail!("no bhai daemon runs; start one with `bhai daemon run` or `bhai daemon install`")
}

/// `bhai pair`: show the pair link and its QR, then answer each phone that asks, until
/// one is approved, stdin ends or ctrl-c.
pub async fn pair() -> Result<()> {
    let home = home()?;
    let config = Config::load_global(Some(&home))?;
    let running = daemon(&home, &config).await?;
    let base = format!("http://127.0.0.1:{}", running.port);
    let http = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .build()?;
    let call = |request: reqwest::RequestBuilder| {
        request
            .header(crate::server::TOKEN_HEADER, &running.token)
            .timeout(Duration::from_secs(30))
    };
    // The link must name the relay the daemon is linked to, which phones reach it by.
    let mut relay = running.linked.clone();
    let until = Instant::now() + Duration::from_secs(15);
    while relay.is_none() && Instant::now() < until {
        tokio::time::sleep(Duration::from_millis(250)).await;
        relay = machine::running(&home).and_then(|r| r.linked);
    }
    let Some(relay) = relay else {
        bail!("the bhai daemon is not linked to a relay; see `bhai daemon status`");
    };
    let identity = crate::relay::Identity::load(&home.join(".bhai/control-key.pem"))?;
    let name = config.remote.name.clone().unwrap_or_else(machine::hostname);
    let link = crate::e2e::pair_link(&relay, &identity.public(), &name);
    // Open before showing the link, so a phone that scans at once is not turned away.
    call(http.post(format!("{base}/pair/open")))
        .send()
        .await?
        .error_for_status()?;
    for row in crate::relay::qr(&link)? {
        println!("{row}");
    }
    println!("{link}");
    println!(
        "Scan this with the bhai app to pair a phone with {name} (machine {}) through {relay}.",
        &identity.id()[..12]
    );
    println!("Waiting for a phone; ctrl-c to stop.");

    let mut stdin = tokio::io::BufReader::new(tokio::io::stdin()).lines();
    let mut asked: Vec<String> = Vec::new();
    let result = async {
        loop {
            let waiting: Value = call(http.get(format!("{base}/pair/waiting")))
                .send()
                .await?
                .error_for_status()?
                .json()
                .await?;
            let requests = waiting["requests"].as_array().cloned().unwrap_or_default();
            for request in requests {
                let Some(pairing) = request["pairing"].as_str().map(str::to_string) else {
                    continue;
                };
                if asked.contains(&pairing) {
                    continue;
                }
                asked.push(pairing.clone());
                let (device_name, device, code) = (
                    request["name"].as_str().unwrap_or_default(),
                    request["device"].as_str().unwrap_or_default(),
                    request["code"].as_str().unwrap_or_default(),
                );
                println!();
                println!("{device_name:?} (device {device}) asks to pair.");
                println!("code: {code}");
                println!("Does the phone show the same code? [y/N] ");
                let Some(line) = stdin.next_line().await? else {
                    bail!("no answer: stdin ended");
                };
                let approve = matches!(line.trim().to_ascii_lowercase().as_str(), "y" | "yes");
                let answer = call(http.post(format!("{base}/pair/decide")))
                    .json(&json!({ "pairing": pairing, "approve": approve }))
                    .send()
                    .await?;
                if !answer.status().is_success() {
                    println!("that request expired; ask again from the phone");
                    continue;
                }
                if approve {
                    println!("paired {device_name:?} as {device}");
                    return Ok(());
                }
                println!("refused");
            }
        }
    };
    let result = tokio::select! {
        result = result => result,
        _ = tokio::signal::ctrl_c() => Ok(()),
    };
    let _ = call(http.post(format!("{base}/pair/close"))).send().await;
    result
}

fn date(seconds: u64) -> String {
    chrono::DateTime::from_timestamp(seconds as i64, 0)
        .map(|at| {
            at.with_timezone(&chrono::Local)
                .format("%Y-%m-%d %H:%M")
                .to_string()
        })
        .unwrap_or_default()
}

/// `bhai devices`: every device paired with this machine.
pub fn list() -> Result<()> {
    let devices = crate::e2e::devices(&home()?)?;
    if devices.is_empty() {
        println!("no devices paired; pair one with `bhai pair`");
    }
    for device in devices {
        let revoked = device
            .revoked
            .map(|at| format!("  revoked {}", date(at)))
            .unwrap_or_default();
        println!(
            "{}  {}  paired {}{revoked}",
            device.id,
            device.name,
            date(device.created)
        );
    }
    Ok(())
}

/// `bhai devices revoke <id|name>`.
pub fn revoke(which: &str) -> Result<()> {
    let device = crate::e2e::revoke(&home()?, which)?;
    println!(
        "revoked {:?} ({}); the machine refuses it from its next request",
        device.name, device.id
    );
    Ok(())
}
