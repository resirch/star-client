use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Config {
    #[serde(default)]
    pub overlay: OverlayConfig,
    #[serde(default)]
    pub columns: ColumnConfig,
    #[serde(default)]
    pub behavior: BehaviorConfig,
    #[serde(default)]
    pub features: FeatureConfig,
    #[serde(default)]
    pub star: StarConfig,
    #[serde(default)]
    pub discord: DiscordConfig,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct OverlayConfig {
    pub hotkey: String,
    pub weapon: String,
    pub truncate_skins: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ColumnConfig {
    pub skin: bool,
    pub rr: bool,
    #[serde(alias = "recent_results")]
    pub earned_rr: bool,
    pub peak_rank: bool,
    pub previous_rank: bool,
    pub leaderboard: bool,
    pub headshot_percent: bool,
    pub winrate: bool,
    pub kd: bool,
    pub level: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct BehaviorConfig {
    pub auto_show_pregame: bool,
    pub auto_hide_ingame: bool,
    pub party_finder: bool,
    pub discord_rpc: bool,
    pub auto_check_updates: bool,
    pub launch_without_terminal: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct FeatureConfig {
    pub last_played: bool,
    pub server_id: bool,
    pub truncate_names: bool,
    pub truncate_ranks: bool,
    pub roman_numerals: bool,
}

/// What the Discord Rich Presence shows. The master switch is
/// `behavior.discord_rpc`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct DiscordConfig {
    pub show_map_image: bool,
    pub show_mode: bool,
    pub show_map_name: bool,
    pub show_score: bool,
    pub show_rank: bool,
    pub show_rr: bool,
    pub show_agent: bool,
    pub show_party_size: bool,
    pub show_queue_status: bool,
    pub show_account_level: bool,
    pub show_elapsed_time: bool,
    pub show_profile_button: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct StarConfig {
    pub enabled: bool,
    pub backend_url: String,
}

impl Default for Config {
    fn default() -> Self {
        toml::from_str(include_str!("../../../config.default.toml"))
            .expect("default config must parse")
    }
}

impl Default for OverlayConfig {
    fn default() -> Self {
        Self {
            hotkey: "F2".into(),
            weapon: "Vandal".into(),
            truncate_skins: true,
        }
    }
}

impl Default for ColumnConfig {
    fn default() -> Self {
        Self {
            skin: true,
            rr: true,
            earned_rr: true,
            peak_rank: true,
            previous_rank: true,
            leaderboard: true,
            headshot_percent: true,
            winrate: true,
            kd: true,
            level: true,
        }
    }
}

impl Default for BehaviorConfig {
    fn default() -> Self {
        Self {
            auto_show_pregame: true,
            auto_hide_ingame: true,
            party_finder: true,
            discord_rpc: true,
            auto_check_updates: true,
            launch_without_terminal: false,
        }
    }
}

impl Default for FeatureConfig {
    fn default() -> Self {
        Self {
            last_played: true,
            server_id: false,
            truncate_names: true,
            truncate_ranks: true,
            roman_numerals: true,
        }
    }
}

impl Default for DiscordConfig {
    fn default() -> Self {
        Self {
            show_map_image: true,
            show_mode: true,
            show_map_name: true,
            show_score: true,
            show_rank: true,
            show_rr: true,
            show_agent: true,
            show_party_size: true,
            show_queue_status: true,
            show_account_level: true,
            show_elapsed_time: true,
            show_profile_button: true,
        }
    }
}

impl Default for StarConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            backend_url: "https://star-client.fly.dev".into(),
        }
    }
}

impl Config {
    pub fn load() -> anyhow::Result<Self> {
        let path = Self::config_path();
        if path.exists() {
            let contents = std::fs::read_to_string(&path)?;
            let config: Config = toml::from_str(&contents)?;
            Ok(config)
        } else {
            let config = Config::default();
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::write(&path, toml::to_string_pretty(&config)?)?;
            Ok(config)
        }
    }

    pub fn config_path() -> PathBuf {
        let dirs =
            directories::ProjectDirs::from("dev", "star", "star-client").expect("home directory");
        dirs.config_dir().join("config.toml")
    }

    pub fn save(&self) -> anyhow::Result<()> {
        let path = Self::config_path();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(path, toml::to_string_pretty(self)?)?;
        Ok(())
    }

    pub fn data_dir() -> PathBuf {
        let dirs =
            directories::ProjectDirs::from("dev", "star", "star-client").expect("home directory");
        dirs.data_dir().to_path_buf()
    }
}

#[cfg(test)]
mod tests {
    use super::Config;

    #[test]
    fn loads_legacy_recent_results_column_key() {
        let config: Config = toml::from_str(
            r#"
[columns]
recent_results = false
"#,
        )
        .unwrap();

        assert!(!config.columns.earned_rr);
    }

    #[test]
    fn loads_earned_rr_column_key() {
        let config: Config = toml::from_str(
            r#"
[columns]
earned_rr = false
"#,
        )
        .unwrap();

        assert!(!config.columns.earned_rr);
    }

    #[test]
    fn missing_settings_use_the_defaults() {
        let sections = "[overlay]\n[columns]\n[behavior]\n[features]\n[star]\n[discord]\n";

        for toml in ["", sections] {
            assert_eq!(toml::from_str::<Config>(toml).unwrap(), Config::default());
        }
    }

    #[test]
    fn loads_settings_saved_by_older_versions() {
        let config: Config = toml::from_str("[overlay]\nhotkey = \"F3\"\nopacity = 0.85\n").unwrap();

        assert_eq!(config.overlay.hotkey, "F3");
        assert_eq!(config.overlay.weapon, "Vandal");
    }
}
