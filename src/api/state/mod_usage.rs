use std::time::Duration;

use sea_orm::{ConnectionTrait as _, DatabaseConnection};
use tokio::time::sleep;
use tracing::warn;

const FIRST_RUN_DELAY: Duration = Duration::from_secs(10 * 60);
const REFRESH_INTERVAL: Duration = Duration::from_secs(24 * 60 * 60);
const REFRESH: &str = "REFRESH MATERIALIZED VIEW CONCURRENTLY analytics_mod_daily";

pub(super) fn spawn_mod_usage_refresh(database: DatabaseConnection) {
	tokio::spawn(async move {
		sleep(FIRST_RUN_DELAY).await;
		loop {
			if let Err(error) = database.execute_unprepared(REFRESH).await {
				warn!("Unable to refresh mod usage: {error}");
			}
			sleep(REFRESH_INTERVAL).await;
		}
	});
}
