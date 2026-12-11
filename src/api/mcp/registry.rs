use std::{collections::HashMap, sync::Arc};

use aide::openapi::OpenApi;
use axum::http::Method;
use rmcp::model::{JsonObject, Tool, ToolAnnotations};
use serde_json::{Map, Value, json};

use crate::api::{
	api_tokens::OPENAPI_SECURITY_NAME,
	permissions::{has, perm}
};

const PREFIXES: &[&str] = &["/v1/admin/support/", "/v1/agent/support/"];

const EXCLUDED: &[&str] = &["supportAgentEvents", "supportStaffEvents"];

const COMPONENTS: &str = "#/components/schemas/";

pub(super) const BODY: &str = "body";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Gate {
	All(u64),
	Any(u64),
	Agent
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Kind {
	Player,
	Token,
	Agent
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Location {
	Path,
	Query
}

#[derive(Debug, Clone)]
pub(super) struct Param {
	pub(super) name: String,
	pub(super) location: Location,
	pub(super) required: bool
}

#[derive(Debug, Clone)]
pub(super) struct Entry {
	pub(super) tool: Tool,
	pub(super) method: Method,
	pub(super) path: String,
	pub(super) params: Vec<Param>,
	pub(super) body: bool,
	pub(super) gate: Gate,
	pub(super) keys: bool,
	pub(super) player_only: bool
}

impl Entry {
	pub(super) fn visible(&self, kind: Kind, bits: u64) -> bool {
		match (kind, self.gate) {
			(Kind::Agent, Gate::Agent) => bits & perm::SUPPORT_AGENT != 0,
			(Kind::Agent, _) | (_, Gate::Agent) => false,
			(Kind::Token, _) if !self.keys || self.player_only => false,
			(_, Gate::All(required)) => has(bits, required),
			(_, Gate::Any(any)) => has(bits, perm::ADMINISTRATOR) || bits & any != 0
		}
	}

	pub(super) fn reads(&self) -> bool { self.method == Method::GET }

	pub(super) fn name(&self) -> &str { &self.tool.name }
}

#[derive(Debug, Default)]
pub(super) struct Registry {
	entries: Vec<Entry>,
	by_name: HashMap<String, usize>
}

impl Registry {
	pub(super) fn from_openapi(openapi: &OpenApi) -> Self {
		let mut registry = Self::default();
		let document = match serde_json::to_value(openapi) {
			Ok(document) => document,
			Err(error) => {
				tracing::error!(%error, "couldn't read the OpenAPI document for MCP");
				return registry;
			}
		};
		let empty = Map::new();
		let components = document
			.pointer("/components/schemas")
			.and_then(Value::as_object)
			.unwrap_or(&empty);
		let Some(paths) = document.get("paths").and_then(Value::as_object) else {
			return registry;
		};
		for (path, item) in paths {
			if !PREFIXES.iter().any(|prefix| path.starts_with(prefix)) {
				continue;
			}
			for (verb, method) in methods() {
				if let Some(entry) = item
					.get(verb)
					.and_then(|operation| entry(path, method, operation, components))
				{
					registry.push(entry);
				}
			}
		}
		registry
	}

	fn push(&mut self, entry: Entry) {
		let name = entry.name().to_owned();
		if self.by_name.contains_key(&name) {
			tracing::warn!(tool = %name, "two routes share one MCP tool name");
			return;
		}
		self.by_name.insert(name, self.entries.len());
		self.entries.push(entry);
	}

	pub(super) fn get(&self, name: &str) -> Option<&Entry> {
		self.by_name
			.get(name)
			.and_then(|&index| self.entries.get(index))
	}

	pub(super) fn entries(&self) -> impl Iterator<Item = &Entry> { self.entries.iter() }
}

fn methods() -> [(&'static str, Method); 5] {
	[
		("get", Method::GET),
		("post", Method::POST),
		("put", Method::PUT),
		("patch", Method::PATCH),
		("delete", Method::DELETE)
	]
}

fn bits_of(value: Option<&Value>) -> Option<u64> {
	match value? {
		Value::String(text) => text.parse().ok(),
		Value::Number(number) => number.as_u64(),
		_ => None
	}
}

fn gate_of(operation: &Value) -> Option<Gate> {
	if operation.get("x-required-scope").is_some() {
		return Some(Gate::Agent);
	}
	if let Some(bits) = bits_of(operation.get("x-required-permission")) {
		return Some(Gate::All(bits));
	}
	bits_of(operation.get("x-required-any-permission")).map(Gate::Any)
}

fn takes_keys(operation: &Value) -> bool {
	operation
		.get("security")
		.and_then(Value::as_array)
		.is_some_and(|requirements| {
			requirements
				.iter()
				.any(|requirement| requirement.get(OPENAPI_SECURITY_NAME).is_some())
		})
}

fn entry(
	path: &str,
	method: Method,
	operation: &Value,
	components: &Map<String, Value>
) -> Option<Entry> {
	let id = operation.get("operationId")?.as_str()?;
	if EXCLUDED.contains(&id) {
		return None;
	}
	let gate = gate_of(operation)?;

	let mut properties = Map::new();
	let mut required = Vec::new();
	let mut params = Vec::new();
	for parameter in operation
		.get("parameters")
		.and_then(Value::as_array)
		.into_iter()
		.flatten()
	{
		let Some(name) = parameter.get("name").and_then(Value::as_str) else {
			continue;
		};
		let location = match parameter.get("in").and_then(Value::as_str) {
			Some("path") => Location::Path,
			Some("query") => Location::Query,
			_ => continue
		};
		let needed = location == Location::Path
			|| parameter
				.get("required")
				.and_then(Value::as_bool)
				.unwrap_or(false);
		let mut schema = parameter
			.get("schema")
			.cloned()
			.unwrap_or_else(|| json!({}));
		if let (Some(description), Some(fields)) =
			(parameter.get("description"), schema.as_object_mut())
		{
			fields.insert("description".to_owned(), description.clone());
		}
		properties.insert(name.to_owned(), schema);
		if needed {
			required.push(json!(name));
		}
		params.push(Param {
			name: name.to_owned(),
			location,
			required: needed
		});
	}

	let body = operation
		.pointer("/requestBody/content/application~1json/schema")
		.cloned();
	let has_body = body.is_some();
	if let Some(schema) = body {
		properties.insert(BODY.to_owned(), schema);
		if operation
			.pointer("/requestBody/required")
			.and_then(Value::as_bool)
			.unwrap_or(true)
		{
			required.push(json!(BODY));
		}
	}

	let mut properties = Value::Object(properties);
	let mut defs = Map::new();
	inline_refs(&mut properties, components, &mut defs);

	let mut schema = JsonObject::new();
	schema.insert("type".to_owned(), json!("object"));
	schema.insert("properties".to_owned(), properties);
	if !required.is_empty() {
		schema.insert("required".to_owned(), Value::Array(required));
	}
	if !defs.is_empty() {
		schema.insert("$defs".to_owned(), Value::Object(defs));
	}

	let summary = operation.get("summary").and_then(Value::as_str);
	let description = [
		summary,
		operation.get("description").and_then(Value::as_str)
	]
	.into_iter()
	.flatten()
	.collect::<Vec<_>>()
	.join("\n\n");
	let annotations = match method {
		Method::GET => ToolAnnotations::new().read_only(true),
		Method::DELETE => ToolAnnotations::new().read_only(false).destructive(true),
		_ => ToolAnnotations::new().read_only(false).destructive(false)
	};
	let mut tool =
		Tool::new(tool_name(id), description, Arc::new(schema)).annotate(annotations);
	if let Some(summary) = summary {
		tool = tool.with_title(summary);
	}

	Some(Entry {
		tool,
		method,
		path: path.to_owned(),
		params,
		body: has_body,
		gate,
		keys: takes_keys(operation),
		player_only: operation.get("x-player-only").is_some()
	})
}

fn inline_refs(
	value: &mut Value,
	components: &Map<String, Value>,
	defs: &mut Map<String, Value>
) {
	match value {
		Value::Object(map) => {
			if let Some(Value::String(reference)) = map.get_mut("$ref")
				&& let Some(name) = reference.strip_prefix(COMPONENTS).map(str::to_owned)
			{
				*reference = format!("#/$defs/{name}");
				if !defs.contains_key(&name)
					&& let Some(schema) = components.get(&name)
				{
					defs.insert(name.clone(), Value::Null);
					let mut schema = schema.clone();
					inline_refs(&mut schema, components, defs);
					defs.insert(name, schema);
				}
			}
			for field in map.values_mut() {
				inline_refs(field, components, defs);
			}
		}
		Value::Array(items) =>
			for item in items {
				inline_refs(item, components, defs);
			},
		_ => {}
	}
}

pub(super) fn tool_name(operation_id: &str) -> String {
	let id = operation_id.replace("GitHub", "Github");
	let characters: Vec<char> = id.chars().collect();
	let mut name = String::with_capacity(id.len() + 8);
	for (index, &character) in characters.iter().enumerate() {
		if !character.is_ascii_uppercase() {
			name.push(character);
			continue;
		}
		let previous = index
			.checked_sub(1)
			.and_then(|before| characters.get(before));
		let next = characters.get(index + 1);
		let boundary = match previous {
			Some(before) if before.is_ascii_lowercase() || before.is_ascii_digit() =>
				true,
			Some(before) if before.is_ascii_uppercase() =>
				next.is_some_and(char::is_ascii_lowercase),
			_ => false
		};
		if boundary {
			name.push('_');
		}
		name.push(character.to_ascii_lowercase());
	}
	name
}

#[cfg(test)]
mod tests {
	use std::sync::Arc;

	use axum::http::Method;
	use rmcp::model::{JsonObject, Tool};
	use serde_json::{Map, json};

	use super::{Entry, Gate, Kind, entry, tool_name};
	use crate::api::permissions::perm;

	fn gated(gate: Gate, keys: bool, player_only: bool) -> Entry {
		Entry {
			tool: Tool::new("tool", "", Arc::new(JsonObject::new())),
			method: Method::GET,
			path: "/v1/admin/support/tickets".to_owned(),
			params: Vec::new(),
			body: false,
			gate,
			keys,
			player_only
		}
	}

	#[test]
	fn names_follow_the_operation_id() {
		assert_eq!(
			tool_name("listSupportStaffTickets"),
			"list_support_staff_tickets"
		);
		assert_eq!(tool_name("supportKbCoverage"), "support_kb_coverage");
		assert_eq!(
			tool_name("fileSupportGitHubIssue"),
			"file_support_github_issue"
		);
		assert_eq!(tool_name("getHTTPStatus"), "get_http_status");
		assert_eq!(tool_name("supportAgentReply"), "support_agent_reply");
	}

	#[test]
	fn agent_tokens_only_see_the_agent_set() {
		let agent = gated(Gate::Agent, true, false);
		let staff = gated(Gate::Any(perm::VIEW_SUPPORT), true, false);

		assert!(agent.visible(Kind::Agent, perm::SUPPORT_AGENT));
		assert!(!agent.visible(Kind::Agent, perm::VIEW_SUPPORT));
		assert!(!staff.visible(Kind::Agent, perm::SUPPORT_AGENT | perm::VIEW_SUPPORT));
		assert!(!agent.visible(Kind::Player, perm::ADMINISTRATOR));
		assert!(!agent.visible(Kind::Token, perm::SUPPORT_AGENT));
	}

	#[test]
	fn staff_see_what_their_bits_allow() {
		let read = gated(
			Gate::Any(perm::VIEW_SUPPORT | perm::SUPPORT_DEV),
			false,
			false
		);
		let write = gated(Gate::All(perm::MANAGE_SUPPORT), true, false);
		let player = gated(Gate::All(perm::MANAGE_SUPPORT), true, true);

		assert!(read.visible(Kind::Player, perm::SUPPORT_DEV));
		assert!(read.visible(Kind::Player, perm::ADMINISTRATOR));
		assert!(!read.visible(Kind::Player, perm::MANAGE_SUPPORT_RULES));
		assert!(!read.visible(Kind::Token, perm::VIEW_SUPPORT));
		assert!(write.visible(Kind::Token, perm::MANAGE_SUPPORT));
		assert!(!write.visible(Kind::Player, perm::VIEW_SUPPORT));
		assert!(!player.visible(Kind::Token, perm::MANAGE_SUPPORT));
		assert!(player.visible(Kind::Player, perm::MANAGE_SUPPORT));
	}

	#[test]
	fn operations_become_tools_with_inlined_schemas() {
		let components = Map::from_iter([
			(
				"Reply".to_owned(),
				json!({"type": "object", "properties": {"turn": {"$ref": "#/components/schemas/Turn"}}})
			),
			(
				"Turn".to_owned(),
				json!({"type": "string", "format": "uuid"})
			)
		]);
		let operation = json!({
			"operationId": "supportAgentReply",
			"summary": "Reply to the player",
			"x-required-scope": "support_agent",
			"security": [{"API Token": []}],
			"parameters": [
				{"in": "path", "name": "id", "required": true, "schema": {"type": "string"}},
				{"in": "query", "name": "q", "schema": {"type": "string"}},
				{"in": "header", "name": "x-agent-run", "schema": {"type": "string"}}
			],
			"requestBody": {
				"content": {"application/json": {"schema": {"$ref": "#/components/schemas/Reply"}}},
				"required": true
			}
		});
		let built = entry(
			"/v1/agent/support/tickets/{id}/reply",
			Method::POST,
			&operation,
			&components
		)
		.expect("a gated operation becomes a tool");

		assert_eq!(built.name(), "support_agent_reply");
		assert_eq!(built.gate, Gate::Agent);
		assert!(built.keys);
		assert!(built.body);
		assert_eq!(built.params.len(), 2);
		let schema = serde_json::to_value(built.tool.input_schema.as_ref())
			.expect("schemas serialize");
		assert_eq!(schema["required"], json!(["id", "body"]));
		assert_eq!(schema["properties"]["body"]["$ref"], json!("#/$defs/Reply"));
		assert_eq!(
			schema["$defs"]["Reply"]["properties"]["turn"]["$ref"],
			json!("#/$defs/Turn")
		);
		assert_eq!(schema["$defs"]["Turn"]["format"], json!("uuid"));

		let ungated = json!({"operationId": "supportArticles"});
		assert!(
			entry(
				"/v1/agent/support/articles",
				Method::GET,
				&ungated,
				&components
			)
			.is_none()
		);
	}
}
