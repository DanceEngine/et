//! 顺序读取 Schema 子节点。原文游标只前进一次，已解析的值直接借用。

use std::collections::btree_map;
use std::slice;

use serde_json::{Value, map};

use crate::fast_json::{Cursor, JsonError, JsonString};

/// 原文节点只在当前成员被消费之前借用游标，名字继续借用输入原文。
pub(super) enum Node<'a, 'c> {
    Raw(&'c mut Cursor<'a>),
    Parsed(&'a Value),
}

pub(super) enum Fields<'a, 'c> {
    Raw(Container<'a, 'c>),
    Map(map::Iter<'a>),
    Tree(btree_map::Iter<'a, String, Value>),
}

pub(super) enum Elements<'a, 'c> {
    Raw(Container<'a, 'c>),
    Parsed(slice::Iter<'a, Value>),
}

pub(super) struct Container<'a, 'c> {
    cursor: &'c mut Cursor<'a>,
    first: bool,
}

impl Container<'_, '_> {
    fn advance(&mut self, close: u8) -> Result<bool, JsonError> {
        if self.first {
            self.first = false;
            self.cursor.open(close)
        } else {
            self.cursor.more(close)
        }
    }
}

impl<'a> Fields<'a, '_> {
    pub(super) fn next(&mut self) -> Result<Option<(JsonString<'a>, Node<'a, '_>)>, JsonError> {
        let entry = match self {
            Self::Raw(container) => {
                if !container.advance(b'}')? {
                    return Ok(None);
                }
                let key = container.cursor.key()?;
                return Ok(Some((key, Node::Raw(container.cursor))));
            }
            Self::Map(fields) => fields.next(),
            Self::Tree(fields) => fields.next(),
        };
        Ok(entry.map(|(key, value)| (JsonString::plain(key), Node::Parsed(value))))
    }
}

impl<'a> Elements<'a, '_> {
    pub(super) fn next(&mut self) -> Result<Option<Node<'a, '_>>, JsonError> {
        match self {
            Self::Raw(container) => {
                if !container.advance(b']')? {
                    return Ok(None);
                }
                Ok(Some(Node::Raw(container.cursor)))
            }
            Self::Parsed(items) => Ok(items.next().map(Node::Parsed)),
        }
    }
}

impl<'a, 'c> Node<'a, 'c> {
    pub(super) fn skip(self) -> Result<(), JsonError> {
        match self {
            Self::Raw(cursor) => cursor.skip_value(),
            Self::Parsed(_) => Ok(()),
        }
    }

    /// 容器形状不匹配时返还原节点，调用方决定跳过、尝试另一种形状或报错。
    pub(super) fn fields(self) -> Result<Fields<'a, 'c>, Self> {
        match self {
            Self::Raw(cursor) if cursor.peek() == Some(b'{') => Ok(Fields::Raw(Container {
                cursor,
                first: true,
            })),
            Self::Parsed(Value::Object(map)) => Ok(Fields::Map(map.iter())),
            node @ (Self::Raw(_) | Self::Parsed(_)) => Err(node),
        }
    }

    pub(super) fn elements(self) -> Result<Elements<'a, 'c>, Self> {
        match self {
            Self::Raw(cursor) if cursor.peek() == Some(b'[') => Ok(Elements::Raw(Container {
                cursor,
                first: true,
            })),
            Self::Parsed(Value::Array(items)) => Ok(Elements::Parsed(items.iter())),
            node @ (Self::Raw(_) | Self::Parsed(_)) => Err(node),
        }
    }

    pub(super) fn string(self) -> Result<Option<JsonString<'a>>, JsonError> {
        match self {
            Self::Raw(cursor) => {
                if cursor.peek() == Some(b'"') {
                    return cursor.string().map(Some);
                }
                cursor.skip_value()?;
                Ok(None)
            }
            Self::Parsed(value) => Ok(value.as_str().map(JsonString::plain)),
        }
    }

    pub(super) fn read_false(self) -> Result<bool, JsonError> {
        match self {
            Self::Raw(cursor) => {
                let first = cursor.peek();
                cursor.skip_value()?;
                Ok(first == Some(b'f'))
            }
            Self::Parsed(value) => Ok(value.as_bool() == Some(false)),
        }
    }

    /// Anthropic 的 minItems 仅接受整数 0 或 1，排除小数与指数形式。
    pub(super) fn valid_min_items(self) -> Result<bool, JsonError> {
        match self {
            Self::Raw(cursor) => {
                let first = cursor.peek();
                let start = cursor.pos;
                cursor.skip_value()?;
                Ok(cursor.pos == start + 1 && (first == Some(b'0') || first == Some(b'1')))
            }
            Self::Parsed(value) => Ok(value.as_u64().is_some_and(|n| n <= 1)),
        }
    }
}
