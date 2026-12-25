use super::client::StarClient;
use crate::app::AppState;
use std::sync::Arc;
use tokio::sync::RwLock;

/// Marks shown players who are also star-client users once the backend answers.
/// Runs in the background so a slow or offline backend never delays the overlay.
pub fn mark_star_users(
    app_state: &Arc<RwLock<AppState>>,
    star_client: &Arc<StarClient>,
    puuids: Vec<String>,
) {
    if puuids.is_empty() {
        return;
    }

    let app_state = Arc::clone(app_state);
    let star_client = Arc::clone(star_client);
    tokio::spawn(async move {
        match star_client.query(&puuids).await {
            Ok(star_users) => {
                let mut state = app_state.write().await;
                for player in &mut state.players {
                    if puuids.contains(&player.puuid) {
                        player.is_star_user = star_users.contains(&player.puuid);
                    }
                }
            }
            Err(e) => {
                tracing::warn!("Star query failed: {}", e);
            }
        }
    });
}
