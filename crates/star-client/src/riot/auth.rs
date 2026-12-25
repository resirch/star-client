use super::types::{EntitlementsResponse, LockfileData, RiotAuth};
use anyhow::{Context, Result};
use base64::Engine;
use std::time::Duration;

const LOCAL_RIOT_REQUEST_TIMEOUT: Duration = Duration::from_secs(5);

pub async fn authenticate(lockfile: &LockfileData) -> Result<RiotAuth> {
    let client = reqwest::Client::builder()
        .danger_accept_invalid_certs(true)
        .timeout(LOCAL_RIOT_REQUEST_TIMEOUT)
        .build()?;

    let basic_auth =
        base64::engine::general_purpose::STANDARD.encode(format!("riot:{}", lockfile.password));

    let url = format!("https://127.0.0.1:{}/entitlements/v1/token", lockfile.port);

    let http_resp = client
        .get(&url)
        .header("Authorization", format!("Basic {}", basic_auth))
        .send()
        .await
        .context("Failed to connect to Riot Client")?;

    let status = http_resp.status();
    if !status.is_success() {
        // The Riot Client returns 404 "Invalid URI format" for every endpoint until a
        // user has signed in and its plugins are loaded.
        let body = http_resp.text().await.unwrap_or_default();
        let message = serde_json::from_str::<serde_json::Value>(&body)
            .ok()
            .and_then(|v| v.get("message")?.as_str().map(str::to_owned))
            .unwrap_or(body);
        anyhow::bail!(
            "Entitlements not available ({}: {}). Is the Riot Client signed in?",
            status,
            message
        );
    }

    let resp: EntitlementsResponse = http_resp
        .json()
        .await
        .context("Failed to parse entitlements")?;

    let (region, shard) = detect_region_shard().unwrap_or(("na".into(), "na".into()));

    Ok(RiotAuth {
        puuid: resp.subject.clone(),
        lockfile: lockfile.clone(),
        access_token: resp.access_token,
        entitlements_token: resp.token,
        region,
        shard,
    })
}

fn detect_region_shard() -> Option<(String, String)> {
    let local_app_data = std::env::var("LOCALAPPDATA").ok()?;
    let log_path = std::path::PathBuf::from(&local_app_data)
        .join("VALORANT")
        .join("Saved")
        .join("Logs")
        .join("ShooterGame.log");

    parse_region_shard(&std::fs::read(&log_path).ok()?)
}

fn parse_region_shard(log: &[u8]) -> Option<(String, String)> {
    // The log can hold bytes that aren't valid text, which must not hide the region.
    let contents = String::from_utf8_lossy(log);
    let mut region = None;
    let mut shard = None;

    for line in contents.lines().rev() {
        if region.is_none() {
            if let Some(idx) = line.find("https://glz-") {
                let after = &line[idx + 12..];
                if let Some(dash) = after.find('-') {
                    region = Some(after[..dash].to_string());
                }
            }
        }
        if shard.is_none() {
            if let Some(idx) = line.find("https://pd.") {
                let after = &line[idx + 11..];
                if let Some(dot) = after.find('.') {
                    shard = Some(after[..dot].to_string());
                }
            }
        }
        if region.is_some() && shard.is_some() {
            break;
        }
    }

    match (region, shard) {
        (Some(r), Some(s)) => Some((r, s)),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::parse_region_shard;

    #[test]
    fn finds_the_region_in_a_log_with_invalid_text() {
        let log = b"name: \xff\xfe\nhttps://glz-eu-1.eu.a.pvp.net/x\nhttps://pd.eu.a.pvp.net/y\n";

        assert_eq!(
            parse_region_shard(log),
            Some(("eu".into(), "eu".into()))
        );
    }
}
