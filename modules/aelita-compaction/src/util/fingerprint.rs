//! 基于 `blake3` 的零拷贝流式上下文前缀确定性指纹（用于后台预压缩 / Two-Pass 前缀一致性校验）。

use std::io::{self, Write};

use aelita_types::context::ConversationItem;
use blake3::Hasher;
use serde::{Deserialize, Serialize};

/// 32 字节确定性上下文前缀指纹。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct PrefixFingerprint(pub [u8; 32]);

/// 零堆分配流式哈希写入器：直接将序列化字节送入 `blake3::Hasher` 并统计写入字节数。
struct CountingBlake3Writer<'a> {
    hasher: &'a mut Hasher,
    bytes_written: u64,
}

impl Write for CountingBlake3Writer<'_> {
    #[inline]
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.hasher.update(buf);
        self.bytes_written = self.bytes_written.saturating_add(buf.len() as u64);
        Ok(buf.len())
    }

    #[inline]
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// 零堆分配计算上下文条目前缀的确定性 `blake3` 指纹。
///
/// 相同条目序列产生完全一致的指纹；条目增删、重排或内容变更均会导致指纹变化。
#[must_use]
pub fn fingerprint_items(items: &[ConversationItem]) -> PrefixFingerprint {
    let mut hasher = Hasher::new();
    hasher.update(b"aelita-compaction-prefix-v1");
    hasher.update(&(items.len() as u64).to_le_bytes());

    for item in items {
        hash_conversation_item(&mut hasher, item);
    }

    PrefixFingerprint(*hasher.finalize().as_bytes())
}

fn hash_conversation_item(hasher: &mut Hasher, item: &ConversationItem) {
    hasher.update(b"json");
    let mut writer = CountingBlake3Writer {
        hasher,
        bytes_written: 0,
    };
    let serialized = serde_json::to_writer(&mut writer, item);
    let written = writer.bytes_written;
    match serialized {
        Ok(()) => {
            // 0xFF 永不出现在合法 UTF-8 JSON 中，配合精确字节长度封帧杜绝跨条目拼接碰撞。
            hasher.update(&[0xFF]);
            hasher.update(&written.to_le_bytes());
        }
        Err(err) => {
            tracing::warn!(
                error = %err,
                "failed to serialize conversation item for prefix fingerprint, hashing text fallback"
            );
            let text = item.text_content();
            hasher.update(&[0xFE]);
            hasher.update(&(text.len() as u64).to_le_bytes());
            hasher.update(text.as_bytes());
        }
    }
}
