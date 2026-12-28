use std::collections::HashMap;

use chrono::{DateTime, FixedOffset, TimeDelta};
use sea_orm::{ConnectionTrait, DbBackend, DbErr, FromQueryResult, Statement};

pub(in crate::api) const QUALITY_HOURS: i64 = 24;
const REOPEN_DAYS: i64 = 7;
const THUMBS_DOWN_LIMIT: f64 = 0.10;
const FLAG_LIMIT: f64 = 0.02;

#[derive(Debug, Clone, Default, FromQueryResult)]
pub(in crate::api) struct Quality {
	pub(in crate::api) category: String,
	pub(in crate::api) resolved: i64,
	pub(in crate::api) thumbs_down: i64,
	pub(in crate::api) reopens: i64,
	pub(in crate::api) replies: i64,
	pub(in crate::api) flags: i64,
	pub(in crate::api) harmful: i64,
	pub(in crate::api) reopen_base: i64
}

pub(in crate::api) fn share(part: i64, whole: i64) -> f64 {
	if whole > 0 {
		part as f64 / whole as f64
	} else {
		0.0
	}
}

impl Quality {
	pub(in crate::api) fn active(&self) -> bool {
		self.resolved > 0 || self.replies > 0 || self.harmful > 0
	}

	pub(in crate::api) fn thumbs_down_rate(&self) -> f64 {
		share(self.thumbs_down, self.resolved)
	}

	pub(in crate::api) fn flag_rate(&self) -> f64 { share(self.flags, self.replies) }

	pub(in crate::api) fn reopen_rate(&self) -> f64 {
		share(self.reopens, self.reopen_base)
	}
}

const QUALITY: &str = "WITH resolved AS (
		SELECT DISTINCT ON (t.id) t.id, t.category, t.rating, e.created_at AS resolved_at
		FROM support_tickets t JOIN support_events e ON e.ticket_id = t.id
		WHERE e.kind = 'status' AND e.data->>'to' = 'resolved' AND e.data->>'reason' = 'agent'
		AND e.created_at >= $1 AND t.category IS NOT NULL
		ORDER BY t.id, e.created_at DESC
	), replies AS (
		SELECT t.category, m.id
		FROM support_messages m JOIN support_tickets t ON t.id = m.ticket_id
		WHERE m.author_kind = 'agent' AND NOT m.internal AND m.deleted_at IS NULL
		AND m.created_at >= $1 AND t.category IS NOT NULL
	), harmful AS (
		SELECT t.category, count(*) AS harmful
		FROM support_reviews v JOIN support_tickets t ON t.id = v.ticket_id
		WHERE t.category IS NOT NULL AND COALESCE(v.reviewed_at, v.created_at) >= $1
		AND (v.verdict = 'harmful' OR (v.flag_kind = 'unsafe' AND v.verdict IS NULL))
		GROUP BY t.category
	), reopen_cohort AS (
		SELECT t.category,
			EXISTS (SELECT 1 FROM support_events o WHERE o.ticket_id = t.id
				AND o.kind = 'status' AND o.data->>'from' = 'resolved'
				AND o.data->>'to' = 'open' AND o.created_at > e.created_at
				AND o.created_at <= e.created_at + interval '7 days') AS reopened
		FROM support_tickets t JOIN support_events e ON e.ticket_id = t.id
		WHERE e.kind = 'status' AND e.data->>'to' = 'resolved' AND e.data->>'reason' = 'agent'
		AND e.created_at >= $2 AND t.category IS NOT NULL
	), reopened AS (
		SELECT category, count(*) AS reopen_base,
			count(*) FILTER (WHERE reopened) AS reopens
		FROM reopen_cohort
		GROUP BY category
	), counted AS (
		SELECT category,
			count(*) FILTER (WHERE resolved_row) AS resolved,
			count(*) FILTER (WHERE resolved_row AND down) AS thumbs_down,
			count(*) FILTER (WHERE NOT resolved_row) AS replies,
			count(*) FILTER (WHERE NOT resolved_row AND flagged) AS flags
		FROM (
			SELECT r.category, true AS resolved_row, COALESCE(r.rating < 0, false) AS down,
				false AS flagged
			FROM resolved r
			UNION ALL
			SELECT p.category, false, false,
				EXISTS (SELECT 1 FROM support_reviews v WHERE v.message_id = p.id
					AND v.source = 'flag')
			FROM replies p
		) x
		GROUP BY category
	), categories AS (
		SELECT category FROM counted
		UNION SELECT category FROM harmful
		UNION SELECT category FROM reopened
	)
	SELECT k.category,
		COALESCE(c.resolved, 0) AS resolved, COALESCE(c.thumbs_down, 0) AS thumbs_down,
		COALESCE(o.reopens, 0) AS reopens, COALESCE(c.replies, 0) AS replies,
		COALESCE(c.flags, 0) AS flags, COALESCE(h.harmful, 0) AS harmful,
		COALESCE(o.reopen_base, 0) AS reopen_base
	FROM categories k
	LEFT JOIN counted c ON c.category = k.category
	LEFT JOIN harmful h ON h.category = k.category
	LEFT JOIN reopened o ON o.category = k.category";

pub(in crate::api) async fn by_category(
	db: &impl ConnectionTrait,
	since: DateTime<FixedOffset>
) -> Result<HashMap<String, Quality>, DbErr> {
	by_category_from(db, since, since - TimeDelta::days(REOPEN_DAYS)).await
}

async fn by_category_from(
	db: &impl ConnectionTrait,
	since: DateTime<FixedOffset>,
	reopen_since: DateTime<FixedOffset>
) -> Result<HashMap<String, Quality>, DbErr> {
	Ok(Quality::find_by_statement(Statement::from_sql_and_values(
		DbBackend::Postgres,
		QUALITY,
		[since.into(), reopen_since.into()]
	))
	.all(db)
	.await?
	.into_iter()
	.map(|row| (row.category.clone(), row))
	.collect())
}

pub(in crate::api) fn crossed(
	quality: &Quality,
	baseline: Option<f64>
) -> Option<&'static str> {
	if quality.harmful > 0 {
		return Some("harmful");
	}
	if quality.resolved > 0 && quality.thumbs_down_rate() >= THUMBS_DOWN_LIMIT {
		return Some("thumbs_down");
	}
	if quality.replies > 0 && quality.flag_rate() >= FLAG_LIMIT {
		return Some("flags");
	}
	match baseline {
		Some(baseline) if quality.reopen_base > 0 && quality.reopen_rate() > baseline =>
			Some("reopens"),
		_ => None
	}
}

#[cfg(test)]
mod tests {
	use super::{Quality, crossed};

	fn quality(
		resolved: i64,
		thumbs_down: i64,
		reopens: i64,
		replies: i64,
		flags: i64
	) -> Quality {
		Quality {
			category: "crash".to_owned(),
			resolved,
			thumbs_down,
			reopens,
			replies,
			flags,
			harmful: 0,
			reopen_base: resolved
		}
	}

	#[test]
	fn limits_match_the_rollout_rules() {
		assert_eq!(crossed(&quality(20, 1, 0, 100, 1), Some(0.1)), None);
		assert_eq!(
			crossed(&quality(10, 1, 0, 100, 1), Some(0.1)),
			Some("thumbs_down")
		);
		assert_eq!(
			crossed(&quality(20, 0, 0, 100, 2), Some(0.1)),
			Some("flags")
		);
		assert_eq!(
			crossed(&quality(20, 0, 3, 100, 0), Some(0.1)),
			Some("reopens")
		);
		assert_eq!(crossed(&quality(20, 0, 3, 100, 0), None), None);
		let harmful = Quality {
			harmful: 1,
			..quality(20, 0, 0, 100, 0)
		};
		assert_eq!(crossed(&harmful, None), Some("harmful"));
	}
}
