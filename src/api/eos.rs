use std::{
	fmt,
	future::Future,
	net::IpAddr,
	sync::Arc,
	time::{Duration, Instant},
};

use reqwest::{Client, StatusCode};
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;
use tracing::warn;

use crate::commands::ServeArgs;
#[cfg(test)]
use fake_epic::epic_api;

const EPIC_TIMEOUT: Duration = Duration::from_secs(10);
const TOKEN_REFRESH_MARGIN: Duration = Duration::from_secs(60);
const OPENID_PROVIDER: &str = "openid";
const BACKGROUND_RETRIES: u32 = 3;

#[cfg(not(test))]
fn epic_api() -> &'static str {
	"https://api.epicgames.dev"
}

#[derive(Clone)]
pub(in crate::api) struct EosClient {
	client_id: String,
	client_secret: String,
	deployment_id: String,
	token: Arc<Mutex<Option<CachedToken>>>,
}

struct CachedToken {
	access_token: String,
	refresh_at: Instant,
}

impl fmt::Debug for EosClient {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.debug_struct("EosClient")
			.field("client_id", &self.client_id)
			.field("deployment_id", &self.deployment_id)
			.finish_non_exhaustive()
	}
}

#[derive(thiserror::Error, Debug)]
pub(in crate::api) enum EosError {
	#[error("Unable to reach Epic Online Services: {0}")]
	Request(#[from] reqwest::Error),
	#[error("Epic Online Services returned no participant token")]
	MissingParticipant,
}

#[derive(Deserialize)]
struct TokenResponse {
	access_token: String,
	expires_in: u64,
}

#[derive(Deserialize)]
struct AccountsResponse {
	#[serde(default)]
	ids: std::collections::HashMap<String, String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct RoomTokenRequest<'a> {
	participants: [RoomParticipant<'a>; 1],
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct RoomParticipant<'a> {
	puid: &'a str,
	#[serde(skip_serializing_if = "Option::is_none")]
	client_ip: Option<String>,
	hard_muted: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RoomTokenResponse {
	client_base_url: String,
	#[serde(default)]
	participants: Vec<IssuedParticipant>,
}

#[derive(Deserialize)]
struct IssuedParticipant {
	token: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct HardMuteRequest {
	hard_muted: bool,
}

#[derive(Debug, Clone)]
pub(in crate::api) struct RoomToken {
	pub(in crate::api) client_base_url: String,
	pub(in crate::api) participant_token: String,
}

impl EosClient {
	pub(in crate::api) fn from_args(args: &ServeArgs) -> Option<Self> {
		let configured = !args.eos_trusted_client_id.is_empty()
			&& !args.eos_trusted_client_secret.is_empty()
			&& !args.eos_deployment_id.is_empty();

		configured.then(|| Self {
			client_id: args.eos_trusted_client_id.clone(),
			client_secret: args.eos_trusted_client_secret.expose().to_owned(),
			deployment_id: args.eos_deployment_id.clone(),
			token: Arc::default(),
		})
	}

	async fn access_token(&self, http: &Client) -> Result<String, EosError> {
		let mut cached = self.token.lock().await;
		if let Some(token) = cached.as_ref()
			&& Instant::now() < token.refresh_at
		{
			return Ok(token.access_token.clone());
		}

		let response: TokenResponse = http
			.post(format!("{}/auth/v1/oauth/token", epic_api()))
			.timeout(EPIC_TIMEOUT)
			.basic_auth(&self.client_id, Some(&self.client_secret))
			.form(&[
				("grant_type", "client_credentials"),
				("deployment_id", self.deployment_id.as_str()),
			])
			.send()
			.await?
			.error_for_status()?
			.json()
			.await?;

		let lifetime =
			Duration::from_secs(response.expires_in).saturating_sub(TOKEN_REFRESH_MARGIN);
		*cached = Some(CachedToken {
			access_token: response.access_token.clone(),
			refresh_at: Instant::now() + lifetime,
		});

		Ok(response.access_token)
	}

	pub(in crate::api) async fn product_user_id(
		&self,
		http: &Client,
		account_id: &str,
	) -> Result<Option<String>, EosError> {
		let token = self.access_token(http).await?;

		let response: AccountsResponse = http
			.get(format!("{}/user/v1/accounts", epic_api()))
			.timeout(EPIC_TIMEOUT)
			.bearer_auth(token)
			.query(&[
				("accountId", account_id),
				("identityProviderId", OPENID_PROVIDER),
			])
			.send()
			.await?
			.error_for_status()?
			.json()
			.await?;

		Ok(response.ids.get(account_id).cloned())
	}

	pub(in crate::api) async fn create_room_token(
		&self,
		http: &Client,
		room: &str,
		puid: &str,
		client_ip: Option<IpAddr>,
		hard_muted: bool,
	) -> Result<RoomToken, EosError> {
		let token = self.access_token(http).await?;

		let response: RoomTokenResponse = http
			.post(self.room_url(room))
			.timeout(EPIC_TIMEOUT)
			.bearer_auth(token)
			.json(&RoomTokenRequest {
				participants: [RoomParticipant {
					puid,
					client_ip: client_ip.map(|ip| ip.to_canonical().to_string()),
					hard_muted,
				}],
			})
			.send()
			.await?
			.error_for_status()?
			.json()
			.await?;

		let participant = response
			.participants
			.into_iter()
			.next()
			.ok_or(EosError::MissingParticipant)?;

		Ok(RoomToken {
			client_base_url: response.client_base_url,
			participant_token: participant.token,
		})
	}

	pub(in crate::api) async fn remove_participant(
		&self,
		http: &Client,
		room: &str,
		puid: &str,
	) -> Result<(), EosError> {
		let token = self.access_token(http).await?;

		let response = http
			.delete(self.participant_url(room, puid))
			.timeout(EPIC_TIMEOUT)
			.bearer_auth(token)
			.send()
			.await?;
		if response.status() == StatusCode::NOT_FOUND {
			return Ok(());
		}
		response.error_for_status()?;

		Ok(())
	}

	pub(in crate::api) async fn set_hard_muted(
		&self,
		http: &Client,
		room: &str,
		puid: &str,
		hard_muted: bool,
	) -> Result<(), EosError> {
		let token = self.access_token(http).await?;

		let response = http
			.post(self.participant_url(room, puid))
			.timeout(EPIC_TIMEOUT)
			.bearer_auth(token)
			.json(&HardMuteRequest { hard_muted })
			.send()
			.await?;
		if response.status() == StatusCode::NOT_FOUND {
			return Ok(());
		}
		response.error_for_status()?;

		Ok(())
	}

	fn room_url(&self, room: &str) -> String {
		format!("{}/rtc/v1/{}/room/{room}", epic_api(), self.deployment_id)
	}

	fn participant_url(&self, room: &str, puid: &str) -> String {
		format!("{}/participants/{puid}", self.room_url(room))
	}
}

pub(in crate::api) fn spawn_with_retries<F, Fut>(action: &'static str, mut attempt: F)
where
	F: FnMut() -> Fut + Send + 'static,
	Fut: Future<Output = Result<(), EosError>> + Send,
{
	tokio::spawn(async move {
		let mut delay = Duration::from_secs(1);
		for tries in 0..=BACKGROUND_RETRIES {
			match attempt().await {
				Ok(()) => return,
				Err(error) if tries == BACKGROUND_RETRIES => {
					warn!("Giving up on EOS {action}: {error}");
				}
				Err(error) => {
					warn!("EOS {action} failed, retrying: {error}");
					tokio::time::sleep(delay).await;
					delay *= 2;
				}
			}
		}
	});
}

/// Answers instead of Epic in tests, and remembers what was asked about each room.
#[cfg(test)]
pub(in crate::api) mod fake_epic {
	use std::{
		net::TcpListener,
		sync::{LazyLock, Mutex},
		thread,
		time::Duration,
	};

	use axum::{
		Json, Router,
		body::Bytes,
		http::{Method, Uri},
		serve,
	};
	use serde_json::{Value, json};
	use tokio::{runtime::Runtime, time::sleep};

	static ASKED: Mutex<Vec<(String, Value)>> = Mutex::new(Vec::new());

	/// Outlives the runtime of the test that needs it first.
	static ADDRESS: LazyLock<String> = LazyLock::new(|| {
		let listener = TcpListener::bind("127.0.0.1:0").expect("test step");
		let address = listener.local_addr().expect("test step");
		listener.set_nonblocking(true).expect("test step");
		thread::spawn(move || {
			Runtime::new().expect("test step").block_on(async move {
				let listener =
					tokio::net::TcpListener::from_std(listener).expect("test step");
				serve(listener, Router::new().fallback(answer)).await
			})
		});
		format!("http://{address}")
	});

	pub(super) fn epic_api() -> &'static str {
		&ADDRESS
	}

	async fn answer(method: Method, uri: Uri, body: Bytes) -> Json<Value> {
		if let Some((_, room)) = uri.path().split_once("/room/") {
			let (room, participant) =
				room.split_once("/participants/").unwrap_or((room, ""));
			let body = serde_json::from_slice(&body).unwrap_or(Value::Null);
			let asked = json!([method.as_str(), participant, body]);
			ASKED
				.lock()
				.expect("test step")
				.push((room.to_owned(), asked));
		}
		Json(json!({
			"access_token": "test", "expires_in": 3600,
			"clientBaseUrl": "wss://test", "participants": [{ "token": "test" }],
		}))
	}

	/// The first `count` requests about a room, as `[method, participant, body]`.
	pub(in crate::api) async fn asked(room: &str, count: usize) -> Vec<Value> {
		for _ in 0..200 {
			let asked = ASKED
				.lock()
				.expect("test step")
				.iter()
				.filter(|(about, _)| about == room)
				.map(|(_, asked)| asked.clone())
				.collect::<Vec<_>>();
			if asked.len() >= count {
				return asked;
			}
			sleep(Duration::from_millis(20)).await;
		}
		panic!("Epic wasn't asked {count} times about {room}");
	}
}
