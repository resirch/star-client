use crate::config::Config;
use crate::discord::activity::SelfPresence;
use crate::game::history::{EncounterRecord, PlayerHistory};
use crate::game::match_data::{self, MatchContext};
use crate::game::teams;
use crate::game::party;
use crate::game::players;
use crate::game::state::{self, GameState};
use crate::riot::api::RiotApiClient;
use crate::riot::types::{PlayerDisplayData, PrivatePresence};
use crate::star::client::StarClient;
use crate::star::presence;
use anyhow::Result;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tokio::sync::RwLock;

pub struct AppState {
    pub config: Config,
    pub game_state: GameState,
    pub players: Vec<PlayerDisplayData>,
    pub match_context: Option<MatchContext>,
    pub auto_visible: bool,
    pub last_match_id: String,
    /// Last agent-select match id (used to recover Gauntlet duo teams in coregame).
    pub pregame_match_id: String,
    /// PUUID -> pregame team id (duo grouping), cached for the current match.
    pub roster_team_by_puuid: HashMap<String, String>,
    pub local_puuid: String,
    /// Rounds completed in `last_match_id`, from presence; drives side colors.
    pub rounds_played: Option<u32>,
    /// Local player's Valorant presence, refreshed each poll for Discord RPC.
    pub self_presence: Option<SelfPresence>,
    pub self_presence_updated: Option<std::time::Instant>,
}

impl AppState {
    /// Whether Red/Blue currently play the opposite sides from where they started.
    pub fn sides_swapped(&self) -> bool {
        matches!(self.game_state, GameState::Ingame { .. })
            && self
                .rounds_played
                .is_some_and(|rounds| teams::sides_swapped(rounds, self.match_context.as_ref()))
    }
}

const WAITING_FOR_CLIENT_DEBOUNCE_POLLS: u8 = 3;
const MENU_DECISION_LOG_INTERVAL_POLLS: u16 = 6;
const SCREEN_CHECK_INTERVAL: std::time::Duration = std::time::Duration::from_millis(500);
const DETECTION_AUTH_REFRESH_COOLDOWN: std::time::Duration = std::time::Duration::from_secs(30);
const PARTY_LOOKUP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);
const PARTY_PRESENCE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(3);
const CATALOG_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

impl AppState {
    pub fn new(config: Config) -> Self {
        Self {
            config,
            game_state: GameState::WaitingForClient,
            players: Vec::new(),
            match_context: None,
            auto_visible: false,
            last_match_id: String::new(),
            pregame_match_id: String::new(),
            roster_team_by_puuid: HashMap::new(),
            local_puuid: String::new(),
            rounds_played: None,
            self_presence: None,
            self_presence_updated: None,
        }
    }
}

/// Waits for the next regular poll, or less if a match starts first. In the menu
/// and agent select it asks the Riot Client on this PC which screen the game is on,
/// which costs no requests to Riot's servers.
async fn wait_for_next_poll(
    poll_interval: &mut tokio::time::Interval,
    api: &RwLock<RiotApiClient>,
    shown_state: &GameState,
    noticed_screen: &mut Option<String>,
) {
    loop {
        tokio::select! {
            biased;
            _ = poll_interval.tick() => return,
            screen = local_game_screen(api), if current_screen(shown_state).is_some() => {
                if let Some(screen) = screen {
                    if is_new_screen(shown_state, screen, noticed_screen) {
                        return;
                    }
                }
            }
        }
    }
}

async fn local_game_screen(api: &RwLock<RiotApiClient>) -> Option<String> {
    tokio::time::sleep(SCREEN_CHECK_INTERVAL).await;
    let presence = api.read().await.get_self_presence_json().await.ok()??;
    Some(SelfPresence::from_json(&presence).session_loop_state.to_ascii_uppercase())
}

/// The name the game client uses for a screen a match can start from.
fn current_screen(state: &GameState) -> Option<&'static str> {
    match state {
        GameState::Menu => Some("MENUS"),
        GameState::Pregame { .. } => Some("PREGAME"),
        _ => None,
    }
}

/// True once per change, so a client that disagrees with Riot's servers for a while
/// causes one extra poll and not one every half second.
fn is_new_screen(shown: &GameState, screen: String, noticed: &mut Option<String>) -> bool {
    if current_screen(shown) == Some(screen.as_str()) {
        *noticed = None;
        return false;
    }
    if !matches!(screen.as_str(), "MENUS" | "PREGAME" | "INGAME")
        || noticed.as_deref() == Some(screen.as_str())
    {
        return false;
    }
    *noticed = Some(screen);
    true
}

pub async fn run_data_loop(
    app_state: Arc<RwLock<AppState>>,
    api: Arc<RwLock<RiotApiClient>>,
    star_client: Arc<StarClient>,
    quit_flag: Arc<AtomicBool>,
    poll_heartbeat: Arc<parking_lot::Mutex<std::time::Instant>>,
) {
    let history = {
        let data_dir = Config::data_dir();
        PlayerHistory::open(&data_dir).ok()
    };

    let mut noticed_screen = None;
    let mut poll_interval = tokio::time::interval(std::time::Duration::from_secs(5));
    // After a slow poll, wait again instead of catching up with back-to-back polls.
    poll_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut waiting_for_client_polls = 0u8;
    let mut menu_detection_polls = 0u16;
    let mut last_detection_auth_refresh = None;
    let mut catalogs_tried_in = None;
    let mut selected_overlay_weapon = {
        let state = app_state.read().await;
        players::normalize_overlay_weapon(&state.config.overlay.weapon).to_string()
    };

    loop {
        let shown_state = app_state.read().await.game_state.clone();
        wait_for_next_poll(&mut poll_interval, &api, &shown_state, &mut noticed_screen).await;
        *poll_heartbeat.lock() = std::time::Instant::now();

        if quit_flag.load(Ordering::Relaxed) {
            break;
        }

        let mut api_guard = api.write().await;
        let detection =
            detect_game_state_with_reauth(&mut api_guard, &mut last_detection_auth_refresh).await;
        let detected_state = detection.state.clone();
        let previous_state = {
            let state = app_state.read().await;
            state.game_state.clone()
        };
        let current_puuid = api_guard.puuid().to_string();
        {
            let mut state = app_state.write().await;
            if state.local_puuid != current_puuid {
                state.local_puuid = current_puuid;
            }
        }
        let debounce_candidate = should_debounce_detected_state(&previous_state, &detected_state);
        let new_state = stabilize_game_state(
            &previous_state,
            detected_state,
            &mut waiting_for_client_polls,
        );
        if matches!(detection.state, GameState::Menu) {
            menu_detection_polls = menu_detection_polls.saturating_add(1);
        } else {
            menu_detection_polls = 0;
        }

        let debounce_kept_previous = new_state != detection.state;
        let accepted_state_changed = new_state != previous_state;
        let periodic_menu_log = matches!(detection.state, GameState::Menu)
            && (menu_detection_polls == 1
                || menu_detection_polls.is_multiple_of(MENU_DECISION_LOG_INTERVAL_POLLS));
        if accepted_state_changed || debounce_kept_previous || periodic_menu_log {
            let debounce_status = if !debounce_candidate {
                "not-applied"
            } else if debounce_kept_previous {
                "kept-previous"
            } else {
                "threshold-accepted"
            };
            tracing::info!(
                "Game state decision: previous={:?}, detected={:?}, accepted={:?}, source={}, debounce={} ({}/{}), evidence={}",
                previous_state,
                detection.state,
                new_state,
                detection.source,
                debounce_status,
                if debounce_candidate {
                    waiting_for_client_polls
                } else {
                    0
                },
                WAITING_FOR_CLIENT_DEBOUNCE_POLLS,
                detection.evidence
            );
        }

        let config = {
            let state = app_state.read().await;
            state.config.clone()
        };
        let next_overlay_weapon = players::normalize_overlay_weapon(&config.overlay.weapon);
        let overlay_weapon_changed = next_overlay_weapon != selected_overlay_weapon;
        if overlay_weapon_changed {
            selected_overlay_weapon = next_overlay_weapon.to_string();
        }

        // Discord RPC runs in its own task; it only needs the presence
        // snapshot, which is cheap to fetch from the local client.
        let self_presence = if config.behavior.discord_rpc {
            match tokio::time::timeout(PARTY_PRESENCE_TIMEOUT, api_guard.get_self_presence_json())
                .await
            {
                Ok(Ok(Some(json))) => Some(SelfPresence::from_json(&json)),
                _ => None,
            }
        } else {
            None
        };
        {
            let mut state = app_state.write().await;
            state.self_presence_updated = self_presence.is_some().then(std::time::Instant::now);
            state.self_presence = self_presence;
        }

        let state_changed;
        let match_id;
        {
            let state = app_state.read().await;
            state_changed = new_state != state.game_state;
            match_id = match &new_state {
                GameState::Pregame { match_id } | GameState::Ingame { match_id } => {
                    match_id.clone()
                }
                _ => String::new(),
            };
        }

        if state_changed {
            let mut state = app_state.write().await;
            state.game_state = new_state.clone();

            match &new_state {
                GameState::Pregame { .. } if config.behavior.auto_show_pregame => {
                    state.auto_visible = true;
                }
                GameState::Ingame { .. } if config.behavior.auto_hide_ingame => {
                    state.auto_visible = false;
                }
                GameState::Menu | GameState::WaitingForClient => {
                    state.auto_visible = false;
                    state.rounds_played = None;
                    state.players.clear();
                    state.match_context = None;
                    state.last_match_id.clear();
                    state.pregame_match_id.clear();
                    state.roster_team_by_puuid.clear();
                }
                GameState::Pregame { match_id } => {
                    state.pregame_match_id = match_id.clone();
                }
                _ => {}
            }
        }

        let is_new_match = {
            let state = app_state.read().await;
            !match_id.is_empty() && match_id != state.last_match_id
        };

        if matches!(new_state, GameState::Ingame { .. }) {
            update_rounds_played(&app_state, &api_guard, &match_id, is_new_match).await;
        }

        if is_new_match {
            if let (
                GameState::Pregame {
                    match_id: previous_match_id,
                },
                GameState::Ingame { .. },
            ) = (&previous_state, &new_state)
            {
                if let Some(history) = &history {
                    if let Err(error) = history.continue_match(previous_match_id, &match_id) {
                        tracing::warn!(
                            "Failed to continue encounter history from pregame to ingame: {}",
                            error
                        );
                    }
                }
            }
        }

        let should_fetch_initial_players = should_fetch_initial_player_snapshot(
            &new_state,
            state_changed,
            is_new_match,
            overlay_weapon_changed,
        );

        if should_fetch_initial_players {
            // Phase 1: Fetch basic player info (names, agents, levels, teams)
            tracing::debug!(
                "Player retrieval triggered: state_changed={}, is_new_match={}, overlay_weapon_changed={}, game_state={:?}, match_id={}",
                state_changed,
                is_new_match,
                overlay_weapon_changed,
                new_state,
                match_id
            );
            let mut players_data =
                fetch_players_for_state_with_reauth(&mut api_guard, &new_state, &config).await;

            let refreshed_puuid = api_guard.puuid().to_string();
            {
                let mut state = app_state.write().await;
                if state.local_puuid != refreshed_puuid {
                    state.local_puuid = refreshed_puuid;
                }
            }

            tracing::debug!(
                "Phase 1 complete: fetched {} basic players",
                players_data.len()
            );

            let side_swap_only = {
                let state = app_state.read().await;
                is_ingame_match_id_change(&previous_state, &new_state)
                    && !state.players.is_empty()
                    && (players_data.is_empty()
                        || same_player_roster(&state.players, &players_data)
                        || player_roster_is_subset(&state.players, &players_data))
            };

            if side_swap_only {
                if let (
                    Some(history),
                    GameState::Ingame {
                        match_id: previous_match_id,
                    },
                ) = (&history, &previous_state)
                {
                    if let Err(error) = history.continue_match(previous_match_id, &match_id) {
                        tracing::warn!(
                            "Failed to continue encounter history across side swap: {}",
                            error
                        );
                    }
                }
                let ctx = match_data::fetch_coregame_context(&mut api_guard, &match_id)
                    .await
                    .ok();
                let mut state = app_state.write().await;
                merge_or_swap_side_change(&mut state.players, players_data);
                if ctx.is_some() {
                    state.match_context = ctx;
                }
                state.last_match_id = match_id.clone();
                tracing::info!(
                    "Detected in-game side swap; preserved enriched player data and updated team colors"
                );
                continue;
            }

            // Carry over enriched data and party groupings when transitioning from
            // pregame to ingame. Riot usually keeps the same match_id across that
            // transition, so this cannot depend on `is_new_match`.
            if matches!(previous_state, GameState::Pregame { .. })
                && (is_new_match || matches!(new_state, GameState::Ingame { .. }))
            {
                let state = app_state.read().await;
                let previous_by_puuid: HashMap<&str, &PlayerDisplayData> = state
                    .players
                    .iter()
                    .map(|player| (player.puuid.as_str(), player))
                    .collect();
                let mut carried_enrichment = 0usize;
                let mut carried_party = 0usize;
                for player in &mut players_data {
                    if let Some(prev) = previous_by_puuid.get(player.puuid.as_str()) {
                        if prev.enriched {
                            carry_over_enrichment(player, prev);
                            carried_enrichment += 1;
                        }
                        if carry_over_party(player, prev) {
                            carried_party += 1;
                        }
                        carry_over_roster_team(player, prev);
                    }
                }
                tracing::debug!(
                    "Carried over enrichment for {} pregame players and party data for {}",
                    carried_enrichment,
                    carried_party
                );
            }

            let shown_before = app_state.read().await.players.clone();
            // Show names and agents now. The lookups below can take several seconds
            // on a slow connection, and fill in the rest when they finish.
            if new_state.is_in_match() && !players_data.is_empty() {
                let mut state = app_state.write().await;
                show_basic_players(&mut state, players_data.clone(), is_new_match);
            }

            if new_state.is_in_match() && !players_data.is_empty() {
                apply_party_lookups(
                    &api_guard,
                    &match_id,
                    &mut players_data,
                    config.behavior.party_finder,
                )
                .await;
            }

            let local_puuid = {
                let state = app_state.read().await;
                state.local_puuid.clone()
            };
            let existing_players_by_puuid: HashMap<String, PlayerDisplayData> = {
                let state = app_state.read().await;
                if state.last_match_id == match_id {
                    shown_before
                        .iter()
                        .cloned()
                        .map(|player| (player.puuid.clone(), player))
                        .collect()
                } else {
                    HashMap::new()
                }
            };
            carry_over_existing_enrichment(&mut players_data, &existing_players_by_puuid);
            carry_over_roster_teams(&mut players_data, &existing_players_by_puuid);

            let ctx = match &new_state {
                GameState::Pregame { match_id } => {
                    match_data::fetch_pregame_context(&mut api_guard, match_id)
                        .await
                        .ok()
                }
                GameState::Ingame { match_id } => {
                    match_data::fetch_coregame_context(&mut api_guard, match_id)
                        .await
                        .ok()
                }
                _ => None,
            };

            let gauntlet_match = ctx
                .as_ref()
                .is_some_and(teams::is_gauntlet_context);

            let mut roster_cache_update: HashMap<String, String> = HashMap::new();
            if gauntlet_match && matches!(&new_state, GameState::Ingame { .. }) {
                let (mut pregame_match_id, mut roster_cache) = {
                    let state = app_state.read().await;
                    (state.pregame_match_id.clone(), state.roster_team_by_puuid.clone())
                };
                if pregame_match_id.is_empty() {
                    if let Ok(pregame_player) = api_guard.get_pregame_player().await {
                        pregame_match_id = pregame_player.match_i_d;
                    }
                }
                if !pregame_match_id.is_empty() {
                    match players::backfill_roster_teams_from_pregame(
                        &mut api_guard,
                        &pregame_match_id,
                        &mut players_data,
                    )
                    .await
                    {
                        Ok(map) => {
                            players::merge_roster_team_cache(&mut roster_cache, &map);
                            roster_cache_update = map;
                        }
                        Err(error) => {
                            tracing::debug!(
                                "Could not backfill Gauntlet roster teams from pregame {}: {}",
                                pregame_match_id,
                                error
                            );
                        }
                    }
                }
                players::apply_roster_team_cache(&mut players_data, &roster_cache);
                players::sanitize_roster_team_ids(&mut players_data);
            } else if gauntlet_match && matches!(&new_state, GameState::Pregame { .. }) {
                roster_cache_update = players::roster_team_map_from_players(&players_data);
            }

            let previous_players_by_puuid: HashMap<String, PlayerDisplayData> = {
                let state = app_state.read().await;
                if state.last_match_id != match_id {
                    shown_before
                        .iter()
                        .cloned()
                        .map(|player| (player.puuid.clone(), player))
                        .collect()
                } else {
                    HashMap::new()
                }
            };
            let map_name = ctx
                .as_ref()
                .map(|context| context.map.name.as_str())
                .unwrap_or("");
            if let Some(history) = &history {
                for player in &mut players_data {
                    hydrate_player_history(
                        player,
                        &local_puuid,
                        &existing_players_by_puuid,
                        history.encounter(&player.puuid, &match_id),
                    );
                }

                for player in &players_data {
                    if player.puuid == local_puuid {
                        continue;
                    }

                    let update_identity = !player.game_name.is_empty();
                    if is_new_match {
                        let _ = history.record_encounter(
                            &player.puuid,
                            &match_id,
                            &player.game_name,
                            &player.tag_line,
                            map_name,
                            &player.agent_name,
                            update_identity,
                            previous_players_by_puuid
                                .get(&player.puuid)
                                .filter(|previous| previous.enriched)
                                .map(|previous| previous.kd),
                            matches!(new_state, GameState::Ingame { .. }),
                        );
                        continue;
                    }

                    if should_refresh_encounter_identity(
                        player,
                        existing_players_by_puuid.get(&player.puuid),
                    ) {
                        let _ = history.update_identity(
                            &player.puuid,
                            &player.game_name,
                            &player.tag_line,
                            None,
                        );
                    }
                }
            }

            let roster_puuids: Vec<String> = players_data
                .iter()
                .map(|player| player.puuid.clone())
                .collect();

            // Show basic info immediately
            {
                let mut state = app_state.write().await;
                if gauntlet_match {
                    players::merge_roster_team_cache(
                        &mut state.roster_team_by_puuid,
                        &roster_cache_update,
                    );
                    players::merge_roster_team_cache(
                        &mut state.roster_team_by_puuid,
                        &players::roster_team_map_from_players(&players_data),
                    );
                }
                state.players = players_data;
                state.match_context = ctx;
                state.last_match_id = match_id.clone();
            }

            if config.star.enabled {
                presence::mark_star_users(&app_state, &star_client, roster_puuids);
            }

            let player_count = {
                let state = app_state.read().await;
                state.players.len()
            };

            if player_count == 0 {
                if new_state.is_in_match() {
                    tracing::warn!(
                        "Player retrieval returned 0 players for {:?}; will retry on next poll",
                        new_state
                    );
                } else {
                    tracing::debug!("Menu party retrieval returned 0 players");
                }
            } else {
                // Phase 2: Enrich each player with rank/KD/HS% and update after each
                let has_unenriched_players = {
                    let state = app_state.read().await;
                    state
                        .players
                        .iter()
                        .any(|p| !p.enriched && !p.puuid.is_empty())
                };
                if !has_unenriched_players {
                    tracing::debug!(
                        "Initial enrichment skipped: all {} players already enriched",
                        player_count
                    );
                } else {
                    let current_season = api_guard.get_current_season_id().await.ok().flatten();
                    let season_lookup = api_guard
                        .get_content()
                        .await
                        .ok()
                        .map(|content| players::build_season_lookup(&content))
                        .unwrap_or_default();
                    tracing::debug!(
                        "Phase 2 start: current_season={}",
                        current_season.as_deref().unwrap_or("none")
                    );

                    for i in 0..player_count {
                        let mut player = {
                            let state = app_state.read().await;
                            if i >= state.players.len() {
                                break;
                            }
                            state.players[i].clone()
                        };

                        let short_id = &player.puuid[..8.min(player.puuid.len())];

                        if player.enriched {
                            tracing::debug!(
                                "Phase 2 skip [{} / {}]: {} already enriched",
                                i + 1,
                                player_count,
                                short_id
                            );
                            continue;
                        }

                        tracing::debug!(
                            "Phase 2 enrich [{} / {}]: {} '{}#{}'",
                            i + 1,
                            player_count,
                            short_id,
                            player.game_name,
                            player.tag_line
                        );
                        // One slow player is fine; only a load that stops moving is a stall.
                        *poll_heartbeat.lock() = std::time::Instant::now();
                        players::enrich_player(
                            &api_guard,
                            &mut player,
                            &current_season,
                            &season_lookup,
                        )
                        .await;

                        let mut state = app_state.write().await;
                        if i >= state.players.len() {
                            break;
                        }
                        if state.players[i].puuid != player.puuid {
                            continue;
                        }

                        // The star lookup may have answered while this player was enriched.
                        player.is_star_user = state.players[i].is_star_user;
                        state.players[i] = player;
                        if let Some(history) = &history {
                            if state.players[i].puuid != local_puuid && state.players[i].enriched {
                                let _ = history.update_identity(
                                    &state.players[i].puuid,
                                    &state.players[i].game_name,
                                    &state.players[i].tag_line,
                                    Some(state.players[i].kd),
                                );
                            }
                        }
                    }

                    let enriched_count = {
                        let state = app_state.read().await;
                        state.players.iter().filter(|p| p.enriched).count()
                    };
                    tracing::info!(
                        "Initial enrichment: {}/{} players complete",
                        enriched_count,
                        player_count
                    );
                }
            }
        } else if matches!(new_state, GameState::Menu) {
            let refreshed_players =
                fetch_players_for_state_with_reauth(&mut api_guard, &new_state, &config).await;
            if !refreshed_players.is_empty() {
                let new_player_puuids: Vec<String> = {
                    let state = app_state.read().await;
                    refreshed_players
                        .iter()
                        .filter(|player| {
                            !state
                                .players
                                .iter()
                                .any(|existing| existing.puuid == player.puuid)
                        })
                        .map(|player| player.puuid.clone())
                        .collect()
                };
                let mut state = app_state.write().await;
                if matches!(state.game_state, GameState::Menu) {
                    if state.players.is_empty() {
                        state.players = refreshed_players;
                    } else {
                        merge_live_players(&mut state.players, refreshed_players);
                    }
                }
                drop(state);

                if config.star.enabled {
                    presence::mark_star_users(
                        &app_state,
                        &star_client,
                        new_player_puuids.clone(),
                    );
                }

                if !new_player_puuids.is_empty() {
                    tracing::debug!(
                        "Live menu enrichment: {} new players",
                        new_player_puuids.len()
                    );
                    let local_puuid = {
                        let state = app_state.read().await;
                        state.local_puuid.clone()
                    };
                    let current_season = api_guard.get_current_season_id().await.ok().flatten();
                    let season_lookup = api_guard
                        .get_content()
                        .await
                        .ok()
                        .map(|content| players::build_season_lookup(&content))
                        .unwrap_or_default();

                    for puuid in &new_player_puuids {
                        let mut player = {
                            let state = app_state.read().await;
                            match state.players.iter().find(|player| player.puuid == *puuid) {
                                Some(player) if !player.enriched => player.clone(),
                                _ => continue,
                            }
                        };

                        // One slow player is fine; only a load that stops moving is a stall.
                        *poll_heartbeat.lock() = std::time::Instant::now();
                        players::enrich_player(
                            &api_guard,
                            &mut player,
                            &current_season,
                            &season_lookup,
                        )
                        .await;

                        let mut state = app_state.write().await;
                        if let Some(existing) = state
                            .players
                            .iter_mut()
                            .find(|existing| existing.puuid == player.puuid)
                        {
                            player.is_star_user = existing.is_star_user;
                            *existing = player;
                        }

                        if let Some(history) = &history {
                            if let Some(player) = state.players.iter().find(|p| p.puuid == *puuid) {
                                if player.puuid != local_puuid && player.enriched {
                                    let _ = history.update_identity(
                                        &player.puuid,
                                        &player.game_name,
                                        &player.tag_line,
                                        Some(player.kd),
                                    );
                                }
                            }
                        }
                    }
                }
            }
        } else if let GameState::Pregame { match_id } = &new_state {
            let mut refreshed_players =
                fetch_players_for_state_with_reauth(&mut api_guard, &new_state, &config).await;
            if !refreshed_players.is_empty() {
                apply_party_lookups(
                    &api_guard,
                    match_id,
                    &mut refreshed_players,
                    config.behavior.party_finder,
                )
                .await;
                let (local_puuid, map_name, existing_players_by_puuid) = {
                    let state = app_state.read().await;
                    (
                        state.local_puuid.clone(),
                        state
                            .match_context
                            .as_ref()
                            .map(|context| context.map.name.clone())
                            .unwrap_or_default(),
                        state
                            .players
                            .iter()
                            .cloned()
                            .map(|player| (player.puuid.clone(), player))
                            .collect(),
                    )
                };
                if let Some(history) = &history {
                    sync_current_match_history(
                        history,
                        &mut refreshed_players,
                        &local_puuid,
                        match_id,
                        &map_name,
                        &existing_players_by_puuid,
                        false,
                    );
                }
                let mut state = app_state.write().await;
                if state.last_match_id == *match_id {
                    if state.players.is_empty() {
                        state.players = refreshed_players;
                    } else {
                        merge_match_players(&mut state.players, refreshed_players);
                    }
                }
            }
        } else if let GameState::Ingame { match_id } = &new_state {
            let mut refreshed_players =
                fetch_players_for_state_with_reauth(&mut api_guard, &new_state, &config).await;
            if !refreshed_players.is_empty() {
                {
                    let state = app_state.read().await;
                    carry_over_parties(&mut refreshed_players, &state.players);
                }
                apply_party_lookups(
                    &api_guard,
                    match_id,
                    &mut refreshed_players,
                    config.behavior.party_finder,
                )
                .await;
                let (local_puuid, map_name, existing_players_by_puuid) = {
                    let state = app_state.read().await;
                    (
                        state.local_puuid.clone(),
                        state
                            .match_context
                            .as_ref()
                            .map(|context| context.map.name.clone())
                            .unwrap_or_default(),
                        state
                            .players
                            .iter()
                            .cloned()
                            .map(|player| (player.puuid.clone(), player))
                            .collect(),
                    )
                };
                if let Some(history) = &history {
                    sync_current_match_history(
                        history,
                        &mut refreshed_players,
                        &local_puuid,
                        match_id,
                        &map_name,
                        &existing_players_by_puuid,
                        true,
                    );
                }
                let mut state = app_state.write().await;
                if state.last_match_id == *match_id {
                    if state.players.is_empty() {
                        state.players = refreshed_players;
                    } else {
                        merge_match_players(&mut state.players, refreshed_players);
                    }
                }
            }
        }

        // Load agent, map and skin names while there is time, so the player list
        // doesn't wait for them. Does nothing once they are cached.
        if matches!(new_state, GameState::Menu | GameState::Pregame { .. })
            && catalogs_tried_in.as_ref() != Some(&new_state)
        {
            catalogs_tried_in = Some(new_state.clone());
            let weapon = players::overlay_weapon_uuid(&config.overlay.weapon);
            let _ =
                tokio::time::timeout(CATALOG_TIMEOUT, api_guard.load_catalogs(weapon)).await;
        }

        // Phase 3: Re-enrich players that failed on previous attempts
        if !match_id.is_empty() && !api_guard.is_rate_limited() {
            let local_puuid = {
                let state = app_state.read().await;
                state.local_puuid.clone()
            };
            let unenriched: Vec<(usize, String)> = {
                let state = app_state.read().await;
                if state.last_match_id != match_id {
                    Vec::new()
                } else {
                    state
                        .players
                        .iter()
                        .enumerate()
                        .filter(|(_, p)| (!p.enriched || p.retry_stats) && !p.puuid.is_empty())
                        .map(|(i, p)| (i, p.puuid.clone()))
                        .collect()
                }
            };

            if !unenriched.is_empty() {
                tracing::debug!("Re-enriching {} incomplete players", unenriched.len());
                let current_season = api_guard.get_current_season_id().await.ok().flatten();
                let season_lookup = api_guard
                    .get_content()
                    .await
                    .ok()
                    .map(|content| players::build_season_lookup(&content))
                    .unwrap_or_default();

                for (idx, puuid) in &unenriched {
                    let mut player = {
                        let state = app_state.read().await;
                        if *idx >= state.players.len() {
                            continue;
                        }
                        state.players[*idx].clone()
                    };

                    // One slow player is fine; only a load that stops moving is a stall.
                    *poll_heartbeat.lock() = std::time::Instant::now();
                    players::enrich_player(
                        &api_guard,
                        &mut player,
                        &current_season,
                        &season_lookup,
                    )
                    .await;

                    let mut state = app_state.write().await;
                    if *idx < state.players.len() && state.players[*idx].puuid == *puuid {
                        player.is_star_user = state.players[*idx].is_star_user;
                        state.players[*idx] = player;
                        if let Some(history) = &history {
                            if state.players[*idx].puuid != local_puuid
                                && state.players[*idx].enriched
                            {
                                let _ = history.update_identity(
                                    &state.players[*idx].puuid,
                                    &state.players[*idx].game_name,
                                    &state.players[*idx].tag_line,
                                    Some(state.players[*idx].kd),
                                );
                            }
                        }
                    }
                }
            }
        }
    }
}

/// Puts a freshly fetched roster on screen before the slower lookups finish.
/// Leaves `last_match_id` alone, so an interrupted poll is started over.
fn show_basic_players(
    state: &mut AppState,
    players: Vec<PlayerDisplayData>,
    is_new_match: bool,
) {
    if is_new_match {
        state.players = players;
    } else {
        merge_match_players(&mut state.players, players);
    }
}

fn merge_live_players(existing: &mut Vec<PlayerDisplayData>, refreshed: Vec<PlayerDisplayData>) {
    let mut existing_by_puuid: HashMap<String, PlayerDisplayData> = existing
        .drain(..)
        .map(|player| (player.puuid.clone(), player))
        .collect();
    let mut merged = Vec::with_capacity(refreshed.len());

    for latest in refreshed {
        if let Some(mut current) = existing_by_puuid.remove(&latest.puuid) {
            if !latest.game_name.is_empty() {
                current.game_name = latest.game_name;
            }
            if !latest.tag_line.is_empty() {
                current.tag_line = latest.tag_line;
            }
            if !latest.team_id.is_empty() {
                current.team_id = latest.team_id;
            }
            if !latest.agent_name.is_empty() {
                current.agent_name = latest.agent_name;
            }
            if latest.agent_icon.is_some() {
                current.agent_icon = latest.agent_icon;
            }
            if latest.account_level > 0 {
                current.account_level = latest.account_level;
            }
            if !latest.skin_name.is_empty() {
                current.skin_name = latest.skin_name;
                current.skin_level = latest.skin_level;
                current.skin_level_total = latest.skin_level_total;
                current.skin_color = latest.skin_color;
            }
            if !latest.party_id.is_empty() {
                current.party_id = latest.party_id;
            }
            if !latest.match_party_id.is_empty() {
                current.match_party_id = latest.match_party_id;
            }
            if !latest.roster_team_id.is_empty() {
                current.roster_team_id = latest.roster_team_id;
            }
            if latest.party_number > 0 {
                current.party_number = latest.party_number;
            }
            current.is_incognito = latest.is_incognito;
            if !latest.incognito_display_name.is_empty() {
                current.incognito_display_name = latest.incognito_display_name;
            }
            if latest.incognito_team_marker.is_some() {
                current.incognito_team_marker = latest.incognito_team_marker;
            }
            merged.push(current);
        } else {
            merged.push(latest);
        }
    }

    *existing = merged;
}

fn merge_match_players(existing: &mut Vec<PlayerDisplayData>, refreshed: Vec<PlayerDisplayData>) {
    let refreshed_puuids: HashMap<&str, ()> = refreshed
        .iter()
        .filter(|player| !player.puuid.is_empty())
        .map(|player| (player.puuid.as_str(), ()))
        .collect();
    let missing_players: Vec<PlayerDisplayData> = existing
        .iter()
        .filter(|player| {
            !player.puuid.is_empty() && !refreshed_puuids.contains_key(player.puuid.as_str())
        })
        .cloned()
        .collect();

    if !missing_players.is_empty() {
        tracing::debug!(
            "Partial live roster response omitted {} of {} known players; preserving them",
            missing_players.len(),
            existing.len()
        );
    }

    merge_live_players(existing, refreshed);
    existing.extend(missing_players);
}

/// Merges a refreshed roster after an in-game match ID change. Team IDs stay
/// as Riot reports them; side colors come from the round count instead
/// (see `AppState::sides_swapped`).
fn merge_or_swap_side_change(
    existing: &mut Vec<PlayerDisplayData>,
    refreshed: Vec<PlayerDisplayData>,
) {
    merge_match_players(existing, refreshed);
}

fn same_player_roster(existing: &[PlayerDisplayData], refreshed: &[PlayerDisplayData]) -> bool {
    if existing.len() != refreshed.len() {
        return false;
    }

    let existing_by_puuid: HashMap<&str, ()> = existing
        .iter()
        .filter(|player| !player.puuid.is_empty())
        .map(|player| (player.puuid.as_str(), ()))
        .collect();

    existing_by_puuid.len() == existing.len()
        && refreshed
            .iter()
            .all(|player| existing_by_puuid.contains_key(player.puuid.as_str()))
}

fn player_roster_is_subset(
    existing: &[PlayerDisplayData],
    refreshed: &[PlayerDisplayData],
) -> bool {
    if refreshed.is_empty() {
        return false;
    }

    let existing_by_puuid: HashMap<&str, ()> = existing
        .iter()
        .filter(|player| !player.puuid.is_empty())
        .map(|player| (player.puuid.as_str(), ()))
        .collect();

    refreshed.iter().all(|player| {
        !player.puuid.is_empty() && existing_by_puuid.contains_key(player.puuid.as_str())
    })
}

fn hydrate_player_history(
    player: &mut PlayerDisplayData,
    local_puuid: &str,
    existing_players_by_puuid: &HashMap<String, PlayerDisplayData>,
    encounter: Option<EncounterRecord>,
) {
    if player.puuid == local_puuid {
        return;
    }

    if let Some(existing_player) = existing_players_by_puuid.get(&player.puuid) {
        player.times_seen_before = existing_player.times_seen_before;
        player.last_seen_at = existing_player.last_seen_at.clone();
        player.last_seen_game_name = existing_player.last_seen_game_name.clone();
        player.last_seen_tag_line = existing_player.last_seen_tag_line.clone();
        player.last_seen_map_name = existing_player.last_seen_map_name.clone();
        player.last_seen_agent_name = existing_player.last_seen_agent_name.clone();
        player.last_seen_kd = existing_player.last_seen_kd;
    } else if let Some(encounter) = encounter {
        player.times_seen_before = encounter.times_seen;
        player.last_seen_at = encounter.last_seen_at;
        player.last_seen_game_name = encounter.game_name;
        player.last_seen_tag_line = encounter.tag_line;
        player.last_seen_map_name = encounter.last_map_name;
        player.last_seen_agent_name = encounter.last_agent_name;
        player.last_seen_kd = encounter.last_match_kd;
    }
}

fn sync_current_match_history(
    history: &PlayerHistory,
    players: &mut [PlayerDisplayData],
    local_puuid: &str,
    match_id: &str,
    map_name: &str,
    existing_players_by_puuid: &HashMap<String, PlayerDisplayData>,
    reached_ingame: bool,
) {
    for player in players {
        hydrate_player_history(
            player,
            local_puuid,
            existing_players_by_puuid,
            history.encounter(&player.puuid, match_id),
        );

        if player.puuid == local_puuid {
            continue;
        }

        let _ = history.record_encounter(
            &player.puuid,
            match_id,
            &player.game_name,
            &player.tag_line,
            map_name,
            &player.agent_name,
            !player.game_name.is_empty(),
            None,
            reached_ingame,
        );
    }
}

fn should_refresh_encounter_identity(
    player: &PlayerDisplayData,
    existing_player: Option<&PlayerDisplayData>,
) -> bool {
    if player.game_name.is_empty() {
        return false;
    }

    match existing_player {
        Some(existing_player) => {
            existing_player.game_name != player.game_name
                || existing_player.tag_line != player.tag_line
        }
        None => true,
    }
}

async fn fetch_players_for_state_with_reauth(
    api: &mut RiotApiClient,
    game_state: &GameState,
    config: &Config,
) -> Vec<PlayerDisplayData> {
    match fetch_players_for_state(api, game_state, config).await {
        Ok(players) => players,
        Err(error) if game_state.is_in_match() => {
            tracing::warn!(
                "Failed to fetch players for {:?}: {}; refreshing Riot session and retrying",
                game_state,
                error
            );

            match api.refresh_auth_from_lockfile().await {
                Ok(_) => match fetch_players_for_state(api, game_state, config).await {
                    Ok(players) => players,
                    Err(retry_error) => {
                        tracing::warn!(
                            "Retry failed to fetch players for {:?}: {}",
                            game_state,
                            retry_error
                        );
                        Vec::new()
                    }
                },
                Err(refresh_error) => {
                    tracing::warn!("Riot session refresh failed: {}", refresh_error);
                    Vec::new()
                }
            }
        }
        Err(error) => {
            tracing::debug!("Failed to fetch players for {:?}: {}", game_state, error);
            Vec::new()
        }
    }
}

async fn fetch_players_for_state(
    api: &mut RiotApiClient,
    game_state: &GameState,
    config: &Config,
) -> Result<Vec<PlayerDisplayData>> {
    match game_state {
        GameState::Pregame { match_id } => {
            players::fetch_pregame_players(api, match_id, config).await
        }
        GameState::Ingame { match_id } => {
            players::fetch_coregame_players(api, match_id, config).await
        }
        GameState::Menu => players::fetch_menu_party_players(api).await,
        GameState::WaitingForClient => Ok(Vec::new()),
    }
}

async fn detect_game_state_with_reauth(
    api: &mut RiotApiClient,
    last_auth_refresh: &mut Option<std::time::Instant>,
) -> state::GameStateDetection {
    let detection =
        state::detect_game_state(api)
            .await
            .unwrap_or_else(|error| state::GameStateDetection {
                state: GameState::Menu,
                source: state::DetectionSource::PresenceUnavailable,
                evidence: format!("detection_error={error}"),
                auth_refresh_recommended: true,
            });
    if detection.state != GameState::WaitingForClient && !detection.auth_refresh_recommended {
        return detection;
    }

    if last_auth_refresh
        .is_some_and(|refreshed_at| refreshed_at.elapsed() < DETECTION_AUTH_REFRESH_COOLDOWN)
    {
        return detection;
    }
    *last_auth_refresh = Some(std::time::Instant::now());

    if detection.auth_refresh_recommended {
        tracing::warn!(
            "Game-state GLZ session is unavailable while Valorant is active; refreshing Riot authentication"
        );
    }

    match api.refresh_auth_from_lockfile().await {
        Ok(true) => {
            tracing::info!("Refreshed Riot client authentication for game-state detection");
            state::detect_game_state(api)
                .await
                .unwrap_or_else(|error| state::GameStateDetection {
                    state: GameState::Menu,
                    source: state::DetectionSource::PresenceUnavailable,
                    evidence: format!("detection_error_after_reauth={error}"),
                    auth_refresh_recommended: false,
                })
        }
        Ok(false) => {
            tracing::debug!("Riot authentication refresh returned unchanged credentials");
            detection
        }
        Err(error) => {
            tracing::debug!("Riot session refresh unavailable: {}", error);
            detection
        }
    }
}

fn stabilize_game_state(
    previous_state: &GameState,
    detected_state: GameState,
    waiting_for_client_polls: &mut u8,
) -> GameState {
    if should_debounce_detected_state(previous_state, &detected_state) {
        *waiting_for_client_polls = waiting_for_client_polls.saturating_add(1);
        if *waiting_for_client_polls < WAITING_FOR_CLIENT_DEBOUNCE_POLLS {
            return previous_state.clone();
        }
    } else {
        *waiting_for_client_polls = 0;
    }

    detected_state
}

fn should_debounce_detected_state(previous_state: &GameState, detected_state: &GameState) -> bool {
    (detected_state == &GameState::WaitingForClient
        && previous_state != &GameState::WaitingForClient)
        || (detected_state == &GameState::Menu && previous_state.is_in_match())
}

/// Refreshes the completed-round count from the local presence scoreline so
/// side colors follow halftime and overtime swaps.
async fn update_rounds_played(
    app_state: &Arc<RwLock<AppState>>,
    api: &RiotApiClient,
    match_id: &str,
    is_new_match: bool,
) {
    let rounds = match api.get_self_presence().await {
        Ok(Some(presence)) => presence_rounds_for_match(&presence, match_id),
        Ok(None) => None,
        Err(error) => {
            tracing::debug!("Could not read presence for round count: {}", error);
            None
        }
    };

    let mut state = app_state.write().await;
    if is_new_match {
        state.rounds_played = None;
    }
    if rounds.is_some() && rounds != state.rounds_played {
        let previous_swapped = state.sides_swapped();
        state.rounds_played = rounds;
        let swapped = state.sides_swapped();
        if swapped != previous_swapped {
            tracing::info!(
                "Teams switched sides after {} rounds; attackers are now {}",
                rounds.unwrap_or_default(),
                if swapped { "Blue" } else { "Red" }
            );
        }
    }
}

/// Completed rounds from a presence, ignoring presences that describe a
/// different match or a non-ingame state.
fn presence_rounds_for_match(presence: &PrivatePresence, match_id: &str) -> Option<u32> {
    let loop_state = presence.session_loop_state.trim();
    if !loop_state.is_empty() && !loop_state.eq_ignore_ascii_case("ingame") {
        return None;
    }
    let presence_match_id = presence.match_id.trim();
    if !presence_match_id.is_empty() && !presence_match_id.eq_ignore_ascii_case(match_id) {
        return None;
    }
    presence.rounds_played()
}

fn is_ingame_match_id_change(previous_state: &GameState, new_state: &GameState) -> bool {
    matches!(
        (previous_state, new_state),
        (
            GameState::Ingame {
                match_id: previous_match_id
            },
            GameState::Ingame {
                match_id: new_match_id
            }
        ) if !previous_match_id.is_empty()
            && !new_match_id.is_empty()
            && previous_match_id != new_match_id
    )
}

async fn apply_party_lookups(
    api: &RiotApiClient,
    match_id: &str,
    players: &mut [PlayerDisplayData],
    party_finder: bool,
) {
    let skip_history_party_finder = players.len() > teams::STANDARD_LOBBY_SIZE
        || teams::duo_party_group_count_for_roster(players) >= teams::MIN_DUO_PARTY_GROUPS_FOR_MULTI_TEAM;

    // Presence is authoritative for the local player's party, so apply it
    // first; the history finder then only has to infer everyone else.
    if tokio::time::timeout(
        PARTY_PRESENCE_TIMEOUT,
        players::mark_party_from_presences(api, players),
    )
    .await
    .is_err()
    {
        tracing::warn!("Party presence lookup timed out; showing roster without it");
    }

    if party_finder
        && !skip_history_party_finder
        && tokio::time::timeout(
            PARTY_LOOKUP_TIMEOUT,
            party::detect_parties(api, match_id, players),
        )
        .await
        .is_err()
    {
        tracing::warn!("Party history lookup timed out; showing roster without it");
    }
}

fn carry_over_roster_team(player: &mut PlayerDisplayData, source: &PlayerDisplayData) -> bool {
    if player.roster_team_id.is_empty() && !source.roster_team_id.is_empty() {
        player.roster_team_id = source.roster_team_id.clone();
        return true;
    }
    if player.roster_team_id.is_empty()
        && !source.team_id.is_empty()
        && !teams::is_standard_team_id(&source.team_id)
    {
        player.roster_team_id = source.team_id.clone();
        return true;
    }
    false
}

fn carry_over_roster_teams(
    players: &mut [PlayerDisplayData],
    existing: &HashMap<String, PlayerDisplayData>,
) {
    for player in players {
        if let Some(source) = existing.get(&player.puuid) {
            carry_over_roster_team(player, source);
        }
    }
}

fn carry_over_party(player: &mut PlayerDisplayData, source: &PlayerDisplayData) -> bool {
    let mut carried = false;
    if player.party_id.is_empty() && !source.party_id.is_empty() {
        player.party_id = source.party_id.clone();
        carried = true;
    }
    if player.match_party_id.is_empty() && !source.match_party_id.is_empty() {
        player.match_party_id = source.match_party_id.clone();
        carried = true;
    }
    carried |= carry_over_roster_team(player, source);
    if player.party_number <= 0 && source.party_number > 0 {
        player.party_number = source.party_number;
        carried = true;
    }
    carried
}

fn carry_over_parties(players: &mut [PlayerDisplayData], existing: &[PlayerDisplayData]) {
    let existing_by_puuid: HashMap<&str, &PlayerDisplayData> = existing
        .iter()
        .map(|player| (player.puuid.as_str(), player))
        .collect();
    for player in players {
        if let Some(source) = existing_by_puuid.get(player.puuid.as_str()) {
            carry_over_party(player, source);
        }
    }
}

fn carry_over_enrichment(player: &mut PlayerDisplayData, source: &PlayerDisplayData) {
    player.current_rank = source.current_rank;
    player.rank_name = source.rank_name.clone();
    player.rr = source.rr;
    player.leaderboard_position = source.leaderboard_position;
    player.peak_rank = source.peak_rank;
    player.peak_rank_name = source.peak_rank_name.clone();
    player.previous_rank = source.previous_rank;
    player.previous_rank_name = source.previous_rank_name.clone();
    player.wins = source.wins;
    player.games = source.games;
    player.winrate = source.winrate;
    player.current_act_games = source.current_act_games;
    player.earned_rr = source.earned_rr;
    player.has_comp_update = source.has_comp_update;
    player.afk_penalty = source.afk_penalty;
    player.kd = source.kd;
    player.headshot_percent = source.headshot_percent;
    player.is_star_user = source.is_star_user;
    player.times_seen_before = source.times_seen_before;
    player.last_seen_at = source.last_seen_at.clone();
    player.last_seen_game_name = source.last_seen_game_name.clone();
    player.last_seen_tag_line = source.last_seen_tag_line.clone();
    player.last_seen_map_name = source.last_seen_map_name.clone();
    player.last_seen_agent_name = source.last_seen_agent_name.clone();
    player.last_seen_kd = source.last_seen_kd;
    player.enriched = source.enriched;
    player.retry_stats = source.retry_stats;
}

fn carry_over_existing_enrichment(
    players: &mut [PlayerDisplayData],
    existing_players_by_puuid: &HashMap<String, PlayerDisplayData>,
) {
    for player in players {
        if player.enriched {
            continue;
        }

        if let Some(existing) = existing_players_by_puuid
            .get(&player.puuid)
            .filter(|existing| existing.enriched)
        {
            carry_over_enrichment(player, existing);
        }
    }
}

fn should_fetch_menu_party(game_state: &GameState) -> bool {
    matches!(game_state, GameState::Menu)
}

fn should_fetch_initial_player_snapshot(
    game_state: &GameState,
    state_changed: bool,
    is_new_match: bool,
    overlay_weapon_changed: bool,
) -> bool {
    is_new_match
        || (game_state.is_in_match() && (state_changed || overlay_weapon_changed))
        || (state_changed && should_fetch_menu_party(game_state))
}

#[cfg(test)]
mod tests {
    use super::{
        carry_over_enrichment, carry_over_existing_enrichment, carry_over_parties,
        carry_over_party, hydrate_player_history, is_ingame_match_id_change, merge_live_players,
        merge_match_players, merge_or_swap_side_change, player_roster_is_subset,
        same_player_roster, should_fetch_initial_player_snapshot,
        presence_rounds_for_match, should_refresh_encounter_identity, stabilize_game_state,
        sync_current_match_history, WAITING_FOR_CLIENT_DEBOUNCE_POLLS,
    };
    use super::{show_basic_players, AppState};
    use crate::config::Config;
    use crate::game::history::{EncounterRecord, PlayerHistory};
    use crate::game::state::GameState;
    use crate::riot::types::{PlayerDisplayData, PrivatePresence};
    use std::collections::HashMap;

    #[test]
    fn basic_players_keep_known_ranks_in_the_same_match() {
        let named = |puuid: &str| PlayerDisplayData {
            puuid: puuid.into(),
            game_name: puuid.into(),
            ..Default::default()
        };
        let mut state = AppState::new(Config::default());
        state.last_match_id = "previous".into();
        state.players = vec![PlayerDisplayData {
            rank_name: "Gold 1".into(),
            enriched: true,
            ..named("ally")
        }];

        show_basic_players(&mut state, vec![named("ally"), named("enemy")], false);
        assert_eq!(state.players.len(), 2);
        assert_eq!(state.players[0].rank_name, "Gold 1");
        assert!(state.players[0].enriched);

        show_basic_players(&mut state, vec![named("stranger")], true);
        assert_eq!(state.players.len(), 1);
        assert_eq!(state.players[0].puuid, "stranger");
        assert_eq!(state.last_match_id, "previous");
    }

    #[test]
    fn live_merge_updates_agent_name_without_dropping_enriched_fields() {
        let mut existing = vec![PlayerDisplayData {
            puuid: "player-1".into(),
            game_name: "OldName".into(),
            tag_line: "NA1".into(),
            team_id: "Blue".into(),
            agent_name: String::new(),
            rank_name: "Ascendant 1".into(),
            current_rank: 21,
            rr: 55,
            party_number: 2,
            is_star_user: true,
            enriched: true,
            ..Default::default()
        }];

        let refreshed = vec![PlayerDisplayData {
            puuid: "player-1".into(),
            game_name: "NewName".into(),
            tag_line: "NA1".into(),
            team_id: "Blue".into(),
            agent_name: "Jett".into(),
            ..Default::default()
        }];

        merge_live_players(&mut existing, refreshed);

        assert_eq!(existing.len(), 1);
        assert_eq!(existing[0].game_name, "NewName");
        assert_eq!(existing[0].agent_name, "Jett");
        assert_eq!(existing[0].rank_name, "Ascendant 1");
        assert_eq!(existing[0].rr, 55);
        assert_eq!(existing[0].party_number, 2);
        assert!(existing[0].is_star_user);
        assert!(existing[0].enriched);
    }

    #[test]
    fn live_merge_updates_team_assignment_without_resetting_enrichment() {
        let mut existing = vec![PlayerDisplayData {
            puuid: "local-player".into(),
            team_id: "Blue".into(),
            skin_name: "Prime Vandal".into(),
            skin_level: 4,
            skin_level_total: 4,
            party_id: "party-1".into(),
            party_number: 1,
            current_rank: 20,
            rank_name: "Diamond 3".into(),
            enriched: true,
            ..Default::default()
        }];

        let refreshed = vec![PlayerDisplayData {
            puuid: "local-player".into(),
            team_id: "Red".into(),
            skin_name: "Prime Vandal".into(),
            skin_level: 4,
            skin_level_total: 4,
            ..Default::default()
        }];

        merge_live_players(&mut existing, refreshed);

        assert_eq!(existing[0].team_id, "Red");
        assert_eq!(existing[0].party_id, "party-1");
        assert_eq!(existing[0].party_number, 1);
        assert_eq!(existing[0].rank_name, "Diamond 3");
        assert!(existing[0].enriched);
    }

    #[test]
    fn match_merge_preserves_players_missing_from_partial_refresh() {
        let mut existing = vec![
            PlayerDisplayData {
                puuid: "local-player".into(),
                game_name: "Local".into(),
                team_id: "Blue".into(),
                ..Default::default()
            },
            PlayerDisplayData {
                puuid: "teammate".into(),
                game_name: "Teammate".into(),
                team_id: "Blue".into(),
                current_rank: 20,
                enriched: true,
                ..Default::default()
            },
        ];
        let refreshed = vec![PlayerDisplayData {
            puuid: "local-player".into(),
            game_name: "Local Updated".into(),
            team_id: "Blue".into(),
            ..Default::default()
        }];

        merge_match_players(&mut existing, refreshed);

        assert_eq!(existing.len(), 2);
        assert_eq!(existing[0].game_name, "Local Updated");
        assert_eq!(existing[1].puuid, "teammate");
        assert_eq!(existing[1].current_rank, 20);
        assert!(existing[1].enriched);
    }

    #[test]
    fn partial_roster_is_recognized_as_existing_match_subset() {
        let existing = vec![
            PlayerDisplayData {
                puuid: "local-player".into(),
                ..Default::default()
            },
            PlayerDisplayData {
                puuid: "teammate".into(),
                ..Default::default()
            },
        ];
        let partial = vec![PlayerDisplayData {
            puuid: "local-player".into(),
            ..Default::default()
        }];
        let different = vec![PlayerDisplayData {
            puuid: "new-player".into(),
            ..Default::default()
        }];

        assert!(player_roster_is_subset(&existing, &partial));
        assert!(!player_roster_is_subset(&existing, &different));
    }

    #[test]
    fn partial_side_swap_keeps_missing_players_without_recoloring() {
        let mut existing = vec![
            PlayerDisplayData {
                puuid: "local-player".into(),
                team_id: "Blue".into(),
                ..Default::default()
            },
            PlayerDisplayData {
                puuid: "teammate".into(),
                team_id: "Red".into(),
                ..Default::default()
            },
        ];
        let refreshed = vec![PlayerDisplayData {
            puuid: "local-player".into(),
            team_id: "Red".into(),
            ..Default::default()
        }];

        merge_or_swap_side_change(&mut existing, refreshed);

        assert_eq!(existing.len(), 2);
        assert_eq!(existing[0].team_id, "Red");
        assert_eq!(existing[1].puuid, "teammate");
        assert_eq!(existing[1].team_id, "Red");
    }

    #[test]
    fn hydrate_player_history_prefers_existing_match_snapshot() {
        let mut player = PlayerDisplayData {
            puuid: "player-1".into(),
            ..Default::default()
        };
        let existing_players_by_puuid = HashMap::from([(
            "player-1".to_string(),
            PlayerDisplayData {
                puuid: "player-1".into(),
                times_seen_before: 4,
                last_seen_at: "2026-03-08 12:00:00".into(),
                last_seen_game_name: "Existing".into(),
                last_seen_tag_line: "OLD".into(),
                last_seen_map_name: "Ascent".into(),
                last_seen_agent_name: "Jett".into(),
                last_seen_kd: Some(1.24),
                ..Default::default()
            },
        )]);

        hydrate_player_history(
            &mut player,
            "local-player",
            &existing_players_by_puuid,
            Some(EncounterRecord {
                game_name: "Database".into(),
                tag_line: "NEW".into(),
                times_seen: 9,
                last_seen_at: "2026-03-10 12:00:00".into(),
                last_map_name: "Bind".into(),
                last_agent_name: "Sage".into(),
                last_match_kd: Some(0.95),
            }),
        );

        assert_eq!(player.times_seen_before, 4);
        assert_eq!(player.last_seen_at, "2026-03-08 12:00:00");
        assert_eq!(player.last_seen_game_name, "Existing");
        assert_eq!(player.last_seen_tag_line, "OLD");
        assert_eq!(player.last_seen_map_name, "Ascent");
        assert_eq!(player.last_seen_agent_name, "Jett");
        assert_eq!(player.last_seen_kd, Some(1.24));
    }

    #[test]
    fn hydrate_player_history_uses_database_when_no_existing_snapshot() {
        let mut player = PlayerDisplayData {
            puuid: "player-1".into(),
            ..Default::default()
        };

        hydrate_player_history(
            &mut player,
            "local-player",
            &HashMap::new(),
            Some(EncounterRecord {
                game_name: "Database".into(),
                tag_line: "TAG".into(),
                times_seen: 3,
                last_seen_at: "2026-03-07 12:00:00".into(),
                last_map_name: "Haven".into(),
                last_agent_name: "Omen".into(),
                last_match_kd: Some(1.11),
            }),
        );

        assert_eq!(player.times_seen_before, 3);
        assert_eq!(player.last_seen_at, "2026-03-07 12:00:00");
        assert_eq!(player.last_seen_game_name, "Database");
        assert_eq!(player.last_seen_tag_line, "TAG");
        assert_eq!(player.last_seen_map_name, "Haven");
        assert_eq!(player.last_seen_agent_name, "Omen");
        assert_eq!(player.last_seen_kd, Some(1.11));
    }

    #[test]
    fn refreshed_player_is_recorded_with_current_match_details() {
        let data_dir =
            std::env::temp_dir().join(format!("star-client-history-{}", uuid::Uuid::new_v4()));

        {
            let history = PlayerHistory::open(&data_dir).unwrap();
            let mut players = vec![PlayerDisplayData {
                puuid: "player-1".into(),
                game_name: "Player".into(),
                tag_line: "TAG".into(),
                agent_name: "Sage".into(),
                ..Default::default()
            }];

            sync_current_match_history(
                &history,
                &mut players,
                "local-player",
                "match-1",
                "Haven",
                &HashMap::new(),
                true,
            );

            let during_match = history.encounter("player-1", "match-1").unwrap();
            assert_eq!(during_match.times_seen, 0);
            assert!(during_match.last_seen_at.is_empty());

            let after_match = history.encounter("player-1", "match-2").unwrap();
            assert_eq!(after_match.times_seen, 1);
            assert_eq!(after_match.last_map_name, "Haven");
            assert_eq!(after_match.last_agent_name, "Sage");
        }

        let _ = std::fs::remove_dir_all(data_dir);
    }

    #[test]
    fn refreshes_encounter_identity_when_name_appears_mid_match() {
        let player = PlayerDisplayData {
            game_name: "Revealed".into(),
            tag_line: "TAG".into(),
            ..Default::default()
        };
        let existing_player = PlayerDisplayData::default();

        assert!(should_refresh_encounter_identity(
            &player,
            Some(&existing_player)
        ));
    }

    #[test]
    fn skips_encounter_identity_refresh_when_name_is_unchanged() {
        let player = PlayerDisplayData {
            game_name: "Same".into(),
            tag_line: "TAG".into(),
            ..Default::default()
        };
        let existing_player = PlayerDisplayData {
            game_name: "Same".into(),
            tag_line: "TAG".into(),
            ..Default::default()
        };

        assert!(!should_refresh_encounter_identity(
            &player,
            Some(&existing_player)
        ));
    }

    #[test]
    fn ignores_transient_waiting_for_client_while_in_match() {
        let previous_state = GameState::Ingame {
            match_id: "match-1".into(),
        };
        let mut waiting_polls = 0;

        for _ in 0..WAITING_FOR_CLIENT_DEBOUNCE_POLLS - 1 {
            assert_eq!(
                stabilize_game_state(
                    &previous_state,
                    GameState::WaitingForClient,
                    &mut waiting_polls,
                ),
                previous_state
            );
        }
    }

    #[test]
    fn accepts_waiting_for_client_after_threshold() {
        let previous_state = GameState::Ingame {
            match_id: "match-1".into(),
        };
        let mut waiting_polls = WAITING_FOR_CLIENT_DEBOUNCE_POLLS - 1;

        assert_eq!(
            stabilize_game_state(
                &previous_state,
                GameState::WaitingForClient,
                &mut waiting_polls,
            ),
            GameState::WaitingForClient
        );
    }

    #[test]
    fn resets_waiting_debounce_after_valid_state() {
        let previous_state = GameState::Ingame {
            match_id: "match-1".into(),
        };
        let mut waiting_polls = 2;

        assert_eq!(
            stabilize_game_state(
                &previous_state,
                GameState::Ingame {
                    match_id: "match-1".into()
                },
                &mut waiting_polls,
            ),
            previous_state
        );
        assert_eq!(waiting_polls, 0);
    }

    #[test]
    fn ignores_transient_menu_while_in_match() {
        let previous_state = GameState::Ingame {
            match_id: "match-1".into(),
        };
        let mut waiting_polls = 0;

        for _ in 0..WAITING_FOR_CLIENT_DEBOUNCE_POLLS - 1 {
            assert_eq!(
                stabilize_game_state(&previous_state, GameState::Menu, &mut waiting_polls),
                previous_state
            );
        }
    }

    #[test]
    fn accepts_menu_after_debounce_threshold() {
        let previous_state = GameState::Ingame {
            match_id: "match-1".into(),
        };
        let mut waiting_polls = WAITING_FOR_CLIENT_DEBOUNCE_POLLS - 1;

        assert_eq!(
            stabilize_game_state(&previous_state, GameState::Menu, &mut waiting_polls),
            GameState::Menu
        );
    }

    #[test]
    fn menu_live_poll_does_not_use_initial_player_snapshot() {
        assert!(should_fetch_initial_player_snapshot(
            &GameState::Menu,
            true,
            false,
            false
        ));
        assert!(!should_fetch_initial_player_snapshot(
            &GameState::Menu,
            false,
            false,
            false
        ));
    }

    #[test]
    fn match_snapshot_fetches_on_match_or_overlay_changes() {
        let ingame = GameState::Ingame {
            match_id: "match-1".into(),
        };

        assert!(should_fetch_initial_player_snapshot(
            &ingame, false, true, false
        ));
        assert!(should_fetch_initial_player_snapshot(
            &ingame, true, false, false
        ));
        assert!(should_fetch_initial_player_snapshot(
            &ingame, false, false, true
        ));
        assert!(!should_fetch_initial_player_snapshot(
            &ingame, false, false, false
        ));
    }

    #[test]
    fn carries_over_existing_enrichment_for_live_menu_refreshes() {
        let mut refreshed = vec![
            PlayerDisplayData {
                puuid: "player-1".into(),
                game_name: "NewName".into(),
                tag_line: "NA1".into(),
                team_id: "party".into(),
                party_id: "party-live".into(),
                party_number: 1,
                ..Default::default()
            },
            PlayerDisplayData {
                puuid: "player-2".into(),
                game_name: "NewPlayer".into(),
                tag_line: "NA1".into(),
                team_id: "party".into(),
                party_id: "party-live".into(),
                party_number: 1,
                ..Default::default()
            },
        ];
        let existing = HashMap::from([(
            "player-1".to_string(),
            PlayerDisplayData {
                puuid: "player-1".into(),
                current_rank: 21,
                rank_name: "Ascendant 1".into(),
                kd: 1.25,
                headshot_percent: 24.0,
                enriched: true,
                ..Default::default()
            },
        )]);

        carry_over_existing_enrichment(&mut refreshed, &existing);

        assert!(refreshed[0].enriched);
        assert_eq!(refreshed[0].rank_name, "Ascendant 1");
        assert_eq!(refreshed[0].kd, 1.25);
        assert_eq!(refreshed[0].game_name, "NewName");
        assert!(!refreshed[1].enriched);
    }

    #[test]
    fn carry_over_preserves_enriched_stats_with_new_team_id() {
        let source = PlayerDisplayData {
            puuid: "player-1".into(),
            team_id: "Blue".into(),
            current_rank: 21,
            rank_name: "Ascendant 1".into(),
            rr: 55,
            peak_rank: 24,
            peak_rank_name: "Immortal 1".into(),
            previous_rank: 20,
            previous_rank_name: "Diamond 3".into(),
            kd: 1.32,
            headshot_percent: 28.5,
            winrate: 56.0,
            wins: 28,
            games: 50,
            current_act_games: 20,
            earned_rr: 18,
            has_comp_update: true,
            is_star_user: true,
            enriched: true,
            ..Default::default()
        };

        // Ingame player has a different team_id (sides swapped) and no enrichment
        let mut player = PlayerDisplayData {
            puuid: "player-1".into(),
            game_name: "NewName".into(),
            tag_line: "NA1".into(),
            team_id: "Red".into(),
            agent_name: "Jett".into(),
            ..Default::default()
        };

        carry_over_enrichment(&mut player, &source);

        // Enriched stats carried over
        assert!(player.enriched);
        assert_eq!(player.current_rank, 21);
        assert_eq!(player.rank_name, "Ascendant 1");
        assert_eq!(player.rr, 55);
        assert_eq!(player.kd, 1.32);
        assert_eq!(player.headshot_percent, 28.5);
        assert!(player.is_star_user);

        // Basic fields from Phase 1 preserved (not overwritten)
        assert_eq!(player.team_id, "Red");
        assert_eq!(player.game_name, "NewName");
        assert_eq!(player.agent_name, "Jett");
    }

    #[test]
    fn carry_over_party_preserves_pregame_groupings() {
        let source = PlayerDisplayData {
            puuid: "player-1".into(),
            party_id: "pregame-party".into(),
            party_number: 2,
            ..Default::default()
        };
        let mut player = PlayerDisplayData {
            puuid: "player-1".into(),
            team_id: "Red".into(),
            ..Default::default()
        };

        assert!(carry_over_party(&mut player, &source));
        assert_eq!(player.party_id, "pregame-party");
        assert_eq!(player.party_number, 2);
        assert_eq!(player.team_id, "Red");
    }

    #[test]
    fn carry_over_party_does_not_overwrite_live_party() {
        let source = PlayerDisplayData {
            puuid: "player-1".into(),
            party_id: "pregame-party".into(),
            party_number: 1,
            ..Default::default()
        };
        let mut player = PlayerDisplayData {
            puuid: "player-1".into(),
            party_id: "live-party".into(),
            party_number: 3,
            ..Default::default()
        };

        assert!(!carry_over_party(&mut player, &source));
        assert_eq!(player.party_id, "live-party");
        assert_eq!(player.party_number, 3);
    }

    #[test]
    fn carry_over_parties_copies_missing_groupings_by_puuid() {
        let existing = vec![
            PlayerDisplayData {
                puuid: "stack-a".into(),
                party_id: "party-1".into(),
                party_number: 1,
                ..Default::default()
            },
            PlayerDisplayData {
                puuid: "stack-b".into(),
                party_id: "party-1".into(),
                party_number: 1,
                ..Default::default()
            },
        ];
        let mut refreshed = vec![
            PlayerDisplayData {
                puuid: "stack-a".into(),
                team_id: "Blue".into(),
                ..Default::default()
            },
            PlayerDisplayData {
                puuid: "stack-b".into(),
                team_id: "Blue".into(),
                ..Default::default()
            },
            PlayerDisplayData {
                puuid: "solo".into(),
                team_id: "Red".into(),
                ..Default::default()
            },
        ];

        carry_over_parties(&mut refreshed, &existing);

        assert_eq!(refreshed[0].party_id, "party-1");
        assert_eq!(refreshed[0].party_number, 1);
        assert_eq!(refreshed[1].party_id, "party-1");
        assert_eq!(refreshed[1].party_number, 1);
        assert!(refreshed[2].party_id.is_empty());
        assert_eq!(refreshed[2].party_number, 0);
    }

    #[test]
    fn detects_ingame_match_id_change() {
        assert!(is_ingame_match_id_change(
            &GameState::Ingame {
                match_id: "first-half".into()
            },
            &GameState::Ingame {
                match_id: "second-half".into()
            },
        ));
        assert!(!is_ingame_match_id_change(
            &GameState::Pregame {
                match_id: "pregame".into()
            },
            &GameState::Ingame {
                match_id: "coregame".into()
            },
        ));
    }

    #[test]
    fn side_swap_uses_refreshed_team_assignments_when_available() {
        let mut existing = vec![
            PlayerDisplayData {
                puuid: "player-1".into(),
                team_id: "Blue".into(),
                current_rank: 21,
                rank_name: "Ascendant 1".into(),
                enriched: true,
                ..Default::default()
            },
            PlayerDisplayData {
                puuid: "player-2".into(),
                team_id: "Red".into(),
                current_rank: 18,
                rank_name: "Diamond 1".into(),
                enriched: true,
                ..Default::default()
            },
        ];

        let refreshed = vec![
            PlayerDisplayData {
                puuid: "player-1".into(),
                team_id: "Red".into(),
                ..Default::default()
            },
            PlayerDisplayData {
                puuid: "player-2".into(),
                team_id: "Blue".into(),
                ..Default::default()
            },
        ];

        assert!(same_player_roster(&existing, &refreshed));
        merge_or_swap_side_change(&mut existing, refreshed);

        assert_eq!(existing[0].team_id, "Red");
        assert_eq!(existing[1].team_id, "Blue");
        assert_eq!(existing[0].rank_name, "Ascendant 1");
        assert!(existing[0].enriched);
    }

    #[test]
    fn side_swap_keeps_team_ids_when_refreshed_players_are_empty() {
        let mut existing = vec![
            PlayerDisplayData {
                puuid: "player-1".into(),
                team_id: "Blue".into(),
                enriched: true,
                ..Default::default()
            },
            PlayerDisplayData {
                puuid: "player-2".into(),
                team_id: "Red".into(),
                enriched: true,
                ..Default::default()
            },
        ];

        merge_or_swap_side_change(&mut existing, Vec::new());

        assert_eq!(existing[0].team_id, "Blue");
        assert_eq!(existing[1].team_id, "Red");
        assert!(existing[0].enriched);
        assert!(existing[1].enriched);
    }

    #[test]
    fn side_swap_keeps_team_ids_when_refreshed_teams_have_not_changed() {
        let mut existing = vec![PlayerDisplayData {
            puuid: "player-1".into(),
            team_id: "Blue".into(),
            enriched: true,
            ..Default::default()
        }];

        let refreshed = vec![PlayerDisplayData {
            puuid: "player-1".into(),
            team_id: "Blue".into(),
            ..Default::default()
        }];

        merge_or_swap_side_change(&mut existing, refreshed);

        assert_eq!(existing[0].team_id, "Blue");
        assert!(existing[0].enriched);
    }

    #[test]
    fn presence_rounds_come_from_the_current_match_scoreline() {
        let presence = PrivatePresence::from_json(&serde_json::json!({
            "sessionLoopState": "INGAME",
            "partyOwnerMatchScoreAllyTeam": 7,
            "partyOwnerMatchScoreEnemyTeam": 5,
        }));
        assert_eq!(presence_rounds_for_match(&presence, "match-1"), Some(12));

        let other_match = PrivatePresence {
            match_id: "match-0".into(),
            ..presence.clone()
        };
        assert_eq!(presence_rounds_for_match(&other_match, "match-1"), None);

        let menu = PrivatePresence {
            session_loop_state: "MENUS".into(),
            ..presence
        };
        assert_eq!(presence_rounds_for_match(&menu, "match-1"), None);
    }

    #[test]
    fn presence_scores_tolerate_missing_or_odd_values() {
        let presence = PrivatePresence::from_json(&serde_json::json!({
            "sessionLoopState": "INGAME",
            "partyOwnerMatchScoreAllyTeam": null,
            "partyOwnerMatchScoreEnemyTeam": "3",
        }));
        assert_eq!(presence.party_owner_match_score_enemy_team, Some(3));
        assert_eq!(presence_rounds_for_match(&presence, "match-1"), None);
    }

    #[test]
    fn presence_scores_read_from_nested_party_presence() {
        let presence = PrivatePresence::from_json(&serde_json::json!({
            "matchPresenceData": { "sessionLoopState": "INGAME" },
            "partyPresenceData": {
                "partyOwnerMatchScoreAllyTeam": 4,
                "partyOwnerMatchScoreEnemyTeam": 9,
            },
        }));
        assert_eq!(presence_rounds_for_match(&presence, "match-1"), Some(13));
    }

    #[test]
    fn a_new_screen_causes_one_early_poll() {
        let mut noticed = None;
        let mut check = |shown: &GameState, screen: &str| {
            super::is_new_screen(shown, screen.into(), &mut noticed)
        };
        let agent_select = GameState::Pregame {
            match_id: "match-1".into(),
        };

        assert!(!check(&GameState::Menu, "MENUS"));
        assert!(!check(&GameState::Menu, ""));
        assert!(check(&GameState::Menu, "PREGAME"));
        assert!(!check(&GameState::Menu, "PREGAME"));
        assert!(!check(&agent_select, "PREGAME"));
        assert!(check(&agent_select, "INGAME"));
        assert!(!check(&agent_select, "INGAME"));
    }
}
