use chrono::Utc;
use serde_json::{Value, json};

use super::{Chat, Player, TokenAccess, calls::Device};
use crate::api::{
	state::ClientFeature,
	v0::websocket::{handle_packet, structs::ServerBoundPacket, unregister_connection},
};

impl Chat {
	async fn with_phone(&self, player: &Player, features: &[ClientFeature]) -> Device {
		let device = self
			.connect_with(player, TokenAccess::Player, features)
			.await;
		let mut players = self.state.realtime.player_runtime.write().await;
		players.entry(player.row.minecraft_uuid).or_default().live = true;
		device
	}

	/// What the server answers, or its error.
	async fn packet(
		&self,
		player: &Player,
		device: &Device,
		packet: Value,
	) -> Result<Value, String> {
		let packet: ServerBoundPacket =
			serde_json::from_value(packet).expect("test step");
		let now = Utc::now().timestamp_millis();
		handle_packet(&self.state, &player.row, device.id, packet, now)
			.await
			.map(|answer| serde_json::to_value(answer).expect("test step"))
			.map_err(|error| error.to_string())
	}

	async fn hold_phone(
		&self,
		player: &Player,
		device: &Device,
		out: bool,
	) -> Result<Value, String> {
		self.packet(player, device, json!({ "type": "SetPhoneOut", "out": out }))
			.await
	}

	/// Starts watching `player` and tells who holds a phone.
	async fn meet(&self, watcher: &Player, device: &Device, player: &Player) -> Value {
		let packet = json!({ "type": "SubscribePlayers", "players": [player.uuid()] });
		let snapshot = self.packet(watcher, device, packet).await;
		snapshot.expect("test step")["phones_out"].clone()
	}
}

fn phone(player: &Player, out: bool) -> Value {
	json!({ "type": "PlayerPhone", "player": player.uuid(), "out": out })
}

#[tokio::test]
async fn a_phone_in_hand_reaches_the_players_around() {
	let Some(chat) = Chat::new().await else {
		return;
	};
	let (a, near, far, late) = (
		chat.player().await,
		chat.player().await,
		chat.player().await,
		chat.player().await,
	);
	let phones = &[ClientFeature::Phone];
	let mut a_pc = chat.with_phone(&a, phones).await;
	let mut near_pc = chat.with_phone(&near, phones).await;
	let mut old_pc = chat.with_phone(&near, &[ClientFeature::Calls]).await;
	let mut far_pc = chat.with_phone(&far, phones).await;
	let late_pc = chat.with_phone(&late, phones).await;
	for device in [&near_pc, &old_pc] {
		assert_eq!(chat.meet(&near, device, &a).await, json!([]));
	}

	chat.hold_phone(&a, &a_pc, true).await.expect("test step");
	chat.hold_phone(&a, &a_pc, true).await.expect("test step");
	assert_eq!(near_pc.heard(), [phone(&a, true)]);
	for device in [&mut old_pc, &mut far_pc, &mut a_pc] {
		assert!(device.heard().is_empty());
	}
	assert_eq!(chat.meet(&late, &late_pc, &a).await, json!([a.uuid()]));

	chat.hold_phone(&a, &a_pc, false).await.expect("test step");
	chat.hold_phone(&a, &a_pc, false).await.expect("test step");
	assert_eq!(near_pc.heard(), [phone(&a, false)]);
	assert_eq!(chat.meet(&far, &far_pc, &a).await, json!([]));
}

#[tokio::test]
async fn the_phone_is_gone_with_the_last_connection() {
	let Some(chat) = Chat::new().await else {
		return;
	};
	let (a, b, late) = (
		chat.player().await,
		chat.player().await,
		chat.player().await,
	);
	let phones = &[ClientFeature::Phone];
	let (first, second) = (
		chat.with_phone(&a, phones).await,
		chat.with_phone(&a, phones).await,
	);
	let mut b_pc = chat.with_phone(&b, phones).await;
	let late_pc = chat.with_phone(&late, phones).await;
	chat.meet(&b, &b_pc, &a).await;
	chat.hold_phone(&a, &first, true).await.expect("test step");
	b_pc.heard();

	let told = |device: &mut Device| {
		let mut heard = device.heard();
		heard.retain(|packet| packet["type"] == "PlayerPhone");
		heard
	};
	unregister_connection(&chat.state, first.id).await;
	assert!(told(&mut b_pc).is_empty());
	unregister_connection(&chat.state, second.id).await;
	assert_eq!(told(&mut b_pc), [phone(&a, false)]);
	assert_eq!(chat.meet(&late, &late_pc, &a).await, json!([]));

	// A packet that was still being handled comes too late.
	chat.hold_phone(&a, &second, true).await.expect("test step");
	assert!(told(&mut b_pc).is_empty());
}

#[tokio::test]
async fn a_flickering_phone_is_refused_but_can_be_put_away() {
	let Some(chat) = Chat::new().await else {
		return;
	};
	let (a, b) = (chat.player().await, chat.player().await);
	let phones = &[ClientFeature::Phone];
	let a_pc = chat.with_phone(&a, phones).await;
	let mut b_pc = chat.with_phone(&b, phones).await;
	chat.meet(&b, &b_pc, &a).await;
	for _ in 0..5 {
		chat.hold_phone(&a, &a_pc, true).await.expect("test step");
		chat.hold_phone(&a, &a_pc, false).await.expect("test step");
	}
	assert_eq!(b_pc.heard().len(), 10);
	assert!(chat.hold_phone(&a, &a_pc, true).await.is_err());
	assert!(b_pc.heard().is_empty());
	chat.hold_phone(&a, &a_pc, false).await.expect("test step");
}
