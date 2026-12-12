//! 在同一条真实对话中增删延迟工具。这里只按名称查询，命中后直接调用唯一的业务函数。

use std::fs;
use std::sync::Arc;

use aelita_sampler::{RequestConfig, StopReason};
use aelita_tools::{ToolContract, ToolDescriptor, ToolExposure, ToolRegistry, ToolSource};
use aelita_types::id::{Namespace, ToolName};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Map, Value, json};

use super::{append_result, chat_tools, check_final, only_call, send, start_dialogue};
use crate::libraries::{builtin, path, rust};

struct Search;
struct Use;

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct SearchInput {
    /// 要精确查找的工具名称。
    name: String,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct UseInput {
    /// 本次搜索命中的规范名。
    name: String,
    /// 按目标工具的参数定义填写的 JSON 对象。
    arguments: Map<String, Value>,
}

impl ToolContract for Search {
    type Input = SearchInput;
    type Output = Vec<Value>;
}

impl ToolContract for Use {
    type Input = UseInput;
    type Output = usize;
}

fn fixed_entries() -> Arc<ToolRegistry> {
    let search = ToolDescriptor::from_contract::<Search>(
        ToolName::try_new(Arc::from("tool_search")).unwrap(),
        Some(Arc::from(
            "按名称查询当前可用的延迟工具，返回匹配的定义列表。",
        )),
        builtin("catalog", "lookup", "查找工具"),
    )
    .unwrap();
    let use_tool = ToolDescriptor::from_contract::<Use>(
        ToolName::try_new(Arc::from("use_tool")).unwrap(),
        Some(Arc::from(
            "使用已发现的工具。把目标工具的参数完整放入 arguments。",
        )),
        builtin("catalog", "use", "使用工具"),
    )
    .unwrap();
    ToolRegistry::build([search, use_tool]).unwrap()
}

async fn lookup(
    request: &RequestConfig<'_>,
    registry: &ToolRegistry,
    history: &mut Vec<Value>,
    hits: usize,
) {
    let item = send(request, registry, history, StopReason::ToolUse).await;
    let call = only_call(&item, "tool_search");
    let input = <Search as ToolContract>::Input::deserialize(call.input.as_value()).unwrap();
    assert_eq!(input.name, "rust_lines");
    let result: <Search as ToolContract>::Output = registry
        .get(&input.name)
        .filter(|tool| tool.metadata().exposure == ToolExposure::Deferred)
        .into_iter()
        .map(|tool| serde_json::to_value(tool.spec()).unwrap())
        .collect();
    assert_eq!(result.len(), hits);
    append_result(
        history,
        &item,
        call,
        serde_json::to_string(&result).unwrap(),
    );
}

async fn count_lines(
    request: &RequestConfig<'_>,
    registry: &ToolRegistry,
    history: &mut Vec<Value>,
    file: rust::SourceFile,
) {
    let item = send(request, registry, history, StopReason::ToolUse).await;
    let call = only_call(&item, "use_tool");
    let input = <Use as ToolContract>::Input::deserialize(call.input.as_value()).unwrap();
    assert_eq!(input.name, "rust_lines");
    let selected = registry.get(&input.name).unwrap();
    assert_eq!(selected.metadata().exposure, ToolExposure::Deferred);
    let args: <rust::SourceLines as ToolContract>::Input =
        serde_json::from_value(Value::Object(input.arguments)).unwrap();
    assert_eq!(args.path, file);
    let source = match file {
        rust::SourceFile::Library => "src/lib.rs",
        rust::SourceFile::Registry => "src/registry.rs",
    };
    let expected = fs::read_to_string(path(source)).unwrap().lines().count();
    let result: <Use as ToolContract>::Output = rust::count(args).unwrap();
    println!("{source} 本地函数返回 {result}，独立核对值 {expected}");
    assert_eq!(result, expected);
    append_result(history, &item, call, result.to_string());
    check_final(request, registry, history, expected).await;
}

pub(super) async fn verify(request: &RequestConfig<'_>) {
    let initial = fixed_entries();
    let prefix = serde_json::to_vec(&chat_tools(&initial)).unwrap();
    let mut history = start_dialogue(
        "请用 tool_search 精确查询 rust_lines，告诉我匹配的工具数量。只查询，不调用目标工具。",
    );
    lookup(request, &initial, &mut history, 0).await;
    check_final(request, &initial, &mut history, 0).await;

    let source = ToolSource::Dynamic(Namespace::try_new(Arc::from("rust")).unwrap());
    let mut metadata = builtin("rust", "lines", "源码 行数");
    metadata.source = source.clone();
    metadata.exposure = ToolExposure::Deferred;
    let connected = initial
        .replace_source(&source, [rust::with_metadata(metadata)])
        .unwrap();
    assert_eq!(serde_json::to_vec(&chat_tools(&connected)).unwrap(), prefix);
    history.push(json!({
        "role": "user",
        "content": "工具目录刚刚更新，请重新用 tool_search 查询 rust_lines 的定义，再通过 use_tool 统计 src/lib.rs 的总行数。"
    }));
    lookup(request, &connected, &mut history, 1).await;
    count_lines(request, &connected, &mut history, rust::SourceFile::Library).await;

    history.push(json!({
        "role": "user",
        "content": "沿用刚才发现的工具，直接通过 use_tool 统计 src/registry.rs 的总行数。"
    }));
    count_lines(
        request,
        &connected,
        &mut history,
        rust::SourceFile::Registry,
    )
    .await;

    let removed = connected.replace_source(&source, []).unwrap();
    assert_eq!(serde_json::to_vec(&chat_tools(&removed)).unwrap(), prefix);
    history.push(json!({
        "role": "user",
        "content": "目录又更新了，请通过 tool_search 重新精确查询 rust_lines，告诉我当前匹配的工具数量。只查询，不调用目标工具。"
    }));
    lookup(request, &removed, &mut history, 0).await;
    check_final(request, &removed, &mut history, 0).await;
}
