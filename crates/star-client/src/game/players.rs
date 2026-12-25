use crate::config::Config;
use crate::game::party;
use crate::game::teams;
use crate::riot::api::RiotApiClient;
use crate::riot::types::*;
use crate::stats::performance::{extract_player_performance, PerformanceStats};
use anyhow::Result;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Instant;

/// Finished matches whose player stats are kept, about 2 KB each.
const MATCH_STATS_CACHE_LIMIT: usize = 1000;

pub const OVERLAY_WEAPONS: &[&str] = &[
    "Vandal", "Phantom", "Operator", "Sheriff", "Spectre", "Classic",
];

#[derive(Debug, Default)]
struct EquippedSkin {
    name: String,
    level: usize,
    total_levels: usize,
    color: egui::Color32,
}

#[derive(Debug, Clone, Default)]
pub struct SeasonLookup {
    act_order: Vec<String>,
}

pub fn build_season_lookup(content: &ContentResponse) -> SeasonLookup {
    let mut lookup = SeasonLookup::default();
    let mut active_act_index = None;

    if let Some(seasons) = &content.seasons {
        for season in seasons {
            if season.season_type.as_deref() != Some("act") {
                continue;
            }

            let Some(season_id) = season.i_d.clone() else {
                continue;
            };

            lookup.act_order.push(season_id.clone());
            if season.is_active == Some(true) {
                active_act_index = lookup.act_order.len().checked_sub(1);
            }
        }
    }

    if active_act_index == Some(0) {
        lookup.act_order.reverse();
    }

    lookup
}

pub async fn fetch_pregame_players(
    api: &mut RiotApiClient,
    match_id: &str,
    _config: &Config,
) -> Result<Vec<PlayerDisplayData>> {
    tracing::debug!("Fetching pregame players for match_id={}", match_id);
    let pregame = api.get_pregame_match(match_id).await?;
    api.enter_match(match_id);
    if let Err(e) = api.fetch_agents().await {
        tracing::warn!("Failed to fetch agent data from valorant-api.com: {}", e);
    }

    let pregame_teams = pregame_match_teams(&pregame);
    let mut puuids: Vec<String> = Vec::new();
    for team in &pregame_teams {
        for p in &team.players {
            puuids.push(p.subject.clone());
        }
    }

    tracing::debug!(
        "Pregame roster puuids: {} across {} teams",
        puuids.len(),
        pregame_teams.len()
    );
    let names = api.get_names(&puuids).await;
    tracing::debug!("Pregame name service returned {} entries", names.len());
    let name_map: HashMap<String, &NameServiceEntry> =
        names.iter().map(|n| (n.subject.clone(), n)).collect();

    let mut players = Vec::new();
    for (team_index, team) in pregame_teams.iter().enumerate() {
        let team_id = roster_key_for_pregame_team(team, team_index);
        let side_team_id = team
            .team_i_d
            .clone()
            .filter(|id| teams::is_standard_team_id(id))
            .unwrap_or_default();
        for p in &team.players {
            let mut display = build_basic_player(&p.subject, &name_map);

            if let Some(identity) = &p.player_identity {
                display.account_level = identity.visible_account_level();
                display.is_incognito = identity.incognito.unwrap_or(false);
            }

            if let Some(char_id) = selected_character_id(p.character_i_d.as_deref()) {
                let (agent_name, agent_icon) = api.resolve_agent(char_id).await;
                display.agent_name = agent_name;
                display.agent_icon = agent_icon;
            }

            display.team_id = team_id.clone();
            display.roster_team_id = team_id.clone();
            display.side_team_id = side_team_id.clone();
            if let Some(party_id) = p.party_id.as_deref().filter(|id| !id.is_empty()) {
                display.party_id = party_id.to_string();
            }
            players.push(display);
        }
    }

    party::apply_match_party_ids(&mut players);
    capture_match_party_ids(&mut players);
    sanitize_roster_team_ids(&mut players);
    teams::apply_incognito_team_markers(&mut players, None);
    tracing::debug!("Built {} pregame PlayerDisplayData entries", players.len());
    Ok(players)
}

pub async fn fetch_coregame_players(
    api: &mut RiotApiClient,
    match_id: &str,
    config: &Config,
) -> Result<Vec<PlayerDisplayData>> {
    tracing::debug!("Fetching coregame players for match_id={}", match_id);
    let coregame = api.get_coregame_match(match_id).await?;
    api.enter_match(match_id);
    if let Err(e) = api.fetch_agents().await {
        tracing::warn!("Failed to fetch agent data from valorant-api.com: {}", e);
    }
    api.fetch_skin_levels(overlay_weapon_uuid(&config.overlay.weapon))
        .await
        .ok();

    let puuids: Vec<String> = coregame.players.iter().map(|p| p.subject.clone()).collect();
    tracing::debug!("Coregame player puuids: {}", puuids.len());
    let names = api.get_names(&puuids).await;
    tracing::debug!("Coregame name service returned {} entries", names.len());
    let name_map: HashMap<String, &NameServiceEntry> =
        names.iter().map(|n| (n.subject.clone(), n)).collect();

    // Players can swap agents in the Range, but the match keeps the agent
    // they loaded in with, so prefer the loadout's agent there and ask for it
    // on every poll.
    let in_range = crate::game::match_data::is_range(
        coregame.provisioning_flow.as_deref(),
        coregame.map_i_d.as_deref(),
    );
    let loadouts = if in_range {
        api.get_coregame_loadouts(match_id).await.ok()
    } else {
        api.get_match_loadouts(match_id, &puuids).await.ok()
    };
    tracing::debug!("Coregame loadouts available: {}", loadouts.is_some());

    let loadout_map: HashMap<String, &PlayerLoadout> = loadouts
        .as_ref()
        .map(|l| {
            l.loadouts
                .iter()
                .map(|lo| (lo.subject.clone(), lo))
                .collect()
        })
        .unwrap_or_default();

    let mut players = Vec::new();
    for p in &coregame.players {
        let mut display = build_basic_player(&p.subject, &name_map);

        if let Some(identity) = &p.player_identity {
            display.account_level = identity.visible_account_level();
            display.is_incognito = identity.incognito.unwrap_or(false);
        }

        let match_character = selected_character_id(p.character_i_d.as_deref());
        let loadout_character = loadout_map
            .get(&p.subject)
            .and_then(|loadout| selected_character_id(loadout.character_i_d.as_deref()));
        let character = if in_range {
            tracing::debug!(
                "Range agent for {}: match={:?}, loadout={:?}",
                &p.subject[..8.min(p.subject.len())],
                match_character,
                loadout_character
            );
            loadout_character.or(match_character)
        } else {
            match_character
        };
        if let Some(char_id) = character {
            let (agent_name, agent_icon) = api.resolve_agent(char_id).await;
            display.agent_name = agent_name;
            display.agent_icon = agent_icon;
        }

        display.team_id = p.team_i_d.clone().unwrap_or_default();
        if let Some(party_id) = p.party_id.as_deref().filter(|id| !id.is_empty()) {
            display.party_id = party_id.to_string();
        }

        if let Some(loadout) = loadout_map.get(&p.subject) {
            let skin = extract_weapon_skin(api, loadout, &config.overlay.weapon);
            display.skin_name = skin.name;
            display.skin_level = skin.level;
            display.skin_level_total = skin.total_levels;
            display.skin_color = skin.color;
        }

        players.push(display);
    }

    party::apply_match_party_ids(&mut players);
    capture_match_party_ids(&mut players);
    finalize_roster_team_ids_from_match_team(&mut players);
    teams::apply_incognito_team_markers(&mut players, None);
    tracing::debug!("Built {} coregame PlayerDisplayData entries", players.len());
    Ok(players)
}

/// Clears roster IDs that are not shared by exactly two players in the lobby.
pub fn sanitize_roster_team_ids(players: &mut [PlayerDisplayData]) {
    let mut counts: HashMap<String, usize> = HashMap::new();
    for player in players.iter() {
        if !player.roster_team_id.is_empty() {
            *counts.entry(player.roster_team_id.clone()).or_insert(0) += 1;
        }
    }

    for player in players.iter_mut() {
        if !player.roster_team_id.is_empty()
            && counts.get(&player.roster_team_id).copied() != Some(2)
        {
            player.roster_team_id.clear();
        }
    }
}

/// Records duo party IDs from the match payload for stable Gauntlet team grouping.
fn capture_match_party_ids(players: &mut [PlayerDisplayData]) {
    let mut counts: HashMap<String, usize> = HashMap::new();
    for player in players.iter() {
        if !player.party_id.is_empty() {
            *counts.entry(player.party_id.clone()).or_insert(0) += 1;
        }
    }

    for player in players.iter_mut() {
        player.match_party_id.clear();
        if counts.get(&player.party_id).copied() == Some(2) {
            player.match_party_id = player.party_id.clone();
        }
    }
}

fn roster_key_for_pregame_team(team: &PregameTeam, team_index: usize) -> String {
    let team_id = team.team_i_d.clone().unwrap_or_default();
    if !team_id.is_empty() && !teams::is_standard_team_id(&team_id) {
        return team_id;
    }
    format!("pregame-team:{team_index}")
}

pub fn roster_team_map_from_pregame(pregame: &PregameMatchResponse) -> HashMap<String, String> {
    let mut roster_by_puuid: HashMap<String, String> = HashMap::new();
    for (team_index, team) in pregame_match_teams(pregame).iter().enumerate() {
        let roster_key = roster_key_for_pregame_team(team, team_index);
        for player in &team.players {
            roster_by_puuid.insert(player.subject.clone(), roster_key.clone());
        }
    }
    roster_by_puuid
}

pub fn roster_team_map_from_players(players: &[PlayerDisplayData]) -> HashMap<String, String> {
    players
        .iter()
        .filter(|player| !player.roster_team_id.is_empty())
        .map(|player| (player.puuid.clone(), player.roster_team_id.clone()))
        .collect()
}

pub fn merge_roster_team_cache(
    cache: &mut HashMap<String, String>,
    extra: &HashMap<String, String>,
) {
    for (puuid, team_id) in extra {
        cache.insert(puuid.clone(), team_id.clone());
    }
}

pub fn apply_roster_team_cache(
    players: &mut [PlayerDisplayData],
    cache: &HashMap<String, String>,
) {
    for player in players.iter_mut() {
        if let Some(team_id) = cache.get(&player.puuid) {
            player.roster_team_id = team_id.clone();
        }
    }
}

pub async fn backfill_roster_teams_from_pregame(
    api: &mut RiotApiClient,
    pregame_match_id: &str,
    players: &mut [PlayerDisplayData],
) -> Result<HashMap<String, String>> {
    if pregame_match_id.is_empty() {
        return Ok(HashMap::new());
    }

    let pregame = api.get_pregame_match(pregame_match_id).await?;
    let roster_by_puuid = roster_team_map_from_pregame(&pregame);

    apply_roster_team_cache(players, &roster_by_puuid);
    sanitize_roster_team_ids(players);
    Ok(roster_by_puuid)
}

fn finalize_roster_team_ids_from_match_team(players: &mut [PlayerDisplayData]) {
    let mut counts: HashMap<String, usize> = HashMap::new();
    for player in players.iter() {
        if !player.team_id.is_empty() && !teams::is_standard_team_id(&player.team_id) {
            *counts.entry(player.team_id.clone()).or_insert(0) += 1;
        }
    }

    for player in players.iter_mut() {
        if player.roster_team_id.is_empty()
            && counts.get(&player.team_id).copied() == Some(2)
        {
            player.roster_team_id = player.team_id.clone();
        }
    }
}

fn pregame_match_teams(pregame: &PregameMatchResponse) -> Vec<PregameTeam> {
    let mut teams = pregame.teams.clone();
    let mut rostered_puuids: HashSet<String> = teams
        .iter()
        .flat_map(|team| team.players.iter().map(|player| player.subject.clone()))
        .collect();

    for extra in [&pregame.ally_team, &pregame.enemy_team] {
        if let Some(team) = extra {
            let has_new_players = team
                .players
                .iter()
                .any(|player| !rostered_puuids.contains(&player.subject));
            if has_new_players {
                teams.push(team.clone());
                for player in &team.players {
                    rostered_puuids.insert(player.subject.clone());
                }
            }
        }
    }

    if teams.is_empty() {
        if let Some(ally) = &pregame.ally_team {
            teams.push(ally.clone());
        }
        if let Some(enemy) = &pregame.enemy_team {
            teams.push(enemy.clone());
        }
    }

    teams
}

/// Marks players that share the local player's party using chat presences.
/// This ensures incognito party members have their `party_id` set so the
/// overlay can reveal their names (matching in-game behaviour).
pub async fn mark_party_from_presences(api: &RiotApiClient, players: &mut [PlayerDisplayData]) {
    if players.len() > teams::STANDARD_LOBBY_SIZE {
        return;
    }

    let presences = match api.get_valorant_presences().await {
        Ok(p) => p,
        Err(_) => return,
    };

    let local_puuid = api.puuid();
    let Some((_, local_presence)) = presences.iter().find(|(puuid, _)| puuid == local_puuid) else {
        return;
    };

    if local_presence.party_id.is_empty() {
        return;
    }

    let party_puuids: HashSet<&str> = presences
        .iter()
        .filter(|(_, presence)| presence.party_id == local_presence.party_id)
        .map(|(puuid, _)| puuid.as_str())
        .collect();

    apply_local_presence_party(
        players,
        local_puuid,
        &local_presence.party_id,
        &party_puuids,
    );
}

fn apply_local_presence_party(
    players: &mut [PlayerDisplayData],
    local_puuid: &str,
    local_party_id: &str,
    presence_party_puuids: &HashSet<&str>,
) {
    if local_party_id.is_empty() {
        return;
    }

    let roster_matches = players
        .iter()
        .filter(|player| presence_party_puuids.contains(player.puuid.as_str()))
        .count();
    if roster_matches < 2 {
        return;
    }

    let existing_local = players.iter().find(|player| player.puuid == local_puuid);
    let existing_party_id = existing_local
        .map(|player| player.party_id.clone())
        .unwrap_or_default();
    let party_number = local_presence_party_number(players, local_puuid);

    for player in players.iter_mut() {
        let in_presence_party = presence_party_puuids.contains(player.puuid.as_str());
        let in_existing_local_party = !existing_party_id.is_empty()
            && player.party_id == existing_party_id;
        if in_presence_party || in_existing_local_party {
            player.party_id = local_party_id.to_string();
            player.party_number = party_number;
        }
    }
}

fn local_presence_party_number(players: &[PlayerDisplayData], local_puuid: &str) -> i32 {
    players
        .iter()
        .find(|player| player.puuid == local_puuid && player.party_number > 0)
        .map(|player| player.party_number)
        .unwrap_or_else(|| {
            players
                .iter()
                .map(|player| player.party_number)
                .max()
                .unwrap_or(0)
                + 1
        })
        .max(1)
}

pub async fn fetch_menu_party_players(api: &mut RiotApiClient) -> Result<Vec<PlayerDisplayData>> {
    let presences = api.get_valorant_presences().await.unwrap_or_default();
    let local_puuid = api.puuid().to_string();
    let local_puuid = local_puuid.as_str();
    let local_presence = presences
        .iter()
        .find(|(puuid, _)| puuid == local_puuid)
        .map(|(_, presence)| presence);
    let local_party_id = local_presence
        .filter(|presence| !presence.party_id.is_empty())
        .map(|presence| presence.party_id.as_str())
        .unwrap_or_default();

    let mut party_puuids = Vec::new();
    party_puuids.push(local_puuid.to_string());
    if !local_party_id.is_empty() {
        party_puuids.extend(
            presences
                .iter()
                .filter(|(puuid, presence)| {
                    puuid.as_str() != local_puuid && presence.party_id == local_party_id
                })
                .map(|(puuid, _)| puuid.clone()),
        );
    }

    let names = api.get_names(&party_puuids).await;
    let name_map: HashMap<String, &NameServiceEntry> = names
        .iter()
        .map(|name| (name.subject.clone(), name))
        .collect();

    let mut players = Vec::with_capacity(party_puuids.len());
    for puuid in party_puuids {
        let mut display = build_basic_player(&puuid, &name_map);
        display.team_id = "party".to_string();
        display.party_id = local_party_id.to_string();
        if !local_party_id.is_empty() {
            display.party_number = 1;
        }
        players.push(display);
    }

    Ok(players)
}

fn selected_character_id(id: Option<&str>) -> Option<&str> {
    id.map(str::trim).filter(|id| !id.is_empty())
}

fn build_basic_player(
    puuid: &str,
    name_map: &HashMap<String, &NameServiceEntry>,
) -> PlayerDisplayData {
    let mut display = PlayerDisplayData {
        puuid: puuid.to_string(),
        ..Default::default()
    };

    if let Some(name_entry) = name_map.get(puuid) {
        display.game_name = name_entry
            .game_name
            .clone()
            .or_else(|| name_entry.display_name.clone())
            .unwrap_or_default();
        display.tag_line = name_entry.tag_line.clone().unwrap_or_default();
        display.incognito_display_name = name_entry
            .display_name
            .clone()
            .filter(|name| !name.is_empty())
            .unwrap_or_default();
    }

    display
}

pub async fn enrich_player(
    api: &RiotApiClient,
    player: &mut PlayerDisplayData,
    current_season: &Option<String>,
    season_lookup: &SeasonLookup,
) {
    if api.is_rate_limited() {
        player.retry_stats = true;
        return;
    }
    let last_limit = api.rate_limited_until();

    let puuid = player.puuid.clone();
    let short_id = &puuid[..8.min(puuid.len())];
    tracing::debug!(
        "Enriching player {} name='{}' tag='{}' season={}",
        short_id,
        player.game_name,
        player.tag_line,
        current_season.as_deref().unwrap_or("none")
    );

    let (mmr_ok, latest_comp_match_id) = match api.get_mmr(&puuid).await {
        Ok(mmr) => {
            let has_data = mmr.subject.is_some();
            if mmr.queue_skills.is_none() && has_data {
                tracing::debug!("MMR response has no queue_skills for {}", short_id);
            }
            extract_rank_data(player, &mmr, current_season, season_lookup);
            extract_latest_comp_update(player, mmr.latest_competitive_update.as_ref());
            (
                has_data,
                mmr.latest_competitive_update
                    .as_ref()
                    .and_then(|update| update.match_i_d.clone()),
            )
        }
        Err(e) => {
            tracing::warn!("Failed to fetch MMR for {}: {}", short_id, e);
            (false, None)
        }
    };

    let comp_ok = match api.get_competitive_updates(&puuid).await {
        Ok(updates) => {
            if !player.has_comp_update {
                extract_earned_rr(player, &updates);
            }
            extract_performance_from_matches(
                player,
                api,
                &updates,
                latest_comp_match_id.as_deref(),
                current_season,
            )
            .await;
            true
        }
        Err(e) => {
            tracing::warn!(
                "Failed to fetch competitive updates for {}: {}",
                short_id,
                e
            );
            false
        }
    };

    player.enriched |= mmr_ok || comp_ok;
    player.retry_stats = api.rate_limited_until() != last_limit;
}

fn extract_rank_data(
    display: &mut PlayerDisplayData,
    mmr: &MmrResponse,
    current_season: &Option<String>,
    season_lookup: &SeasonLookup,
) {
    if let Some(skills) = &mmr.queue_skills {
        if let Some(comp) = skills.get("competitive") {
            if let Some(seasonal) = &comp.seasonal_info_by_season_i_d {
                let season_ids = ordered_season_ids(seasonal, season_lookup);
                let total_wins: i32 = seasonal
                    .values()
                    .map(|info| info.number_of_wins.unwrap_or(0))
                    .sum();
                let total_games: i32 = seasonal
                    .values()
                    .map(|info| info.number_of_games.unwrap_or(0))
                    .sum();

                // Current season rank
                if let Some(season_id) = current_season {
                    if let Some(info) = seasonal.get(season_id) {
                        display.current_rank = info.competitive_tier.unwrap_or(0);
                        display.rank_name = rank_name(display.current_rank).to_string();
                        display.rr = info.ranking_in_tier.unwrap_or(0);
                        display.leaderboard_position = info.leaderboard_rank.unwrap_or(0);
                        display.current_act_games = info.number_of_games.unwrap_or(0);
                    }
                }

                display.wins = total_wins;
                display.games = total_games;
                if display.games > 0 {
                    display.winrate = (display.wins as f64 / display.games as f64) * 100.0;
                }

                // Peak rank across all seasons
                let mut peak_tier = 0i32;
                let mut prev_tier = 0i32;

                for season_id in &season_ids {
                    let Some(info) = seasonal.get(season_id) else {
                        continue;
                    };

                    let mut season_peak = info.competitive_tier.unwrap_or(0);
                    if let Some(wins_by_tier) = &info.wins_by_tier {
                        for (tier_str, _) in wins_by_tier {
                            if let Ok(tier) = tier_str.parse::<i32>() {
                                season_peak = season_peak.max(tier);
                            }
                        }
                    }

                    if season_peak >= peak_tier {
                        peak_tier = season_peak;
                    }
                }

                // Previous season: the closest completed act next to the current act.
                if let Some(current_sid) = current_season.as_deref() {
                    prev_tier = previous_rank_tier(seasonal, &season_ids, current_sid);
                }

                display.peak_rank = peak_tier;
                display.peak_rank_name = rank_name(peak_tier).to_string();
                display.previous_rank = prev_tier;
                display.previous_rank_name = rank_name(prev_tier).to_string();
            }
        }
    }

    if display.rank_name.is_empty() {
        display.rank_name = rank_name(display.current_rank).to_string();
    }
}

fn extract_latest_comp_update(
    player: &mut PlayerDisplayData,
    latest_update: Option<&CompetitiveUpdate>,
) {
    if let Some(update) = latest_update {
        apply_competitive_update(player, update);
    }
}

fn ordered_season_ids(
    seasonal: &HashMap<String, SeasonalInfo>,
    season_lookup: &SeasonLookup,
) -> Vec<String> {
    let mut season_ids = Vec::new();

    for season_id in &season_lookup.act_order {
        if seasonal.contains_key(season_id) {
            season_ids.push(season_id.clone());
        }
    }

    let mut remainder: Vec<String> = seasonal
        .keys()
        .filter(|season_id| !season_lookup.act_order.contains(*season_id))
        .cloned()
        .collect();
    remainder.sort();
    season_ids.extend(remainder);
    season_ids
}

fn previous_rank_tier(
    seasonal: &HashMap<String, SeasonalInfo>,
    season_ids: &[String],
    current_season: &str,
) -> i32 {
    let Some(current_index) = season_ids
        .iter()
        .position(|season_id| season_id == current_season)
    else {
        return 0;
    };

    let search: Box<dyn Iterator<Item = &String>> = if current_index == 0 {
        Box::new(season_ids.iter().skip(1))
    } else {
        Box::new(season_ids[..current_index].iter().rev())
    };

    for season_id in search {
        let Some(info) = seasonal.get(season_id) else {
            continue;
        };

        let tier = info.competitive_tier.unwrap_or(0);
        if tier > 0 {
            return tier;
        }
    }

    0
}

fn extract_earned_rr(player: &mut PlayerDisplayData, updates: &CompetitiveUpdatesResponse) {
    let short_id = player.puuid[..8.min(player.puuid.len())].to_string();
    tracing::debug!(
        "Competitive updates for {}: {} matches",
        short_id,
        updates.matches.len()
    );

    if let Some(first) = updates.matches.first() {
        apply_competitive_update(player, first);

        tracing::debug!(
            "Comp update for {}: earned_rr={:?} resolved_earned_rr={} afk_penalty={} tier_after={:?} tier_before={:?} rr_after={:?} rr_before={:?}",
            short_id,
            first.ranked_rating_earned,
            player.earned_rr,
            player.afk_penalty,
            first.tier_after_update,
            first.tier_before_update,
            first.ranked_rating_after_update,
            first.ranked_rating_before_update
        );
    }
}

fn apply_competitive_update(player: &mut PlayerDisplayData, update: &CompetitiveUpdate) {
    player.earned_rr = earned_rr_from_update(update).unwrap_or(0);
    player.afk_penalty = update.afk_penalty.unwrap_or(0);
    player.has_comp_update = true;

    // The mmr/v1/players endpoint returns 404 for every player while a match is
    // active, so fall back to the latest competitive update for the current rank
    // when MMR did not provide one.
    if player.current_rank == 0 {
        let tier = update
            .tier_after_update
            .or(update.competitive_tier)
            .unwrap_or(0);
        if tier > 0 {
            player.current_rank = tier;
            player.rank_name = rank_name(tier).to_string();
            if let Some(rr) = update.ranked_rating_after_update.or(update.ranking_in_tier) {
                player.rr = rr;
            }
            if tier > player.peak_rank {
                player.peak_rank = tier;
                player.peak_rank_name = rank_name(tier).to_string();
            }
        }
    }
}

fn earned_rr_from_update(update: &CompetitiveUpdate) -> Option<i32> {
    let afk_penalty = update.afk_penalty.unwrap_or(0);
    let derived_delta = match (
        update.ranked_rating_after_update,
        update.ranked_rating_before_update,
    ) {
        (Some(after), Some(before)) => Some((after - before) + afk_penalty),
        _ => None,
    };

    match (update.ranked_rating_earned, derived_delta) {
        (Some(earned), Some(derived)) if earned == 0 && derived != 0 => Some(derived),
        (Some(earned), _) => Some(earned),
        (None, Some(derived)) => Some(derived),
        (None, None) => None,
    }
}

/// The parts of one finished match that feed a player's K/D and HS%.
#[derive(Debug, Clone, Default, PartialEq)]
struct PlayerMatchStats {
    performance: Option<PerformanceStats>,
    /// Head, body and leg hits.
    shots: (i32, i32, i32),
}

/// PUUID -> stats for one finished match.
type MatchStats = Arc<HashMap<String, PlayerMatchStats>>;

/// Least-recently-used cache of finished matches. Their details never change,
/// and party members share matches with each other and from game to game.
#[derive(Default)]
struct MatchStatsCache {
    matches: HashMap<String, (Instant, MatchStats)>,
}

impl MatchStatsCache {
    fn get(&mut self, match_id: &str) -> Option<MatchStats> {
        let (last_used, stats) = self.matches.get_mut(match_id)?;
        *last_used = Instant::now();
        Some(Arc::clone(stats))
    }

    fn insert(&mut self, match_id: &str, stats: MatchStats, limit: usize) {
        self.matches
            .insert(match_id.to_string(), (Instant::now(), stats));
        while self.matches.len() > limit {
            let oldest = self
                .matches
                .iter()
                .min_by_key(|(_, (last_used, _))| *last_used)
                .map(|(match_id, _)| match_id.clone());
            let Some(oldest) = oldest else { break };
            self.matches.remove(&oldest);
        }
    }
}

fn match_stats_cache() -> &'static Mutex<MatchStatsCache> {
    static CACHE: OnceLock<Mutex<MatchStatsCache>> = OnceLock::new();
    CACHE.get_or_init(Default::default)
}

/// Stats for every player in a finished match, downloaded at most once.
/// Failed downloads are not cached, so they are retried on the next lookup.
async fn fetch_match_stats(api: &RiotApiClient, match_id: &str) -> Result<MatchStats> {
    let cached = match_stats_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(match_id);
    if let Some(stats) = cached {
        return Ok(stats);
    }

    let details = api.get_match_details(match_id).await?;
    let stats = Arc::new(summarize_match(&details));
    match_stats_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(match_id, Arc::clone(&stats), MATCH_STATS_CACHE_LIMIT);
    Ok(stats)
}

fn summarize_match(details: &MatchDetailsResponse) -> HashMap<String, PlayerMatchStats> {
    details
        .players
        .iter()
        .map(|player| {
            let stats = PlayerMatchStats {
                performance: extract_player_performance(details, &player.subject),
                shots: aggregate_damage(details, &player.subject),
            };
            (player.subject.clone(), stats)
        })
        .collect()
}

async fn extract_performance_from_matches(
    display: &mut PlayerDisplayData,
    api: &RiotApiClient,
    updates: &CompetitiveUpdatesResponse,
    latest_comp_match_id: Option<&str>,
    current_season: &Option<String>,
) {
    // Collect match IDs from the current act
    let act_match_ids: Vec<String> = if let Some(season_id) = current_season {
        updates
            .matches
            .iter()
            .filter(|u| u.season_i_d.as_deref() == Some(season_id))
            .filter_map(|u| u.match_i_d.clone())
            .filter(|id| !id.is_empty())
            .collect()
    } else {
        Vec::new()
    };

    if !act_match_ids.is_empty() {
        // Fetch match details for all current-act matches concurrently
        let futs: Vec<_> = act_match_ids
            .iter()
            .map(|id| fetch_match_stats(api, id))
            .collect();
        let results = futures_util::future::join_all(futs).await;

        let mut total_kills = 0i32;
        let mut total_deaths = 0i32;
        let mut total_hs = 0i32;
        let mut total_bs = 0i32;
        let mut total_ls = 0i32;
        let mut match_count = 0;

        for result in results {
            let Ok(stats) = result else { continue };
            let Some(player) = stats.get(&display.puuid) else {
                continue;
            };
            if let Some(perf) = &player.performance {
                total_kills += perf.kills;
                total_deaths += perf.deaths;
                match_count += 1;
            }
            let (hs, bs, ls) = player.shots;
            total_hs += hs;
            total_bs += bs;
            total_ls += ls;
        }

        if match_count > 0 {
            let deaths = total_deaths.max(1);
            display.kd = (total_kills as f64 / deaths as f64 * 100.0).round() / 100.0;

            let total_shots = total_hs + total_bs + total_ls;
            if total_shots > 0 {
                display.headshot_percent =
                    (total_hs as f64 / total_shots as f64 * 100.0 * 10.0).round() / 10.0;
            }
            return;
        }
    }

    // Fallback: use single most recent match if no act matches found
    let mut match_id = preferred_recent_match_id(latest_comp_match_id, updates, None);
    if match_id.is_none() {
        let history = api.get_match_history(&display.puuid).await.ok();
        match_id = preferred_recent_match_id(latest_comp_match_id, updates, history.as_ref());
    }

    let Some(match_id) = match_id else {
        return;
    };

    if let Ok(stats) = fetch_match_stats(api, &match_id).await {
        if let Some(player) = stats.get(&display.puuid) {
            apply_match_performance(display, player);
        }
    }
}

fn preferred_recent_match_id(
    latest_comp_match_id: Option<&str>,
    updates: &CompetitiveUpdatesResponse,
    fallback_history: Option<&serde_json::Value>,
) -> Option<String> {
    latest_comp_match_id
        .filter(|match_id| !match_id.is_empty())
        .map(str::to_owned)
        .or_else(|| {
            updates
                .matches
                .iter()
                .find_map(|update| update.match_i_d.as_deref())
                .filter(|match_id| !match_id.is_empty())
                .map(str::to_owned)
        })
        .or_else(|| fallback_history.and_then(latest_match_id_from_history))
}

fn latest_match_id_from_history(history: &serde_json::Value) -> Option<String> {
    history
        .get("History")?
        .as_array()?
        .iter()
        .find_map(|entry| entry.get("MatchID")?.as_str())
        .filter(|match_id| !match_id.is_empty())
        .map(str::to_owned)
}

fn apply_match_performance(display: &mut PlayerDisplayData, stats: &PlayerMatchStats) {
    if let Some(performance) = &stats.performance {
        display.kd = performance.kd;
    }

    let (hs, bs, ls) = stats.shots;
    let total = hs + bs + ls;
    if total > 0 {
        display.headshot_percent = (hs as f64 / total as f64 * 100.0 * 10.0).round() / 10.0;
    }
}

fn aggregate_damage(details: &MatchDetailsResponse, puuid: &str) -> (i32, i32, i32) {
    let mut hs = 0i32;
    let mut bs = 0i32;
    let mut ls = 0i32;

    if let Some(rounds) = &details.round_results {
        for round in rounds {
            if let Some(stats) = &round.player_stats {
                for ps in stats {
                    if ps.subject == puuid {
                        if let Some(damages) = &ps.damage {
                            for d in damages {
                                hs += d.headshots.unwrap_or(0);
                                bs += d.bodyshots.unwrap_or(0);
                                ls += d.legshots.unwrap_or(0);
                            }
                        }
                    }
                }
            }
        }
    }

    (hs, bs, ls)
}

fn extract_weapon_skin(
    api: &RiotApiClient,
    loadout: &PlayerLoadout,
    weapon_name: &str,
) -> EquippedSkin {
    let weapon_name = normalize_overlay_weapon(weapon_name);
    let weapon_uuid = overlay_weapon_uuid(weapon_name);

    if let Some(items) = loadout.items() {
        if let Some(item) = items.get(weapon_uuid) {
            if let Some(sockets) = &item.sockets {
                for socket in sockets.values() {
                    if let Some(socket_item) = &socket.item {
                        if let Some(id) = &socket_item.i_d {
                            if let Some(skin) = api.get_skin_level_info(id) {
                                return EquippedSkin {
                                    name: skin.skin_name.clone(),
                                    level: skin.level,
                                    total_levels: skin.total_levels,
                                    color: skin.color,
                                };
                            }

                            let name = api.get_skin_name(id);
                            if name != "Unknown" {
                                return EquippedSkin {
                                    name,
                                    color: skin_tier_color(None),
                                    ..Default::default()
                                };
                            }
                        }
                    }
                }
            }
        }
    }

    EquippedSkin {
        name: standard_skin_name(weapon_name),
        color: skin_tier_color(None),
        ..Default::default()
    }
}

pub fn normalize_overlay_weapon(name: &str) -> &'static str {
    let trimmed = name.trim();
    OVERLAY_WEAPONS
        .iter()
        .copied()
        .find(|option| option.eq_ignore_ascii_case(trimmed))
        .unwrap_or("Vandal")
}

pub fn overlay_weapon_uuid(weapon_name: &str) -> &'static str {
    match normalize_overlay_weapon(weapon_name) {
        "Vandal" => "9c82e19d-4575-0200-1a81-3eacf00cf872",
        "Phantom" => "ee8e8d15-496b-07ac-e5f6-8fae5d4c7b1a",
        "Operator" => "a03b24d3-4319-996d-0f8c-94bbfba1dfc7",
        "Sheriff" => "e336c6b8-418d-9340-d77f-7a9e4cfe0702",
        "Spectre" => "462080d1-4035-2937-7c09-27aa2a5c27a7",
        "Classic" => "29a0cfab-485b-f5d5-779a-b59f85e204a8",
        _ => "9c82e19d-4575-0200-1a81-3eacf00cf872",
    }
}

fn standard_skin_name(weapon_name: &str) -> String {
    let weapon_name = weapon_name.trim();
    if weapon_name.is_empty() {
        "Standard".to_string()
    } else {
        format!("Standard {weapon_name}")
    }
}

#[cfg(test)]
mod tests {
    use super::{
        apply_competitive_update, apply_local_presence_party, build_season_lookup,
        earned_rr_from_update, extract_latest_comp_update, extract_rank_data,
        local_presence_party_number, normalize_overlay_weapon, preferred_recent_match_id,
        roster_team_map_from_pregame, sanitize_roster_team_ids, selected_character_id,
        summarize_match, MatchStatsCache, SeasonLookup,
    };
    use crate::riot::types::{
        CompetitiveUpdate, CompetitiveUpdatesResponse, ContentResponse, ContentSeason, MmrResponse,
        PlayerDisplayData, PregameMatchResponse, PregamePlayer, PregameTeam, QueueSkill,
        SeasonalInfo,
    };
    use serde_json::json;
    use std::collections::{HashMap, HashSet};

    #[test]
    fn match_summary_keeps_each_players_kills_deaths_and_shots() {
        let details = serde_json::from_value(json!({
            "matchInfo": { "matchId": "m", "mapId": "map" },
            "players": [
                { "subject": "a", "stats": { "kills": 20, "deaths": 10 } },
                { "subject": "b" }
            ],
            "roundResults": [{ "playerStats": [
                { "subject": "a", "damage": [
                    { "headshots": 1, "bodyshots": 2, "legshots": 3 },
                    { "headshots": 1 }
                ] },
                { "subject": "b", "damage": [{ "bodyshots": 4 }] }
            ] }]
        }))
        .unwrap();

        let stats = summarize_match(&details);

        let performance = stats["a"].performance.as_ref().unwrap();
        assert_eq!((performance.kills, performance.deaths), (20, 10));
        assert_eq!(stats["a"].shots, (2, 2, 3));
        assert_eq!(stats["b"].performance, None);
        assert_eq!(stats["b"].shots, (0, 4, 0));
    }

    #[test]
    fn match_stats_cache_drops_the_least_recently_used_match() {
        let mut cache = MatchStatsCache::default();
        let pause = || std::thread::sleep(std::time::Duration::from_millis(2));
        cache.insert("party", Default::default(), 2);
        pause();
        cache.insert("stranger", Default::default(), 2);
        pause();
        assert!(cache.get("party").is_some());
        pause();
        cache.insert("new", Default::default(), 2);

        assert!(cache.get("party").is_some());
        assert!(cache.get("stranger").is_none());
        assert!(cache.get("new").is_some());
    }

    #[test]
    fn selected_character_id_ignores_unpicked_agents() {
        assert_eq!(selected_character_id(None), None);
        assert_eq!(selected_character_id(Some("")), None);
        assert_eq!(selected_character_id(Some("   ")), None);
        assert_eq!(
            selected_character_id(Some("add6443a-41bd-e414-f6ad-e58d267f4e95")),
            Some("add6443a-41bd-e414-f6ad-e58d267f4e95")
        );
    }

    #[test]
    fn local_presence_party_number_uses_next_available_number() {
        let players = vec![
            PlayerDisplayData {
                puuid: "local".into(),
                ..Default::default()
            },
            PlayerDisplayData {
                puuid: "party-mate".into(),
                ..Default::default()
            },
            PlayerDisplayData {
                puuid: "other-party-a".into(),
                party_number: 1,
                ..Default::default()
            },
            PlayerDisplayData {
                puuid: "other-party-b".into(),
                party_number: 1,
                ..Default::default()
            },
        ];
        assert_eq!(local_presence_party_number(&players, "local"), 2);
    }

    #[test]
    fn local_presence_party_number_keeps_existing_local_party_number() {
        let players = vec![
            PlayerDisplayData {
                puuid: "local".into(),
                party_number: 3,
                ..Default::default()
            },
            PlayerDisplayData {
                puuid: "other-party".into(),
                party_number: 1,
                ..Default::default()
            },
        ];
        assert_eq!(local_presence_party_number(&players, "local"), 3);
    }

    #[test]
    fn presence_party_requires_two_roster_members() {
        let mut players = vec![
            PlayerDisplayData {
                puuid: "local".into(),
                party_id: "carried".into(),
                party_number: 1,
                ..Default::default()
            },
            PlayerDisplayData {
                puuid: "mate".into(),
                party_id: "carried".into(),
                party_number: 1,
                ..Default::default()
            },
        ];
        let presence_party = HashSet::from(["local"]);

        apply_local_presence_party(&mut players, "local", "live-party", &presence_party);

        assert_eq!(players[0].party_id, "carried");
        assert_eq!(players[1].party_id, "carried");
        assert_eq!(players[0].party_number, 1);
        assert_eq!(players[1].party_number, 1);
    }

    #[test]
    fn presence_party_does_not_merge_unrelated_players_by_party_number() {
        let mut players = vec![
            PlayerDisplayData {
                puuid: "local".into(),
                party_id: "carried".into(),
                match_party_id: "match-local".into(),
                party_number: 1,
                ..Default::default()
            },
            PlayerDisplayData {
                puuid: "mate".into(),
                party_id: "carried".into(),
                match_party_id: "match-local".into(),
                party_number: 1,
                ..Default::default()
            },
            PlayerDisplayData {
                puuid: "other-a".into(),
                party_id: "other".into(),
                match_party_id: "match-other".into(),
                party_number: 1,
                ..Default::default()
            },
            PlayerDisplayData {
                puuid: "other-b".into(),
                party_id: "other".into(),
                match_party_id: "match-other".into(),
                party_number: 1,
                ..Default::default()
            },
        ];
        let presence_party = HashSet::from(["local", "mate"]);

        apply_local_presence_party(&mut players, "local", "live-party", &presence_party);

        assert_eq!(players[0].party_id, "live-party");
        assert_eq!(players[1].party_id, "live-party");
        assert_eq!(players[2].party_id, "other");
        assert_eq!(players[3].party_id, "other");
        assert_eq!(players[0].match_party_id, "match-local");
        assert_eq!(players[2].match_party_id, "match-other");
    }

    #[test]
    fn presence_party_keeps_existing_local_mates_missing_from_presence() {
        let mut players = vec![
            PlayerDisplayData {
                puuid: "local".into(),
                party_id: "carried".into(),
                party_number: 1,
                ..Default::default()
            },
            PlayerDisplayData {
                puuid: "offline-mate".into(),
                party_id: "carried".into(),
                party_number: 1,
                ..Default::default()
            },
            PlayerDisplayData {
                puuid: "online-mate".into(),
                ..Default::default()
            },
        ];
        let presence_party = HashSet::from(["local", "online-mate"]);

        apply_local_presence_party(&mut players, "local", "live-party", &presence_party);

        assert_eq!(players[0].party_id, "live-party");
        assert_eq!(players[1].party_id, "live-party");
        assert_eq!(players[2].party_id, "live-party");
        assert_eq!(players[0].party_number, 1);
        assert_eq!(players[1].party_number, 1);
        assert_eq!(players[2].party_number, 1);
    }

    #[test]
    fn pregame_roster_map_uses_team_index_when_team_id_is_blue_or_red() {
        let pregame = PregameMatchResponse {
            i_d: "match".into(),
            map_i_d: None,
            mode: None,
            queue_i_d: None,
            provisioning_flow_i_d: None,
            game_pod_id: None,
            teams: vec![
                PregameTeam {
                    team_i_d: Some("Blue".into()),
                    players: vec![
                        PregamePlayer {
                            subject: "a".into(),
                            character_i_d: None,
                            character_selection_state: None,
                            player_identity: None,
                            is_captain: None,
                            party_id: None,
                        },
                        PregamePlayer {
                            subject: "b".into(),
                            character_i_d: None,
                            character_selection_state: None,
                            player_identity: None,
                            is_captain: None,
                            party_id: None,
                        },
                    ],
                },
                PregameTeam {
                    team_i_d: Some("Blue".into()),
                    players: vec![
                        PregamePlayer {
                            subject: "c".into(),
                            character_i_d: None,
                            character_selection_state: None,
                            player_identity: None,
                            is_captain: None,
                            party_id: None,
                        },
                        PregamePlayer {
                            subject: "d".into(),
                            character_i_d: None,
                            character_selection_state: None,
                            player_identity: None,
                            is_captain: None,
                            party_id: None,
                        },
                    ],
                },
            ],
            ally_team: None,
            enemy_team: None,
        };

        let roster = roster_team_map_from_pregame(&pregame);
        assert_eq!(roster.get("a"), roster.get("b"));
        assert_eq!(roster.get("c"), roster.get("d"));
        assert_ne!(roster.get("a"), roster.get("c"));

        let mut players = vec![
            PlayerDisplayData {
                puuid: "a".into(),
                ..Default::default()
            },
            PlayerDisplayData {
                puuid: "b".into(),
                ..Default::default()
            },
            PlayerDisplayData {
                puuid: "c".into(),
                ..Default::default()
            },
            PlayerDisplayData {
                puuid: "d".into(),
                ..Default::default()
            },
        ];
        for player in &mut players {
            if let Some(team_id) = roster.get(&player.puuid) {
                player.roster_team_id = team_id.clone();
            }
        }
        sanitize_roster_team_ids(&mut players);
        assert!(!players[0].roster_team_id.is_empty());
        assert_eq!(players[0].roster_team_id, players[1].roster_team_id);
        assert_eq!(players[2].roster_team_id, players[3].roster_team_id);
    }

    #[test]
    fn finds_previous_rank_when_current_act_is_last() {
        let mut seasonal = HashMap::new();
        seasonal.insert(
            "act-1".to_string(),
            SeasonalInfo {
                competitive_tier: Some(17),
                ..Default::default()
            },
        );
        seasonal.insert(
            "act-2".to_string(),
            SeasonalInfo {
                competitive_tier: Some(20),
                ..Default::default()
            },
        );

        let mmr = MmrResponse {
            queue_skills: Some(HashMap::from([(
                "competitive".to_string(),
                QueueSkill {
                    seasonal_info_by_season_i_d: Some(seasonal),
                    ..Default::default()
                },
            )])),
            ..Default::default()
        };

        let lookup = build_season_lookup(&ContentResponse {
            seasons: Some(vec![
                ContentSeason {
                    i_d: Some("act-1".to_string()),
                    name: Some("Episode 8 Act 3".to_string()),
                    is_active: Some(false),
                    season_type: Some("act".to_string()),
                },
                ContentSeason {
                    i_d: Some("act-2".to_string()),
                    name: Some("Episode 9 Act 1".to_string()),
                    is_active: Some(true),
                    season_type: Some("act".to_string()),
                },
            ]),
        });

        let mut player = PlayerDisplayData::default();
        extract_rank_data(&mut player, &mmr, &Some("act-2".to_string()), &lookup);

        assert_eq!(player.peak_rank, 20);
        assert_eq!(player.previous_rank, 17);
    }

    #[test]
    fn winrate_uses_total_comp_history_and_tracks_current_act_games() {
        let mut seasonal = HashMap::new();
        seasonal.insert(
            "act-1".to_string(),
            SeasonalInfo {
                number_of_wins: Some(18),
                number_of_games: Some(30),
                competitive_tier: Some(17),
                ..Default::default()
            },
        );
        seasonal.insert(
            "act-2".to_string(),
            SeasonalInfo {
                number_of_wins: Some(10),
                number_of_games: Some(20),
                competitive_tier: Some(20),
                ..Default::default()
            },
        );

        let mmr = MmrResponse {
            queue_skills: Some(HashMap::from([(
                "competitive".to_string(),
                QueueSkill {
                    seasonal_info_by_season_i_d: Some(seasonal),
                    ..Default::default()
                },
            )])),
            ..Default::default()
        };

        let lookup = build_season_lookup(&ContentResponse {
            seasons: Some(vec![
                ContentSeason {
                    i_d: Some("act-1".to_string()),
                    name: Some("Episode 8 Act 3".to_string()),
                    is_active: Some(false),
                    season_type: Some("act".to_string()),
                },
                ContentSeason {
                    i_d: Some("act-2".to_string()),
                    name: Some("Episode 9 Act 1".to_string()),
                    is_active: Some(true),
                    season_type: Some("act".to_string()),
                },
            ]),
        });

        let mut player = PlayerDisplayData::default();
        extract_rank_data(&mut player, &mmr, &Some("act-2".to_string()), &lookup);

        assert_eq!(player.wins, 28);
        assert_eq!(player.games, 50);
        assert_eq!(player.current_act_games, 20);
        assert!((player.winrate - 56.0).abs() < 1e-9);
    }

    #[test]
    fn finds_previous_rank_when_current_act_is_first() {
        let mut seasonal = HashMap::new();
        seasonal.insert(
            "act-1".to_string(),
            SeasonalInfo {
                competitive_tier: Some(17),
                ..Default::default()
            },
        );
        seasonal.insert(
            "act-2".to_string(),
            SeasonalInfo {
                competitive_tier: Some(20),
                ..Default::default()
            },
        );

        let mmr = MmrResponse {
            queue_skills: Some(HashMap::from([(
                "competitive".to_string(),
                QueueSkill {
                    seasonal_info_by_season_i_d: Some(seasonal),
                    ..Default::default()
                },
            )])),
            ..Default::default()
        };

        let lookup = build_season_lookup(&ContentResponse {
            seasons: Some(vec![
                ContentSeason {
                    i_d: Some("act-2".to_string()),
                    name: Some("Episode 9 Act 1".to_string()),
                    is_active: Some(true),
                    season_type: Some("act".to_string()),
                },
                ContentSeason {
                    i_d: Some("act-1".to_string()),
                    name: Some("Episode 8 Act 3".to_string()),
                    is_active: Some(false),
                    season_type: Some("act".to_string()),
                },
            ]),
        });

        let mut player = PlayerDisplayData::default();
        extract_rank_data(&mut player, &mmr, &Some("act-2".to_string()), &lookup);

        assert_eq!(player.previous_rank, 17);
    }

    #[test]
    fn falls_back_when_no_content_lookup_exists() {
        let lookup = SeasonLookup::default();
        let mut seasonal = HashMap::new();
        seasonal.insert(
            "zzz".to_string(),
            SeasonalInfo {
                competitive_tier: Some(12),
                ..Default::default()
            },
        );

        let mmr = MmrResponse {
            queue_skills: Some(HashMap::from([(
                "competitive".to_string(),
                QueueSkill {
                    seasonal_info_by_season_i_d: Some(seasonal),
                    ..Default::default()
                },
            )])),
            ..Default::default()
        };

        let mut player = PlayerDisplayData::default();
        extract_rank_data(&mut player, &mmr, &None, &lookup);

        assert_eq!(player.peak_rank, 12);
        assert_eq!(player.previous_rank, 0);
    }

    #[test]
    fn normalizes_overlay_weapon_choices() {
        assert_eq!(normalize_overlay_weapon("phantom"), "Phantom");
        assert_eq!(normalize_overlay_weapon("unknown"), "Vandal");
    }

    #[test]
    fn keeps_direct_earned_rr_when_present() {
        let update = CompetitiveUpdate {
            ranked_rating_earned: Some(18),
            ranked_rating_after_update: Some(62),
            ranked_rating_before_update: Some(44),
            afk_penalty: Some(0),
            ..Default::default()
        };

        assert_eq!(earned_rr_from_update(&update), Some(18));
    }

    #[test]
    fn reconstructs_earned_rr_from_progress_when_direct_value_is_zero() {
        let update = CompetitiveUpdate {
            ranked_rating_earned: Some(0),
            ranked_rating_after_update: Some(71),
            ranked_rating_before_update: Some(55),
            afk_penalty: Some(0),
            ..Default::default()
        };

        assert_eq!(earned_rr_from_update(&update), Some(16));
    }

    #[test]
    fn reconstructs_pre_penalty_rr_from_progress_and_afk_penalty() {
        let update = CompetitiveUpdate {
            ranked_rating_earned: Some(0),
            ranked_rating_after_update: Some(42),
            ranked_rating_before_update: Some(50),
            afk_penalty: Some(8),
            ..Default::default()
        };

        assert_eq!(earned_rr_from_update(&update), Some(0));
    }

    #[test]
    fn extracts_delta_rr_from_latest_mmr_update() {
        let mut player = PlayerDisplayData::default();
        let update = CompetitiveUpdate {
            ranked_rating_earned: Some(-17),
            afk_penalty: Some(0),
            ..Default::default()
        };

        extract_latest_comp_update(&mut player, Some(&update));

        assert!(player.has_comp_update);
        assert_eq!(player.earned_rr, -17);
        assert_eq!(player.afk_penalty, 0);
    }

    #[test]
    fn apply_competitive_update_reconstructs_from_progress() {
        let mut player = PlayerDisplayData::default();
        let update = CompetitiveUpdate {
            ranked_rating_earned: Some(0),
            ranked_rating_after_update: Some(63),
            ranked_rating_before_update: Some(44),
            afk_penalty: Some(0),
            ..Default::default()
        };

        apply_competitive_update(&mut player, &update);

        assert!(player.has_comp_update);
        assert_eq!(player.earned_rr, 19);
    }

    #[test]
    fn preferred_recent_match_id_prefers_latest_comp_match() {
        let updates = CompetitiveUpdatesResponse {
            matches: vec![CompetitiveUpdate {
                match_i_d: Some("comp-from-updates".into()),
                ..Default::default()
            }],
            subject: None,
        };
        let history = json!({
            "History": [
                { "MatchID": "latest-overall" }
            ]
        });

        let match_id =
            preferred_recent_match_id(Some("latest-comp"), &updates, Some(&history)).unwrap();

        assert_eq!(match_id, "latest-comp");
    }

    #[test]
    fn preferred_recent_match_id_falls_back_to_latest_match_history() {
        let updates = CompetitiveUpdatesResponse {
            matches: Vec::new(),
            subject: None,
        };
        let history = json!({
            "History": [
                { "MatchID": "latest-overall" }
            ]
        });

        let match_id = preferred_recent_match_id(None, &updates, Some(&history)).unwrap();

        assert_eq!(match_id, "latest-overall");
    }

    #[test]
    fn hidden_account_levels_stay_hidden() {
        let identity = |hide: bool| -> crate::riot::types::PlayerIdentity {
            serde_json::from_value(serde_json::json!({
                "AccountLevel": 321,
                "HideAccountLevel": hide,
            }))
            .unwrap()
        };

        assert_eq!(identity(true).visible_account_level(), 0);
        assert_eq!(identity(false).visible_account_level(), 321);
    }
}
