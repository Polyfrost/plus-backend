use std::cmp::Reverse;

use chrono::Utc;
use entities::{
	prelude::*,
	sea_orm_active_enums::{SupportAuthorKind, SupportChannel},
	support_events,
	support_messages,
	support_tickets
};
use sea_orm::{
	ActiveModelTrait,
	ColumnTrait,
	ConnectionTrait,
	DatabaseConnection,
	DbErr,
	EntityTrait,
	PaginatorTrait,
	QueryFilter,
	QueryOrder,
	QuerySelect,
	Set,
	TransactionTrait,
	sea_query::Expr
};
use serde_json::json;
use uuid::Uuid;

use crate::{
	api::support::{SupportResult, events},
	utils::encryption::MessageCipher
};

const FALLBACK: &str = "en";
const MIN_SCORE: usize = 2;
const MAX_TAG_CHARS: usize = 35;
const RECENT_MESSAGES: u64 = 10;

const WORDS: &[(&str, &[&str])] = &[
	("en", &[
		"the", "and", "is", "it", "my", "to", "of", "that", "with", "when", "this",
		"you", "have", "but", "does", "what", "how", "i", "im", "i'm", "it's", "can",
		"not", "please", "why", "for", "keeps", "doesn't", "don't", "can't", "won't",
		"help", "just", "get", "was", "after"
	]),
	("es", &[
		"el", "la", "los", "las", "que", "y", "mi", "pero", "porque", "por", "con",
		"cuando", "juego", "tengo", "hola", "ayuda", "puedo", "una", "del", "al", "lo",
		"yo", "qué", "también", "ya", "muy", "esto", "eso", "funciona", "abre", "sale"
	]),
	("pt", &[
		"o", "os", "um", "uma", "não", "nao", "é", "com", "meu", "minha", "jogo",
		"quando", "mas", "isso", "isto", "você", "voce", "ele", "ela", "tenho",
		"obrigado", "do", "da", "dos", "das", "na", "ao", "também", "eu", "oi", "olá",
		"fica"
	]),
	("de", &[
		"der",
		"die",
		"das",
		"und",
		"ist",
		"ich",
		"nicht",
		"mein",
		"meine",
		"mit",
		"ein",
		"eine",
		"auf",
		"wenn",
		"aber",
		"spiel",
		"habe",
		"hab",
		"kann",
		"funktioniert",
		"bitte",
		"warum",
		"wie",
		"was",
		"auch",
		"noch",
		"schon",
		"dass",
		"hallo",
		"immer"
	]),
	("fr", &[
		"le", "les", "des", "est", "et", "je", "ne", "pas", "mon", "ma", "mes", "avec",
		"quand", "mais", "jeu", "j'ai", "c'est", "une", "pour", "qui", "dans", "sur",
		"ça", "ca", "merci", "bonjour", "il", "elle", "vous", "aide", "lance"
	]),
	("pl", &[
		"nie", "jest", "się", "sie", "w", "mam", "mój", "moj", "moja", "gra", "gry",
		"ale", "co", "jak", "czy", "dlaczego", "działa", "dziala", "proszę", "prosze",
		"że", "mnie", "gdy", "kiedy", "jestem", "już", "juz", "tylko", "cześć", "czesc"
	]),
	("tr", &[
		"ve", "bir", "bu", "ben", "benim", "oyun", "oyunum", "değil", "degil", "için",
		"icin", "ama", "çok", "cok", "var", "yok", "nasıl", "nasil", "neden", "yardım",
		"yardim", "şu", "gibi", "sonra", "oluyor", "merhaba", "selam"
	])
];

const LETTERS: &[(&str, &[char])] = &[
	("es", &['ñ', '¿', '¡']),
	("pt", &['ã', 'õ']),
	("de", &['ß', 'ä']),
	("fr", &['è', 'ù', 'œ', 'û']),
	("pl", &['ą', 'ę', 'ł', 'ń', 'ś', 'ź', 'ż', 'ć']),
	("tr", &['ğ', 'ı', 'ş'])
];

const UKRAINIAN: &[char] = &['і', 'ї', 'є', 'ґ'];

pub(in crate::api) fn for_new_ticket(
	channel: SupportChannel,
	content: &str
) -> Option<String> {
	(channel == SupportChannel::Discord).then(|| detect(content).to_owned())
}

pub(in crate::api) fn detect(text: &str) -> &'static str {
	detect_clear(text).unwrap_or(FALLBACK)
}

/// `None` when the text doesn't clearly match one language.
pub(super) fn detect_clear(text: &str) -> Option<&'static str> {
	let text = text.to_lowercase();
	let (mut latin, mut cyrillic) = (0usize, 0usize);
	for ch in text.chars().filter(|ch| ch.is_alphabetic()) {
		if ch.is_ascii_alphabetic() || ('\u{00C0}'..='\u{024F}').contains(&ch) {
			latin += 1;
		} else if ('\u{0400}'..='\u{04FF}').contains(&ch) {
			cyrillic += 1;
		}
	}
	if cyrillic > latin {
		return (!text.contains(UKRAINIAN)).then_some("ru");
	}
	let words: Vec<&str> = text
		.split(|ch: char| !(ch.is_alphanumeric() || ch == '\''))
		.map(|word| word.trim_matches('\''))
		.filter(|word| !word.is_empty() && !word.contains("http"))
		.collect();
	let mut scores: Vec<(&'static str, usize)> = WORDS
		.iter()
		.map(|(language, list)| {
			let hits = words.iter().filter(|word| list.contains(word)).count();
			let letters = LETTERS
				.iter()
				.filter(|(owner, _)| owner == language)
				.flat_map(|(_, chars)| chars.iter())
				.filter(|ch| text.contains(**ch))
				.count();
			(*language, hits + letters)
		})
		.collect();
	scores.sort_by_key(|entry| Reverse(entry.1));
	match scores.as_slice() {
		[(best, score), (_, second), ..] if *score >= MIN_SCORE && score > second =>
			Some(best),
		_ => None
	}
}

pub(in crate::api) fn from_locale(raw: &str) -> Option<String> {
	let raw = raw.trim();
	if raw.is_empty() || raw.len() > MAX_TAG_CHARS {
		return None;
	}
	let mut parts = raw.split(['_', '-']);
	let language = parts.next()?;
	if !(2..=3).contains(&language.len())
		|| !language.chars().all(|ch| ch.is_ascii_alphabetic())
	{
		return None;
	}
	if parts.any(|part| {
		part.is_empty()
			|| part.len() > 8
			|| !part.chars().all(|ch| ch.is_ascii_alphanumeric())
	}) {
		return None;
	}
	Some(language.to_ascii_lowercase())
}

pub(in crate::api) const SET_BY_STAFF: &str = "staff";
const SET_BY_AGENT: &str = "agent";
const SET_BY_DISCORD_LOCALE: &str = "discord_locale";

/// Whether staff or the agent picked the ticket's language.
pub(super) async fn is_chosen(
	db: &impl ConnectionTrait,
	ticket_id: Uuid
) -> Result<bool, DbErr> {
	let chosen = SupportEvents::find()
		.filter(support_events::Column::TicketId.eq(ticket_id))
		.filter(support_events::Column::Kind.eq("language"))
		.filter(Expr::cust_with_values(
			"support_events.data->>'by' IN ($1, $2)",
			[SET_BY_STAFF, SET_BY_AGENT]
		))
		.count(db)
		.await?;
	Ok(chosen > 0)
}

/// The language the player clearly writes in.
async fn written(
	db: &impl ConnectionTrait,
	cipher: &MessageCipher,
	ticket_id: Uuid
) -> SupportResult<Option<&'static str>> {
	let rows = SupportMessages::find()
		.filter(support_messages::Column::TicketId.eq(ticket_id))
		.filter(support_messages::Column::AuthorKind.eq(SupportAuthorKind::Contact))
		.filter(support_messages::Column::Internal.eq(false))
		.filter(support_messages::Column::DeletedAt.is_null())
		.order_by_desc(support_messages::Column::Id)
		.limit(RECENT_MESSAGES)
		.all(db)
		.await?;
	let mut text = String::new();
	for row in rows {
		match cipher.decrypt(&row.content) {
			Ok(content) => {
				text.push_str(&content);
				text.push('\n');
			}
			Err(error) => {
				tracing::error!(%error, message = row.id, "could not read a message");
			}
		}
	}
	Ok(detect_clear(&text))
}

/// Discord's language is only a guess, so what the player writes and what staff
/// or the agent picked win over it.
pub(super) async fn apply_interaction_locale(
	db: &DatabaseConnection,
	cipher: &MessageCipher,
	ticket_id: Uuid,
	locale: Option<&str>
) -> SupportResult<Option<support_tickets::Model>> {
	let Some(language) = locale.and_then(from_locale) else {
		return Ok(None);
	};
	let txn = db.begin().await?;
	let Some(ticket) = SupportTickets::find_by_id(ticket_id)
		.lock_exclusive()
		.one(&txn)
		.await?
	else {
		return Ok(None);
	};
	if ticket.source != SupportChannel::Discord
		|| ticket.language.as_deref() == Some(language.as_str())
	{
		return Ok(None);
	}
	if is_chosen(&txn, ticket.id).await?
		|| written(&txn, cipher, ticket.id)
			.await?
			.is_some_and(|written| written != language)
	{
		return Ok(None);
	}
	let previous = ticket.language.clone();
	let mut active: support_tickets::ActiveModel = ticket.into();
	active.language = Set(Some(language.clone()));
	active.updated_at = Set(Utc::now().fixed_offset());
	let updated = active.update(&txn).await?;
	events::write(
		&txn,
		updated.id,
		None,
		"language",
		json!({ "from": previous, "to": language, "by": SET_BY_DISCORD_LOCALE })
	)
	.await?;
	txn.commit().await?;
	Ok(Some(updated))
}

#[cfg(test)]
mod tests {
	use entities::sea_orm_active_enums::SupportChannel;
	use migrations::{Migrator, MigratorTrait};
	use sea_orm::{ConnectionTrait, Database, DatabaseConnection};
	use serde_json::json;
	use uuid::Uuid;

	use super::{
		MessageCipher,
		WORDS,
		apply_interaction_locale,
		detect,
		events,
		for_new_ticket,
		from_locale
	};

	fn cipher() -> MessageCipher {
		MessageCipher::from_config("a:AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=", "a")
			.expect("test step")
			.expect("test step")
	}

	async fn press(db: &DatabaseConnection, id: Uuid, locale: &str) -> Option<String> {
		apply_interaction_locale(db, &cipher(), id, Some(locale))
			.await
			.expect("test step")
			.and_then(|ticket| ticket.language)
	}

	// Runs against a scratch database when SUPPORT_TEST_DATABASE_URL is set.
	async fn ticket(said: &str) -> Option<(DatabaseConnection, Uuid)> {
		let url = std::env::var("SUPPORT_TEST_DATABASE_URL").ok()?;
		let db = Database::connect(url).await.expect("test step");
		Migrator::up(&db, None).await.expect("test step");
		let id = Uuid::new_v4();
		let said = cipher().encrypt(said);
		db.execute_unprepared(&format!(
			"INSERT INTO support_contacts (id, discord_user_id) VALUES ('{id}', \
			 '{id}'); INSERT INTO support_tickets (id, contact_id, source, status, \
			 language) VALUES ('{id}', '{id}', 'discord', 'open', 'en'); INSERT INTO \
			 support_messages (ticket_id, author_kind, channel, content) VALUES \
			 ('{id}', 'contact', 'discord', '{said}')"
		))
		.await
		.expect("test step");
		Some((db, id))
	}

	#[tokio::test]
	async fn the_discord_locale_never_replaces_a_language_the_agent_set() {
		let Some((db, id)) = ticket("hi").await else {
			return;
		};
		assert_eq!(press(&db, id, "de").await.as_deref(), Some("de"));
		let data = json!({ "from": "de", "to": "en", "by": "agent" });
		events::write(&db, id, None, "language", data)
			.await
			.expect("test step");
		assert_eq!(press(&db, id, "fr").await, None);
	}

	#[tokio::test]
	async fn the_discord_locale_never_replaces_the_language_the_player_writes() {
		let Some((db, id)) = ticket("my game keeps crashing when i join").await else {
			return;
		};
		assert_eq!(press(&db, id, "de").await, None);
		let Some((db, id)) = ticket("mein Spiel stürzt ab wenn ich joine").await else {
			return;
		};
		assert_eq!(press(&db, id, "fr").await, None);
		assert_eq!(press(&db, id, "de").await.as_deref(), Some("de"));
	}

	#[test]
	fn first_messages_are_detected() {
		let cases = [
			("My game keeps crashing when I join a server", "en"),
			("Hola, mi juego se cierra cuando entro al servidor", "es"),
			("Oi, meu jogo não abre quando eu clico", "pt"),
			("Hallo, mein Spiel stürzt ab wenn ich die Welt lade", "de"),
			("Bonjour, mon jeu crash quand je lance", "fr"),
			("Cześć, moja gra się nie uruchamia", "pl"),
			("Merhaba, oyunum açılmıyor ve çok yavaş", "tr"),
			("Привет, у меня игра вылетает при запуске", "ru")
		];
		for (text, expected) in cases {
			assert_eq!(detect(text), expected, "{text}");
			assert!(
				expected == "ru"
					|| WORDS.iter().any(|(language, _)| *language == expected)
			);
		}
	}

	#[test]
	fn unclear_text_falls_back_to_english() {
		for text in [
			"",
			"hi",
			"jajaja",
			"https://example.com/log.txt",
			"Привіт, у мене гра вилітає"
		] {
			assert_eq!(detect(text), "en", "{text}");
		}
		assert_eq!(
			for_new_ticket(SupportChannel::Ingame, "Hola, mi juego no funciona"),
			None
		);
		assert_eq!(
			for_new_ticket(SupportChannel::Discord, "Hola, mi juego no funciona")
				.as_deref(),
			Some("es")
		);
	}

	#[test]
	fn locales_and_tags_become_primary_subtags() {
		assert_eq!(from_locale("en_us").as_deref(), Some("en"));
		assert_eq!(from_locale("pt-BR").as_deref(), Some("pt"));
		assert_eq!(from_locale("zh_hant_tw").as_deref(), Some("zh"));
		assert_eq!(from_locale("DE").as_deref(), Some("de"));
		assert_eq!(
			from_locale(detect("Hola, mi juego no funciona")).as_deref(),
			Some("es")
		);
		assert_eq!(from_locale("  "), None);
		assert_eq!(from_locale("english"), None);
		assert_eq!(from_locale("en__us"), None);
	}
}
