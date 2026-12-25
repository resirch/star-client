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
pub struct OverlayConfig {
    #[serde(default = "default_hotkey")]
    pub hotkey: String,
    #[serde(default = "default_weapon")]
    pub weapon: String,
    #[serde(default = "default_opacity")]
    pub opacity: f32,
    #[serde(default = "bool_true")]
    pub truncate_skins: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ColumnConfig {
    #[serde(default = "bool_true")]
    pub skin: bool,
    #[serde(default = "bool_true")]
    pub rr: bool,
    #[serde(default = "bool_true", alias = "recent_results")]
    pub earned_rr: bool,
    #[serde(default = "bool_true")]
    pub peak_rank: bool,
    #[serde(default = "bool_true")]
    pub previous_rank: bool,
    #[serde(default = "bool_true")]
    pub leaderboard: bool,
    #[serde(default = "bool_true")]
    pub headshot_percent: bool,
    #[serde(default = "bool_true")]
    pub winrate: bool,
    #[serde(default = "bool_true")]
    pub kd: bool,
    #[serde(default = "bool_true")]
    pub level: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BehaviorConfig {
    #[serde(default = "bool_true")]
    pub auto_show_pregame: bool,
    #[serde(default = "bool_true")]
    pub auto_hide_ingame: bool,
    #[serde(default = "bool_true")]
    pub party_finder: bool,
    #[serde(default = "bool_true")]
    pub discord_rpc: bool,
    #[serde(default = "bool_true")]
    pub auto_check_updates: bool,
    #[serde(default = "bool_false")]
    pub launch_without_terminal: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FeatureConfig {
    #[serde(default = "bool_true")]
    pub last_played: bool,
    #[serde(default = "bool_false")]
    pub server_id: bool,
    #[serde(default = "bool_true")]
    pub truncate_names: bool,
    #[serde(default = "bool_true")]
    pub truncate_ranks: bool,
    #[serde(default = "bool_true")]
    pub roman_numerals: bool,
}

/// What the Discord Rich Presence shows. The master switch is
/// `behavior.discord_rpc`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DiscordConfig {
    #[serde(default = "bool_true")]
    pub show_map_image: bool,
    #[serde(default = "bool_true")]
    pub show_mode: bool,
    #[serde(default = "bool_true")]
    pub show_map_name: bool,
    #[serde(default = "bool_true")]
    pub show_score: bool,
    #[serde(default = "bool_true")]
    pub show_rank: bool,
    #[serde(default = "bool_true")]
    pub show_rr: bool,
    #[serde(default = "bool_true")]
    pub show_agent: bool,
    #[serde(default = "bool_true")]
    pub show_party_size: bool,
    #[serde(default = "bool_true")]
    pub show_queue_status: bool,
    #[serde(default = "bool_true")]
    pub show_account_level: bool,
    #[serde(default = "bool_true")]
    pub show_elapsed_time: bool,
    #[serde(default = "bool_true")]
    pub show_profile_button: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StarConfig {
    #[serde(default = "bool_true")]
    pub enabled: bool,
    #[serde(default = "default_backend_url")]
    pub backend_url: String,
}

fn bool_true() -> bool {
    true
}
fn bool_false() -> bool {
    false
}
fn default_hotkey() -> String {
    "F2".into()
}
fn default_weapon() -> String {
    "Vandal".into()
}
fn default_opacity() -> f32 {
    0.85
}
fn default_backend_url() -> String {
    "https://star-client.fly.dev".into()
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
            hotkey: default_hotkey(),
            weapon: default_weapon(),
            opacity: default_opacity(),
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
            backend_url: default_backend_url(),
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
