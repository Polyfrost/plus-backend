use std::collections::{BTreeSet, HashMap, HashSet};

use entities::{prelude::*, support_projects};
use sea_orm::{ActiveModelTrait, EntityTrait, Set};
use serde::Serialize;

use super::{
	SOURCE_BUNDLES,
	sources::{BundleIndex, BundledMods, Facts, FeedMod, index_project}
};
use crate::api::{
	ApiState,
	support::{
		SupportResult,
		logs::ModEntry,
		staff::projects::{MAX_MOD_IDS, valid_mod_id},
		versions::bare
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

/// Builds by mod ID. Only a complete feed is used: a build whose jar couldn't be
/// read has no mod IDs, and leaving it out could make an older pack look fixed.
pub(super) fn refs(feed: &BundledMods) -> BundleRefs {
	let mut refs = BundleRefs::new();
	if !feed.complete {
		return refs;
	}
	for build in feed.mods.iter().flat_map(|bundled| &bundled.builds) {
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

#[derive(Debug)]
struct PackMod {
	name: Option<String>,
	on_by_default: bool,
	ids: Vec<String>,
	file: Option<String>
}

/// What the OneClient modpack ships, by Minecraft version and loader.
#[derive(Debug, Default)]
pub(in crate::api) struct Packs(HashMap<(String, String), Vec<PackMod>>);

#[derive(Debug, PartialEq, Eq, Serialize)]
struct MissingMod {
	id: String,
	#[serde(skip_serializing_if = "Option::is_none")]
	name: Option<String>
}

#[derive(Debug, PartialEq, Eq, Serialize)]
struct ChangedMod {
	id: String,
	version: String,
	pack_file: String
}

/// How a log's mod list differs from the modpack for its version and loader.
#[derive(Debug, PartialEq, Eq, Serialize)]
pub(in crate::api) struct PackDiff {
	added: Vec<ModEntry>,
	missing: Vec<MissingMod>,
	changed: Vec<ChangedMod>
}

fn file_name(url: &str) -> Option<String> {
	let name = urlencoding::decode(url.rsplit('/').next()?).ok()?;
	Some(name.strip_suffix(".jar").unwrap_or(&name).to_lowercase())
}

/// Whether the file name carries this version as a whole number, so `1.2` isn't
/// found in `1.2.3` or `11.2`.
fn names_version(file: &str, version: &str) -> bool {
	file.match_indices(version).any(|(at, _)| {
		let before = file[..at].chars().next_back();
		let mut after = file[at + version.len()..].chars();
		let next = after.next();
		!before.is_some_and(|last| last.is_ascii_digit() || last == '.')
			&& !next.is_some_and(|next| next.is_ascii_digit())
			&& !(next == Some('.')
				&& after.next().is_some_and(|digit| digit.is_ascii_digit()))
	})
}

impl Packs {
	/// `None` for an incomplete feed: a mod without its IDs would show as
	/// added.
	pub(super) fn of(feed: &BundledMods) -> Option<Self> {
		if !feed.complete {
			return None;
		}
		let mut packs: HashMap<(String, String), Vec<PackMod>> = HashMap::new();
		for bundled in &feed.mods {
			for build in &bundled.builds {
				let Some(loader) = build.loader.as_deref() else {
					continue;
				};
				packs
					.entry((build.minecraft.to_lowercase(), loader.to_lowercase()))
					.or_default()
					.push(PackMod {
						name: bundled.name.clone(),
						on_by_default: bundled.on_by_default,
						ids: build.mod_ids.iter().map(|id| clean(id)).collect(),
						file: build.url.as_deref().and_then(file_name)
					});
			}
		}
		Some(Self(packs))
	}

	pub(in crate::api) fn diff(
		&self,
		minecraft: &str,
		loader: &str,
		mods: &[ModEntry]
	) -> Option<PackDiff> {
		let minecraft = minecraft.to_lowercase();
		let pack = self.0.get(&(minecraft.clone(), loader.to_lowercase()))?;
		let installed: HashSet<&str> =
			mods.iter().map(|entry| entry.id.as_str()).collect();
		let missing = pack
			.iter()
			.filter(|bundled| {
				bundled.on_by_default
					&& !bundled.ids.iter().any(|id| installed.contains(id.as_str()))
			})
			.filter_map(|bundled| {
				Some(MissingMod {
					id: bundled.ids.first()?.clone(),
					name: bundled.name.clone()
				})
			})
			.collect();
		let mut added = Vec::new();
		let mut changed = Vec::new();
		for entry in mods {
			let builds: Vec<&PackMod> = pack
				.iter()
				.filter(|bundled| bundled.ids.contains(&entry.id))
				.collect();
			if builds.is_empty() {
				if !PLATFORM_MOD_IDS.contains(&entry.id.as_str()) {
					added.push(entry.clone());
				}
				continue;
			}
			if let Some(version) = entry.version.as_deref()
				&& let Some(pack_file) = other_version(&builds, version, &minecraft)
			{
				changed.push(ChangedMod {
					id: entry.id.clone(),
					version: version.to_owned(),
					pack_file
				});
			}
		}
		Some(PackDiff {
			added,
			missing,
			changed
		})
	}
}

/// The pack's file for a mod when it's another version than the installed one.
/// The feed has no version numbers, only the file names that carry them. One that
/// names none, or a jar with several mods, can't be compared.
fn other_version(builds: &[&PackMod], version: &str, minecraft: &str) -> Option<String> {
	let version = bare(version).split('+').next()?.to_lowercase();
	if version.is_empty() {
		return None;
	}
	let mut other = None;
	for bundled in builds {
		let file = bundled.file.as_deref().filter(|_| bundled.ids.len() == 1)?;
		let names_any = file
			.replace(minecraft, "")
			.contains(|letter: char| letter.is_ascii_digit());
		if !names_any || names_version(file, &version) {
			return None;
		}
		other = Some(file.to_owned());
	}
	other
}

/// Whether every build the ticket could be running has the fix, or `None` when
/// no such build is in the bundle index (disabled, or not bundled for the
/// ticket). A mod can come from different downloads per version (Modrinth on
/// one, GitHub on another), so each build is checked against its own project in
/// its own pack.
pub(super) fn reached(
	refs: &[BundleRef],
	index: &BundleIndex,
	facts: &Facts,
	version: &str
) -> Option<bool> {
	let mut shipped = refs
		.iter()
		.filter(|bundled| facts.fits(&bundled.minecraft, &bundled.loader))
		.map(|bundled| {
			let scoped = Facts {
				minecraft: Some(bundled.minecraft.clone()),
				loader: Some(bundled.loader.clone()),
				bundle: facts.bundle
			};
			(scoped, bundled.project.as_str())
		})
		.filter(|(scoped, project)| index.ships(scoped, project))
		.peekable();
	shipped.peek()?;
	Some(shipped.all(|(scoped, project)| index.has(&scoped, project, version)))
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

	use super::{BundledMods, FeedMod, Packs, reached, refs};
	use crate::api::support::{
		logs::ModEntry,
		releases::sources::{BundleIndex, BundledMod, Facts}
	};

	fn pack(index: &mut BundleIndex, minecraft: &str, project: &str, version: &str) {
		index
			.packs
			.insert((minecraft.to_owned(), "fabric".to_owned()), vec![BundledMod {
				project: project.to_owned(),
				version: version.to_owned()
			}]);
	}

	#[test]
	fn a_mod_list_is_compared_with_the_pack_for_its_version() {
		let build = |minecraft: &str, id: &str, file: &str| {
			json!({
				"minecraftVersion": minecraft,
				"loader": "fabric",
				"url": format!("https://cdn.modrinth.com/data/a/versions/b/{file}"),
				"modIds": [id]
			})
		};
		let listed = |name: &str, on: bool, builds: serde_json::Value| {
			json!({ "name": name, "enabledByDefault": on, "modIds": [], "builds": builds })
		};
		let mods: Vec<FeedMod> = serde_json::from_value(json!([
			listed("Sodium", true, json!([build("26.3", "sodium", "sodium-fabric-0.9.2%2Bmc26.3.jar")])),
			listed("Iris", true, json!([build("26.3", "iris", "iris-1.10.11.jar")])),
			listed("Loot Beams", true, json!([build("26.3", "lootbeams", "lootbeams-26.3-fabric.jar")])),
			listed("Zoomify", true, json!([build("26.3", "Zoomify", "zoomify-2.jar")])),
			listed("Jade", false, json!([build("26.3", "jade", "jade-1.jar")])),
			listed("Old", true, json!([build("1.21.1", "old", "old-1.jar")])),
			{ "modIds": [], "builds": [build("26.3", "fabric-api", "fabric-api-0.150.0.jar")] }
		]))
		.expect("test step");
		assert!(
			Packs::of(&BundledMods {
				complete: false,
				mods: mods.clone()
			})
			.is_none()
		);
		let packs = Packs::of(&BundledMods {
			complete: true,
			mods
		})
		.expect("test step");
		let entry = |id: &str, version: &str| ModEntry {
			id: id.to_owned(),
			version: Some(version.to_owned())
		};
		let log = [
			entry("sodium", "0.9.2+mc26.3"),
			entry("iris", "1.10.1"),
			entry("lootbeams", "1.0.0+26.3"),
			entry("old", "1"),
			entry("mixinextras", "0.5.0")
		];
		let diff = packs.diff("26.3", "fabric", &log).expect("test step");
		assert_eq!(
			serde_json::to_value(diff).expect("test step"),
			json!({
				"added": [{ "id": "old", "version": "1" }],
				"missing": [{ "id": "zoomify", "name": "Zoomify" }],
				"changed": [{ "id": "iris", "version": "1.10.1", "pack_file": "iris-1.10.11" }]
			})
		);
		assert!(packs.diff("1.20.1", "fabric", &log).is_none());
	}

	#[test]
	fn every_fitting_build_needs_the_fix() {
		let feed: Vec<FeedMod> = serde_json::from_value(json!([{
			"modIds": ["fabric-language-kotlin"],
			"builds": [{
				"minecraftVersion": "26.3",
				"loader": "fabric",
				"url": "https://cdn.modrinth.com/data/Ha28R6CL/versions/5gm6MHc3/a.jar",
				"id": "Ha28R6CL",
				"modIds": ["fabric-language-kotlin"]
			}, {
				"minecraftVersion": "1.21.11",
				"loader": "fabric",
				"url": "https://github.com/FabricMC/fabric-language-kotlin/releases/download/1.14.4/a.jar",
				"modIds": ["fabric-language-kotlin"]
			}]
		}]))
		.expect("test step");
		let partial = BundledMods {
			complete: false,
			mods: feed.clone()
		};
		assert!(refs(&partial).is_empty());
		let refs = refs(&BundledMods {
			complete: true,
			mods: feed
		});
		let refs = &refs["fabric-language-kotlin"];
		let unknown = Facts::default();
		let mut index = BundleIndex::default();
		pack(&mut index, "26.3", "Ha28R6CL", "1.14.4");
		pack(&mut index, "1.21.11", "fabricmc/fabric-language-kotlin", "1.14.4");
		assert_eq!(reached(refs, &index, &unknown, "1.14.4"), Some(true));
		pack(&mut index, "1.21.11", "fabricmc/fabric-language-kotlin", "1.14.3");
		assert_eq!(reached(refs, &index, &unknown, "1.14.4"), Some(false));
		let on_26_3 = Facts {
			minecraft: Some("26.3".to_owned()),
			..Facts::default()
		};
		assert_eq!(reached(refs, &index, &on_26_3, "1.14.4"), Some(true));
		let on_1_8_9 = Facts {
			minecraft: Some("1.8.9".to_owned()),
			..Facts::default()
		};
		assert_eq!(reached(refs, &index, &on_1_8_9, "1.0.0"), None);
		// A build missing from the index, like a disabled one, is skipped.
		index.packs.remove(&("26.3".to_owned(), "fabric".to_owned()));
		pack(&mut index, "1.21.11", "fabricmc/fabric-language-kotlin", "1.14.4");
		assert_eq!(reached(refs, &index, &unknown, "1.14.4"), Some(true));
		pack(&mut index, "26.3", "Ha28R6CL", "");
		assert_eq!(
			reached(refs, &index, &unknown, "1.14.4"),
			Some(false),
			"a build Modrinth didn't name a version for has no fix yet"
		);
	}
}
