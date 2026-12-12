//! 区分策略拒绝和无法完成检测、审批、存储的技术错误。

use std::error::Error as StdError;
use std::io;
use std::sync::Arc;

use aelita_types::id::ToolName;
use thiserror::Error;
use tokio::sync::oneshot::error::RecvError;

#[derive(Debug, Error)]
pub enum ToolPermissionError {
    #[error("权限存储读取失败，{0}")]
    StoreQuery(#[source] StoreError),
    #[error("权限存储写入失败，{0}")]
    StoreWrite(#[source] StoreError),
    #[error("未配置持久化授权存储")]
    NoStore,
    #[error("工具 {0} 的目标参数 {1} 缺失或格式错误")]
    InvalidTarget(ToolName, Arc<str>),
    #[error("工具 {0} 的权限分析失败，{1}")]
    AnalyzerFailed(ToolName, #[source] Box<dyn StdError + Send + Sync>),
    #[error("授权选项 {0} 超出本次提供的 {1} 项")]
    InvalidGrantOffer(usize, usize),
    #[error("授权选项 {0} 不允许持久化")]
    GrantNotPersistable(usize),
    #[error("策略限制，{0}")]
    PolicyLocked(&'static str),
    #[error(transparent)]
    RuleCompile(#[from] RuleCompileError),
    #[error("人工审批通道已关闭")]
    ApprovalClosed,
    #[error("审批端未回传结果，{0}")]
    AnswerDropped(#[from] RecvError),
}

#[derive(Debug, Error)]
pub enum StoreError {
    #[error("授权存储不可用，{0}")]
    Unavailable(Arc<str>),
    #[error("授权数据损坏，{0}")]
    Corrupted(#[from] serde_json::Error),
    #[error("授权存储读写失败，{0}")]
    Io(#[from] io::Error),
    #[error("存储操作已取消")]
    Cancelled,
}

#[derive(Debug, Error)]
pub enum RuleCompileError {
    #[error("无效的通配规则，{0}")]
    InvalidGlob(#[from] globset::Error),
    #[error("规则匹配项不能为空")]
    EmptyMatcher,
    #[error("静态规则不能声明会话授权")]
    SessionLayer,
}

#[derive(Debug, Error)]
pub enum AutoReviewError {
    #[error("自动审查配置无效，{0}")]
    InvalidConfig(#[source] Box<dyn StdError + Send + Sync>),
    #[error("自动审查超时")]
    TimedOut,
    #[error("自动审查已取消")]
    Cancelled,
    #[error("自动审查请求失败，{0}")]
    Transport(#[source] Box<dyn StdError + Send + Sync>),
    #[error("审查结果不是有效的 JSON，{0}")]
    InvalidJson(#[from] serde_json::Error),
    #[error("自动审查结果无效，{0}")]
    InvalidOutput(&'static str),
}
