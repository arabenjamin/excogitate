//! The `tools_list` tool, over a list of definitions.
#![allow(clippy::unwrap_used, reason = "a test: a panic is how it fails")]
#![allow(clippy::indexing_slicing, reason = "a test: a panic is how it fails")]

use plugin_api::{Effect, Tool, ToolContext, ToolDefinition};
use protocol::{DataClass, RunId, Trust};
use schema::Validator;
use serde_json::{Value, json};
use tools::ToolsListTool;

fn definition(name: &str, effect: Effect, description: &str, input: Value) -> ToolDefinition {
    ToolDefinition::new(
        name,
        description,
        input,
        json!({ "type": "object", "additionalProperties": false }),
        effect,
    )
}

fn object(required: &[&str], optional: &[&str]) -> Value {
    let properties: serde_json::Map<String, Value> = required
        .iter()
        .chain(optional)
        .map(|name| {
            (
                (*name).to_owned(),
                json!({ "type": "string", "maxLength": 10 }),
            )
        })
        .collect();
    json!({
        "type": "object",
        "additionalProperties": false,
        "required": required,
        "properties": properties,
    })
}

fn filled() -> ToolsListTool {
    let tool = ToolsListTool::new();
    let long = "a".repeat(400);
    let many: Vec<String> = (0..40).map(|i| format!("f{i}")).collect();
    let many: Vec<&str> = many.iter().map(String::as_str).collect();
    assert!(tool.fill(&[
        definition(
            "lake_query",
            Effect::Read,
            "Runs a read-only query.",
            object(&["sql"], &["limit"])
        ),
        definition("lake_tables", Effect::Read, &long, object(&[], &[])),
        definition(
            "dev_item_add",
            Effect::Write,
            "Files a dev item.",
            object(&["key", "goal"], &[])
        ),
        definition("wide", Effect::Read, "Has many fields.", object(&[], &many)),
    ]));
    tool
}

async fn list(tool: &ToolsListTool, args: Value) -> Value {
    let definition = tool.definition();
    Validator::from_schema(&definition.input_schema)
        .unwrap()
        .check(&args)
        .unwrap();
    let output = tool
        .run(
            args,
            ToolContext::new(RunId::generate(), DataClass::Public, 1000),
        )
        .await
        .unwrap();
    Validator::from_schema(&definition.output_schema)
        .unwrap()
        .check(&output.value)
        .unwrap();
    // Descriptions come from each tool's author.
    assert_eq!(output.trust, Trust::Untrusted);
    output.value
}

fn names(found: &Value) -> Vec<&str> {
    found["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["name"].as_str().unwrap())
        .collect()
}

#[tokio::test]
async fn it_lists_every_tool_by_name_with_its_fields() {
    let tool = filled();
    let found = list(&tool, json!({})).await;
    assert_eq!(
        names(&found),
        ["dev_item_add", "lake_query", "lake_tables", "wide"]
    );
    assert_eq!(found["total"], 4);
    assert_eq!(found["has_more"], false);
    let query = &found["tools"][1];
    assert_eq!(query["effect"], "read");
    assert_eq!(query["required"], json!(["sql"]));
    assert_eq!(query["optional"], json!(["limit"]));
    assert_eq!(query["description_cut"], false);
    assert_eq!(found["tools"][0]["effect"], "write");
}

#[tokio::test]
async fn it_keeps_one_effect_and_one_prefix() {
    let tool = filled();
    let reads = list(&tool, json!({ "effect": "read" })).await;
    assert_eq!(names(&reads), ["lake_query", "lake_tables", "wide"]);
    let lake = list(&tool, json!({ "prefix": "lake_" })).await;
    assert_eq!(names(&lake), ["lake_query", "lake_tables"]);
    let writes = list(&tool, json!({ "effect": "write", "prefix": "lake_" })).await;
    assert_eq!(names(&writes), Vec::<&str>::new());
    assert_eq!(writes["total"], 0);
}

#[tokio::test]
async fn a_long_description_and_many_fields_are_cut_and_say_so() {
    let tool = filled();
    let found = list(&tool, json!({ "prefix": "lake_tables" })).await;
    let tables = &found["tools"][0];
    assert_eq!(tables["description_cut"], true);
    assert_eq!(tables["description"].as_str().unwrap().chars().count(), 300);
    let wide = &list(&tool, json!({ "prefix": "wide" })).await["tools"][0];
    assert_eq!(wide["fields_cut"], true);
    assert_eq!(wide["optional"].as_array().unwrap().len(), 32);
}

#[tokio::test]
async fn it_pages_and_counts_what_it_didnt_list() {
    let tool = filled();
    let first = list(&tool, json!({ "limit": 2 })).await;
    assert_eq!(names(&first), ["dev_item_add", "lake_query"]);
    assert_eq!(first["total"], 4);
    assert_eq!(first["has_more"], true);
    let rest = list(&tool, json!({ "limit": 2, "offset": 2 })).await;
    assert_eq!(names(&rest), ["lake_tables", "wide"]);
    assert_eq!(rest["has_more"], false);
}

#[tokio::test]
async fn the_list_is_set_once() {
    let tool = filled();
    assert!(!tool.fill(&[]));
    assert_eq!(list(&tool, json!({})).await["total"], 4);
    let empty = ToolsListTool::new();
    let refused = empty
        .run(
            json!({}),
            ToolContext::new(RunId::generate(), DataClass::Public, 1000),
        )
        .await
        .unwrap_err();
    assert!(refused.to_string().contains("isn't ready"), "{refused}");
}

#[tokio::test]
async fn shapes_say_what_json_each_field_takes_when_asked() {
    let tool = ToolsListTool::new();
    let input = json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["pattern"],
        "properties": {
            "pattern": {"type": "string", "maxLength": 200},
            "limit": {"type": ["integer", "null"], "minimum": 1},
            "status": {"anyOf": [{"$ref": "#/$defs/Status"}, {"type": "null"}]},
            "paths": {"type": "array", "items": {"type": "string"}},
            "mode": {"const": "fast"},
            "many": {"enum": (0..20).collect::<Vec<u32>>()},
            "anything": {"description": "no type said"}
        },
        "$defs": {"Status": {"type": "string", "enum": ["open", "done"]}}
    });
    assert!(tool.fill(&[definition("grep", Effect::Read, "Greps.", input)]));
    let plain = list(&tool, json!({})).await;
    assert!(plain["tools"][0].get("shapes").is_none(), "{plain}");
    let found = list(&tool, json!({ "shapes": true })).await;
    let shapes = found["tools"][0]["shapes"].as_array().unwrap();
    let by = |name: &str| shapes.iter().find(|s| s["name"] == name).unwrap().clone();
    assert_eq!(shapes[0]["name"], "pattern", "required first");
    assert_eq!(
        by("pattern"),
        json!({"name": "pattern", "types": ["string"], "items": [], "values": [], "values_cut": false})
    );
    assert_eq!(by("limit")["types"], json!(["integer", "null"]));
    assert_eq!(by("limit")["values"], json!([]));
    assert_eq!(by("status")["types"], json!(["string", "null"]));
    assert_eq!(
        by("status")["values"],
        json!(["\"open\"", "\"done\"", "null"])
    );
    assert_eq!(by("paths")["items"], json!(["string"]));
    assert_eq!(by("mode")["values"], json!(["\"fast\""]));
    assert_eq!(by("many")["values"].as_array().unwrap().len(), 12);
    assert_eq!(by("many")["values_cut"], true);
    assert_eq!(by("anything")["types"], json!([]));
}
