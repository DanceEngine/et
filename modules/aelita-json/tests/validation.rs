//! 复用真实 Chat Completions 录制和官方 SDK 提取的 Schema。

use std::collections::BTreeMap;
use std::error::Error;
use std::fmt::Write;

use aelita_json::{
    JsonErrorKind, JsonText, SchemaDialect, SchemaErrorKind, ToolSchemaRef, is_valid_json,
    validate_anthropic_input_schema, validate_json, validate_map_strict_schema,
    validate_raw_json_object, validate_raw_root_object_schema, validate_raw_strict_schema,
    validate_root_object_schema, validate_value_strict_schema,
};
use aelita_protocol::anthropic::types::tools::InputSchema;
use serde_json::Value;
use serde_json::value::RawValue;

const RECORDINGS: &str =
    include_str!("../../aelita-protocol/tests/fixtures/openai_chat_recorded_cassettes.json");
const CHAT_SCHEMA: &str = include_str!(
    "../../aelita-protocol-serialization/tests/official_schemas/openai_chat_completions.schema.json"
);

fn recording<'a>(entries: &'a [Value], name: &str) -> Result<&'a Value, String> {
    entries
        .iter()
        .find(|entry| entry["name"] == name)
        .ok_or_else(|| format!("找不到录制样本 {name}"))
}

#[test]
fn recorded_arguments_require_a_complete_object() -> Result<(), Box<dyn Error>> {
    // 整份录制包含转义后的参数、流式消息和浮点数，最外层是数组。
    validate_json(RECORDINGS)?;
    assert!(is_valid_json(RECORDINGS));
    assert_eq!(
        validate_raw_json_object(RECORDINGS).map_err(|error| (error.kind, error.offset)),
        Err((JsonErrorKind::ExpectedObject, 0))
    );

    let entries: Vec<Value> = serde_json::from_str(RECORDINGS)?;
    let turn = recording(&entries, "allowed_tools_turn1_assistant_null_content")?;
    let arguments =
        turn["response"]["choices"][0]["message"]["tool_calls"][0]["function"]["arguments"]
            .as_str()
            .ok_or("录制中缺少工具参数原文")?;
    validate_raw_json_object(arguments)?;
    let value: Value = serde_json::from_str(arguments)?;
    let original = JsonText::Value {
        value: &value,
        raw: Some(arguments),
    };
    assert_eq!(
        aelita_json::to_vec(&original)?,
        serde_json::to_vec(arguments)?
    );
    let fallback = serde_json::to_vec(&serde_json::to_string(&value)?)?;
    // 在每个 UTF-8 字符边界模拟接收中断，包含多字节字符之后的截断。
    for (end, _) in arguments.char_indices() {
        let prefix = arguments.get(..end).ok_or("无效的参数切分位置")?;
        assert_eq!(
            validate_json(prefix).map_err(|error| error.offset),
            Err(end)
        );
        assert!(!is_valid_json(prefix));
        // 录制参数截断后，从完整的结构化输入写出同一个字符串字段。
        let partial = JsonText::Value {
            value: &value,
            raw: Some(prefix),
        };
        assert_eq!(aelita_json::to_vec(&partial)?, fallback);
    }
    Ok(())
}

#[test]
fn recorded_non_json_text_reports_the_first_invalid_byte() -> Result<(), Box<dyn Error>> {
    let entries: Vec<Value> = serde_json::from_str(RECORDINGS)?;
    let reply = recording(&entries, "safety_identifier_and_user")?;
    let stream = recording(&entries, "moderation_stream")?;
    // 回复从一个完整数字开始，流式混淆串从缺少数字的指数开始。
    for (field, kind) in [
        (
            &reply["response"]["choices"][0]["message"]["content"],
            JsonErrorKind::TrailingCharacters,
        ),
        (
            &stream["chunks"][3]["obfuscation"],
            JsonErrorKind::InvalidNumber,
        ),
    ] {
        let text = field.as_str().ok_or("录制字段应为文本")?;
        let syntax = validate_json(text).err().ok_or("录制文本包含无效 JSON")?;
        assert_eq!(syntax.kind, kind);
        assert_eq!(syntax.offset, 2);
        let raw = ToolSchemaRef::RawJson(text);
        assert!(serde_json::to_vec(&raw).is_err());
        assert!(aelita_json::to_vec(&raw).is_err());
        let expected = SchemaErrorKind::Json(syntax);
        for result in [
            validate_raw_root_object_schema(text),
            validate_raw_strict_schema(text, SchemaDialect::OpenAiStrict),
        ] {
            let error = result.err().ok_or("语法错误应优先于根类型错误")?;
            assert_eq!(error.kind, expected);
        }
    }
    Ok(())
}

fn check_object_schema(raw: &str, openai: bool, anthropic: bool) -> Result<(), Box<dyn Error>> {
    let value: Value = serde_json::from_str(raw)?;
    let map: BTreeMap<String, Value> = serde_json::from_str(raw)?;
    let input: InputSchema = serde_json::from_str(raw)?;
    assert_eq!(validate_anthropic_input_schema(&input).is_ok(), anthropic);
    validate_root_object_schema(&value)?;
    validate_raw_root_object_schema(raw)?;
    for (dialect, accepted) in [
        (SchemaDialect::OpenAiStrict, openai),
        (SchemaDialect::AnthropicStrict, anthropic),
    ] {
        for result in [
            validate_raw_strict_schema(raw, dialect),
            validate_value_strict_schema(&value, dialect),
            validate_map_strict_schema(&map, dialect),
        ] {
            assert_eq!(result.is_ok(), accepted, "{dialect:?} {result:?} {raw}");
        }
    }
    Ok(())
}

#[test]
fn recorded_function_schemas_distinguish_root_and_strict_checks() -> Result<(), Box<dyn Error>> {
    let entries: Vec<Value> = serde_json::from_str(RECORDINGS)?;
    let turn = recording(&entries, "allowed_tools_turn0")?;
    let parameters = &turn["request"]["tools"][2]["function"]["parameters"];
    check_object_schema(&serde_json::to_string(parameters)?, true, true)?;

    // 旧版 functions 的参数是对象，但没有关闭额外属性。
    let legacy = recording(&entries, "deprecated_functions_and_function_call")?;
    let parameters = &legacy["request"]["functions"][0]["parameters"];
    check_object_schema(&serde_json::to_string(parameters)?, false, false)
}

#[test]
fn official_schemas_cover_optional_fields_and_nested_items() -> Result<(), Box<dyn Error>> {
    // 官方文档根节点为 anyOf，能作为 JSON 对象读取，不能作为结构化输出的对象根。
    validate_raw_json_object(CHAT_SCHEMA)?;
    assert!(validate_raw_root_object_schema(CHAT_SCHEMA).is_err());
    assert!(validate_root_object_schema(&serde_json::from_str(CHAT_SCHEMA)?).is_err());

    let root: BTreeMap<&str, &RawValue> = serde_json::from_str(CHAT_SCHEMA)?;
    let definitions: BTreeMap<&str, &RawValue> = serde_json::from_str(root["$defs"].get())?;
    // ttl 可选，只满足 Anthropic 的必填约束。
    let optional = definitions["PromptCacheBreakpoint"].get();
    check_object_schema(optional, false, true)?;
    let error = validate_raw_strict_schema(optional, SchemaDialect::OpenAiStrict)
        .err()
        .ok_or("OpenAI 严格模式应拒绝可选属性")?;
    assert_eq!(error.kind, SchemaErrorKind::Required);
    assert_eq!(error.path, "/required");
    // content 的 anyOf 内含数组分支，数组元素通过独立的 $ref 描述。
    check_object_schema(
        definitions["ChatCompletionToolMessageParam"].get(),
        true,
        true,
    )?;
    // 外层对象满足两种方言，但 tools.items 是允许附加属性的对象。
    let allowed_tools = definitions["ChatCompletionAllowedTools"].get();
    check_object_schema(allowed_tools, false, false)?;
    let error = validate_raw_strict_schema(allowed_tools, SchemaDialect::OpenAiStrict)
        .err()
        .ok_or("嵌套对象允许附加属性")?;
    assert_eq!(error.path, "/properties/tools/items/additionalProperties");
    assert_eq!(
        error.kind,
        SchemaErrorKind::AdditionalProperties(SchemaDialect::OpenAiStrict)
    );
    Ok(())
}

#[test]
fn escaped_property_matches_the_recorded_required_name() -> Result<(), Box<dyn Error>> {
    let root: BTreeMap<&str, &RawValue> = serde_json::from_str(CHAT_SCHEMA)?;
    let definitions: BTreeMap<&str, &RawValue> = serde_json::from_str(root["$defs"].get())?;
    let raw = definitions["FunctionCall"].get();
    let original: Value = serde_json::from_str(raw)?;
    let name = original["required"][0].as_str().ok_or("缺少必填字段名")?;

    // 将官方定义中首次出现的属性名改用 UTF-16 转义编码，required 仍保留原文。
    let mut encoded = String::new();
    for code in name.encode_utf16() {
        write!(encoded, "\\u{code:04x}")?;
    }
    let escaped = raw.replacen(name, &encoded, 1);
    assert_ne!(escaped, raw);
    assert_eq!(serde_json::from_str::<Value>(&escaped)?, original);
    validate_raw_strict_schema(&escaped, SchemaDialect::OpenAiStrict)?;
    Ok(())
}

#[test]
fn official_definitions_agree_across_schema_inputs() -> Result<(), Box<dyn Error>> {
    // 每次只解析一个定义，同一份原文分别交给各个公开入口。
    let sources = [
        CHAT_SCHEMA,
        include_str!(
            "../../aelita-protocol-serialization/tests/official_schemas/openai_responses.schema.json"
        ),
        include_str!(
            "../../aelita-protocol-serialization/tests/official_schemas/openai_responses_compact.schema.json"
        ),
        include_str!(
            "../../aelita-protocol-serialization/tests/official_schemas/openai_responses_ws_create.schema.json"
        ),
        include_str!(
            "../../aelita-protocol-serialization/tests/official_schemas/anthropic_messages.schema.json"
        ),
        include_str!(
            "../../aelita-protocol-serialization/tests/official_schemas/anthropic_beta_messages.schema.json"
        ),
    ];
    for source in sources {
        validate_raw_json_object(source)?;
        let root: BTreeMap<&str, &RawValue> = serde_json::from_str(source)?;
        let definitions: BTreeMap<&str, &RawValue> = serde_json::from_str(root["$defs"].get())?;
        assert!(!definitions.is_empty());
        for (name, raw) in definitions {
            let value: Value = serde_json::from_str(raw.get())?;
            let map: BTreeMap<String, Value> = serde_json::from_str(raw.get())?;
            let input: InputSchema = serde_json::from_str(raw.get())?;
            validate_raw_root_object_schema(raw.get())?;
            validate_root_object_schema(&value)?;
            for dialect in [SchemaDialect::OpenAiStrict, SchemaDialect::AnthropicStrict] {
                let accepted = validate_raw_strict_schema(raw.get(), dialect).is_ok();
                assert_eq!(
                    validate_value_strict_schema(&value, dialect).is_ok(),
                    accepted,
                    "{name} {dialect:?}"
                );
                assert_eq!(
                    validate_map_strict_schema(&map, dialect).is_ok(),
                    accepted,
                    "{name} {dialect:?}"
                );
                if dialect == SchemaDialect::AnthropicStrict {
                    assert_eq!(
                        validate_anthropic_input_schema(&input).is_ok(),
                        accepted,
                        "{name}"
                    );
                }
            }
        }
    }
    Ok(())
}

mod serialization {
    use super::{
        BTreeMap, CHAT_SCHEMA, Error, JsonText, RECORDINGS, RawValue, ToolSchemaRef, Value,
        recording,
    };
    use aelita_json::{
        FastJsonSerializer, fmt_json_map, fmt_json_value, serialize_into, to_vec, to_writer,
    };
    use aelita_protocol::openai::completions::request::CreateChatCompletionRequest;
    use aelita_protocol::openai::completions::types::{
        ChatCompletionResponse, ChatCompletionStreamResponse,
    };
    use aelita_protocol::openai::responses::input::InputItem;
    use serde::{Deserialize, Serialize, Serializer};

    fn check_bytes(message: &impl Serialize, name: &Value) -> Result<(), serde_json::Error> {
        let expected = serde_json::to_vec(message)?;
        assert_eq!(to_vec(message)?, expected, "{name}");
        let mut bytes = Vec::new();
        message.serialize(&mut FastJsonSerializer::new(&mut bytes))?;
        assert_eq!(bytes, expected, "{name}");
        bytes.clear();
        to_writer(&mut bytes, message)?;
        assert_eq!(bytes, expected, "{name}");
        Ok(())
    }

    #[test]
    fn escape_blocks_preserve_utf8_and_append_boundaries() -> Result<(), Box<dyn Error>> {
        // 从录制和中文源码截取完整字符，让 32 字节的块边界落在不同字符内部。
        let mut split_utf8 = false;
        for source in [RECORDINGS, include_str!("../src/serialize.rs")] {
            for (start, _) in source.char_indices().take(128) {
                for len in [31, 32, 33, 63, 64, 65, 95, 96, 97] {
                    let Some(text) = source.get(start..start + len) else {
                        continue;
                    };
                    split_utf8 |= len > 32 && !text.is_char_boundary(32);
                    let expected = serde_json::to_vec(text)?;
                    assert_eq!(to_vec(text)?, expected);
                    let mut stream = Vec::new();
                    to_writer(&mut stream, text)?;
                    assert_eq!(stream, expected);

                    // 尾部空间从不足到刚好够用，两次写入都必须保留原始前缀。
                    for spare in [0, expected.len() - 1, expected.len()] {
                        let mut out = Vec::with_capacity(expected.len() + spare);
                        out.extend_from_slice(&expected);
                        serialize_into(text, &mut out)?;
                        let (prefix, appended) = out.split_at(expected.len());
                        assert_eq!(prefix, expected);
                        assert_eq!(appended, expected);
                        out.truncate(expected.len());
                        FastJsonSerializer::new(&mut out).collect_str(text)?;
                        let (prefix, appended) = out.split_at(expected.len());
                        assert_eq!(prefix, expected);
                        assert_eq!(appended, expected);
                    }
                }
            }
        }
        assert!(split_utf8);
        Ok(())
    }

    #[test]
    fn recorded_protocol_messages_match_serde_json() -> Result<(), Box<dyn Error>> {
        let entries: Vec<Value> = serde_json::from_str(RECORDINGS)?;
        let (mut requests, mut responses, mut chunks) = (0, 0, 0);
        for entry in entries.iter().filter(|entry| entry["status"] == 200) {
            let name = &entry["name"];
            // 协议类型会省略部分可空字段，两种序列化器使用同一个反序列化结果。
            if entry["request"].is_object() {
                let request = CreateChatCompletionRequest::deserialize(&entry["request"])?;
                check_bytes(&request, name)?;
                requests += 1;
            }
            if entry["response"].is_object() {
                let response = ChatCompletionResponse::deserialize(&entry["response"])?;
                check_bytes(&response, name)?;
                responses += 1;
            }
            for chunk in entry["chunks"].as_array().into_iter().flatten() {
                let message = ChatCompletionStreamResponse::deserialize(chunk)?;
                check_bytes(&message, name)?;
                chunks += 1;
            }
        }
        assert_eq!((requests, responses, chunks), (19, 19, 37));
        Ok(())
    }

    #[test]
    fn schema_and_argument_text_preserve_distinct_wire_types() -> Result<(), Box<dyn Error>> {
        // 同一份官方原文作为 Schema 时直接嵌入，作为字符串字段时只转义一层。
        let schema = ToolSchemaRef::RawJson(CHAT_SCHEMA);
        let value: Value = serde_json::from_str(CHAT_SCHEMA)?;
        let text = JsonText::Value {
            value: &value,
            raw: Some(CHAT_SCHEMA),
        };
        let checked = schema.validate_object()?;
        assert!(schema.validate_root_object().is_err());
        assert_eq!(serde_json::to_vec(&schema)?, CHAT_SCHEMA.as_bytes());
        assert_eq!(to_vec(&checked)?, CHAT_SCHEMA.as_bytes());
        assert_eq!(serde_json::to_value(&checked)?, value);
        let expected = serde_json::to_vec(CHAT_SCHEMA)?;
        assert_eq!(to_vec(&text)?, expected);
        assert_eq!(serde_json::to_vec(&text)?, expected);
        let mut bytes = Vec::new();
        to_writer(&mut bytes, &text)?;
        assert_eq!(bytes, expected);
        Ok(())
    }

    #[test]
    fn append_preserves_raw_schema_and_rolls_back_on_protocol_error() -> Result<(), Box<dyn Error>>
    {
        let entries: Vec<Value> = serde_json::from_str(RECORDINGS)?;
        let turn = recording(&entries, "allowed_tools_turn0")?;
        let request = &turn["request"];
        let raw: &RawValue = serde_json::from_str(CHAT_SCHEMA)?;
        let prefix = serde_json::to_vec(request)?;
        let expected = (prefix.as_slice(), raw.get().as_bytes());
        let mut bytes = to_vec(request)?;
        serialize_into(&raw, &mut bytes)?;
        assert_eq!(bytes.split_at(prefix.len()), expected);

        // Chat 的 function 定义作为 Responses 输入时类型未知，数组开头写出后首项报错。
        let items = Vec::<InputItem>::deserialize(&request["tools"])?;
        assert!(serde_json::to_vec(&items).is_err());
        assert!(serialize_into(&items, &mut bytes).is_err());
        assert_eq!(bytes.split_at(prefix.len()), expected);
        Ok(())
    }

    #[test]
    fn format_recorded_text_and_escape_it_as_a_json_string() -> Result<(), Box<dyn Error>> {
        // 录制中的长提示词、换行、非 ASCII 字符和带引号的工具参数跨越多次缓冲写入。
        let value: Value = serde_json::from_str(RECORDINGS)?;
        let mut text = String::new();
        fmt_json_value(&value, &mut text)?;
        assert_eq!(text, serde_json::to_string(&value)?);
        let arguments = JsonText::Value {
            value: &value,
            raw: None,
        };
        assert_eq!(to_vec(&arguments)?, serde_json::to_vec(&text)?);

        let schema: BTreeMap<String, Value> = serde_json::from_str(CHAT_SCHEMA)?;
        text.clear();
        fmt_json_map(&schema, &mut text)?;
        assert_eq!(text, serde_json::to_string(&schema)?);
        let arguments = JsonText::Map(&schema);
        assert_eq!(to_vec(&arguments)?, serde_json::to_vec(&text)?);
        Ok(())
    }
}
