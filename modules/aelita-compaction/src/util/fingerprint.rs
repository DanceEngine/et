//! 按上下文的完整序列化内容校验后台压缩前缀，避免手写字段表漏掉新增载荷。

use aelita_types::context::ConversationItem;

pub fn fingerprint_items(items: &[ConversationItem]) -> Result<blake3::Hash, serde_json::Error> {
    let mut hasher = blake3::Hasher::new();
    serde_json::to_writer(&mut hasher, items)?;
    Ok(hasher.finalize())
}
