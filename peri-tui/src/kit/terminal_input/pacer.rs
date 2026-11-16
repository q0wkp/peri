//! 状态驱动重绘的帧间隔。
//!
//! 只节流组件状态变更引起的重绘（流式输出、spinner）；输入触发的重绘不受影响。
//! 缺省值来自基准对比，见 `docs/standards/tui-environment-variables.md` 的 `PERI_TUI_MAX_FPS`。

use std::time::Duration;

/// 缺省状态重绘上限（帧/秒）。
///
/// 基准 `bench_state_wake_frame_cap`（200x60，2ms 一次状态写入）：不节流 326 帧/s、
/// CPU 46.8%；60 帧 7.5%；30 帧 4.5%。60 已压住唤醒风暴，30 只再省 3 个百分点却让
/// 流式输出与 spinner 明显卡顿；常规 20ms 唤醒下 60 帧上限不改变帧数。
pub(crate) const DEFAULT_MAX_FPS: u32 = 60;

const ENV_MAX_FPS: &str = "PERI_TUI_MAX_FPS";

/// 解析帧率上限；`0` 关闭节流，非法值回落缺省。
pub(crate) fn frame_interval_from(raw: Option<&str>) -> Option<Duration> {
    let fps = match raw.map(str::trim) {
        None | Some("") => DEFAULT_MAX_FPS,
        Some(value) => match value.parse::<u32>() {
            Ok(fps) => fps,
            Err(error) => {
                tracing::warn!(value, %error, "invalid {ENV_MAX_FPS}; using default");
                DEFAULT_MAX_FPS
            }
        },
    };
    (fps > 0).then(|| Duration::from_secs(1) / fps)
}

pub(crate) fn frame_interval() -> Option<Duration> {
    frame_interval_from(std::env::var(ENV_MAX_FPS).ok().as_deref())
}

/// 距上一帧不足 `interval` 时返回仍需等待的时长。
pub(crate) fn remaining(interval: Option<Duration>, since_last_draw: Duration) -> Option<Duration> {
    let interval = interval?;
    interval
        .checked_sub(since_last_draw)
        .filter(|left| !left.is_zero())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_frame_interval_parsing() {
        assert_eq!(
            frame_interval_from(None),
            Some(Duration::from_secs(1) / DEFAULT_MAX_FPS)
        );
        assert_eq!(frame_interval_from(Some("0")), None);
        assert_eq!(
            frame_interval_from(Some(" 30 ")),
            Some(Duration::from_secs(1) / 30)
        );
        assert_eq!(
            frame_interval_from(Some("fast")),
            Some(Duration::from_secs(1) / DEFAULT_MAX_FPS)
        );
    }

    #[test]
    fn test_remaining_only_within_interval() {
        let interval = Some(Duration::from_millis(16));
        assert_eq!(
            remaining(interval, Duration::from_millis(10)),
            Some(Duration::from_millis(6))
        );
        assert_eq!(remaining(interval, Duration::from_millis(16)), None);
        assert_eq!(remaining(interval, Duration::from_millis(40)), None);
        assert_eq!(remaining(None, Duration::ZERO), None);
    }
}
