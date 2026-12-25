use crate::riot::api::RiotApiClient;
use anyhow::Result;

#[derive(Clone)]
pub struct MapInfo {
    pub name: String,
    /// Loading-screen image URL from valorant-api.com, when known.
    pub splash: Option<String>,
}

#[derive(Clone)]
pub struct MatchContext {
    pub map: MapInfo,
    pub queue: String,
    pub mode: String,
    pub server_id: String,
    /// How the match was created, e.g. "Matchmaking", "CustomGame" or
    /// "ShootingRange".
    pub provisioning_flow: String,
}

impl MatchContext {
    pub fn is_range(&self) -> bool {
        is_range_flow(&self.provisioning_flow)
    }
}

/// The Range has no queue of its own; Riot marks it by provisioning flow.
pub fn is_range_flow(provisioning_flow: &str) -> bool {
    provisioning_flow.eq_ignore_ascii_case("ShootingRange")
}

/// Whether a match is the Range, going by its map when Riot leaves the flow out.
pub fn is_range(provisioning_flow: Option<&str>, map_id: Option<&str>) -> bool {
    is_range_flow(&provisioning_flow_or_range(
        provisioning_flow.map(str::to_string),
        map_id.unwrap_or_default(),
    ))
}

/// Fills in the Range's flow from its map path ("/Game/Maps/Poveglia/Range")
/// when Riot leaves the provisioning flow out.
fn provisioning_flow_or_range(flow: Option<String>, map_id: &str) -> String {
    match flow.filter(|flow| !flow.is_empty()) {
        Some(flow) => flow,
        None if map_id.to_ascii_lowercase().ends_with("/range") => "ShootingRange".into(),
        None => String::new(),
    }
}

pub async fn fetch_pregame_context(
    api: &mut RiotApiClient,
    match_id: &str,
) -> Result<MatchContext> {
    let pregame = api.get_pregame_match(match_id).await?;
    let map_id = pregame.map_i_d.unwrap_or_default();

    Ok(MatchContext {
        map: resolve_map_name(api, &map_id).await,
        // Left empty when unknown so callers fall back to presence instead
        // of guessing a queue.
        queue: pregame.queue_i_d.unwrap_or_default(),
        mode: pregame.mode.unwrap_or_default(),
        server_id: pregame.game_pod_id.unwrap_or_default(),
        provisioning_flow: provisioning_flow_or_range(pregame.provisioning_flow_i_d, &map_id),
    })
}

pub async fn fetch_coregame_context(
    api: &mut RiotApiClient,
    match_id: &str,
) -> Result<MatchContext> {
    let coregame = api.get_coregame_match(match_id).await?;
    let queue = coregame.queue_id().unwrap_or_default().to_string();
    let map_id = coregame.map_i_d.unwrap_or_default();

    Ok(MatchContext {
        map: resolve_map_name(api, &map_id).await,
        queue,
        mode: coregame.mode_i_d.unwrap_or_default(),
        server_id: coregame.game_pod_id.unwrap_or_default(),
        provisioning_flow: provisioning_flow_or_range(coregame.provisioning_flow, &map_id),
    })
}

async fn resolve_map_name(api: &mut RiotApiClient, map_id: &str) -> MapInfo {
    let name = api
        .resolve_map(map_id)
        .await
        .unwrap_or_else(|| fallback_map_name(map_id).to_string());

    MapInfo {
        name,
        splash: api.map_splash(map_id),
    }
}

fn fallback_map_name(map_id: &str) -> &'static str {
    let map_id = map_id.to_ascii_lowercase();
    match map_id.as_str() {
        s if s.contains("ascent") => "Ascent",
        s if s.contains("bind") || s.contains("duality") => "Bind",
        s if s.contains("bonsai") => "Split",
        s if s.contains("triad") => "Haven",
        s if s.contains("port") => "Icebox",
        s if s.contains("foxtrot") => "Breeze",
        s if s.contains("canyon") => "Fracture",
        s if s.contains("pitt") => "Pearl",
        s if s.contains("jam") => "Lotus",
        s if s.contains("juliett") => "Sunset",
        s if s.contains("infinity") => "Abyss",
        s if s.contains("rook") => "Corrode",
        s if s.contains("plummet") => "Summit",
        s if s.contains("hurm") => "Team Deathmatch",
        _ => "Unknown",
    }
}

pub fn mode_display_name(mode_id: &str) -> &str {
    match mode_id {
        s if s.contains("competitive") => "Competitive",
        s if s.contains("unrated") => "Unrated",
        s if s.contains("spikerush") => "Spike Rush",
        s if s.contains("deathmatch") => "Deathmatch",
        s if s.contains("ggteam") => "Escalation",
        s if s.contains("swiftplay") => "Swiftplay",
        s if s.contains("hurm") => "Team Deathmatch",
        s if s.contains("premier") => "Premier",
        s if s.contains("gauntlet") => "Gauntlet",
        _ => "Unknown",
    }
}

#[cfg(test)]
mod tests {
    use super::{fallback_map_name, is_range_flow, provisioning_flow_or_range};

    #[test]
    fn detects_the_range_from_flow_or_map_path() {
        assert!(is_range_flow(&provisioning_flow_or_range(
            Some("ShootingRange".into()),
            ""
        )));
        assert!(is_range_flow(&provisioning_flow_or_range(
            None,
            "/Game/Maps/Poveglia/Range"
        )));
        assert!(!is_range_flow(&provisioning_flow_or_range(
            Some("Matchmaking".into()),
            "/Game/Maps/Ascent/Ascent"
        )));
    }

    #[test]
    fn fallback_resolves_recent_map_codenames_case_insensitively() {
        assert_eq!(fallback_map_name("/Game/Maps/Rook/Rook"), "Corrode");
        assert_eq!(fallback_map_name("/game/maps/plummet/plummet"), "Summit");
    }

    #[test]
    fn fallback_keeps_existing_map_codenames() {
        assert_eq!(fallback_map_name("/Game/Maps/Duality/Duality"), "Bind");
        assert_eq!(fallback_map_name("/Game/Maps/Infinity/Infinity"), "Abyss");
    }
}
