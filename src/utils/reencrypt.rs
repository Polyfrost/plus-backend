use sea_orm::{
	ConnectionTrait,
	DatabaseConnection,
	DbBackend,
	DbErr,
	Statement,
	TransactionTrait as _,
	Value as SqlValue
};
use serde_json::Value;
use tracing::warn;

use crate::utils::encryption::{CipherError, MessageCipher, PREFIX};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum IdType {
	BigInt,
	Uuid
}

impl IdType {
	fn sql(self) -> &'static str {
		match self {
			Self::BigInt => "bigint",
			Self::Uuid => "uuid"
		}
	}
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ColumnKind {
	Text,
	JsonString,
	JsonField(&'static [&'static str]),
	JsonEach(&'static [&'static str]),
	#[cfg_attr(
		not(test),
		expect(dead_code, reason = "no JSON object array column is registered yet")
	)]
	JsonEachFields(&'static [&'static str]),
	#[cfg_attr(
		not(test),
		expect(dead_code, reason = "no text[] column is registered yet")
	)]
	TextArray
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct EncryptedColumn {
	pub(crate) table: &'static str,
	pub(crate) id: &'static str,
	pub(crate) id_type: IdType,
	pub(crate) column: &'static str,
	pub(crate) kind: ColumnKind,
	pub(crate) filter: Option<&'static str>,
	pub(crate) seal_plain: bool
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ColumnReport {
	pub(crate) resealed: u64,
	pub(crate) changed: u64,
	pub(crate) failed: u64
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StaleCount {
	pub(crate) key_id: String,
	pub(crate) rows: i64
}

#[derive(thiserror::Error, Debug)]
pub(crate) enum ResealError {
	#[error(transparent)]
	Cipher(#[from] CipherError),
	#[error("The stored value isn't the JSON shape its column kind expects")]
	Shape
}

fn valid_name(name: &str) -> bool {
	let mut bytes = name.bytes();
	bytes
		.next()
		.is_some_and(|first| first.is_ascii_lowercase() || first == b'_')
		&& bytes.all(|byte| {
			byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_'
		})
}

impl EncryptedColumn {
	pub(crate) fn is_well_formed(&self) -> bool {
		let path_ok = match self.kind {
			ColumnKind::JsonField(path)
			| ColumnKind::JsonEach(path)
			| ColumnKind::JsonEachFields(path) =>
				!path.is_empty() && path.iter().all(|segment| valid_name(segment)),
			ColumnKind::Text | ColumnKind::JsonString | ColumnKind::TextArray => true
		};
		let plain_ok = !self.seal_plain
			|| matches!(
				self.kind,
				ColumnKind::Text | ColumnKind::JsonString | ColumnKind::JsonField(_)
			);
		valid_name(self.table)
			&& valid_name(self.id)
			&& valid_name(self.column)
			&& path_ok
			&& plain_ok
	}

	fn column_ref(&self) -> String { format!("r.\"{}\"", self.column) }

	fn path_literal(path: &[&str]) -> String { format!("'{{{}}}'", path.join(",")) }

	fn array_items(column: &str) -> String {
		format!(
			"jsonb_array_elements(CASE WHEN jsonb_typeof({column}) = 'array' THEN \
			 {column} ELSE '[]'::jsonb END) AS items(item)"
		)
	}

	fn elements(&self) -> String {
		let column = self.column_ref();
		match self.kind {
			ColumnKind::Text => format!("(SELECT {column})"),
			ColumnKind::JsonString => format!("(SELECT {column} #>> '{{}}')"),
			ColumnKind::JsonField(path) => {
				format!("(SELECT {column} #>> {})", Self::path_literal(path))
			}
			ColumnKind::JsonEach(path) => format!(
				"(SELECT item #>> {} FROM {})",
				Self::path_literal(path),
				Self::array_items(&column)
			),
			ColumnKind::JsonEachFields(fields) => format!(
				"(SELECT item ->> field FROM {} CROSS JOIN unnest(CAST({} AS text[])) \
				 AS fields(field))",
				Self::array_items(&column),
				Self::path_literal(fields)
			),
			ColumnKind::TextArray => format!("unnest({column})")
		}
	}

	fn raw_value(&self) -> String {
		let column = self.column_ref();
		match self.kind {
			ColumnKind::Text => column,
			ColumnKind::JsonString => format!("{column} #>> '{{}}'"),
			ColumnKind::JsonField(path) => {
				format!("{column} #>> {}", Self::path_literal(path))
			}
			ColumnKind::JsonEach(_) | ColumnKind::JsonEachFields(_) => {
				format!("CAST({column} AS text)")
			}
			ColumnKind::TextArray => format!("CAST(to_jsonb({column}) AS text)")
		}
	}

	fn filter_sql(&self) -> String {
		self.filter
			.map(|filter| format!(" AND ({filter})"))
			.unwrap_or_default()
	}

	fn stale_sql(&self) -> String {
		if self.seal_plain {
			"NOT starts_with(e.v, $1)".to_owned()
		} else {
			format!("starts_with(e.v, '{PREFIX}') AND NOT starts_with(e.v, $1)")
		}
	}

	fn key_id_sql(&self) -> String {
		if self.seal_plain {
			format!(
				"CASE WHEN starts_with(e.v, '{PREFIX}') THEN split_part(e.v, ':', 3) \
				 ELSE 'plain' END"
			)
		} else {
			"split_part(e.v, ':', 3)".to_owned()
		}
	}

	pub(crate) fn select_sql(&self) -> String {
		format!(
			"SELECT CAST(r.\"{id}\" AS text) AS id, {value} AS value FROM \"{table}\" \
			 AS r WHERE EXISTS (SELECT 1 FROM {elements} AS e(v) WHERE {stale}){filter} \
			 AND (CAST($2 AS text) IS NULL OR r.\"{id}\" > CAST($2 AS {id_type})) ORDER \
			 BY r.\"{id}\" LIMIT $3",
			id = self.id,
			value = self.raw_value(),
			table = self.table,
			elements = self.elements(),
			stale = self.stale_sql(),
			filter = self.filter_sql(),
			id_type = self.id_type.sql(),
		)
	}

	pub(crate) fn update_sql(&self) -> String {
		let column = format!("\"{}\"", self.column);
		let (set, check) = match self.kind {
			ColumnKind::Text => ("$1".to_owned(), format!("{column} = $3")),
			ColumnKind::JsonString => (
				"to_jsonb(CAST($1 AS text))".to_owned(),
				format!("{column} = to_jsonb(CAST($3 AS text))")
			),
			ColumnKind::JsonField(path) => {
				let path = Self::path_literal(path);
				(
					format!("jsonb_set({column}, {path}, to_jsonb(CAST($1 AS text)))"),
					format!("{column} #>> {path} = $3")
				)
			}
			ColumnKind::JsonEach(_) | ColumnKind::JsonEachFields(_) => (
				"CAST($1 AS jsonb)".to_owned(),
				format!("{column} = CAST($3 AS jsonb)")
			),
			ColumnKind::TextArray => (
				"ARRAY(SELECT jsonb_array_elements_text(CAST($1 AS jsonb)))".to_owned(),
				format!("to_jsonb({column}) = CAST($3 AS jsonb)")
			)
		};
		format!(
			"UPDATE \"{table}\" SET {column} = {set} WHERE \"{id}\" = CAST($2 AS \
			 {id_type}) AND {check}",
			table = self.table,
			id = self.id,
			id_type = self.id_type.sql(),
		)
	}

	pub(crate) fn count_sql(&self) -> String {
		format!(
			"SELECT {key_id} AS key_id, COUNT(DISTINCT r.\"{id}\") AS rows FROM \
			 \"{table}\" AS r CROSS JOIN LATERAL {elements} AS e(v) WHERE \
			 {stale}{filter} GROUP BY 1 ORDER BY 1",
			key_id = self.key_id_sql(),
			id = self.id,
			table = self.table,
			elements = self.elements(),
			stale = self.stale_sql(),
			filter = self.filter_sql(),
		)
	}

	pub(crate) fn reseal(
		&self,
		cipher: &MessageCipher,
		value: &str
	) -> Result<String, ResealError> {
		match self.kind {
			ColumnKind::Text | ColumnKind::JsonString | ColumnKind::JsonField(_)
				if self.seal_plain && MessageCipher::key_id_of(value).is_none() =>
				Ok(cipher.encrypt(value)),
			ColumnKind::Text | ColumnKind::JsonString | ColumnKind::JsonField(_) =>
				Ok(cipher.reseal(value)?),
			ColumnKind::TextArray => {
				let items: Vec<Option<String>> =
					serde_json::from_str(value).map_err(|_| ResealError::Shape)?;
				let items = items
					.into_iter()
					.map(|item| match item {
						Some(item) if cipher.is_stale(&item) =>
							cipher.reseal(&item).map(Some),
						other => Ok(other)
					})
					.collect::<Result<Vec<_>, _>>()?;
				serde_json::to_string(&items).map_err(|_| ResealError::Shape)
			}
			ColumnKind::JsonEach(path) =>
				reseal_each(cipher, value, &[format!("/{}", path.join("/"))]),
			ColumnKind::JsonEachFields(fields) => {
				let pointers: Vec<String> =
					fields.iter().map(|field| format!("/{field}")).collect();
				reseal_each(cipher, value, &pointers)
			}
		}
	}

	pub(crate) fn name(&self) -> String {
		match self.kind {
			ColumnKind::JsonField(path) | ColumnKind::JsonEach(path) => {
				format!("{}.{}.{}", self.table, self.column, path.join("."))
			}
			ColumnKind::JsonEachFields(fields) => {
				format!("{}.{}[{}]", self.table, self.column, fields.join(","))
			}
			ColumnKind::Text | ColumnKind::JsonString | ColumnKind::TextArray => {
				format!("{}.{}", self.table, self.column)
			}
		}
	}
}

fn reseal_each(
	cipher: &MessageCipher,
	value: &str,
	pointers: &[String]
) -> Result<String, ResealError> {
	let mut items: Value = serde_json::from_str(value).map_err(|_| ResealError::Shape)?;
	match &mut items {
		Value::Null => {}
		Value::Array(items) =>
			for item in items {
				for pointer in pointers {
					if let Some(slot) = item.pointer_mut(pointer)
						&& let Some(sealed) = slot.as_str()
						&& cipher.is_stale(sealed)
					{
						*slot = Value::String(cipher.reseal(sealed)?);
					}
				}
			},
		_ => return Err(ResealError::Shape)
	}
	serde_json::to_string(&items).map_err(|_| ResealError::Shape)
}

fn statement(sql: String, values: Vec<SqlValue>) -> Statement {
	Statement::from_sql_and_values(DbBackend::Postgres, sql, values)
}

pub(crate) async fn reencrypt_column(
	db: &DatabaseConnection,
	cipher: &MessageCipher,
	column: &EncryptedColumn,
	batch_size: u64
) -> Result<ColumnReport, DbErr> {
	let mut report = ColumnReport::default();
	let current = cipher.current_prefix();
	let select = column.select_sql();
	let update = column.update_sql();
	let mut cursor: Option<String> = None;
	loop {
		let rows = db
			.query_all(statement(select.clone(), vec![
				current.clone().into(),
				cursor.clone().into(),
				(batch_size as i64).into(),
			]))
			.await?;
		let Some(last) = rows.last() else { break };
		cursor = Some(last.try_get::<String>("", "id")?);
		let txn = db.begin().await?;
		for row in &rows {
			let id: String = row.try_get("", "id")?;
			let Some(old) = row.try_get::<Option<String>>("", "value")? else {
				continue;
			};
			let new = match column.reseal(cipher, &old) {
				Ok(new) => new,
				Err(error) => {
					report.failed += 1;
					warn!(column = column.name(), %id, %error, "couldn't reseal a value");
					continue;
				}
			};
			let result = txn
				.execute(statement(update.clone(), vec![
					new.into(),
					id.into(),
					old.into(),
				]))
				.await?;
			if result.rows_affected() == 0 {
				report.changed += 1;
			} else {
				report.resealed += 1;
			}
		}
		txn.commit().await?;
		if (rows.len() as u64) < batch_size {
			break;
		}
	}
	Ok(report)
}

pub(crate) async fn stale_counts(
	db: &impl ConnectionTrait,
	current_key_id: &str,
	column: &EncryptedColumn
) -> Result<Vec<StaleCount>, DbErr> {
	let current = format!("{PREFIX}{current_key_id}:");
	db.query_all(statement(column.count_sql(), vec![current.into()]))
		.await?
		.iter()
		.map(|row| {
			Ok(StaleCount {
				key_id: row.try_get("", "key_id")?,
				rows: row.try_get("", "rows")?
			})
		})
		.collect()
}

#[cfg(test)]
mod tests {
	use serde_json::json;

	use super::{ColumnKind, EncryptedColumn, IdType};
	use crate::utils::encryption::MessageCipher;

	const KEY_A: &str = "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=";
	const KEY_B: &str = "HxweHRwbGhkYFxYVFBMSERAPDg0MCwoJCAcGBQQDAgE=";

	fn cipher(current: &str) -> MessageCipher {
		MessageCipher::from_config(&format!("a:{KEY_A},b:{KEY_B}"), current)
			.expect("valid config")
			.expect("keys set")
	}

	fn column(kind: ColumnKind) -> EncryptedColumn {
		EncryptedColumn {
			table: "things",
			id: "id",
			id_type: IdType::BigInt,
			column: "body",
			kind,
			filter: None,
			seal_plain: false
		}
	}

	#[test]
	fn builds_text_statements() {
		let column = column(ColumnKind::Text);
		assert_eq!(
			column.select_sql(),
			"SELECT CAST(r.\"id\" AS text) AS id, r.\"body\" AS value FROM \"things\" \
			 AS r WHERE EXISTS (SELECT 1 FROM (SELECT r.\"body\") AS e(v) WHERE \
			 starts_with(e.v, 'enc:v1:') AND NOT starts_with(e.v, $1)) AND (CAST($2 AS \
			 text) IS NULL OR r.\"id\" > CAST($2 AS bigint)) ORDER BY r.\"id\" LIMIT $3"
		);
		assert_eq!(
			column.update_sql(),
			"UPDATE \"things\" SET \"body\" = $1 WHERE \"id\" = CAST($2 AS bigint) AND \
			 \"body\" = $3"
		);
	}

	#[test]
	fn builds_json_field_statements_with_a_filter() {
		let column = EncryptedColumn {
			id_type: IdType::Uuid,
			filter: Some("kind = 'edit'"),
			..column(ColumnKind::JsonField(&["previous"]))
		};
		assert!(
			column
				.select_sql()
				.contains("(SELECT r.\"body\" #>> '{previous}') AS e(v)")
		);
		assert!(
			column
				.select_sql()
				.contains(") AND (kind = 'edit') AND (CAST($2 AS text)")
		);
		assert!(column.select_sql().contains("r.\"id\" > CAST($2 AS uuid)"));
		assert_eq!(
			column.update_sql(),
			"UPDATE \"things\" SET \"body\" = jsonb_set(\"body\", '{previous}', \
			 to_jsonb(CAST($1 AS text))) WHERE \"id\" = CAST($2 AS uuid) AND \"body\" \
			 #>> '{previous}' = $3"
		);
		assert_eq!(
			column.count_sql(),
			"SELECT split_part(e.v, ':', 3) AS key_id, COUNT(DISTINCT r.\"id\") AS rows \
			 FROM \"things\" AS r CROSS JOIN LATERAL (SELECT r.\"body\" #>> \
			 '{previous}') AS e(v) WHERE starts_with(e.v, 'enc:v1:') AND NOT \
			 starts_with(e.v, $1) AND (kind = 'edit') GROUP BY 1 ORDER BY 1"
		);
	}

	#[test]
	fn builds_json_each_fields_statements() {
		let column = column(ColumnKind::JsonEachFields(&["content", "note"]));
		assert!(column.select_sql().contains(
			"(SELECT item ->> field FROM jsonb_array_elements(CASE WHEN \
			 jsonb_typeof(r.\"body\") = 'array' THEN r.\"body\" ELSE '[]'::jsonb END) \
			 AS items(item) CROSS JOIN unnest(CAST('{content,note}' AS text[])) AS \
			 fields(field)) AS e(v)"
		));
		assert!(column.select_sql().starts_with(
			"SELECT CAST(r.\"id\" AS text) AS id, CAST(r.\"body\" AS text)"
		));
		assert_eq!(
			column.update_sql(),
			"UPDATE \"things\" SET \"body\" = CAST($1 AS jsonb) WHERE \"id\" = CAST($2 \
			 AS bigint) AND \"body\" = CAST($3 AS jsonb)"
		);
		assert_eq!(column.name(), "things.body[content,note]");
	}

	#[test]
	fn reseals_named_fields_in_each_object() {
		let old = cipher("a");
		let new = cipher("b");
		let fresh = new.encrypt("now");
		let other = old.encrypt("left alone");
		let edits = json!([
			{ "content": old.encrypt("first"), "replaced_at": "t1", "other": other },
			{ "replaced_at": "t2" },
			{ "content": fresh, "note": old.encrypt("why") },
			{ "content": "plain", "note": 3 },
			"scalar",
			null
		]);
		let resealed: serde_json::Value = serde_json::from_str(
			&column(ColumnKind::JsonEachFields(&["content", "note"]))
				.reseal(&new, &edits.to_string())
				.expect("reseals")
		)
		.expect("json");
		let opened = |value: &serde_json::Value| {
			let sealed = value.as_str().expect("string");
			assert!(!new.is_stale(sealed));
			new.decrypt(sealed).expect("opens")
		};
		assert_eq!(opened(&resealed[0]["content"]), "first");
		assert_eq!(resealed[0]["replaced_at"], "t1");
		assert_eq!(resealed[0]["other"], other.as_str());
		assert_eq!(resealed[1], json!({ "replaced_at": "t2" }));
		assert_eq!(resealed[2]["content"], fresh.as_str());
		assert_eq!(opened(&resealed[2]["note"]), "why");
		assert_eq!(resealed[3], json!({ "content": "plain", "note": 3 }));
		assert_eq!(resealed[4], "scalar");
		assert_eq!(resealed[5], serde_json::Value::Null);
	}

	#[test]
	fn object_arrays_accept_null_and_empty_but_not_other_shapes() {
		let new = cipher("b");
		let column = column(ColumnKind::JsonEachFields(&["content"]));
		assert_eq!(column.reseal(&new, "null").expect("null"), "null");
		assert_eq!(column.reseal(&new, "[]").expect("empty"), "[]");
		assert!(column.reseal(&new, "{\"content\": \"x\"}").is_err());
		assert!(column.reseal(&new, "{not json").is_err());
		let unknown = MessageCipher::from_config(&format!("z:{KEY_A}"), "z")
			.expect("valid config")
			.expect("keys set")
			.encrypt("x");
		assert!(
			column
				.reseal(&new, &json!([{ "content": unknown }]).to_string())
				.is_err()
		);
	}

	#[test]
	fn rejects_unsafe_names() {
		assert!(column(ColumnKind::JsonEach(&["discord", "url"])).is_well_formed());
		assert!(column(ColumnKind::JsonEachFields(&["content"])).is_well_formed());
		assert!(!column(ColumnKind::JsonEachFields(&[])).is_well_formed());
		assert!(
			!column(ColumnKind::JsonEachFields(&["content", "a/b"])).is_well_formed()
		);
		assert!(!column(ColumnKind::JsonField(&[])).is_well_formed());
		assert!(!column(ColumnKind::JsonField(&["a}'"])).is_well_formed());
		assert!(
			!EncryptedColumn {
				table: "x\"; drop",
				..column(ColumnKind::Text)
			}
			.is_well_formed()
		);
	}

	#[test]
	fn reseals_only_stale_values_in_each_kind() {
		let old = cipher("a");
		let new = cipher("b");
		let scalar = old.encrypt("hi");
		let resealed = column(ColumnKind::Text)
			.reseal(&new, &scalar)
			.expect("reseals");
		assert!(!new.is_stale(&resealed));
		assert_eq!(new.decrypt(&resealed).expect("opens"), "hi");

		let fresh = new.encrypt("kept");
		let array = json!([scalar, null, "plain", fresh]).to_string();
		let resealed: Vec<Option<String>> = serde_json::from_str(
			&column(ColumnKind::TextArray)
				.reseal(&new, &array)
				.expect("reseals")
		)
		.expect("array");
		assert_eq!(resealed[1], None);
		assert_eq!(resealed[2].as_deref(), Some("plain"));
		assert_eq!(resealed[3].as_deref(), Some(fresh.as_str()));
		assert_eq!(
			new.decrypt(resealed[0].as_deref().expect("set"))
				.expect("opens"),
			"hi"
		);

		let each = json!([{ "upload": "x" }, { "discord": { "url": old.encrypt("u"), "id": "1" } }]);
		let resealed: serde_json::Value = serde_json::from_str(
			&column(ColumnKind::JsonEach(&["discord", "url"]))
				.reseal(&new, &each.to_string())
				.expect("reseals")
		)
		.expect("json");
		assert_eq!(resealed[0], json!({ "upload": "x" }));
		assert_eq!(resealed[1]["discord"]["id"], "1");
		let url = resealed[1]["discord"]["url"].as_str().expect("string");
		assert!(!new.is_stale(url));
		assert_eq!(new.decrypt(url).expect("opens"), "u");
	}

	#[test]
	fn seals_plain_values_only_where_asked() {
		let new = cipher("b");
		let plain = EncryptedColumn {
			seal_plain: true,
			..column(ColumnKind::Text)
		};
		let sealed = plain.reseal(&new, "a note").expect("seals");
		assert!(!new.is_stale(&sealed));
		assert_eq!(new.decrypt(&sealed).expect("opens"), "a note");
		assert!(
			plain
				.select_sql()
				.contains("WHERE NOT starts_with(e.v, $1))")
		);
		assert!(plain.count_sql().contains("ELSE 'plain' END AS key_id"));
		assert!(column(ColumnKind::Text).reseal(&new, "a note").is_err());
		assert!(
			!EncryptedColumn {
				seal_plain: true,
				..column(ColumnKind::TextArray)
			}
			.is_well_formed()
		);
	}

	#[test]
	fn refuses_values_it_cannot_open() {
		let other = MessageCipher::from_config(&format!("z:{KEY_A}"), "z")
			.expect("valid config")
			.expect("keys set");
		let foreign = other.encrypt("x");
		assert!(
			column(ColumnKind::Text)
				.reseal(&cipher("b"), &foreign)
				.is_err()
		);
		assert!(
			column(ColumnKind::TextArray)
				.reseal(&cipher("b"), "{not json")
				.is_err()
		);
	}
}
