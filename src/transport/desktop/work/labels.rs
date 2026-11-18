use crate::work::*;
pub(super) fn phase(value: WorkPhase) -> &'static str {
    match value {
        WorkPhase::Queued => "待执行",
        WorkPhase::Running => "执行中",
        WorkPhase::NeedsAnswer => "待回答",
        WorkPhase::Reviewable => "待审阅",
        WorkPhase::Paused => "已暂停",
        WorkPhase::NeedsRecovery => "待恢复",
        WorkPhase::Completed => "已完成",
        WorkPhase::EndedWithoutDelivery => "已取消",
    }
}
pub(super) const PHASES: [Option<WorkPhase>; 9] = [
    None,
    Some(WorkPhase::Queued),
    Some(WorkPhase::Running),
    Some(WorkPhase::NeedsAnswer),
    Some(WorkPhase::Reviewable),
    Some(WorkPhase::Paused),
    Some(WorkPhase::NeedsRecovery),
    Some(WorkPhase::Completed),
    Some(WorkPhase::EndedWithoutDelivery),
];
pub(super) fn notification(value: &WorkNotification) -> String {
    let kind = match value.kind {
        NotificationKind::Created => "已受理",
        NotificationKind::NeedsAnswer => "需要回答",
        NotificationKind::Reviewable => "交付待审阅",
        NotificationKind::NeedsRecovery => "需要恢复",
        NotificationKind::Completed => "已自动完成",
    };
    let state = match value.state {
        NotificationState::Superseded => " · 已失效",
        NotificationState::Resolved => " · 已处理",
        _ if value.read_at_ms.is_some() => " · 已读",
        _ => " · 未读",
    };
    format!("{kind}{state}")
}
pub(super) fn recovery(value: RecoveryReason) -> &'static str {
    match value {
        RecoveryReason::CheckpointUnproven => "没有可安全接续的步骤，核对已有结果后再继续",
        RecoveryReason::AuthorityChanged => "当前配置未授予原工作权限",
        RecoveryReason::AwaitingResume => "等待明确继续",
        RecoveryReason::Interrupted => "执行曾被中断",
        RecoveryReason::MissingReport => "缺少正式报告",
        RecoveryReason::UnknownEffects => "执行效果待核对",
        RecoveryReason::SourceUnavailable => "资料来源不可用",
        RecoveryReason::BudgetExhausted => "累计预算已用尽",
        RecoveryReason::UsageUncertain => "仍有未结算用量",
        RecoveryReason::NoProgress => "本轮未取得进展",
        RecoveryReason::EnvironmentChanged => "执行环境已变化",
    }
}
pub(super) fn action(value: WorkActionKind) -> &'static str {
    match value {
        WorkActionKind::ApprovePlan => "批准所见计划",
        WorkActionKind::RequestPlanChanges => "要求修改计划",
        WorkActionKind::Append => "补充资料",
        WorkActionKind::Amend => "修改要求…",
        WorkActionKind::Pause => "暂停",
        WorkActionKind::Resume => "继续",
        WorkActionKind::Cancel => "取消工作…",
        WorkActionKind::Answer => "回答",
        WorkActionKind::AnswerAndResume => "回答并继续",
        WorkActionKind::Accept => "验收所见版本",
        WorkActionKind::Retry => "重试执行",
        WorkActionKind::ArchiveEnvironment => "归档工作副本",
        WorkActionKind::CleanEnvironment => "清理已归档副本…",
        WorkActionKind::Reopen => "重新开启…",
    }
}
pub(super) fn event(value: WorkEventKind) -> &'static str {
    match value {
        WorkEventKind::PlanReviewed => "审阅目标计划",
        WorkEventKind::ScheduledInput => "提交定时输入",
        WorkEventKind::ScheduledOccurrenceSkipped => "跳过逾期定时输入",
        WorkEventKind::Created => "受理工作",
        WorkEventKind::InputReceived => "收到补充资料",
        WorkEventKind::SpecRevised => "修订工作要求",
        WorkEventKind::Paused => "暂停工作",
        WorkEventKind::Resumed => "继续工作",
        WorkEventKind::Cancelled => "取消工作",
        WorkEventKind::AnswerReceived => "收到回答",
        WorkEventKind::Accepted => "验收交付",
        WorkEventKind::EnvironmentArchived => "工作副本已归档",
        WorkEventKind::EnvironmentCleaned => "工作副本已清理",
        WorkEventKind::Reopened => "开启新一轮",
        WorkEventKind::RetryRequested => "请求重试",
        WorkEventKind::Assigned => "分配执行环境",
        WorkEventKind::ContinuationRecovered => "已核对执行记录，继续下一步",
        WorkEventKind::RoundReserved => "启动执行轮次",
        WorkEventKind::InputsDelivered => "读取待处理输入",
        WorkEventKind::ReportProposed => "提出报告",
        WorkEventKind::RoundFinished => "执行轮次结算",
        WorkEventKind::RecoveryRequired => "需要恢复",
        WorkEventKind::RecoveryResolved => "恢复条件已处理",
    }
}
pub(super) fn time(ms: u64) -> String {
    chrono::DateTime::from_timestamp_millis(ms as i64)
        .map(|t| {
            t.with_timezone(&chrono::Local)
                .format("%m-%d %H:%M")
                .to_string()
        })
        .unwrap_or_default()
}

pub(super) fn run_status(value: crate::runtime::run::RunStatus) -> &'static str {
    use crate::runtime::run::RunStatus::*;
    match value {
        Running => "执行中",
        Completed => "已结束",
        Failed => "失败",
        Cancelled => "已取消",
        Interrupted => "已中断",
    }
}
pub(super) fn step_status(value: crate::runtime::run::StepStatus) -> &'static str {
    use crate::runtime::run::StepStatus::*;
    match value {
        Running => "执行中",
        Completed => "已结束",
        Failed => "失败",
        Cancelled => "已取消",
        Interrupted => "已中断",
    }
}
pub(super) fn run_phase(value: miumiu_core::RunPhase) -> &'static str {
    use miumiu_core::RunPhase::*;
    match value {
        Prepare => "准备",
        AgentLoop => "研究",
        Commit => "提交",
        PostProcess => "结算",
        Complete => "结束",
    }
}
