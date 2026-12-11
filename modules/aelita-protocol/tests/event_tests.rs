#![allow(clippy::unwrap_used, clippy::panic)]

use aelita_protocol::anthropic::types::content::{
    AssistantRole, Citation, CitationCharLocation, ContentBlock, MessageObjectType, RefusalType,
    ServerToolName, ToolCaller, WebSearchResultType, WebSearchToolResultContent,
};
use aelita_protocol::anthropic::types::error::ErrorType;
use aelita_protocol::anthropic::types::event::{
    CitationsDelta, ContentBlockDelta, StopReason, StreamEvent,
};
use aelita_protocol::anthropic::types::usage::{ServiceTier, UsageIteration};

fn parse_sse_events(raw_sse: &str) -> Vec<StreamEvent> {
    raw_sse
        .lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .map(|data| serde_json::from_str::<StreamEvent>(data.trim()).unwrap())
        .collect()
}

#[test]
fn real_anthropic_basic_sse_stream_field_by_field() {
    let raw_sse = r#"event: message_start
data: {"type":"message_start","message":{"id":"msg_4QpJur2dWWDjF6C758FbBw5vm12BaVipnK","type":"message","role":"assistant","content":[],"model":"claude-opus-4-8","stop_reason":null,"stop_sequence":null,"usage":{"input_tokens":11,"output_tokens":1}}}

event: content_block_start
data: {"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}

event: ping
data: {"type": "ping"}

event: content_block_delta
data: {"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Hello"}}

event: content_block_delta
data: {"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":" there"}}

event: content_block_delta
data: {"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"!"}}

event: content_block_stop
data: {"type":"content_block_stop","index":0}

event: message_delta
data: {"type":"message_delta","delta":{"stop_reason":"end_turn","stop_sequence":null},"usage":{"output_tokens":6}}

event: message_stop
data: {"type":"message_stop"}
"#;

    let events = parse_sse_events(raw_sse);
    assert_eq!(events.len(), 9);

    match &events[0] {
        StreamEvent::MessageStart(start) => {
            assert_eq!(start.message.id, "msg_4QpJur2dWWDjF6C758FbBw5vm12BaVipnK");
            assert_eq!(start.message.ty, MessageObjectType::Message);
            assert_eq!(start.message.role, AssistantRole::Assistant);
            assert!(start.message.content.is_empty());
            assert_eq!(start.message.model, "claude-opus-4-8");
            assert_eq!(start.message.stop_reason, None);
            assert_eq!(start.message.stop_sequence, None);
            assert_eq!(start.message.usage.input_tokens, 11);
            assert_eq!(start.message.usage.output_tokens, 1);
        }
        other => panic!("expected MessageStart, got {other:?}"),
    }

    match &events[1] {
        StreamEvent::ContentBlockStart(ev) => {
            assert_eq!(ev.index, 0);
            match &ev.content_block {
                ContentBlock::Text(text) => {
                    assert_eq!(text.text, "");
                    assert_eq!(text.citations, None);
                }
                other => panic!("expected Text block, got {other:?}"),
            }
        }
        other => panic!("expected ContentBlockStart, got {other:?}"),
    }

    assert!(matches!(events[2], StreamEvent::Ping));

    let mut assembled = String::new();
    for (idx, expected) in [(3, "Hello"), (4, " there"), (5, "!")] {
        match &events[idx] {
            StreamEvent::ContentBlockDelta(ev) => {
                assert_eq!(ev.index, 0);
                match &ev.delta {
                    ContentBlockDelta::TextDelta(td) => {
                        assert_eq!(td.text, expected);
                        assembled.push_str(&td.text);
                    }
                    other => panic!("expected TextDelta, got {other:?}"),
                }
            }
            other => panic!("expected ContentBlockDelta, got {other:?}"),
        }
    }
    assert_eq!(assembled, "Hello there!");

    match &events[6] {
        StreamEvent::ContentBlockStop(stop) => assert_eq!(stop.index, 0),
        other => panic!("expected ContentBlockStop, got {other:?}"),
    }

    match &events[7] {
        StreamEvent::MessageDelta(md) => {
            assert_eq!(md.delta.stop_reason, Some(StopReason::EndTurn));
            assert_eq!(md.delta.stop_sequence, None);
            assert_eq!(md.delta.container, None);
            assert_eq!(md.delta.stop_details, None);
            assert_eq!(md.usage.output_tokens, 6);
            assert_eq!(md.usage.input_tokens, None);
        }
        other => panic!("expected MessageDelta, got {other:?}"),
    }

    assert!(matches!(events[8], StreamEvent::MessageStop));
}

#[test]
fn real_anthropic_tool_use_sse_stream_field_by_field() {
    let raw_sse = r#"event: message_start
data: {"type":"message_start","message":{"id":"msg_019Q1hrJbZG26Fb9BQhrkHEr","type":"message","role":"assistant","model":"claude-opus-4-8","content":[],"stop_reason":null,"stop_sequence":null,"usage":{"input_tokens":377,"cache_creation_input_tokens":0,"cache_read_input_tokens":0,"output_tokens":1,"service_tier":"standard"}}}

event: content_block_start
data: {"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}

event: ping
data: {"type": "ping"}

event: content_block_delta
data: {"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"I"}}

event: content_block_delta
data: {"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"'ll check the current weather in Paris for you."}}

event: content_block_stop
data: {"type":"content_block_stop","index":0}

event: content_block_start
data: {"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":"toolu_01NRLabsLyVHZPKxbKvkfSMn","name":"get_weather","input":{}}}

event: content_block_delta
data: {"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":""}}

event: content_block_delta
data: {"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"{\"locati"}}

event: content_block_delta
data: {"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"on\": \"P"}}

event: content_block_delta
data: {"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"ar"}}

event: content_block_delta
data: {"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"is\"}"}}

event: content_block_stop
data: {"type":"content_block_stop","index":1}

event: message_delta
data: {"type":"message_delta","delta":{"stop_reason":"tool_use","stop_sequence":null},"usage":{"output_tokens":65}}

event: message_stop
data: {"type":"message_stop"}
"#;

    let events = parse_sse_events(raw_sse);
    assert_eq!(events.len(), 15);

    match &events[0] {
        StreamEvent::MessageStart(ev) => {
            assert_eq!(ev.message.id, "msg_019Q1hrJbZG26Fb9BQhrkHEr");
            assert_eq!(ev.message.usage.input_tokens, 377);
            assert_eq!(ev.message.usage.cache_creation_input_tokens, Some(0));
            assert_eq!(ev.message.usage.cache_read_input_tokens, Some(0));
            assert_eq!(ev.message.usage.output_tokens, 1);
            assert_eq!(ev.message.usage.service_tier, Some(ServiceTier::Standard));
        }
        other => panic!("expected MessageStart, got {other:?}"),
    }

    match &events[6] {
        StreamEvent::ContentBlockStart(ev) => {
            assert_eq!(ev.index, 1);
            match &ev.content_block {
                ContentBlock::ToolUse(tu) => {
                    assert_eq!(tu.id, "toolu_01NRLabsLyVHZPKxbKvkfSMn");
                    assert_eq!(tu.name, "get_weather");
                    assert!(tu.input.is_empty());
                    assert_eq!(tu.caller, None);
                    assert_eq!(tu.toolset_name, None);
                }
                other => panic!("expected ToolUse, got {other:?}"),
            }
        }
        other => panic!("expected ContentBlockStart, got {other:?}"),
    }

    let mut partial_json = String::new();
    for ev in &events[7..=11] {
        match ev {
            StreamEvent::ContentBlockDelta(delta_ev) => {
                assert_eq!(delta_ev.index, 1);
                match &delta_ev.delta {
                    ContentBlockDelta::InputJsonDelta(jd) => {
                        partial_json.push_str(&jd.partial_json)
                    }
                    other => panic!("expected InputJsonDelta, got {other:?}"),
                }
            }
            other => panic!("expected ContentBlockDelta, got {other:?}"),
        }
    }
    assert_eq!(partial_json, r#"{"location": "Paris"}"#);

    match &events[13] {
        StreamEvent::MessageDelta(md) => {
            assert_eq!(md.delta.stop_reason, Some(StopReason::ToolUse));
            assert_eq!(md.usage.output_tokens, 65);
        }
        other => panic!("expected MessageDelta, got {other:?}"),
    }
}

#[test]
fn real_anthropic_thinking_refusal_and_web_search_sse_streams() {
    let refusal_sse = r#"event: message_start
data: {"type":"message_start","message":{"model":"claude-fable-5","id":"msg_fixture_a_0001","type":"message","role":"assistant","content":[],"stop_reason":null,"stop_sequence":null,"stop_details":null,"usage":{"input_tokens":28,"cache_creation_input_tokens":0,"cache_read_input_tokens":0,"cache_creation":{"ephemeral_5m_input_tokens":0,"ephemeral_1h_input_tokens":0},"output_tokens":5,"service_tier":"standard","inference_geo":"global"}}}

event: content_block_start
data: {"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":"","signature":""}}

event: content_block_delta
data: {"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"Simple educational question"}}

event: content_block_delta
data: {"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"c3ludGhldGljLXNpZ25hdHVyZS1maXh0dXJlLWEtbm90LWEtcmVhbC1zaWduYXR1cmU="}}

event: content_block_stop
data: {"type":"content_block_stop","index":0}

event: content_block_start
data: {"type":"content_block_start","index":1,"content_block":{"type":"server_tool_use","id":"srvtoolu_fixture_a_0001","name":"web_search","input":{}}}

event: content_block_start
data: {"type":"content_block_start","index":2,"content_block":{"type":"web_search_tool_result","tool_use_id":"srvtoolu_fixture_a_0001","content":[{"type":"web_search_result","title":"How to Watch a Solar Eclipse Safely | Example Observatory","url":"https://www.example.com/eclipse-viewing-safety","encrypted_content":"enc_1","page_age":"April 30, 2026"},{"type":"web_search_result","title":"Upcoming Solar Eclipses in 2026 | Example Astronomy News","url":"https://www.example.com/eclipses-2026","encrypted_content":"enc_2","page_age":"1 week ago"}],"caller":{"type":"direct"}}}

event: message_delta
data: {"type":"message_delta","delta":{"stop_reason":"refusal","stop_sequence":null,"stop_details":{"type":"refusal","category":null,"explanation":null,"fallback_credit_token":"tok_synthetic_fixture_a","fallback_has_prefill_claim":true}},"usage":{"input_tokens":28,"cache_creation_input_tokens":0,"cache_read_input_tokens":0,"output_tokens":106,"output_tokens_details":{"thinking_tokens":67},"iterations":[{"input_tokens":28,"output_tokens":106,"cache_read_input_tokens":0,"cache_creation_input_tokens":0,"cache_creation":{"ephemeral_5m_input_tokens":0,"ephemeral_1h_input_tokens":0},"type":"message"}]}}

event: message_stop
data: {"type":"message_stop"}
"#;

    let events = parse_sse_events(refusal_sse);
    assert_eq!(events.len(), 9);

    match &events[0] {
        StreamEvent::MessageStart(ev) => {
            assert_eq!(ev.message.model, "claude-fable-5");
            assert_eq!(ev.message.id, "msg_fixture_a_0001");
            assert_eq!(ev.message.usage.inference_geo.as_deref(), Some("global"));
            let cc = ev.message.usage.cache_creation.as_ref().unwrap();
            assert_eq!(cc.ephemeral_5m_input_tokens, 0);
            assert_eq!(cc.ephemeral_1h_input_tokens, 0);
        }
        other => panic!("expected MessageStart, got {other:?}"),
    }

    match &events[1] {
        StreamEvent::ContentBlockStart(ev) => match &ev.content_block {
            ContentBlock::Thinking(tb) => {
                assert_eq!(tb.thinking, "");
                assert_eq!(tb.signature.as_deref(), Some(""));
            }
            other => panic!("expected Thinking, got {other:?}"),
        },
        other => panic!("expected ContentBlockStart, got {other:?}"),
    }

    match &events[2] {
        StreamEvent::ContentBlockDelta(ev) => match &ev.delta {
            ContentBlockDelta::ThinkingDelta(td) => {
                assert_eq!(td.thinking, "Simple educational question");
            }
            other => panic!("expected ThinkingDelta, got {other:?}"),
        },
        other => panic!("expected ContentBlockDelta, got {other:?}"),
    }

    match &events[3] {
        StreamEvent::ContentBlockDelta(ev) => match &ev.delta {
            ContentBlockDelta::SignatureDelta(sd) => {
                assert_eq!(
                    sd.signature,
                    "c3ludGhldGljLXNpZ25hdHVyZS1maXh0dXJlLWEtbm90LWEtcmVhbC1zaWduYXR1cmU="
                );
            }
            other => panic!("expected SignatureDelta, got {other:?}"),
        },
        other => panic!("expected ContentBlockDelta, got {other:?}"),
    }

    match &events[5] {
        StreamEvent::ContentBlockStart(ev) => match &ev.content_block {
            ContentBlock::ServerToolUse(stu) => {
                assert_eq!(stu.id, "srvtoolu_fixture_a_0001");
                assert_eq!(stu.name, ServerToolName::WebSearch);
                assert!(stu.input.is_empty());
            }
            other => panic!("expected ServerToolUse, got {other:?}"),
        },
        other => panic!("expected ContentBlockStart, got {other:?}"),
    }

    match &events[6] {
        StreamEvent::ContentBlockStart(ev) => match &ev.content_block {
            ContentBlock::WebSearchToolResult(ws) => {
                assert_eq!(ws.tool_use_id, "srvtoolu_fixture_a_0001");
                assert_eq!(ws.caller, Some(ToolCaller::Direct));
                match &ws.content {
                    WebSearchToolResultContent::Results(results) => {
                        assert_eq!(results.len(), 2);
                        assert_eq!(results[0].ty, WebSearchResultType::WebSearchResult);
                        assert_eq!(
                            results[0].title,
                            "How to Watch a Solar Eclipse Safely | Example Observatory"
                        );
                        assert_eq!(
                            results[0].url,
                            "https://www.example.com/eclipse-viewing-safety"
                        );
                        assert_eq!(results[0].encrypted_content, "enc_1");
                        assert_eq!(results[0].page_age.as_deref(), Some("April 30, 2026"));
                        assert_eq!(results[1].page_age.as_deref(), Some("1 week ago"));
                    }
                    other => panic!("expected Results, got {other:?}"),
                }
            }
            other => panic!("expected WebSearchToolResult, got {other:?}"),
        },
        other => panic!("expected ContentBlockStart, got {other:?}"),
    }

    match &events[7] {
        StreamEvent::MessageDelta(md) => {
            assert_eq!(md.delta.stop_reason, Some(StopReason::Refusal));
            let details = md.delta.stop_details.as_ref().unwrap();
            assert_eq!(details.ty, RefusalType::Refusal);
            assert_eq!(details.category, None);
            assert_eq!(details.explanation, None);
            assert_eq!(
                details.fallback_credit_token.as_deref(),
                Some("tok_synthetic_fixture_a")
            );
            assert_eq!(details.fallback_has_prefill_claim, Some(true));
            assert_eq!(md.usage.input_tokens, Some(28));
            assert_eq!(md.usage.output_tokens, 106);
            assert_eq!(
                md.usage
                    .output_tokens_details
                    .as_ref()
                    .unwrap()
                    .thinking_tokens,
                67
            );
            let iterations = md.usage.iterations.as_ref().unwrap();
            assert_eq!(iterations.len(), 1);
            match &iterations[0] {
                UsageIteration::Message {
                    input_tokens,
                    output_tokens,
                    cache_read_input_tokens,
                    cache_creation_input_tokens,
                    cache_creation,
                    model,
                } => {
                    assert_eq!(*input_tokens, 28);
                    assert_eq!(*output_tokens, 106);
                    assert_eq!(*cache_read_input_tokens, 0);
                    assert_eq!(*cache_creation_input_tokens, 0);
                    assert_eq!(
                        cache_creation.as_ref().unwrap().ephemeral_5m_input_tokens,
                        0
                    );
                    assert_eq!(model, &None);
                }
                other => panic!("expected Message iteration, got {other:?}"),
            }
        }
        other => panic!("expected MessageDelta, got {other:?}"),
    }
}

#[test]
fn real_anthropic_sse_error_event_deserializes_nested_error_object() {
    let raw = r#"{"type":"error","error":{"type":"overloaded_error","message":"Overloaded"},"request_id":"req_011CVLotQepAqEAyhJpvkpZN"}"#;
    let event: StreamEvent = serde_json::from_str(raw).unwrap();

    match event {
        StreamEvent::Error(ev) => {
            assert_eq!(ev.error.error_type, ErrorType::OverloadedError);
            assert_eq!(ev.error.message, "Overloaded");
            assert_eq!(ev.error.details, None);
            assert_eq!(
                ev.request_id.as_deref(),
                Some("req_011CVLotQepAqEAyhJpvkpZN")
            );
        }
        other => panic!("expected StreamEvent::Error, got {other:?}"),
    }
}

#[test]
fn anthropic_citations_and_compaction_deltas_and_unknown_variants() {
    let cit_raw = r#"{"type":"content_block_delta","index":0,"delta":{"type":"citations_delta","citation":{"type":"char_location","cited_text":"solar eclipse","document_index":0,"document_title":"Astronomy","start_char_index":10,"end_char_index":23,"file_id":"file_01"}}}"#;
    let cit_ev: StreamEvent = serde_json::from_str(cit_raw).unwrap();
    match cit_ev {
        StreamEvent::ContentBlockDelta(ev) => {
            assert_eq!(ev.index, 0);
            assert_eq!(
                ev.delta,
                ContentBlockDelta::CitationsDelta(CitationsDelta {
                    citation: Citation::CharLocation(CitationCharLocation {
                        cited_text: "solar eclipse".to_owned(),
                        document_index: 0,
                        document_title: Some("Astronomy".to_owned()),
                        end_char_index: 23,
                        file_id: Some("file_01".to_owned()),
                        start_char_index: 10,
                    }),
                })
            );
        }
        other => panic!("expected CitationsDelta, got {other:?}"),
    }

    let compact_raw = r#"{"type":"content_block_delta","index":1,"delta":{"type":"compaction_delta","content":"Summary text","encrypted_content":"enc_abc"}}"#;
    let compact_ev: StreamEvent = serde_json::from_str(compact_raw).unwrap();
    match compact_ev {
        StreamEvent::ContentBlockDelta(ev) => match ev.delta {
            ContentBlockDelta::CompactionDelta(cd) => {
                assert_eq!(cd.content.as_deref(), Some("Summary text"));
                assert_eq!(cd.encrypted_content.as_deref(), Some("enc_abc"));
            }
            other => panic!("expected CompactionDelta, got {other:?}"),
        },
        other => panic!("expected ContentBlockDelta, got {other:?}"),
    }

    let unknown_stop: StopReason = serde_json::from_str(r#""future_stop_reason""#).unwrap();
    assert_eq!(
        unknown_stop,
        StopReason::Unknown("future_stop_reason".to_owned())
    );
    assert_eq!(
        serde_json::from_str::<StopReason>(r#""compaction""#).unwrap(),
        StopReason::Compaction
    );
    assert_eq!(
        serde_json::from_str::<StopReason>(r#""tool_use""#).unwrap(),
        StopReason::ToolUse
    );

    let unknown_ev: StreamEvent =
        serde_json::from_str(r#"{"type":"future_top_level_event","x":1}"#).unwrap();
    assert!(matches!(unknown_ev, StreamEvent::Unknown));
}
