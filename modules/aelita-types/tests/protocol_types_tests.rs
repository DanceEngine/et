#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::Arc;

use aelita_types::context::CompactionOrigin;
use aelita_types::id::{EndpointUrl, ModelId};
use aelita_types::protocol::ApiProtocol;

#[test]
fn compaction_origin_matches_same_protocol_and_endpoint_only() {
    let ep_a = EndpointUrl::try_new(Arc::<str>::from("https://api.openai.com/v1")).unwrap();
    let ep_b = EndpointUrl::try_new(Arc::<str>::from("https://proxy.example.com/v1")).unwrap();
    let origin = CompactionOrigin::new(
        ApiProtocol::OpenAiResponses,
        ep_a.clone(),
        ModelId::try_new(Arc::<str>::from("gpt-5.4")).unwrap(),
    );

    assert!(origin.matches_endpoint(ApiProtocol::OpenAiResponses, &ep_a));
    assert!(!origin.matches_endpoint(ApiProtocol::AnthropicMessages, &ep_a));
    assert!(!origin.matches_endpoint(ApiProtocol::OpenAiResponses, &ep_b));
}
