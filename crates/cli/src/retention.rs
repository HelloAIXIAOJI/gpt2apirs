//! 保留期清理：让 `log_retention_hours` / `image_retention_hours` 真正生效。
//!
//! 每小时跑一次：删过期调用日志、删过期图片文件。
//!
//! **两项默认都是 0（永不清理）**。这是刻意的：会删用户数据的功能，
//! 默认必须是关的，必须由人明确填一个保留时长。历史上这里默认 24 小时，
//! 结果是用户过几天回来发现图片全没了，还找不到自己曾经「设置」过什么。
//!
//! 0 的处理在**三层**都做了，缺任何一层都会变成「关掉反而是删得更狠」：
//! 1. 设置项默认 0、最小值 0；
//! 2. 两个 repo 的 `purge_older_than` 遇到 `<= 0` 直接返回，不下发 SQL；
//! 3. 这里的 `run_once` 在两项都为 0 时整体跳过（连磁盘都不扫）。

use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use gpt2apirs_core::settings::RuntimeSettings;
use gpt2apirs_storage::repo::{CallRecordRepo, ImageAssetRepo};

/// 清理间隔。
const INTERVAL: Duration = Duration::from_secs(3600);

/// 文件是否已过期。
pub fn is_expired(modified: SystemTime, now: SystemTime, hours: i64) -> bool {
    if hours <= 0 {
        return false;
    }
    match now.duration_since(modified) {
        Ok(age) => age > Duration::from_secs(hours as u64 * 3600),
        // 修改时间在未来（时钟漂移）：不动它，宁可少删
        Err(_) => false,
    }
}

/// 删掉某个目录下过期的文件，返回 (删除数, 释放字节)。
pub fn purge_dir(dir: &Path, hours: i64, now: SystemTime) -> (u64, u64) {
    let mut removed = 0u64;
    let mut freed = 0u64;
    let Ok(entries) = std::fs::read_dir(dir) else {
        return (0, 0);
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            let (nested_removed, nested_freed) = purge_dir(&path, hours, now);
            removed += nested_removed;
            freed += nested_freed;
            continue;
        }
        let Ok(metadata) = entry.metadata() else { continue };
        let Ok(modified) = metadata.modified() else { continue };
        if is_expired(modified, now, hours) && std::fs::remove_file(&path).is_ok() {
            removed += 1;
            freed += metadata.len();
        }
    }
    (removed, freed)
}

/// 两项都没开时是否该整轮跳过。
///
/// 单独抽出来是为了能被测试盯住：这是「关掉清理」的唯一语义入口，
/// 一旦有人写成 `!= 0` 或者删掉这个判断，测试立刻红。
pub fn should_run(log_hours: i64, image_hours: i64) -> bool {
    log_hours > 0 || image_hours > 0
}

/// 执行一轮清理。
///
/// 顺序：先按库里的记录删图片（连同文件），再扫目录兜住「有文件没记录」的历史遗留。
pub async fn run_once(
    settings: &RuntimeSettings,
    repo: &CallRecordRepo,
    images: &ImageAssetRepo,
    data_dir: &Path,
) -> (u64, u64, u64) {
    let log_hours = settings.get_i64("log_retention_hours");
    let image_hours = settings.get_i64("image_retention_hours");

    // 两项都没开就什么都不做：不查库、不扫盘。
    // 兜底写在最前面，是为了让「关掉」成为一个真正无副作用的状态。
    if !should_run(log_hours, image_hours) {
        return (0, 0, 0);
    }

    let logs_removed = match repo.purge_older_than(log_hours).await {
        Ok(count) => count,
        Err(error) => {
            tracing::warn!(%error, "清理调用日志失败");
            0
        }
    };
    let mut images_removed = 0u64;
    let mut images_freed = 0u64;
    match images.purge_older_than(image_hours).await {
        Ok(paths) => {
            for rel_path in paths {
                // 缩略图是派生数据，随原图一起清掉。
                gpt2apirs_api::thumbnails::remove(&rel_path);
                let absolute = data_dir.join(rel_path.replace('/', std::path::MAIN_SEPARATOR_STR));
                if let Ok(metadata) = std::fs::metadata(&absolute) {
                    images_freed += metadata.len();
                }
                if std::fs::remove_file(&absolute).is_ok() {
                    images_removed += 1;
                }
            }
        }
        Err(error) => tracing::warn!(%error, "清理图片记录失败"),
    }
    // 兜底：库里没有记录、但磁盘上过期的文件（历史数据）。
    // 只在明确开了图片保留期时才扫；`purge_dir` 自身也会判 0。
    if image_hours > 0 {
        let (orphans_removed, orphans_freed) =
            purge_dir(&data_dir.join("images"), image_hours, SystemTime::now());
        images_removed += orphans_removed;
        images_freed += orphans_freed;
    }

    if logs_removed > 0 || images_removed > 0 {
        tracing::info!(
            logs_removed,
            images_removed,
            images_freed_bytes = images_freed,
            log_hours,
            image_hours,
            "保留期清理完成"
        );
    }
    (logs_removed, images_removed, images_freed)
}

/// 启动后台清理任务。
pub fn spawn(settings: Arc<RuntimeSettings>, pool: sqlx::PgPool, data_dir: std::path::PathBuf) {
    tokio::spawn(async move {
        let repo = CallRecordRepo::new(pool.clone());
        let images = ImageAssetRepo::new(pool);
        loop {
            // 每轮都重新读设置：改设置不用重启就生效
            let log_hours = settings.get_i64("log_retention_hours");
            let image_hours = settings.get_i64("image_retention_hours");
            if should_run(log_hours, image_hours) {
                let _ = run_once(&settings, &repo, &images, &data_dir).await;
            }
            tokio::time::sleep(INTERVAL).await;
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expiry_boundary() {
        let now = SystemTime::now();
        let old = now - Duration::from_secs(48 * 3600);
        assert!(is_expired(old, now, 24));
        assert!(!is_expired(old, now, 72));
        assert!(!is_expired(old, now, 0), "0 表示不清理");
    }

    /// 「关掉」必须真的什么都不做。
    ///
    /// 这条测试盯的是语义本身：两项都是 0 时整轮跳过。
    /// 如果有人把判断改坏（比如只看一项、或者写成 `>= 0`），这里立刻红。
    #[test]
    fn both_zero_means_do_nothing() {
        assert!(!should_run(0, 0), "两项都为 0 必须整轮跳过");
        assert!(!should_run(0, -1), "负数更不该触发");
        assert!(should_run(24, 0), "开图片就要跑");
        assert!(should_run(0, 24), "开日志就要跑");
        assert!(should_run(1, 1));
    }

    #[test]
    fn future_mtime_is_kept() {
        let now = SystemTime::now();
        let future = now + Duration::from_secs(3600);
        assert!(!is_expired(future, now, 1), "时钟漂移时宁可不删");
    }
}
