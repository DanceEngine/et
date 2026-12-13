//! 工具执行器校验参数，模式在宿主放行后的配对提交点顺序读写目标。

use std::marker::PhantomData;
use std::num::NonZeroU64;
use std::sync::Arc;

use aelita_hooks::{PostToolAction, PostToolParams};
use aelita_permission::{Access, AnalyzerRegistry, InputAnalyzer};
use aelita_tool_executor::{Invocation, ToolBinding, ToolError};
use aelita_tools::{ToolContract, ToolExposure, ToolMetadata, ToolSource};
use aelita_types::basic_types::ToolExecOutput;
use aelita_types::id::{SessionId, ToolName};
use schemars::JsonSchema;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{Audit, Goal, GoalError, GoalProgress, GoalStatus, objective};

const GET: &str = "get_goal";
const CREATE: &str = "create_goal";
const UPDATE: &str = "update_goal";
pub(super) const NAMES: [&str; 3] = [GET, CREATE, UPDATE];

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct Get {}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct Create {
    /// 用户明确要求建立的完整目标。
    objective: String,
    /// 仅在用户明确指定时传入正整数。
    #[schemars(with = "Option<u64>", range(min = 1))]
    token_budget: Option<NonZeroU64>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct Update {
    status: Report,
}

#[derive(Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum Report {
    Complete,
    Blocked,
    Paused,
}

/// 执行器的产物为经校验的请求。只有当前扩展可以把它提交为生效的目标。
#[derive(Serialize, Deserialize)]
#[serde(
    tag = "pendingGoalCommand",
    content = "argument",
    rename_all = "snake_case"
)]
enum Request {
    Get,
    Create(Option<NonZeroU64>),
    Update(Report),
}

struct Contract<T>(PhantomData<T>);

impl<T: DeserializeOwned + JsonSchema> ToolContract for Contract<T> {
    type Input = T;
    type Output = Request;
}

fn binding<C: Send + 'static, T: DeserializeOwned + JsonSchema + 'static>(
    analyzers: &mut AnalyzerRegistry,
    name: &'static str,
    description: &'static str,
    prepare: fn(T) -> Result<Request, ToolError>,
) -> Result<ToolBinding<C>, GoalError> {
    let name = ToolName::try_new(Arc::from(name)).map_err(|e| GoalError::Name(e.to_string()))?;
    let binding = ToolBinding::typed::<Contract<T>>(
        name.clone(),
        Some(Arc::from(description)),
        ToolMetadata {
            source: ToolSource::Builtin,
            exposure: ToolExposure::Hidden,
            aliases: Box::new([]),
            namespace: None,
            search_hint: None,
        },
        move |input| {
            let request = prepare(input)?;
            let render = |request| {
                let text = serde_json::to_string(&request)
                    .map_err(|error| ToolError::Conversion(error.to_string()))?;
                Ok([ToolExecOutput::text(text, None)])
            };
            Ok(match request {
                Request::Get => Invocation::concurrent(async { Ok(Request::Get) }, render),
                operation => {
                    Invocation::exclusive(move |_| Box::pin(async move { Ok(operation) }), render)
                }
            })
        },
    )?;
    // 目标操作只涉及当前会话，不涉及文件或外部资源。工具名仍经过权限规则。
    analyzers.register(
        ToolSource::Builtin,
        name,
        Arc::new(InputAnalyzer {
            access: Access::ReadOnly,
            fields: Box::new([]),
        }),
    );
    Ok(binding)
}

/// 与宿主的执行绑定一起构建 ToolSet。只有使用 Goal 扩展的请求展示这三个工具。
pub fn tools<C: Send + 'static>(
    analyzers: &mut AnalyzerRegistry,
) -> Result<[ToolBinding<C>; 3], GoalError> {
    Ok([
        binding(
            analyzers,
            GET,
            "读取当前目标、状态、预算、已用和剩余 token 以及耗时。没有目标时 goal 为 null。",
            |_: Get| Ok(Request::Get),
        )?,
        binding(
            analyzers,
            CREATE,
            "仅当用户或系统、开发者明确要求创建目标时使用，不从普通任务推断。仅在明确指定预算时传 token_budget。已有未完成目标时禁止覆盖。",
            |input: Create| {
                objective(&input.objective).map_err(ToolError::InvalidInput)?;
                Ok(Request::Create(input.token_budget))
            },
        )?,
        binding(
            analyzers,
            UPDATE,
            "更新现有目标的状态。逐项核验当前证据，只有全部完成且没有遗留工作才可 complete，预算将尽不能降低标准。\
             仅在同一实质阻塞连续出现至少三个目标回合，且必须等待用户输入或外部变化才能推进时报告 blocked。\
             首轮与自动续跑均计入，恢复后重新计数。达到条件就报告，困难或不确定不足以判定阻塞。\
             仅在用户明确要求暂停时报告 paused，预算限制优先。报告返回的状态并停止目标工作。\
             恢复和额度状态由用户或系统控制。完成有预算的目标后向用户报告最终 token 用量。",
            |input: Update| Ok(Request::Update(input.status)),
        )?,
    ])
}

/// 直接借用目标正文编码最终回执，避免先构造两层 JSON 树再复制字符串。
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct GoalView<'a> {
    objective: &'a str,
    status: GoalStatus,
    thread_id: SessionId,
    time_used_seconds: u64,
    token_budget: Option<NonZeroU64>,
    tokens_used: u64,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ToolReply<'a> {
    completion_budget_report: Option<&'static str>,
    goal: Option<GoalView<'a>>,
    remaining_tokens: Option<u64>,
}

/// 同一回复中的后一个工具必须读到前一个已提交的变更。
pub(super) fn commit(goal: &mut Goal, params: PostToolParams<'_>) -> PostToolAction {
    let [ToolExecOutput::Text(text)] = params.output else {
        return PostToolAction::Deny("缺少目标操作".into());
    };
    let request: Request = match serde_json::from_str(text.as_str()) {
        Ok(request) => request,
        Err(error) => return PostToolAction::Deny(error.to_string()),
    };
    let completing = match request {
        Request::Get => false,
        Request::Create(budget) => {
            if goal
                .progress
                .as_ref()
                .is_some_and(|current| current.status != GoalStatus::Complete)
            {
                return PostToolAction::Deny("已有未完成目标，不能覆盖".into());
            }
            // 直接取权限裁决后的输入，长目标无需经过执行器的输出截断。
            let Some(text) = params
                .input
                .as_value()
                .get("objective")
                .and_then(Value::as_str)
            else {
                return PostToolAction::Deny("缺少目标正文".into());
            };
            goal.progress = Some(GoalProgress::new(text.trim().to_owned(), budget));
            goal.audit = Audit::default();
            false
        }
        Request::Update(report) => {
            let Some(current) = &mut goal.progress else {
                return PostToolAction::Deny("当前没有目标".into());
            };
            // 状态报告的回执本身已经给出最终状态，无需再附加预算收尾指令。
            goal.audit.budget_notice = false;
            current.status = match report {
                Report::Complete => GoalStatus::Complete,
                _ if current.status == GoalStatus::BudgetLimited => GoalStatus::BudgetLimited,
                Report::Blocked => GoalStatus::Blocked,
                Report::Paused => GoalStatus::Paused,
            };
            current.status == GoalStatus::Complete
        }
    };
    let current = goal.progress.as_ref();
    let result = ToolReply {
        goal: current.map(|g| GoalView {
            thread_id: params.session_id,
            objective: &g.objective,
            status: g.status,
            token_budget: g.token_budget,
            tokens_used: g.tokens_used,
            time_used_seconds: g.elapsed_ms.into_inner() / 1000,
        }),
        remaining_tokens: current.and_then(GoalProgress::remaining),
        completion_budget_report: current
            .filter(|g| {
                completing && (g.token_budget.is_some() || g.elapsed_ms.into_inner() >= 1000)
            })
            .map(|_| "向用户报告最终用量。若设置了预算，列出已用 token 和预算。有耗时则简述用时。"),
    };
    match serde_json::to_string(&result) {
        Ok(text) => PostToolAction::ReplaceOutput(vec![ToolExecOutput::text(text, None)]),
        Err(error) => PostToolAction::Abort(error.to_string()),
    }
}
