#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    clippy::panic,
    clippy::print_stdout
)]

#[path = "support/allocation.rs"]
mod allocation;
#[path = "support/libraries.rs"]
mod libraries;
#[path = "support/live.rs"]
mod live;

use std::hint::black_box;
use std::ptr;
use std::sync::Arc;

use aelita_tools::{
    RegistryError, SchemaError, ToolDescriptor, ToolExposure, ToolMetadata, ToolNamespace,
    ToolRegistry, ToolSource,
};
use aelita_types::basic_types::ToolSpec;
use aelita_types::id::{Namespace, ToolAlias, ToolName};
use schemars::generate::SchemaSettings;
use serde::Deserialize;
use serde_json::Value;

use allocation::Measurement;
use libraries::{files, local_tools, rust};

// Playwright MCP 1.64.1 在 --headless --isolated 下返回的完整 tools/list 响应。
#[derive(Deserialize)]
struct ListResponse {
    result: ToolList,
}

#[derive(Deserialize)]
struct ToolList {
    tools: Vec<McpTool>,
}

#[derive(Deserialize)]
struct McpTool {
    name: ToolName,
    description: Option<Arc<str>>,
    #[serde(rename = "inputSchema")]
    parameters: Value,
}

fn playwright() -> ToolSource {
    ToolSource::Mcp(Namespace::try_new(Arc::from("playwright")).unwrap())
}

fn mcp_metadata() -> ToolMetadata {
    ToolMetadata {
        source: playwright(),
        exposure: ToolExposure::Deferred,
        aliases: Box::new([]),
        namespace: Some(ToolNamespace {
            name: Namespace::try_new(Arc::from("browser")).unwrap(),
            description: Some(Arc::from("Playwright 浏览器操作")),
        }),
        search_hint: None,
    }
}

fn mcp_specs() -> impl DoubleEndedIterator<Item = ToolSpec> + ExactSizeIterator {
    let response: ListResponse =
        serde_json::from_slice(include_bytes!("fixtures/playwright-tools-list.json")).unwrap();
    response.result.tools.into_iter().map(|tool| ToolSpec {
        name: tool.name,
        description: tool.description,
        parameters: tool.parameters,
    })
}

fn mcp_tools() -> impl DoubleEndedIterator<Item = ToolDescriptor> + ExactSizeIterator {
    mcp_specs().map(|spec| ToolDescriptor::from_spec(spec, mcp_metadata()).unwrap())
}

fn direct_bytes(registry: &ToolRegistry) -> Vec<u8> {
    let tools: Vec<_> = registry.direct().map(ToolDescriptor::spec).collect();
    serde_json::to_vec(&tools).unwrap()
}

#[test]
fn typed_contracts_publish_their_actual_fields_and_borrow_by_alias() {
    let registry = local_tools();
    let file = registry.get("file_bytes").unwrap();
    assert!(ptr::eq(file, registry.get("size").unwrap()));
    assert!(registry.get("browser_click").is_none());
    assert_eq!(
        file.metadata().search_hint.as_deref(),
        Some("文件大小 字节数")
    );
    assert_eq!(
        file.metadata().namespace.as_ref().unwrap().name.as_str(),
        "files"
    );
    let schema = &file.spec().parameters;
    assert_eq!(schema["required"][0], "path");
    assert_eq!(schema["additionalProperties"], false);
    assert_eq!(schema["properties"]["path"]["$ref"], "#/$defs/Crate%20file");
    let paths = schema["$defs"]["Crate file"]["enum"].as_array().unwrap();
    assert_eq!(paths.len(), 2);
    for path in paths {
        let file = files::CrateFile::deserialize(path).unwrap();
        let size = files::read(files::Input { path: file }).unwrap();
        assert_eq!(
            size as u64,
            libraries::path(path.as_str().unwrap())
                .metadata()
                .unwrap()
                .len()
        );
    }
    assert!(
        registry
            .direct()
            .map(|tool| tool.spec().name.as_str())
            .eq(["file_bytes", "rust_lines"])
    );
    assert_eq!(registry.deferred().count(), 0);
    assert_eq!(ToolRegistry::build([]).unwrap().iter().len(), 0);
}

#[test]
fn projections_cannot_mutate_the_contract_and_broken_references_are_located() {
    let files = files::definition();
    let mut projection = serde_json::to_value(files.spec()).unwrap();
    projection["parameters"]
        .as_object_mut()
        .unwrap()
        .remove("$defs")
        .unwrap();
    let spec: ToolSpec = serde_json::from_value(projection).unwrap();
    let mut metadata = mcp_metadata();
    metadata.source = ToolSource::Plugin(Namespace::try_new(Arc::from("files")).unwrap());
    let source = metadata.source.clone();
    let err = ToolDescriptor::from_spec(spec, metadata).unwrap_err();
    assert_eq!(err.name, files.spec().name);
    assert_eq!(err.origin, source);
    assert_eq!(err.path, "/properties/path/$ref");
    let SchemaError::UnresolvedReference(reference) = err.error else {
        panic!("{err}")
    };
    assert_eq!(reference, "#/$defs/Crate%20file");
    assert!(files.spec().parameters["$defs"]["Crate file"]["enum"].is_array());
}

#[test]
fn a_provider_changing_its_schema_keeps_the_old_contract_for_existing_readers() {
    // 同一个文件库以不同 Schema 方言导出，规范名、业务含义和来源均保持不变。
    let source = ToolSource::Plugin(Namespace::try_new(Arc::from("files")).unwrap());
    let export = |settings: SchemaSettings| {
        let parameters = settings
            .into_generator()
            .into_root_schema_for::<files::Input>();
        let spec = ToolSpec {
            name: ToolName::try_new(Arc::from("file_bytes")).unwrap(),
            description: None,
            parameters: parameters.into(),
        };
        ToolDescriptor::from_spec(
            spec,
            ToolMetadata {
                source: source.clone(),
                exposure: ToolExposure::Deferred,
                aliases: Box::new([ToolAlias::try_new(Arc::from("size")).unwrap()]),
                namespace: None,
                search_hint: None,
            },
        )
    };
    let old = ToolRegistry::build([export(SchemaSettings::draft07()).unwrap()]).unwrap();
    let current = old
        .replace_source(&source, [export(SchemaSettings::draft2020_12()).unwrap()])
        .unwrap();
    let first = old.get("size").unwrap();
    let second = current.get("size").unwrap();
    assert!(!ptr::eq(first, second));
    assert_eq!(first.spec().description, None);
    assert!(first.spec().parameters["definitions"]["Crate file"].is_object());
    assert!(second.spec().parameters["$defs"]["Crate file"].is_object());
    let error = export(SchemaSettings::openapi3()).unwrap_err();
    assert_eq!(error.path, "/$schema");
    assert_eq!(error.origin, source);
    let SchemaError::Dialect(reason) = error.error else {
        panic!("{error}")
    };
    assert!(reason.to_string().contains("spec.openapis.org"));
    assert!(ptr::eq(current.get("file_bytes").unwrap(), second));
}

#[test]
fn full_mcp_list_round_trips_and_reordering_keeps_the_same_directory() {
    let direct = local_tools();
    let prefix = direct_bytes(&direct);
    let connected = direct.replace_source(&playwright(), mcp_tools()).unwrap();
    assert_eq!(connected.deferred().count(), mcp_specs().len());
    for spec in mcp_specs() {
        let entry = connected.get(spec.name.as_str()).unwrap();
        assert_eq!(entry.spec(), &spec);
        assert_eq!(entry.metadata().source, playwright());
        assert_eq!(entry.metadata().search_hint, None);
    }
    let ordered = connected.iter().map(|tool| tool.spec().name.as_str());
    assert!(ordered.is_sorted());
    let reordered = connected
        .replace_source(&playwright(), mcp_tools().rev())
        .unwrap();
    assert!(Arc::ptr_eq(&connected, &reordered));
    let removed = reordered.replace_source(&playwright(), []).unwrap();
    assert!(removed.get("browser_resize").is_none());
    assert!(connected.get("browser_resize").is_some());
    assert!(direct.get("browser_resize").is_none());
    for view in [&connected, &reordered, &removed] {
        assert!(ptr::eq(
            direct.get("size").unwrap(),
            view.get("size").unwrap()
        ));
        assert_eq!(direct_bytes(view), prefix);
    }
}

#[test]
fn failed_batches_keep_the_previous_owners_and_aliases() {
    let directory = local_tools();
    let previous = directory
        .replace_source(&playwright(), mcp_tools())
        .unwrap();
    for key in ["size", "file_bytes", "browser_click"] {
        let conflicting = mcp_specs().map(|spec| {
            let mut metadata = mcp_metadata();
            if spec.name.as_str() == "browser_resize" {
                metadata.aliases = Box::new([ToolAlias::try_new(Arc::from(key)).unwrap()]);
            }
            ToolDescriptor::from_spec(spec, metadata).unwrap()
        });
        let error = previous
            .replace_source(&playwright(), conflicting)
            .unwrap_err();
        let RegistryError::Conflict(conflict) = error else {
            panic!("{error}")
        };
        assert_eq!(&*conflict.key, key);
        let owner = previous.get(key).unwrap();
        let owners = [conflict.first, conflict.second];
        assert!(
            owners
                .iter()
                .any(|id| id.name == owner.spec().name && id.origin == owner.metadata().source)
        );
        assert!(
            owners
                .iter()
                .any(|id| id.name.as_str() == "browser_resize" && id.origin == playwright())
        );
        assert_eq!(previous.deferred().count(), mcp_specs().len());
    }
    let error = previous
        .replace_source(&playwright(), [files::definition()])
        .unwrap_err();
    let RegistryError::WrongSource(mismatch) = error else {
        panic!("{error}")
    };
    assert_eq!(mismatch.expected, playwright());
    assert_eq!(mismatch.received.origin, ToolSource::Builtin);
    let duplicate = ToolRegistry::build([rust::definition(), rust::definition()]).unwrap_err();
    let RegistryError::Conflict(conflict) = duplicate else {
        panic!("{duplicate}")
    };
    assert_eq!(&*conflict.key, "rust_lines");
}

#[test]
fn measure_build_lookup_and_partial_refresh_on_the_same_directory() {
    let tools: Vec<_> = mcp_tools()
        .chain([files::definition(), rust::definition()])
        .collect();
    let start = Measurement::start();
    let previous = ToolRegistry::build(tools).unwrap();
    start.report("装配完整目录");

    let start = Measurement::start();
    for _ in 0..10_000 {
        for name in ["browser_resize", "size", "rust_lines"] {
            black_box(&previous.get(black_box(name)).unwrap().spec().parameters);
        }
    }
    assert_eq!(start.report("30,000 次规范名及别名查找"), 0);

    let incoming: Vec<_> = mcp_specs()
        .map(|spec| {
            let mut metadata = mcp_metadata();
            if spec.name.as_str() == "browser_resize" {
                metadata.exposure = ToolExposure::Hidden;
            }
            ToolDescriptor::from_spec(spec, metadata).unwrap()
        })
        .collect();
    let start = Measurement::start();
    let updated = previous.replace_source(&playwright(), incoming).unwrap();
    start.report("单个来源刷新，变更一条定义");
    assert_eq!(previous.deferred().count(), updated.deferred().count() + 1);
    assert_eq!(
        updated.get("browser_resize").unwrap().metadata().exposure,
        ToolExposure::Hidden
    );
    assert_eq!(direct_bytes(&previous), direct_bytes(&updated));
    for old in previous.iter() {
        let name = old.spec().name.as_str();
        assert_eq!(
            ptr::eq(old, updated.get(name).unwrap()),
            name != "browser_resize"
        );
    }
}
