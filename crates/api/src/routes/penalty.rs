//! 失败之后怎么处置账号 —— **唯一入口**。
//!
//! 以前每个调用点各写一段 `if blames_account { handle_invalid }`，
//! 于是「限流」被当成「账号坏了」：`invalid_count` 涨到 2 就 abnormal、
//! quota 归 0，一个限流 3 分钟的号从此再也选不上。
//!
//! 现在所有失败处置都从这里走，规则只写一次：
//!
//! | 失败类型 | 处置 |
//! |---|---|
//! | 限流（429 / 「请等待约 3 分钟」） | 冷却，到点自动放行 |
//! | 配额耗尽 | 冷却（默认 5 分钟，等同步把准确额度写回来） |
//! | 凭证失效 / 被封 / 验证码 | 失效判定（保护期后 abnormal） |
//! | 内容策略 / 请求有问题 | 不处置账号 |

use std::sync::Arc;
use std::time::Duration;

use uuid::Uuid;

use gpt2apirs_generate::error::FailureKind;
use gpt2apirs_generate::limit_text::parse_retry_delay;

use crate::state::AppState;

/// 解析不出时长时的兜底冷却。
///
/// 限流给 60 秒：短于这个的重试基本是白打。
const DEFAULT_RATE_LIMIT_COOLDOWN: Duration = Duration::from_secs(60);

/// 配额耗尽且没说多久时的兜底。
///
/// 给 5 分钟：够账号同步跑一轮，把真实额度写回来。
const DEFAULT_QUOTA_COOLDOWN: Duration = Duration::from_secs(300);

/// 「这类失败要等多久」的**唯一**算法。
///
/// 冷却落库和回给客户端的 `Retry-After` 用的是同一个值 —— 各算各的迟早会分叉。
/// 返回 `None` 表示这不是「等一会儿就好」的失败，没有可回的时间。
pub fn cooldown_secs(kind: FailureKind, message: &str) -> Option<u64> {
    match kind {
        FailureKind::RateLimited => Some(
            parse_retry_delay(message)
                .unwrap_or(DEFAULT_RATE_LIMIT_COOLDOWN)
                .as_secs(),
        ),
        FailureKind::QuotaExhausted => Some(
            parse_retry_delay(message)
                .unwrap_or(DEFAULT_QUOTA_COOLDOWN)
                .as_secs(),
        ),
        _ => None,
    }
}

/// 给账号记一次处置。
///
/// 返回值是冷却到什么时候（只有冷却类失败才有），方便调用方回 `Retry-After`。
pub async fn penalize(
    state: &Arc<AppState>,
    account_id: Uuid,
    kind: FailureKind,
    message: &str,
) -> Option<chrono::DateTime<chrono::Utc>> {
    if let Some(secs) = cooldown_secs(kind, message) {
        return state
            .pool
            .cooldown(account_id, message, Duration::from_secs(secs))
            .await
            .ok();
    }
    match kind {
        other if other.blames_account() => {
            state.pool.handle_invalid(account_id, message).await.ok();
            None
        }
        // 内容策略、请求本身有问题：账号没问题，别动它
        _ => None,
    }
}
