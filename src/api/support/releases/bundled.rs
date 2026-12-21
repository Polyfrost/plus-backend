use std::collections::{BTreeSet, HashMap, HashSet};

use entities::{prelude::*, support_projects};
use sea_orm::{ActiveModelTrait, EntityTrait, Set};

use super::{
	SOURCE_BUNDLES,
	sources::{BundleIndex, BundledMods, Facts, FeedMod, index_project}
};
use crate::api::{
	ApiState,
	support::{
		SupportResult,
		staff::projects::{MAX_MOD_IDS, valid_mod_id}
	}
};

const PLATFORM_MOD_IDS: [&str; 8] = [
	"minecraft",
	"java",
	"fabricloader",
	"fabric-loader",
	"fabric",
	"quilt_loader",
	"mixinextras",
	"osl"
];

fn clean(id: &str) -> String { id.trim().to_lowercase() }

fn bundled_ids(feed: &[FeedMod]) -> BTreeSet<String> {
	feed.iter()
		.flat_map(|bundled| bundled.mod_ids.iter().map(|id| clean(id)))
		.filter(|id| valid_mod_id(id) && !PLATFORM_MOD_IDS.contains(&id.as_str()))
		.collect()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct BundleRef {
	project: String,
	minecraft: String,
	loader: String
}

pub(super) type BundleRefs = HashMap<String, Vec<BundleRef>>;

pub(super) fn refs(feed: &[FeedMod]) -> BundleRefs {
	let mut refs = BundleRefs::new();
	for build in feed.iter().flat_map(|bundled| &bundled.builds) {
		let (Some(loader), Some(project)) = (
			build.loader.as_deref(),
			build.url.as_deref().and_then(|url| index_project(url, build.id.as_deref()))
		) else {
			continue;
		};
		let found = BundleRef {
			project,
			minecraft: build.minecraft.to_lowercase(),
			loader: loader.to_lowercase()
		};
		for id in &build.mod_ids {
			let known = refs.entry(clean(id)).or_default();
			if !known.contains(&found) {
				known.push(found.clone());
			}
		}
	}
	refs
}

pub(super) fn fits(refs: &[BundleRef], facts: &Facts) -> bool {
	refs.iter()
		.any(|bundled| facts.fits(&bundled.minecraft, &bundled.loader))
}

pub(super) fn reached(
	refs: &[BundleRef],
	index: &BundleIndex,
	facts: &Facts,
	version: &str
) -> bool {
	let fitting: Vec<&BundleRef> = refs
		.iter()
		.filter(|bundled| facts.fits(&bundled.minecraft, &bundled.loader))
		.collect();
	let projects: HashSet<&str> = fitting
		.iter()
		.map(|bundled| bundled.project.as_str())
		.collect();
	projects.len() == 1
		&& fitting.iter().any(|bundled| {
			let scoped = Facts {
				minecraft: Some(bundled.minecraft.clone()),
				loader: Some(bundled.loader.clone()),
				bundle: facts.bundle
			};
			index.has(&scoped, &bundled.project, version)
		})
}

pub(super) async fn sync(state: &ApiState, feed: &BundledMods) -> SupportResult<()> {
	let mut wanted = bundled_ids(&feed.mods);
	if wanted.is_empty() {
		tracing::warn!("the bundled mod list had no mod IDs; keeping the current ones");
		return Ok(());
	}
	let projects = SupportProjects::find().all(&state.database).await?;
	let mut bundles = projects
		.iter()
		.filter(|project| project.release_source == SOURCE_BUNDLES && !project.archived);
	let (Some(project), None) = (bundles.next(), bundles.next()) else {
		return Ok(());
	};
	let taken: HashSet<String> = projects
		.iter()
		.filter(|other| other.id != project.id)
		.flat_map(|other| other.mod_ids.iter().map(|id| clean(id)))
		.collect();
	let current: BTreeSet<String> = project.mod_ids.iter().map(|id| clean(id)).collect();
	if !feed.complete {
		wanted.extend(current.iter().cloned());
	}
	let mod_ids: Vec<String> = wanted
		.into_iter()
		.filter(|id| !taken.contains(id))
		.collect();
	if mod_ids.len() > MAX_MOD_IDS {
		tracing::warn!(
			count = mod_ids.len(),
			"too many bundled mod IDs for one project; keeping the current ones"
		);
		return Ok(());
	}
	if current.len() == project.mod_ids.len() && current.iter().eq(mod_ids.iter()) {
		return Ok(());
	}
	let count = mod_ids.len();
	let mut active: support_projects::ActiveModel = project.clone().into();
	active.mod_ids = Set(mod_ids);
	active.update(&state.database).await?;
	tracing::info!(project = %project.slug, count, "synced the bundled mod IDs");
	Ok(())
}

#[cfg(test)]
mod tests {
	use serde_json::json;

	use super::{FeedMod, fits, refs};
	use crate::api::support::releases::sources::Facts;

	#[test]
	fn a_mod_fits_only_the_versions_its_builds_list() {
		let feed: Vec<FeedMod> = serde_json::from_value(json!([{
			"modIds": ["slipstream"],
			"builds": [{
				"minecraftVersion": "26.3",
				"loader": "fabric",
				"url": "https://cdn.modrinth.com/data/XDGYMuZ6/versions/abcdefgh/a.jar",
				"id": "slipstream",
				"modIds": ["slipstream"]
			}]
		}]))
		.expect("test step");
		let refs = refs(&feed);
		let facts = |minecraft: &str| Facts {
			minecraft: Some(minecraft.to_owned()),
			loader: Some("fabric".to_owned()),
			bundle: true
		};
		assert!(fits(&refs["slipstream"], &facts("26.3")));
		assert!(!fits(&refs["slipstream"], &facts("1.21.11")));
	}
}
