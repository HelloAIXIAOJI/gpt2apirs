//! 从上游的「拒绝文本」里抠出还需要等多久。
//!
//! 上游拒绝生图时不是只给状态码，而是在正文里写人话：
//!
//! - 「抱歉，你的图像生成额度已用完，请等待约 3 分钟后再试」
//! - 「生成过于频繁，请稍后再试（约 45 秒）」
//! - 「You've reached your limit for creating images. Please wait about 2 hours.」
//!
//! 这些话里带着**准确的恢复时间**，而账号同步默认 5 分钟才跑一轮。
//! 不解析它，就等于把一个 3 分钟就能好的号当成坏号处理 ——
//! 曾经就是这样把它累加进 `invalid_count`，最后标成 abnormal。

use std::time::Duration;

/// 从文本里解析「还要等多久」。解析不出来返回 `None`。
///
/// 只认相对时长（秒/分钟/小时），不认「17:11 后」这种绝对时刻：
/// 绝对时刻要跟上游的时区对齐，猜错方向比不猜更糟 —— 猜早了会立刻重打，
/// 猜晚了会白等。相对时长没有这个问题。
pub fn parse_retry_delay(text: &str) -> Option<Duration> {
    let lowered = text.to_lowercase();
    let bytes = lowered.as_bytes();
    let mut total = Duration::ZERO;
    let mut matched = 0;
    let mut i = 0;

    while i < bytes.len() && matched < 2 {
        if !bytes[i].is_ascii_digit() {
            i += 1;
            continue;
        }
        let start = i;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            i += 1;
        }
        let Ok(number) = lowered[start..i].parse::<u64>() else {
            continue;
        };
        // 数字和单位之间可能有空格或 markdown 的星号
        let mut j = i;
        while j < bytes.len() && matches!(bytes[j], b' ' | b'\t' | b'*' | b'~') {
            j += 1;
        }
        let rest = &lowered[j..];
        let Some(seconds) = unit_seconds(rest) else {
            continue;
        };
        total += Duration::from_secs(number.saturating_mul(seconds));
        matched += 1;
        i = j + unit_len(rest);
    }

    (matched > 0).then_some(total)
}

/// 单位 -> 秒数。
fn unit_seconds(rest: &str) -> Option<u64> {
    if rest.starts_with('秒') {
        return Some(1);
    }
    if rest.starts_with("分钟") || rest.starts_with("分鐘") || rest.starts_with('分') {
        return Some(60);
    }
    if rest.starts_with("小时") || rest.starts_with("小時") {
        return Some(3600);
    }
    if rest.starts_with("second") || rest.starts_with("secs") || rest.starts_with("sec") {
        return Some(1);
    }
    if rest.starts_with("minute") || rest.starts_with("mins") || rest.starts_with("min") {
        return Some(60);
    }
    if rest.starts_with("hour") || rest.starts_with("hrs") || rest.starts_with("hr") {
        return Some(3600);
    }
    None
}

/// 单位在原文里占多少字节（用来跳过它继续找下一段）。
fn unit_len(rest: &str) -> usize {
    for word in [
        "seconds", "second", "secs", "sec", "minutes", "minute", "mins", "min", "hours", "hour",
        "hrs", "hr",
    ] {
        if rest.starts_with(word) {
            return word.len();
        }
    }
    for word in ["分钟", "分鐘", "小时", "小時"] {
        if rest.starts_with(word) {
            return word.len();
        }
    }
    if rest.starts_with('秒') || rest.starts_with('分') {
        return '秒'.len_utf8();
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chinese_minutes() {
        let text = "抱歉，你的图像生成额度已用完，请等待约 3 分钟后再试";
        assert_eq!(parse_retry_delay(text), Some(Duration::from_secs(180)));
    }

    #[test]
    fn chinese_hours_and_minutes() {
        let text = "达到图像生成上限，请等待 2 小时 30 分钟";
        assert_eq!(parse_retry_delay(text), Some(Duration::from_secs(2 * 3600 + 30 * 60)));
    }

    #[test]
    fn chinese_seconds() {
        assert_eq!(
            parse_retry_delay("生成过于频繁，请稍后再试（约 45 秒）"),
            Some(Duration::from_secs(45))
        );
    }

    #[test]
    fn english_forms() {
        assert_eq!(
            parse_retry_delay("Please wait about 45 seconds."),
            Some(Duration::from_secs(45))
        );
        assert_eq!(
            parse_retry_delay("rate limit, retry in 2 minutes"),
            Some(Duration::from_secs(120))
        );
        assert_eq!(
            parse_retry_delay("Please wait about 2 hours and 15 minutes"),
            Some(Duration::from_secs(2 * 3600 + 15 * 60))
        );
    }

    #[test]
    fn markdown_bold_around_numbers_is_tolerated() {
        // 上游正文常带加粗：约 **3 分钟**
        assert_eq!(
            parse_retry_delay("请等待约 **3 分钟**后再试"),
            Some(Duration::from_secs(180))
        );
    }

    #[test]
    fn text_without_duration_is_none() {
        assert_eq!(parse_retry_delay("抱歉，我无法生成这张图片。"), None);
        assert_eq!(parse_retry_delay(""), None);
        // 有数字但没有单位：不能瞎猜
        assert_eq!(parse_retry_delay("错误码 429"), None);
    }
}
