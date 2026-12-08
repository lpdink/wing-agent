//! 会话置顶（pin）—— **前端约定**；后端对 `pin` 的感知仅限一处例外。
//!
//! 例外：自动归档（`sessions.archive`）豁免带 `pin` 标签的会话（见
//! `libs/core/wing/session/tags.py` 的 `PIN_TAG`）——置顶是"我要留着"的
//! 明确信号，被后台扫进归档区从列表消失很突兀。其余一切路径（读取、
//! 排序、增删）后端仍只当它是普通标签。
//!
//! pin 就是一个普通标签（[`PIN_TAG`]）：后端照常存、照常回，不认识它是
//! 什么意思（它只通用地记录「这个标签什么时候被加上的」——
//! `tag_meta[tag].added_at`）。语义全部发生在读到的这一侧：哪些会话被置顶、
//! 置顶的排在前面、后 pin 的排得更前。
//!
//! 排序键的**唯一实现**在这里：当前生产消费者只有 `wing ps --json`。
//! 会话树（`/ss` 面板与 `wing ps --tree`）的顺序走 [`super::session_tree`]
//! ——它复用本模块的 pin 谓词与时间解析，语义是「pin 分两层」（根的 pin 连
//! 子树整棵上浮；子节点的 pin 只在兄弟组内排前），见那里的文档。状态栏 /
//! 标签侧共用的是本模块的谓词与打标操作（`is_pinned` / `pin_tag_ops`），
//! 不消费排序键。它是一条稳定排序的键：
//!
//! ```text
//! 升序 = [ 置顶的（后 pin 的在前，时间未知的排已知之后）, 未置顶的（原序） ]
//! ```
//!
//! **刻意只有一条交互路径**：pin / unpin 都只能对「你所在的会话」做——状态栏
//! 那块星标（`✧` 点亮 / `✦` 熄灭）。给别的会话打 pin 走通用的
//! `wing tag <sid> pin`（幂等同理）；面板里的星标是**只读**的展示。这样一次
//! 误点永远不会摘掉别人（或你不在场的会话）的 pin——不是遗漏，是设计。
//!
//! 「时间未知」不是错误，但**不是**常态：写路径（状态栏星标、`wing tag`、
//! 创建即打标）都会记下时间，未知只来自三种脏源——打标时间上线之前就存在的
//! 老标签、手改 `metadata.json`、记录为空或不可解析。它们照常置顶，只是组内
//! 排在有时间者之后。

use std::cmp::Reverse;
use std::collections::HashMap;

use wing_api_client::models::TagMeta;

/// 置顶标签名（裸 tag：不携带时间，时间在通用标签记录里）。
pub const PIN_TAG: &str = "pin";

/// pin 状态的**字形词表**：实心 = 已置顶，空心 = 未置顶。
///
/// 两个都是 East-Asian **Neutral**：宽度由规范钉死在 1 列，终端没有"模糊宽度"
/// 这条自由度可拨（旧字形 `★` / `☆` 是 *Ambiguous*，会被画成 1 列或 2 列 —— 命中区
/// 落在字形外、字形时大时小，都是它引起的）。词表放这里而不是渲染层，是因为
/// **两处**要用同一份：状态栏画它，开屏提示**指着**它（`shared::tips` 有测试把两者
/// 绑住）；换字形时两处一起换。
pub const PIN_ON: &str = "✦";
pub const PIN_OFF: &str = "✧";

/// 该会话是否被置顶。
pub fn is_pinned(tags: &[String]) -> bool {
    tags.iter().any(|tag| tag == PIN_TAG)
}

/// 置顶时间（`tag_meta[PIN_TAG].added_at`；无记录 / 无时间 = `None`）。
pub fn pin_added_at(tag_meta: &HashMap<String, TagMeta>) -> Option<&str> {
    tag_meta.get(PIN_TAG)?.added_at.as_deref()
}

/// 目标状态 → 标签请求体：`(add, remove)` 二选一（写走通用标签端点）。
///
/// 抽成纯函数是为了让这一步可被测试锚定：映射一旦翻反，星标的表现是"点了
/// 没反应"——幂等会把方向错误变成 no-op，再由服务端回读纠正，现场没有报错。
pub fn pin_tag_ops(pinned: bool) -> (Option<Vec<String>>, Option<Vec<String>>) {
    if pinned {
        (Some(vec![PIN_TAG.to_string()]), None)
    } else {
        (None, Some(vec![PIN_TAG.to_string()]))
    }
}

/// pin 排序键 —— 升序排列即目标顺序（配 `sort_by_cached_key` 使用，
/// 稳定排序：未置顶的条目键相等，相对顺序原样保留）。
///
/// 时间键用微秒比较；本地 naive 与带时区（RFC3339）两种写法都认，
/// 不可解析按未知处理（排在已知之后，而不是炸掉列表）。
pub fn pin_key(pinned: bool, added_at: Option<&str>) -> (bool, Reverse<Option<i64>>) {
    // `!pinned`：false < true，置顶的（`!pinned == false`）排在前面。
    // 时间只在置顶组内说话：未置顶的键恒等，靠稳定排序保持原序
    // （否则一条手写的旧记录会悄悄改写"非置顶"一栏的顺序）。
    let recency = if pinned {
        added_at.and_then(parse_timestamp_micros)
    } else {
        None
    };
    (!pinned, Reverse(recency))
}

/// ISO 时间 → 微秒（只用于**定序**）。会话树排序（[`super::session_tree`]）
/// 与这里的 pin 排序共用同一套解析——同一种「时间怎么比」只有一份实现。
///
/// naive 值按 UTC 基准解释：对单一写者产出的同格式值，取哪个基准都不改变
/// 它们彼此的先后（这里是 Rust 侧的口径；后端 `_timestamp_key` 另按宿主本地
/// 解释 naive——两条路径**不互为一致性合约**）。带偏移 / `Z` 的值按瞬时比较；
/// 两类混排（只有手改 metadata 才会出现）会差一个时区偏移，是已知边界。
pub fn parse_timestamp_micros(value: &str) -> Option<i64> {
    Some(match parse_timestamp(value)? {
        Timestamp::Naive(naive) => naive.and_utc().timestamp_micros(),
        Timestamp::Offset(timestamp) => timestamp.timestamp_micros(),
    })
}

pub(crate) fn local_activity_date(value: &str) -> Option<chrono::NaiveDate> {
    Some(match parse_timestamp(value)? {
        Timestamp::Naive(naive) => naive.date(),
        Timestamp::Offset(timestamp) => timestamp.with_timezone(&chrono::Local).date_naive(),
    })
}

enum Timestamp {
    Naive(chrono::NaiveDateTime),
    Offset(chrono::DateTime<chrono::FixedOffset>),
}

fn parse_timestamp(value: &str) -> Option<Timestamp> {
    chrono::NaiveDateTime::parse_from_str(value, "%Y-%m-%dT%H:%M:%S%.f")
        .map(Timestamp::Naive)
        .or_else(|_| chrono::DateTime::parse_from_rfc3339(value).map(Timestamp::Offset))
        .ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn activity_date_uses_the_local_calendar_for_offset_timestamps() {
        let utc: chrono::DateTime<chrono::Utc> = "2026-02-03T23:30:00Z".parse().unwrap();
        let expected = Some(utc.with_timezone(&chrono::Local).date_naive());
        assert_eq!(local_activity_date("2026-02-03T23:30:00Z"), expected);
        assert_eq!(local_activity_date("2026-02-04T07:30:00+08:00"), expected);
        assert_eq!(
            local_activity_date("2026-02-04T07:30:00"),
            chrono::NaiveDate::from_ymd_opt(2026, 2, 4)
        );
        assert_eq!(local_activity_date("unknown"), None);
    }

    fn meta(entries: &[(&str, Option<&str>)]) -> HashMap<String, TagMeta> {
        entries
            .iter()
            .map(|(tag, at)| {
                (
                    (*tag).to_string(),
                    TagMeta {
                        added_at: at.map(str::to_string),
                    },
                )
            })
            .collect()
    }

    fn tags(values: &[&str]) -> Vec<String> {
        values.iter().map(|t| (*t).to_string()).collect()
    }

    /// 跨语言守卫：后端（`libs/core/wing/session/tags.py`）的 `PIN_TAG` 与这里的
    /// 常量必须一致——自动归档的豁免靠它，一侧改名另一侧就静默失效（用户会话
    /// 半夜被扫进归档区）。仓库里唯一的跨语言契约测试。
    #[test]
    fn pin_tag_matches_the_backend_reserved_tag() {
        let backend = std::fs::read_to_string(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../libs/core/wing/session/tags.py"
        ))
        .expect("backend tags.py (tests run from the repo checkout)");
        assert!(
            backend.contains(&format!("PIN_TAG = {PIN_TAG:?}")),
            "backend PIN_TAG drifted from {PIN_TAG:?} — update both sides together"
        );
    }

    #[test]
    fn pinned_is_the_bare_tag() {
        assert!(is_pinned(&tags(&["pin"])));
        assert!(is_pinned(&tags(&["task=x", "pin"])));
        assert!(!is_pinned(&tags(&["pinned"]))); // 不做前缀 / 语义匹配
        assert!(!is_pinned(&[]));
    }

    #[test]
    fn tag_ops_pick_add_or_remove_by_target_state() {
        assert_eq!(
            pin_tag_ops(true),
            (Some(vec!["pin".to_string()]), None),
            "点 ✧ 要的是 add"
        );
        assert_eq!(
            pin_tag_ops(false),
            (None, Some(vec!["pin".to_string()])),
            "点 ✦ 要的是 remove"
        );
    }

    #[test]
    fn added_at_comes_from_the_generic_tag_record() {
        let records = meta(&[("pin", Some("2026-10-05T21:30:12.000001"))]);
        assert_eq!(pin_added_at(&records), Some("2026-10-05T21:30:12.000001"));
        // 记录缺失 / 时间为空 = 未知（不是错误）。
        assert_eq!(pin_added_at(&meta(&[])), None);
        assert_eq!(pin_added_at(&meta(&[("pin", None)])), None);
    }

    #[test]
    fn pinned_sorts_first_and_newer_pin_sorts_earlier() {
        let mut rows = [
            ("a-unpinned", false, None),
            ("b-old-pin", true, Some("2026-10-05T09:00:00")),
            ("c-unpinned", false, None),
            ("d-new-pin", true, Some("2026-10-06T09:00:00")),
        ];
        rows.sort_by_cached_key(|(_, pinned, at)| pin_key(*pinned, *at));
        let order: Vec<&str> = rows.iter().map(|(name, ..)| *name).collect();
        assert_eq!(
            order,
            ["d-new-pin", "b-old-pin", "a-unpinned", "c-unpinned"]
        );
    }

    #[test]
    fn unknown_time_pins_sort_after_timed_pins() {
        let mut rows = [
            ("unknown", true, None),
            ("timed", true, Some("2026-10-05T09:00:00")),
            ("garbage", true, Some("not-a-time")),
        ];
        rows.sort_by_cached_key(|(_, pinned, at)| pin_key(*pinned, *at));
        let order: Vec<&str> = rows.iter().map(|(name, ..)| *name).collect();
        // 有时间的在前；未知与不可解析都排在后面，且互相保持原序（稳定）。
        assert_eq!(order, ["timed", "unknown", "garbage"]);
    }

    #[test]
    fn unpinned_rows_keep_their_original_order() {
        let mut rows = [
            ("first", false, None),
            ("second", false, Some("2026-10-05T09:00:00")),
            ("third", false, None),
        ];
        rows.sort_by_cached_key(|(_, pinned, at)| pin_key(*pinned, *at));
        let order: Vec<&str> = rows.iter().map(|(name, ..)| *name).collect();
        assert_eq!(order, ["first", "second", "third"]);
    }

    #[test]
    fn rfc3339_timestamps_compare_by_instant() {
        let mut rows = [
            ("early", true, Some("2026-10-05T09:00:00+08:00")),
            ("late", true, Some("2026-10-05T03:00:00Z")),
        ];
        rows.sort_by_cached_key(|(_, pinned, at)| pin_key(*pinned, *at));
        let order: Vec<&str> = rows.iter().map(|(name, ..)| *name).collect();
        // 03:00Z = 11:00+08:00，晚于 09:00+08:00。
        assert_eq!(order, ["late", "early"]);
    }
}
