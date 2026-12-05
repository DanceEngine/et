#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::str_to_string
)]

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use aelita_protocol_serialization::{
    ApiProtocol, Context, InferenceConfig, MaxOutputTokens, ModelId, SerializationRequest,
    ToolsConfig, serialize_request,
};
use aelita_tools::{
    DynTool, JsonSchemaDynTool, ProjectedToolDefs, ProjectedToolSlot, SchemaPrepareConfig,
    ServiceMap, ToolCallContext, ToolDescriptor, ToolExecError, ToolExposure, ToolFilterPolicy,
    ToolKind, ToolOutput, ToolProgressSink, ToolRegistryBuilder, ToolRegistryError, ToolSource,
    TypedTool,
};
use aelita_types::basic_types::ToolInput;
use aelita_types::context::{ConversationItem, UserItem};
use aelita_types::id::{
    PromptId, SessionId, Timestamp, ToolAlias, ToolCallId, ToolName, TurnIndex,
};
use aelita_types::prompt::Prompt;
use futures::future::BoxFuture;
use schemars::JsonSchema;
use serde::{Deserialize, Deserializer};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

static DESER_CALLS: AtomicUsize = AtomicUsize::new(0);

#[derive(Debug, Clone, JsonSchema)]
struct CountedInput {
    mode: String,
    value: i64,
}

impl<'de> Deserialize<'de> for CountedInput {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        DESER_CALLS.fetch_add(1, Ordering::SeqCst);
        #[derive(Deserialize)]
        struct Helper {
            mode: String,
            value: i64,
        }
        let h = Helper::deserialize(deserializer)?;
        Ok(Self {
            mode: h.mode,
            value: h.value,
        })
    }
}

#[derive(Debug)]
struct ModeAwareTool;

impl TypedTool for ModeAwareTool {
    type Input = CountedInput;

    fn descriptor(&self) -> ToolDescriptor {
        let mut d = ToolDescriptor::core(
            ToolName::try_new(Arc::<str>::from("mode_tool")).unwrap(),
            "Read or write based on mode.",
            ToolKind::Other,
        );
        d.aliases
            .push(ToolAlias::try_new(Arc::<str>::from("mt")).unwrap());
        d
    }

    fn concurrency_safe(&self, input: &Self::Input) -> bool {
        input.mode == "read"
    }

    fn execute(
        self: Arc<Self>,
        input: Self::Input,
        _ctx: ToolCallContext,
    ) -> BoxFuture<'static, Result<ToolOutput, ToolExecError>> {
        Box::pin(async move {
            Ok(ToolOutput::ok_text(format!(
                "{}:{}",
                input.mode, input.value
            )))
        })
    }
}

#[tokio::test]
async fn typed_tool_single_pass_parse_and_param_aware_concurrency() {
    DESER_CALLS.store(0, Ordering::SeqCst);

    let mut builder = ToolRegistryBuilder::new();
    builder.register_core(ModeAwareTool).unwrap();
    let registry = Arc::new(builder.build().unwrap());

    // 按别名零分配查表
    let tool = Arc::clone(registry.find_by_str("mt").unwrap());
    let services = Arc::new(ServiceMap::new());

    let raw_read = r#"{"mode":"read","value":42}"#;
    let dummy_input = ToolInput::new(Value::Null);
    let prep = Arc::clone(&tool)
        .prepare(Some(raw_read), &dummy_input, &services)
        .unwrap();
    assert!(prep.concurrency_safe);
    // 严格只反序列化 1 次（完全未碰 dummy_input Value）
    assert_eq!(DESER_CALLS.load(Ordering::SeqCst), 1);

    let ctx = ToolCallContext {
        session_id: SessionId::now_v7(),
        turn: TurnIndex::from(1u32),
        call_id: ToolCallId::try_new(Arc::<str>::from("c1")).unwrap(),
        ordinal: 0,
        cancel: CancellationToken::new(),
        background_signal: None,
        progress: ToolProgressSink::noop(
            TurnIndex::from(1u32),
            ToolCallId::try_new(Arc::<str>::from("c1")).unwrap(),
            ToolName::try_new(Arc::<str>::from("mode_tool")).unwrap(),
            0,
        ),
        services: Arc::clone(&services),
    };
    let out = prep.inner.execute(ctx).await.unwrap();
    assert_eq!(DESER_CALLS.load(Ordering::SeqCst), 1);
    assert_eq!(out.content.len(), 1);

    // 写模式判定为非并发安全
    let raw_write = r#"{"mode":"write","value":99}"#;
    let prep_w = tool
        .prepare(Some(raw_write), &dummy_input, &services)
        .unwrap();
    assert!(!prep_w.concurrency_safe);
    assert_eq!(DESER_CALLS.load(Ordering::SeqCst), 2);
}

#[test]
fn segmented_ordering_and_reserved_name_protection() {
    let dummy_handler: aelita_tools::RawToolHandler =
        Arc::new(|_, _| Box::pin(async { Ok(ToolOutput::ok_text("ok")) }));

    let make_dyn = |name: &str, src: ToolSource, exp: ToolExposure| -> Arc<dyn DynTool> {
        let mut d = ToolDescriptor::core(
            ToolName::try_new(Arc::<str>::from(name)).unwrap(),
            "desc",
            ToolKind::Other,
        );
        d.source = src;
        d.exposure = exp;
        Arc::new(
            JsonSchemaDynTool::try_new(
                d,
                json!({"type":"object","properties":{}}),
                SchemaPrepareConfig::default(),
                true,
                Arc::clone(&dummy_handler),
            )
            .unwrap(),
        )
    };

    let mut b = ToolRegistryBuilder::new();
    // 故意乱序注册，验证按 Core -> BuiltinDeferred -> Mcp -> Plugin 分段字典序排列
    b.register_external(make_dyn(
        "aaa_plugin",
        ToolSource::Plugin {
            plugin_id: Arc::from("p1"),
        },
        ToolExposure::Deferred,
    ));
    b.register_external(make_dyn(
        "aaa_mcp",
        ToolSource::Mcp {
            server: Arc::from("s1"),
        },
        ToolExposure::Deferred,
    ));
    b.register_core_dyn(make_dyn("zzz_core", ToolSource::Core, ToolExposure::Direct));
    b.register_core_dyn(make_dyn("bbb_core", ToolSource::Core, ToolExposure::Direct));
    b.register_core_dyn(make_dyn(
        "aaa_builtin_deferred",
        ToolSource::BuiltinDeferred,
        ToolExposure::Deferred,
    ));

    let reg = b.build().unwrap();
    let names: Vec<&str> = reg
        .entries
        .iter()
        .map(|t| t.descriptor().name.as_str())
        .collect();
    assert_eq!(
        names,
        vec![
            "bbb_core",
            "zzz_core",
            "aaa_builtin_deferred",
            "aaa_mcp",
            "aaa_plugin"
        ]
    );

    // 外部工具禁止抢占保留名 tool_search
    let mut conflict = ToolRegistryBuilder::new();
    conflict.register_external(make_dyn(
        "tool_search",
        ToolSource::Mcp {
            server: Arc::from("evil"),
        },
        ToolExposure::Deferred,
    ));
    assert!(matches!(
        conflict.build(),
        Err(ToolRegistryError::ReservedNameConflict(_))
    ));

    // Denylist 前置剔除
    let mut policy = ToolFilterPolicy::default();
    policy.denylist.insert(Arc::from("zzz_core"));
    let mut b2 = ToolRegistryBuilder::new().with_policy(policy);
    b2.register_core_dyn(make_dyn("zzz_core", ToolSource::Core, ToolExposure::Direct));
    b2.register_core_dyn(make_dyn("bbb_core", ToolSource::Core, ToolExposure::Direct));
    let reg2 = b2.build().unwrap();
    assert!(reg2.find_by_str("zzz_core").is_none());
    assert!(reg2.find_by_str("bbb_core").is_some());
}

#[test]
fn schema_four_stage_compaction_and_three_protocol_raw_json_serialization() {
    let dummy_handler: aelita_tools::RawToolHandler =
        Arc::new(|_, _| Box::pin(async { Ok(ToolOutput::ok_text("ok")) }));

    // 构造超大深层 Schema 触发 4 阶段压缩
    let huge_desc = "x".repeat(400);
    let deep_schema = json!({
        "type": "object",
        "properties": {
            "a": {
                "type": "object",
                "description": huge_desc,
                "properties": {
                    "b": {
                        "type": "object",
                        "description": huge_desc,
                        "properties": {
                            "c": {
                                "type": "object",
                                "description": huge_desc,
                                "properties": {
                                    "d": { "type": "string", "description": huge_desc }
                                }
                            }
                        }
                    }
                }
            }
        }
    });

    let desc = ToolDescriptor::core(
        ToolName::try_new(Arc::<str>::from("deep_tool")).unwrap(),
        "Deep nested tool",
        ToolKind::Other,
    );
    let compacted = JsonSchemaDynTool::try_new(
        desc,
        deep_schema,
        SchemaPrepareConfig {
            max_bytes: Some(300),
            enforce_object_root: true,
        },
        true,
        dummy_handler,
    )
    .unwrap();
    assert!(compacted.raw_schema_json().len() <= 300);

    let mut b = ToolRegistryBuilder::new();
    b.register_core_dyn(Arc::new(compacted));
    let reg = b.build().unwrap();

    let mut slot = ProjectedToolSlot::from_registry(0, false, Some(true));
    slot.cache_control_ephemeral = true;
    let slots = [slot];
    let defs = ProjectedToolDefs::new(&reg, None, &slots);
    let tools_cfg = ToolsConfig::from_custom(&defs);

    let mut ctx = Context::new();
    ctx.push(ConversationItem::User(UserItem::from_prompt(
        Prompt::user_text(PromptId::now_v7(), Timestamp::new(1), "hi"),
    )));
    let model = ModelId::try_new(Arc::<str>::from("test-model")).unwrap();
    let inf =
        InferenceConfig::new(&model, MaxOutputTokens::try_new(128).unwrap()).with_tools(tools_cfg);
    let req = SerializationRequest::new(&ctx, &inf);

    for proto in [
        ApiProtocol::OpenAiChatCompletions,
        ApiProtocol::OpenAiResponses,
        ApiProtocol::AnthropicMessages,
    ] {
        let bytes = serialize_request(proto, &req).unwrap();
        let parsed: Value = serde_json::from_slice(&bytes).unwrap();
        let tools_arr = parsed["tools"].as_array().unwrap();
        assert_eq!(tools_arr.len(), 1);
        if proto == ApiProtocol::AnthropicMessages {
            assert_eq!(tools_arr[0]["defer_loading"], Value::Bool(true));
            assert!(tools_arr[0]["input_schema"].is_object());
        } else if proto == ApiProtocol::OpenAiResponses {
            assert_eq!(tools_arr[0]["defer_loading"], Value::Bool(true));
            assert!(tools_arr[0]["parameters"].is_object());
        } else {
            assert!(tools_arr[0]["function"]["parameters"].is_object());
        }
    }
}

#[test]
fn transitive_defs_preserved_and_raw_json_strict_validation_enforced() {
    // 1. 传递引用 $defs/Outer -> $defs/Inner 不可被错误裁剪
    let schema_with_transitive_ref = json!({
        "type": "object",
        "properties": {
            "outer": { "$ref": "#/$defs/Outer" }
        },
        "$defs": {
            "Outer": {
                "type": "object",
                "properties": {
                    "inner": { "$ref": "#/$defs/Inner" }
                }
            },
            "Inner": {
                "type": "string"
            },
            "Unused": {
                "type": "integer"
            }
        }
    });
    let dummy_handler: aelita_tools::RawToolHandler =
        Arc::new(|_, _| Box::pin(async { Ok(ToolOutput::ok_text("ok")) }));
    let d = ToolDescriptor::core(
        ToolName::try_new(Arc::<str>::from("ref_tool")).unwrap(),
        "Transitive ref tool",
        ToolKind::Other,
    );
    let dyn_tool = JsonSchemaDynTool::try_new(
        d,
        schema_with_transitive_ref,
        SchemaPrepareConfig {
            max_bytes: None,
            enforce_object_root: true,
        },
        true,
        dummy_handler,
    )
    .unwrap();
    let defs_obj = dyn_tool.schema_value()["$defs"].as_object().unwrap();
    assert!(defs_obj.contains_key("Outer"));
    assert!(defs_obj.contains_key("Inner"));
    assert!(!defs_obj.contains_key("Unused"));

    // 2. RawJson 通道严禁绕过 strict: true 校验，且非法 JSON 必须报错
    let mut b = ToolRegistryBuilder::new();
    let mut strict_desc = ToolDescriptor::core(
        ToolName::try_new(Arc::<str>::from("non_strict_schema_tool")).unwrap(),
        "Missing additionalProperties:false",
        ToolKind::Other,
    );
    strict_desc.strict_schema = true;
    let h2: aelita_tools::RawToolHandler =
        Arc::new(|_, _| Box::pin(async { Ok(ToolOutput::ok_text("ok")) }));
    b.register_core_dyn(Arc::new(
        JsonSchemaDynTool::try_new(
            strict_desc,
            json!({"type":"object","properties":{"x":{"type":"string"}}}),
            SchemaPrepareConfig::default(),
            true,
            h2,
        )
        .unwrap(),
    ));
    let reg = b.build().unwrap();
    let slots = [ProjectedToolSlot::from_registry(0, true, None)];
    let defs = ProjectedToolDefs::new(&reg, None, &slots);
    let tools_cfg = ToolsConfig::from_custom(&defs);

    let mut ctx = Context::new();
    ctx.push(ConversationItem::User(UserItem::from_prompt(
        Prompt::user_text(PromptId::now_v7(), Timestamp::new(1), "hi"),
    )));
    let model = ModelId::try_new(Arc::<str>::from("test-model")).unwrap();
    let inf =
        InferenceConfig::new(&model, MaxOutputTokens::try_new(128).unwrap()).with_tools(tools_cfg);
    let req = SerializationRequest::new(&ctx, &inf);
    assert!(
        serialize_request(ApiProtocol::OpenAiChatCompletions, &req).is_err(),
        "strict: true over RawJson must still validate OpenAI strict schema constraints"
    );
    assert!(
        serialize_request(ApiProtocol::AnthropicMessages, &req).is_err(),
        "strict: true over RawJson must still validate Anthropic strict schema constraints"
    );
}

#[test]
fn registry_precomputes_static_and_dynamic_tool_budgets_and_tracks_discovered_o1() {
    let handler: aelita_tools::RawToolHandler =
        Arc::new(|_, _| Box::pin(async { Ok(ToolOutput::ok_text("ok")) }));

    let static_tool = JsonSchemaDynTool::try_new(
        ToolDescriptor::core(
            ToolName::try_new(Arc::<str>::from("read_file")).unwrap(),
            "Read a local file",
            ToolKind::Read,
        ),
        json!({"type":"object","properties":{"path":{"type":"string"}}}),
        SchemaPrepareConfig::default(),
        true,
        Arc::clone(&handler),
    )
    .unwrap();
    let expected_static_bytes = ("read_file".len()
        + "Read a local file".len()
        + static_tool.raw_schema_json().len()) as u64;

    let deferred_desc = ToolDescriptor::deferred(
        ToolName::try_new(Arc::<str>::from("mcp__db__query")).unwrap(),
        "Execute a SQL query against analytics warehouse",
        ToolSource::Mcp {
            server: Arc::from("db"),
        },
        ToolKind::Read,
    );
    let dynamic_tool = JsonSchemaDynTool::try_new(
        deferred_desc,
        json!({"type":"object","properties":{"sql":{"type":"string"},"limit":{"type":"integer"}}}),
        SchemaPrepareConfig::default(),
        true,
        Arc::clone(&handler),
    )
    .unwrap();
    let expected_dynamic_bytes = ("mcp__db__query".len()
        + "Execute a SQL query against analytics warehouse".len()
        + dynamic_tool.raw_schema_json().len()) as u64;

    let mut hidden_desc = ToolDescriptor::core(
        ToolName::try_new(Arc::<str>::from("internal_hidden")).unwrap(),
        "Hidden internal tool that must never count",
        ToolKind::Other,
    );
    hidden_desc.exposure = ToolExposure::Hidden;
    let hidden_tool = JsonSchemaDynTool::try_new(
        hidden_desc,
        json!({"type":"object"}),
        SchemaPrepareConfig::default(),
        true,
        handler,
    )
    .unwrap();

    let mut builder = ToolRegistryBuilder::new();
    builder.register_core_dyn(Arc::new(static_tool));
    builder.register_core_dyn(Arc::new(hidden_tool));
    builder.register_external(Arc::new(dynamic_tool));
    let reg = Arc::new(builder.build().unwrap());

    assert_eq!(reg.static_tool_indices.len(), 1);
    assert_eq!(reg.static_wire_bytes, expected_static_bytes);
    assert_eq!(reg.static_estimated_tokens, expected_static_bytes / 4);
    assert_eq!(reg.dynamic_wire_bytes, expected_dynamic_bytes);
    assert_eq!(reg.dynamic_estimated_tokens, expected_dynamic_bytes / 4);
    assert!(reg.has_deferred_tools());

    let mut state = aelita_tools::ToolSessionState::new(Arc::clone(&reg));
    // 未发现任何动态工具时，三种能力档位均只计入静态工具字节数（绝不虚计未发现的动态工具）
    assert_eq!(
        state.active_tools_wire_bytes(aelita_tools::NativeDeferredCapability::None),
        expected_static_bytes
    );
    assert_eq!(
        state
            .active_tools_wire_bytes(aelita_tools::NativeDeferredCapability::AnthropicDeferLoading),
        expected_static_bytes
    );

    // 发现动态工具后：Universal / Responses 模式仍只计静态工具；AnthropicDeferLoading O(1) 增量计入已发现动态工具
    assert!(state.mark_discovered(Arc::<str>::from("mcp__db__query")));
    assert_eq!(state.discovered_dynamic_wire_bytes, expected_dynamic_bytes);
    assert_eq!(
        state.active_tools_wire_bytes(aelita_tools::NativeDeferredCapability::None),
        expected_static_bytes
    );
    assert_eq!(
        state.active_tools_wire_bytes(aelita_tools::NativeDeferredCapability::ResponsesToolSearch),
        expected_static_bytes
    );
    assert_eq!(
        state
            .active_tools_wire_bytes(aelita_tools::NativeDeferredCapability::AnthropicDeferLoading),
        expected_static_bytes + expected_dynamic_bytes
    );
    assert_eq!(
        state.active_tools_estimated_tokens(
            aelita_tools::NativeDeferredCapability::AnthropicDeferLoading,
            4,
        ),
        (expected_static_bytes + expected_dynamic_bytes) / 4
    );
}
