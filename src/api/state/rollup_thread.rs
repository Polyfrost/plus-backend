use std::thread::Builder as ThreadBuilder;

#[cfg(target_os = "linux")]
use rustix::process::setpriority_process;
use sea_orm::{ConnectOptions, Database};
use tokio::{join, runtime::Builder as RuntimeBuilder};
use tracing::warn;

use super::{analytics_rollup::rollup_loop, perf_regression::regression_loop};

const THREAD_NAME: &str = "rollups";
/// Taken out of the configured maximum, which pgbouncer's pool size matches.
pub(super) const ROLLUP_CONNECTIONS: u32 = 2;
#[cfg(target_os = "linux")]
const NICENESS: i32 = 10;

pub(super) fn spawn_rollups(database_url: String, webhook: Option<String>) {
	spawn_on_rollup_thread(async move {
		let mut opts = ConnectOptions::new(database_url);
		opts.max_connections(ROLLUP_CONNECTIONS);
		opts.connect_lazy(true);
		opts.sqlx_logging(false);

		let database = match Database::connect(opts).await {
			Ok(database) => database,
			Err(error) => {
				warn!("Unable to set up the rollup database connection: {error}");
				return;
			}
		};

		join!(rollup_loop(database.clone()), regression_loop(database, webhook));
	});
}

fn spawn_on_rollup_thread<F>(future: F)
where
	F: Future<Output = ()> + Send + 'static,
{
	ThreadBuilder::new()
		.name(THREAD_NAME.to_owned())
		.spawn(move || {
			lower_priority();
			RuntimeBuilder::new_current_thread()
				.enable_all()
				.build()
				.expect("Unable to build the rollup runtime")
				.block_on(future);
		})
		.expect("Unable to spawn the rollup thread");
}

#[cfg(target_os = "linux")]
fn lower_priority() {
	// Linux applies this to the calling thread only, not the whole process.
	if let Err(error) = setpriority_process(None, NICENESS) {
		warn!("Unable to lower the rollup thread's priority: {error}");
	}
}

#[cfg(not(target_os = "linux"))]
fn lower_priority() {}

#[cfg(test)]
mod tests {
	use std::{sync::mpsc::channel, thread::current, time::Duration};

	use tokio::runtime::{Handle, RuntimeFlavor};

	use super::{THREAD_NAME, spawn_on_rollup_thread};

	#[test]
	fn rollups_run_on_their_own_current_thread_runtime() {
		let (tx, rx) = channel();
		spawn_on_rollup_thread(async move {
			let name = current().name().map(str::to_owned);
			let flavor = Handle::current().runtime_flavor();
			tx.send((name, flavor)).expect("receiver is waiting");
		});

		let (name, flavor) = rx
			.recv_timeout(Duration::from_secs(5))
			.expect("rollup thread ran");
		assert_eq!(name.as_deref(), Some(THREAD_NAME));
		assert_eq!(flavor, RuntimeFlavor::CurrentThread);
	}
}
