use super::{auth, endpoints, lockfile, rate_limit::rate_limit_wait, types::*};
use anyhow::Result;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

const RIOT_REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
const NAME_CACHE_TTL: Duration = Duration::from_secs(600);

#[derive(Clone)]
pub struct RiotApiClient {
    http: reqwest::Client,
    rate_limited_until: Arc<parking_lot::Mutex<Option<Instant>>>,
    auth: RiotAuth,
    client_version: String,
    content_cache: Option<ContentResponse>,
    agent_cache: HashMap<String, AgentData>,
    agent_cache_fetched_at: Option<Instant>,
    unknown_agent_uuids: HashSet<String>,
    map_cache: HashMap<String, String>,
    /// Map URL/UUID (lowercase) -> loading-screen image URL.
    map_splash_cache: HashMap<String, String>,
    map_cache_fetched_at: Option<Instant>,
    unknown_map_ids: HashSet<String>,
    /// The weapon `skin_cache` holds the skin levels of.
    skin_cache_weapon: &'static str,
    skin_cache: HashMap<String, SkinLevelInfo>,
    current_match_id: String,
    name_cache: HashMap<String, (Instant, NameServiceEntry)>,
    loadouts_cache: Option<LoadoutsResponse>,
}

impl RiotApiClient {
    pub fn new(auth: RiotAuth) -> Result<Self> {
        let http = reqwest::Client::builder()
            .danger_accept_invalid_certs(true)
            .timeout(RIOT_REQUEST_TIMEOUT)
            .build()?;

        Ok(Self {
            http,
            rate_limited_until: Arc::default(),
            auth,
            client_version: String::new(),
            content_cache: None,
            agent_cache: HashMap::new(),
            agent_cache_fetched_at: None,
            unknown_agent_uuids: HashSet::new(),
            map_cache: HashMap::new(),
            map_splash_cache: HashMap::new(),
            map_cache_fetched_at: None,
            unknown_map_ids: HashSet::new(),
            skin_cache_weapon: "",
            skin_cache: HashMap::new(),
            current_match_id: String::new(),
            name_cache: HashMap::new(),
            loadouts_cache: None,
        })
    }

    /// When Riot's last request to slow down ends, or ended.
    pub fn rate_limited_until(&self) -> Option<Instant> {
        *self.rate_limited_until.lock()
    }

    pub fn is_rate_limited(&self) -> bool {
        self.rate_limited_until()
            .is_some_and(|until| until > Instant::now())
    }

    /// Turns "too many requests" into an error and remembers how long to wait.
    fn check_rate_limit(&self, response: reqwest::Response) -> Result<reqwest::Response> {
        if response.status() != reqwest::StatusCode::TOO_MANY_REQUESTS {
            return Ok(response);
        }
        let wait = rate_limit_wait(
            response
                .headers()
                .get(reqwest::header::RETRY_AFTER)
                .and_then(|value| value.to_str().ok()),
        );
        let mut until = self.rate_limited_until.lock();
        *until = (*until).max(Some(Instant::now() + wait));
        anyhow::bail!("Riot rate limit reached, waiting {} s", wait.as_secs())
    }

    pub fn puuid(&self) -> &str {
        &self.auth.puuid
    }

    pub async fn refresh_auth_from_lockfile(&mut self) -> Result<bool> {
        let lockfile_data = lockfile::read_lockfile()?;
        let refreshed_auth = auth::authenticate(&lockfile_data).await?;
        Ok(self.apply_auth(refreshed_auth))
    }

    fn apply_auth(&mut self, next_auth: RiotAuth) -> bool {
        let changed = self.auth.puuid != next_auth.puuid
            || self.auth.lockfile.port != next_auth.lockfile.port
            || self.auth.lockfile.password != next_auth.lockfile.password
            || self.auth.lockfile.protocol != next_auth.lockfile.protocol
            || self.auth.access_token != next_auth.access_token
            || self.auth.entitlements_token != next_auth.entitlements_token
            || self.auth.region != next_auth.region
            || self.auth.shard != next_auth.shard;

        if changed {
            if self.auth.puuid != next_auth.puuid || self.auth.shard != next_auth.shard {
                self.name_cache.clear();
                self.loadouts_cache = None;
            }
            self.auth = next_auth;
            self.content_cache = None;
        }

        changed
    }

    fn riot_headers(&self) -> reqwest::header::HeaderMap {
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert(
            "Authorization",
            format!("Bearer {}", self.auth.access_token)
                .parse()
                .unwrap(),
        );
        headers.insert(
            "X-Riot-Entitlements-JWT",
            self.auth.entitlements_token.parse().unwrap(),
        );
        headers.insert(
            "X-Riot-ClientPlatform",
            "ew0KCSJwbGF0Zm9ybVR5cGUiOiAiUEMiLA0KCSJwbGF0Zm9ybU9TIjogIldpbmRvd3MiLA0KCSJwbGF0Zm9ybU9TVmVyc2lvbiI6ICIxMC4wLjE5MDQyLjEuMjU2LjY0Yml0IiwNCgkicGxhdGZvcm1DaGlwc2V0IjogIlVua25vd24iDQp9"
                .parse()
                .unwrap(),
        );
        if !self.client_version.is_empty() {
            headers.insert("X-Riot-ClientVersion", self.client_version.parse().unwrap());
        }
        headers
    }

    fn local_headers(&self) -> reqwest::header::HeaderMap {
        let mut headers = reqwest::header::HeaderMap::new();
        let basic = base64::Engine::encode(
            &base64::engine::general_purpose::STANDARD,
            format!("riot:{}", self.auth.lockfile.password),
        );
        headers.insert("Authorization", format!("Basic {}", basic).parse().unwrap());
        headers
    }

    // --- Presence ---

    pub async fn get_presences(&self) -> Result<Vec<Presence>> {
        let url = endpoints::local_presence(self.auth.lockfile.port);
        let resp: PresencesResponse = self
            .http
            .get(&url)
            .headers(self.local_headers())
            .send()
            .await?
            .json()
            .await?;
        Ok(resp.presences)
    }

    pub async fn get_valorant_presences(&self) -> Result<Vec<(Puuid, PrivatePresence)>> {
        let presences = self.get_presences().await?;
        Ok(presences
            .into_iter()
            .filter_map(|presence| {
                if presence.product != "valorant" {
                    return None;
                }

                let private = decode_private_presence(presence.private.as_deref())?;
                Some((presence.puuid, private))
            })
            .collect())
    }

    /// The local player's decoded Valorant presence as raw JSON. Riot moves
    /// fields between nested objects across patches, so callers that need
    /// many fields read them from the JSON directly.
    pub async fn get_self_presence_json(&self) -> Result<Option<serde_json::Value>> {
        let presences = self.get_presences().await?;
        Ok(presences
            .into_iter()
            .find(|presence| presence.puuid == self.auth.puuid && presence.product == "valorant")
            .and_then(|presence| {
                let encoded = presence.private?;
                let decoded =
                    base64::Engine::decode(&base64::engine::general_purpose::STANDARD, encoded)
                        .ok()?;
                serde_json::from_slice(&decoded).ok()
            }))
    }

    pub async fn get_self_presence(&self) -> Result<Option<PrivatePresence>> {
        let presences = self.get_valorant_presences().await?;
        for (puuid, presence) in presences {
            if puuid == self.auth.puuid {
                return Ok(Some(presence));
            }
        }
        Ok(None)
    }

    // --- MMR ---

    pub async fn get_mmr(&self, puuid: &str) -> Result<MmrResponse> {
        let url = endpoints::mmr(&self.auth, puuid);
        let response = self
            .http
            .get(&url)
            .headers(self.riot_headers())
            .send()
            .await?;
        let response = self.check_rate_limit(response)?;

        let status = response.status();
        let resp_text = response.text().await?;

        if !status.is_success() {
            // Riot returns 404 on this endpoint for every player during an
            // active match; ranks are sourced from competitive updates instead,
            // so this is expected rather than an error.
            if status.as_u16() == 404 {
                tracing::debug!(
                    "MMR request for {} returned 404 (expected during an active match)",
                    &puuid[..8.min(puuid.len())]
                );
            } else {
                tracing::warn!(
                    "MMR request for {} returned HTTP {}: {}",
                    &puuid[..8.min(puuid.len())],
                    status.as_u16(),
                    &resp_text[..500.min(resp_text.len())]
                );
            }
            return Ok(MmrResponse::default());
        }

        match serde_json::from_str::<MmrResponse>(&resp_text) {
            Ok(mmr) => {
                if mmr.subject.is_none() && mmr.queue_skills.is_none() {
                    tracing::warn!(
                        "MMR response for {} parsed OK but has no data — raw: {}",
                        &puuid[..8.min(puuid.len())],
                        &resp_text[..500.min(resp_text.len())]
                    );
                }
                Ok(mmr)
            }
            Err(e) => {
                tracing::warn!(
                    "MMR deserialization failed for {}: {} — raw: {}",
                    &puuid[..8.min(puuid.len())],
                    e,
                    &resp_text[..500.min(resp_text.len())]
                );
                Ok(MmrResponse::default())
            }
        }
    }

    // --- Competitive Updates ---

    pub async fn get_competitive_updates(&self, puuid: &str) -> Result<CompetitiveUpdatesResponse> {
        let url = endpoints::competitive_updates(&self.auth, puuid);
        let resp = self
            .http
            .get(&url)
            .headers(self.riot_headers())
            .send()
            .await?;
        let text = self.check_rate_limit(resp)?.text().await?;
        let parsed: CompetitiveUpdatesResponse = serde_json::from_str(&text).map_err(|e| {
            tracing::debug!("Competitive updates response body: {}", text);
            e
        })?;
        Ok(parsed)
    }

    // --- Match Details ---

    pub async fn get_match_details(&self, match_id: &str) -> Result<MatchDetailsResponse> {
        let url = endpoints::match_details(&self.auth, match_id);
        let resp = self
            .http
            .get(&url)
            .headers(self.riot_headers())
            .send()
            .await?;
        Ok(self.check_rate_limit(resp)?.json().await?)
    }

    /// Fetches match details into a caller-chosen shape, so callers that only
    /// need a few fields (e.g. party IDs) skip deserializing round data.
    pub async fn get_match_details_as<T: serde::de::DeserializeOwned>(
        &self,
        match_id: &str,
    ) -> Result<T> {
        let url = endpoints::match_details(&self.auth, match_id);
        let resp = self
            .http
            .get(&url)
            .headers(self.riot_headers())
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        Ok(resp)
    }

    // --- Match History ---

    /// Recent match history with a caller-chosen depth (newest first).
    pub async fn get_match_history_depth(
        &self,
        puuid: &str,
        depth: usize,
    ) -> Result<serde_json::Value> {
        let url = endpoints::match_history_depth(&self.auth, puuid, depth);
        let resp = self
            .http
            .get(&url)
            .headers(self.riot_headers())
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        Ok(resp)
    }

    pub async fn get_match_history(&self, puuid: &str) -> Result<serde_json::Value> {
        let url = endpoints::match_history(&self.auth, puuid);
        let resp = self
            .http
            .get(&url)
            .headers(self.riot_headers())
            .send()
            .await?;
        Ok(self.check_rate_limit(resp)?.json().await?)
    }

    // --- Name Service ---

    /// Forgets the names and loadouts of the previous match.
    pub fn enter_match(&mut self, match_id: &str) {
        if self.current_match_id != match_id {
            self.current_match_id = match_id.to_string();
            self.name_cache.clear();
            self.loadouts_cache = None;
        }
    }

    /// Names for `puuids`, asking Riot only for the ones not seen recently.
    pub async fn get_names(&mut self, puuids: &[String]) -> Vec<NameServiceEntry> {
        self.name_cache
            .retain(|_, (fetched_at, _)| fetched_at.elapsed() < NAME_CACHE_TTL);
        let (cached, missing): (Vec<_>, Vec<_>) = puuids
            .iter()
            .cloned()
            .partition(|puuid| self.name_cache.contains_key(puuid));
        if !missing.is_empty() {
            let fetched = self.fetch_names(&missing).await.unwrap_or_default();
            return self.merge_names(&cached, fetched);
        }
        self.merge_names(&cached, Vec::new())
    }

    /// Adds the cached names to the fetched ones. Blank names are not cached,
    /// because Riot can fill them in later.
    fn merge_names(
        &mut self,
        cached: &[String],
        fetched: Vec<NameServiceEntry>,
    ) -> Vec<NameServiceEntry> {
        let mut names: Vec<NameServiceEntry> = cached
            .iter()
            .filter_map(|puuid| self.name_cache.get(puuid))
            .map(|(_, entry)| entry.clone())
            .collect();
        for entry in &fetched {
            if entry
                .game_name
                .as_deref()
                .is_some_and(|name| !name.is_empty())
            {
                self.name_cache
                    .insert(entry.subject.clone(), (Instant::now(), entry.clone()));
            }
        }
        names.extend(fetched);
        names
    }

    async fn fetch_names(&self, puuids: &[String]) -> Result<Vec<NameServiceEntry>> {
        let url = endpoints::name_service(&self.auth);
        let resp = self
            .http
            .put(&url)
            .headers(self.riot_headers())
            .json(puuids)
            .send()
            .await?
            .json()
            .await?;
        Ok(resp)
    }

    // --- Player Session ---

    pub async fn get_player_session(&self) -> Result<PlayerSessionResponse> {
        let url = endpoints::player_session(&self.auth, &self.auth.puuid);
        let resp = self
            .http
            .get(&url)
            .headers(self.riot_headers())
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        Ok(resp)
    }

    // --- Pregame ---

    pub async fn get_pregame_player(&self) -> Result<PregamePlayerResponse> {
        let url = endpoints::pregame_player(&self.auth, &self.auth.puuid);
        let resp = self
            .http
            .get(&url)
            .headers(self.riot_headers())
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        Ok(resp)
    }

    pub async fn get_pregame_match(&self, match_id: &str) -> Result<PregameMatchResponse> {
        let url = endpoints::pregame_match(&self.auth, match_id);
        let resp = self
            .http
            .get(&url)
            .headers(self.riot_headers())
            .send()
            .await?
            .json()
            .await?;
        Ok(resp)
    }

    // --- Coregame ---

    pub async fn get_coregame_player(&self) -> Result<CoregamePlayerResponse> {
        let url = endpoints::coregame_player(&self.auth, &self.auth.puuid);
        let resp = self
            .http
            .get(&url)
            .headers(self.riot_headers())
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        Ok(resp)
    }

    pub async fn get_coregame_match(&self, match_id: &str) -> Result<CoregameMatchResponse> {
        let url = endpoints::coregame_match(&self.auth, match_id);
        let resp = self
            .http
            .get(&url)
            .headers(self.riot_headers())
            .send()
            .await?
            .json()
            .await?;
        Ok(resp)
    }

    /// Loadouts stay the same for a whole match, so Riot is only asked again
    /// while one of `puuids` has none.
    pub async fn get_match_loadouts(
        &mut self,
        match_id: &str,
        puuids: &[String],
    ) -> Result<LoadoutsResponse> {
        if let Some(cached) = &self.loadouts_cache {
            if has_every_loadout(cached, puuids) {
                return Ok(cached.clone());
            }
        }
        let loadouts = self.get_coregame_loadouts(match_id).await?;
        self.loadouts_cache = Some(loadouts.clone());
        Ok(loadouts)
    }

    pub async fn get_coregame_loadouts(&self, match_id: &str) -> Result<LoadoutsResponse> {
        let url = endpoints::coregame_loadouts(&self.auth, match_id);
        let resp = self
            .http
            .get(&url)
            .headers(self.riot_headers())
            .send()
            .await?
            .json()
            .await?;
        Ok(resp)
    }

    // --- Content ---

    pub async fn get_content(&mut self) -> Result<ContentResponse> {
        if let Some(cached) = &self.content_cache {
            return Ok(cached.clone());
        }
        let url = endpoints::content(&self.auth);
        let resp: ContentResponse = self
            .http
            .get(&url)
            .headers(self.riot_headers())
            .send()
            .await?
            .json()
            .await?;
        self.content_cache = Some(resp.clone());
        Ok(resp)
    }

    pub async fn get_current_season_id(&mut self) -> Result<Option<String>> {
        let content = self.get_content().await?;
        if let Some(seasons) = content.seasons {
            for season in &seasons {
                if season.is_active == Some(true) && season.season_type.as_deref() == Some("act") {
                    return Ok(season.i_d.clone());
                }
            }
        }
        Ok(None)
    }

    // --- valorant-api.com ---

    pub async fn fetch_client_version(&mut self) -> Result<()> {
        let resp: ValorantApiResponse<VersionData> = self
            .http
            .get("https://valorant-api.com/v1/version")
            .send()
            .await?
            .json()
            .await?;

        if let Some(data) = resp.data {
            if let Some(version) = data.riot_client_version {
                tracing::info!("Using client version: {}", version);
                self.client_version = version;
                return Ok(());
            }
        }

        tracing::warn!("Could not fetch client version from valorant-api.com");
        Ok(())
    }

    /// Fetches the agent, map and skin lists if they are not cached yet.
    pub async fn load_catalogs(&mut self, weapon_uuid: &'static str) {
        if let Err(e) = self.fetch_agents().await {
            tracing::debug!("Could not load the agent list early: {}", e);
        }
        if let Err(e) = self.fetch_maps_if_needed(false).await {
            tracing::debug!("Could not load the map list early: {}", e);
        }
        if let Err(e) = self.fetch_skin_levels(weapon_uuid).await {
            tracing::debug!("Could not load the skin list early: {}", e);
        }
    }

    pub async fn fetch_agents(&mut self) -> Result<()> {
        self.fetch_agents_if_needed(false).await
    }

    /// Resolves a character UUID to a display name and icon.
    ///
    /// Empty IDs are expected during pregame before a player locks an agent.
    /// Unknown IDs trigger a cache refresh so newly shipped agents are picked up
    /// without restarting the client.
    pub async fn resolve_agent(&mut self, uuid: &str) -> (String, Option<String>) {
        let uuid = uuid.trim();
        if uuid.is_empty() {
            return (String::new(), None);
        }

        let key = uuid.to_lowercase();
        if !self.agent_cache.contains_key(&key) {
            if let Err(e) = self.fetch_agents_if_needed(true).await {
                tracing::warn!("Failed to refresh agent cache: {}", e);
            }
        }

        if let Some(agent) = self.agent_cache.get(&key) {
            return (agent.display_name.clone(), agent.display_icon.clone());
        }

        if self.unknown_agent_uuids.insert(key) {
            tracing::warn!(
                "Agent UUID {} not found in cache ({} agents cached)",
                uuid,
                self.agent_cache.len()
            );
        }

        ("Unknown".into(), None)
    }

    async fn fetch_agents_if_needed(&mut self, refresh_if_stale: bool) -> Result<()> {
        const MIN_REFRESH_INTERVAL: Duration = Duration::from_secs(60);

        if !self.agent_cache.is_empty() {
            if !refresh_if_stale {
                return Ok(());
            }
            if self
                .agent_cache_fetched_at
                .is_some_and(|fetched_at| fetched_at.elapsed() < MIN_REFRESH_INTERVAL)
            {
                return Ok(());
            }
        }

        self.refresh_agents().await
    }

    async fn refresh_agents(&mut self) -> Result<()> {
        tracing::debug!("Fetching agent data from valorant-api.com");
        let resp: ValorantApiResponse<Vec<AgentData>> = self
            .http
            .get("https://valorant-api.com/v1/agents?isPlayableCharacter=true")
            .send()
            .await?
            .json()
            .await?;
        if let Some(agents) = resp.data {
            tracing::debug!("Loaded {} agents into cache", agents.len());
            self.agent_cache.clear();
            for agent in agents {
                let key = agent.uuid.to_lowercase();
                self.unknown_agent_uuids.remove(&key);
                self.agent_cache.insert(key, agent);
            }
            self.agent_cache_fetched_at = Some(Instant::now());
        } else {
            tracing::warn!("Agent API returned status {} but no data", resp.status);
        }
        Ok(())
    }

    /// Resolves either a map URL or UUID to its current display name.
    ///
    /// The live map catalog avoids requiring a client update whenever Riot
    /// ships a map with a new internal codename.
    pub async fn resolve_map(&mut self, map_id: &str) -> Option<String> {
        let map_id = map_id.trim();
        if map_id.is_empty() {
            return None;
        }

        let key = map_id.to_lowercase();
        if !self.map_cache.contains_key(&key) {
            if let Err(e) = self.fetch_maps_if_needed(true).await {
                tracing::warn!("Failed to refresh map cache: {}", e);
            }
        }

        if let Some(name) = self.map_cache.get(&key) {
            return Some(name.clone());
        }

        if self.unknown_map_ids.insert(key) {
            tracing::warn!(
                "Map ID {} not found in cache ({} map identifiers cached)",
                map_id,
                self.map_cache.len()
            );
        }

        None
    }

    /// Loading-screen image for a map URL or UUID already seen by `resolve_map`.
    pub fn map_splash(&self, map_id: &str) -> Option<String> {
        self.map_splash_cache
            .get(&map_id.trim().to_lowercase())
            .cloned()
    }

    async fn fetch_maps_if_needed(&mut self, refresh_if_stale: bool) -> Result<()> {
        const MIN_REFRESH_INTERVAL: Duration = Duration::from_secs(60);

        if !self.map_cache.is_empty() {
            if !refresh_if_stale {
                return Ok(());
            }
            if self
                .map_cache_fetched_at
                .is_some_and(|fetched_at| fetched_at.elapsed() < MIN_REFRESH_INTERVAL)
            {
                return Ok(());
            }
        }

        self.refresh_maps().await
    }

    async fn refresh_maps(&mut self) -> Result<()> {
        tracing::debug!("Fetching map data from valorant-api.com");
        let resp: ValorantApiResponse<Vec<MapData>> = self
            .http
            .get("https://valorant-api.com/v1/maps")
            .send()
            .await?
            .json()
            .await?;
        if let Some(maps) = resp.data {
            tracing::debug!("Loaded {} maps into cache", maps.len());
            self.map_cache.clear();
            self.map_splash_cache.clear();
            for map in maps {
                let display_name = map.display_name;
                let uuid_key = map.uuid.to_lowercase();
                self.unknown_map_ids.remove(&uuid_key);
                self.map_cache.insert(uuid_key.clone(), display_name.clone());
                if let Some(splash) = &map.splash {
                    self.map_splash_cache.insert(uuid_key, splash.clone());
                }

                if let Some(map_url) = map.map_url {
                    let url_key = map_url.to_lowercase();
                    self.unknown_map_ids.remove(&url_key);
                    self.map_cache.insert(url_key.clone(), display_name);
                    if let Some(splash) = map.splash {
                        self.map_splash_cache.insert(url_key, splash);
                    }
                }
            }
            self.map_cache_fetched_at = Some(Instant::now());
        } else {
            tracing::warn!("Map API returned status {} but no data", resp.status);
        }
        Ok(())
    }

    pub async fn fetch_skin_levels(&mut self, weapon_uuid: &'static str) -> Result<()> {
        if self.skin_cache_weapon == weapon_uuid && !self.skin_cache.is_empty() {
            return Ok(());
        }
        let resp: ValorantApiResponse<WeaponData> = self
            .http
            .get(format!("https://valorant-api.com/v1/weapons/{weapon_uuid}"))
            .send()
            .await?
            .json()
            .await?;
        if let Some(weapon) = resp.data {
            self.skin_cache.clear();
            self.skin_cache_weapon = weapon_uuid;
            for skin in weapon.skins {
                let total_levels = skin.levels.len().max(1);
                for (index, level) in skin.levels.iter().enumerate() {
                    self.skin_cache.insert(
                        level.uuid.to_lowercase(),
                        SkinLevelInfo {
                            display_name: level
                                .display_name
                                .clone()
                                .unwrap_or_else(|| skin.display_name.clone()),
                            skin_name: skin.display_name.clone(),
                            level: index + 1,
                            total_levels,
                            color: skin_tier_color(skin.content_tier_uuid.as_deref()),
                        },
                    );
                }
            }
        }
        Ok(())
    }

    pub fn get_skin_name(&self, uuid: &str) -> String {
        self.skin_cache
            .get(&uuid.to_lowercase())
            .map(|skin| skin.display_name.clone())
            .unwrap_or_else(|| "Unknown".into())
    }

    pub fn get_skin_level_info(&self, uuid: &str) -> Option<&SkinLevelInfo> {
        self.skin_cache.get(&uuid.to_lowercase())
    }
}

fn decode_private_presence(encoded: Option<&str>) -> Option<PrivatePresence> {
    let encoded = encoded?;
    let decoded =
        base64::Engine::decode(&base64::engine::general_purpose::STANDARD, encoded).ok()?;
    let json: serde_json::Value = serde_json::from_slice(&decoded).ok()?;
    Some(PrivatePresence::from_json(&json))
}

fn has_every_loadout(loadouts: &LoadoutsResponse, puuids: &[String]) -> bool {
    puuids.iter().all(|puuid| {
        loadouts.loadouts.iter().any(|loadout| {
            loadout.subject == *puuid && loadout.items().is_some_and(|items| !items.is_empty())
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn client() -> RiotApiClient {
        RiotApiClient::new(RiotAuth {
            puuid: "local".into(),
            lockfile: LockfileData {
                port: 0,
                password: String::new(),
                protocol: "https".into(),
            },
            access_token: String::new(),
            entitlements_token: String::new(),
            region: "na".into(),
            shard: "na".into(),
        })
        .unwrap()
    }

    fn name(subject: &str, game_name: &str) -> NameServiceEntry {
        serde_json::from_value(serde_json::json!({
            "Subject": subject,
            "GameName": game_name,
        }))
        .unwrap()
    }

    #[test]
    fn blank_names_are_asked_for_again() {
        let mut api = client();
        api.merge_names(&[], vec![name("a", "Alice"), name("b", "")]);

        assert!(api.name_cache.contains_key("a"));
        assert!(!api.name_cache.contains_key("b"));
        let names = api.merge_names(&["a".into()], vec![name("b", "Bob")]);
        assert_eq!(names.len(), 2);
    }

    #[test]
    fn a_new_match_forgets_names_and_loadouts() {
        let mut api = client();
        api.enter_match("one");
        api.merge_names(&[], vec![name("a", "Alice")]);
        api.loadouts_cache = Some(LoadoutsResponse {
            loadouts: Vec::new(),
        });

        api.enter_match("one");
        assert_eq!(api.name_cache.len(), 1);
        assert!(api.loadouts_cache.is_some());

        api.enter_match("two");
        assert!(api.name_cache.is_empty());
        assert!(api.loadouts_cache.is_none());
    }

    #[test]
    fn loadouts_are_reused_only_when_they_cover_the_roster() {
        let loadouts: LoadoutsResponse = serde_json::from_value(serde_json::json!({
            "Loadouts": [
                { "Subject": "a", "Loadout": { "Items": { "gun": {} } } },
                { "Subject": "b", "Loadout": { "Items": {} } },
            ]
        }))
        .unwrap();

        assert!(has_every_loadout(&loadouts, &["a".into()]));
        assert!(!has_every_loadout(&loadouts, &["a".into(), "b".into()]));
        assert!(!has_every_loadout(&loadouts, &["late".into()]));
    }
}
