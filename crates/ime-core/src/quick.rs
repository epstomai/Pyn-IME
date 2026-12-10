//! Quick input: built-in date / time / weekday codes (`rq`, `sj`, `xq`), `v` + digits Chinese
//! numerals, and user custom phrases (Rime `custom_phrase.txt` format).
//!
//! Pure functions: the caller supplies the local time, so the engine stays zero-dependency and
//! deterministic in tests. Quick candidates always consume the whole key string and must never be
//! learned by the caller (dates change; phrases are already the user's own).
//!
//! User-facing description: `docs/quick-input.md`.

use std::io;
use std::path::Path;

/// Local wall-clock time supplied by the caller (`GetLocalTime` on Windows, `Calendar` on Android).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LocalDateTime {
    pub year: i32,
    /// 1..=12
    pub month: u8,
    /// 1..=31
    pub day: u8,
    /// 0..=23
    pub hour: u8,
    /// 0..=59
    pub minute: u8,
    /// 0..=59
    pub second: u8,
    /// 0 = Sunday ... 6 = Saturday (`GetLocalTime`'s `wDayOfWeek`; Android's
    /// `Calendar.DAY_OF_WEEK - 1`). Any other value is computed from the date.
    pub weekday: u8,
}

impl LocalDateTime {
    /// A wall-clock time whose weekday is computed from the date (proleptic Gregorian calendar).
    pub fn new(year: i32, month: u8, day: u8, hour: u8, minute: u8, second: u8) -> Self {
        Self {
            year,
            month,
            day,
            hour,
            minute,
            second,
            weekday: day_of_week(year, month, day) as u8,
        }
    }
}

/// Which quick-candidate sources are enabled (mirrors `ImeConfig::quick_input` / `custom_phrases`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QuickOptions {
    /// `rq` / `sj` / `xq` and `v` + digits.
    pub builtin: bool,
    /// Entries from [`CustomPhrases`].
    pub phrases: bool,
}

impl Default for QuickOptions {
    fn default() -> Self {
        Self {
            builtin: true,
            phrases: true,
        }
    }
}

/// One quick candidate for the complete key string.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuickCandidate {
    pub text: String,
    /// 0-based slot where the caller inserts it into the engine's candidate list (clamped to the
    /// list length; duplicates of an engine candidate replace nothing and are skipped by the
    /// caller). `v`-mode results start at 0 because the engine has no candidates for them.
    pub position: usize,
}

/// User phrases parsed from a Rime `custom_phrase.txt` style file: `text<TAB>code[<TAB>weight]`
/// lines, `#` comments, and an optional YAML header that ends with a `...` line. Text may contain
/// placeholders `$date` (2026-12-09), `$cdate` (2026年12月9日), `$time` (14:05) and `$weekday`
/// (星期三); `$$` is a literal `$`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CustomPhrases {
    entries: Vec<PhraseEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PhraseEntry {
    code: String,
    text: String,
    weight: i64,
}

impl CustomPhrases {
    /// Parses the file content; malformed lines are skipped. A UTF-8 BOM and CRLF line ends are
    /// fine. Lines before a `...` line are an ignored YAML header unless one of them is a phrase.
    pub fn parse(text: &str) -> Self {
        let text = text.strip_prefix('\u{feff}').unwrap_or(text);
        let lines: Vec<&str> = text.split('\n').map(|l| l.trim_end_matches('\r')).collect();
        let body = match yaml_header_end(&lines) {
            Some(end) => &lines[end + 1..],
            None => &lines[..],
        };
        let mut entries: Vec<PhraseEntry> =
            body.iter().copied().filter_map(parse_phrase_line).collect();
        // Stable: equal weights keep the file order.
        entries.sort_by(|a, b| a.code.cmp(&b.code).then_with(|| b.weight.cmp(&a.weight)));
        Self { entries }
    }

    /// Loads and parses `path`. A missing file is an empty set, not an error.
    pub fn load(path: &Path) -> io::Result<Self> {
        match std::fs::read(path) {
            Ok(bytes) => Ok(Self::parse(&String::from_utf8_lossy(&bytes))),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e),
        }
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Phrases whose code is exactly `code`, heaviest first.
    fn lookup(&self, code: &str) -> &[PhraseEntry] {
        let start = self.entries.partition_point(|e| e.code.as_str() < code);
        let len = self.entries[start..].partition_point(|e| e.code == code);
        &self.entries[start..start + len]
    }
}

/// Index of the `...` line that ends an optional YAML header, if no line before it is a phrase.
fn yaml_header_end(lines: &[&str]) -> Option<usize> {
    let end = lines.iter().position(|l| l.trim_end() == "...")?;
    lines[..end]
        .iter()
        .all(|l| parse_phrase_line(l).is_none())
        .then_some(end)
}

/// `text<TAB>code[<TAB>weight]`. The code is lowercased and loses its spaces; a missing or empty
/// weight is 0, a non-numeric one makes the line malformed.
fn parse_phrase_line(line: &str) -> Option<PhraseEntry> {
    if line.trim().is_empty() || line.trim_start().starts_with('#') {
        return None;
    }
    let mut cols = line.split('\t');
    let text = cols.next()?.trim_matches(|c: char| c.is_ascii_whitespace());
    let code: String = cols
        .next()?
        .chars()
        .filter(|c| !c.is_whitespace())
        .map(|c| c.to_ascii_lowercase())
        .collect();
    let weight = match cols.next().map(str::trim) {
        None | Some("") => 0,
        Some(w) => parse_weight(w)?,
    };
    if text.is_empty() || code.is_empty() {
        return None;
    }
    Some(PhraseEntry {
        code,
        text: text.to_owned(),
        weight,
    })
}

fn parse_weight(w: &str) -> Option<i64> {
    if let Ok(weight) = w.parse::<i64>() {
        return Some(weight);
    }
    let weight = w.parse::<f64>().ok().filter(|f| f.is_finite())?;
    // `as` saturates.
    Some(weight.round() as i64)
}

/// `v` followed by digits with at most one `.` (`v2026`, `v3.14`): in this mode digits are input,
/// not candidate-selection keys.
pub fn is_v_mode(keys: &str) -> bool {
    let Some(rest) = keys.strip_prefix('v') else {
        return false;
    };
    rest.as_bytes().first().is_some_and(u8::is_ascii_digit)
        && rest.bytes().all(|b| b.is_ascii_digit() || b == b'.')
        && rest.bytes().filter(|&b| b == b'.').count() <= 1
}

/// Quick candidates for the complete raw key string (lowercase pinyin letters, or `v` + digits).
///
/// Order and slots, meant to be inserted one after another:
/// - custom phrases whose code equals the keys, heaviest first, from slot 0;
/// - `rq` (date), `sj` (time), `xq` (weekday) right after the engine's first candidate, i.e.
///   from slot 1 (behind any phrases), so the normal abbreviation top-1 stays in front;
/// - `v` + digits from slot 0 (behind any phrases): Chinese numerals, capital numerals, a
///   capital amount of money, the digit-by-digit reading and the digits as typed.
///
/// Texts are unique; the output depends only on the arguments.
pub fn quick_candidates(
    keys: &str,
    now: &LocalDateTime,
    phrases: &CustomPhrases,
    opts: QuickOptions,
) -> Vec<QuickCandidate> {
    let mut texts: Vec<String> = Vec::new();
    if opts.phrases && !keys.is_empty() {
        for entry in phrases.lookup(&keys.to_ascii_lowercase()) {
            push_unique(&mut texts, expand_placeholders(&entry.text, now));
        }
    }
    let phrase_count = texts.len();
    let mut first_builtin_slot = phrase_count + 1;
    if opts.builtin {
        let builtin = if is_v_mode(keys) {
            // The engine has no candidates of its own here.
            first_builtin_slot = phrase_count;
            number_candidates(&keys[1..])
        } else {
            match keys {
                "rq" => date_candidates(now),
                "sj" => time_candidates(now),
                "xq" => weekday_candidates(now),
                _ => Vec::new(),
            }
        };
        for text in builtin {
            push_unique(&mut texts, text);
        }
    }
    texts
        .into_iter()
        .enumerate()
        .map(|(i, text)| QuickCandidate {
            text,
            position: if i < phrase_count {
                i
            } else {
                first_builtin_slot + (i - phrase_count)
            },
        })
        .collect()
}

fn push_unique(texts: &mut Vec<String>, text: String) {
    if !texts.contains(&text) {
        texts.push(text);
    }
}

const WEEKDAY_NAMES: [&str; 7] = ["日", "一", "二", "三", "四", "五", "六"];

/// Digits for readings such as years: 二〇二六.
const DIGIT_READING: [char; 10] = ['〇', '一', '二', '三', '四', '五', '六', '七', '八', '九'];

const GROUP_UNITS: [&str; 3] = ["", "万", "亿"];

/// Integers up to 9999亿9999万9999 get numerals; longer ones are only offered as typed.
const MAX_NUMERAL_DIGITS: usize = 12;

struct NumeralStyle {
    digits: [char; 10],
    /// 十 / 百 / 千
    units: [char; 3],
    /// 十 rather than 一十 at the very start (lowercase numerals only).
    drop_leading_one: bool,
}

const LOWER: NumeralStyle = NumeralStyle {
    digits: ['零', '一', '二', '三', '四', '五', '六', '七', '八', '九'],
    units: ['十', '百', '千'],
    drop_leading_one: true,
};

const UPPER: NumeralStyle = NumeralStyle {
    digits: ['零', '壹', '贰', '叁', '肆', '伍', '陆', '柒', '捌', '玖'],
    units: ['拾', '佰', '仟'],
    drop_leading_one: false,
};

/// 2026年12月9日 (`$cdate`)
fn chinese_date(now: &LocalDateTime) -> String {
    format!("{}年{}月{}日", now.year, now.month, now.day)
}

/// 2026-12-09 (`$date`)
fn iso_date(now: &LocalDateTime) -> String {
    format!("{:04}-{:02}-{:02}", now.year, now.month, now.day)
}

/// 14:05 (`$time`)
fn clock(now: &LocalDateTime) -> String {
    format!("{:02}:{:02}", now.hour, now.minute)
}

/// 星期三 (`$weekday`)
fn weekday_name(now: &LocalDateTime) -> String {
    format!("星期{}", WEEKDAY_NAMES[weekday_index(now)])
}

fn date_candidates(now: &LocalDateTime) -> Vec<String> {
    vec![
        chinese_date(now),
        iso_date(now),
        format!("{}/{}/{}", now.year, now.month, now.day),
        format!(
            "{}年{}月{}日",
            digit_reading(&now.year.to_string()),
            integer_numeral(u64::from(now.month), &LOWER),
            integer_numeral(u64::from(now.day), &LOWER)
        ),
    ]
}

fn time_candidates(now: &LocalDateTime) -> Vec<String> {
    let hour = now.hour;
    let (period, hour12) = match hour {
        0..=5 => ("凌晨", hour),
        6..=11 => ("上午", hour),
        12 => ("中午", hour),
        13..=17 => ("下午", hour - 12),
        _ => ("晚上", hour.saturating_sub(12)),
    };
    vec![
        clock(now),
        format!("{:02}:{:02}:{:02}", now.hour, now.minute, now.second),
        format!("{period}{hour12}点{:02}分", now.minute),
    ]
}

fn weekday_candidates(now: &LocalDateTime) -> Vec<String> {
    let name = WEEKDAY_NAMES[weekday_index(now)];
    vec![format!("星期{name}"), format!("周{name}")]
}

/// The caller's weekday, or one computed from the date when it is out of range.
fn weekday_index(now: &LocalDateTime) -> usize {
    if now.weekday <= 6 {
        usize::from(now.weekday)
    } else {
        day_of_week(now.year, now.month, now.day)
    }
}

/// 0 = Sunday, proleptic Gregorian calendar (Sakamoto's method).
fn day_of_week(year: i32, month: u8, day: u8) -> usize {
    const OFFSETS: [i32; 12] = [0, 3, 2, 5, 0, 3, 5, 1, 4, 6, 2, 4];
    let month = usize::from(month.clamp(1, 12));
    let y = if month < 3 { year - 1 } else { year };
    let days = y + y.div_euclid(4) - y.div_euclid(100)
        + y.div_euclid(400)
        + OFFSETS[month - 1]
        + i32::from(day);
    days.rem_euclid(7) as usize
}

/// Expands `$date`, `$cdate`, `$time`, `$weekday` and `$$`; any other `$` stays as written.
fn expand_placeholders(text: &str, now: &LocalDateTime) -> String {
    if !text.contains('$') {
        return text.to_owned();
    }
    let mut out = String::with_capacity(text.len() + 16);
    let mut rest = text;
    while let Some(i) = rest.find('$') {
        out.push_str(&rest[..i]);
        let tail = &rest[i..];
        let (expansion, used) = if tail.starts_with("$$") {
            ("$".to_owned(), 2)
        } else if tail.starts_with("$weekday") {
            (weekday_name(now), "$weekday".len())
        } else if tail.starts_with("$cdate") {
            (chinese_date(now), "$cdate".len())
        } else if tail.starts_with("$date") {
            (iso_date(now), "$date".len())
        } else if tail.starts_with("$time") {
            (clock(now), "$time".len())
        } else {
            ("$".to_owned(), 1)
        };
        out.push_str(&expansion);
        rest = &tail[used..];
    }
    out.push_str(rest);
    out
}

/// Readings of the digits after `v` (`123`, `3.14`; a trailing `.` is ignored).
fn number_candidates(num: &str) -> Vec<String> {
    let num = num.strip_suffix('.').unwrap_or(num);
    let (int_part, frac_part) = num.split_once('.').unwrap_or((num, ""));
    let int_digits = int_part.trim_start_matches('0');
    if int_digits.len() > MAX_NUMERAL_DIGITS
        || !int_part.bytes().all(|b| b.is_ascii_digit())
        || !frac_part.bytes().all(|b| b.is_ascii_digit())
    {
        return vec![num.to_owned()];
    }
    let value = int_digits.parse::<u64>().unwrap_or(0);
    let frac: Vec<usize> = frac_part.bytes().map(|b| usize::from(b - b'0')).collect();
    let lower = integer_numeral(value, &LOWER);
    let upper = integer_numeral(value, &UPPER);
    let mut out = Vec::new();
    if frac.is_empty() {
        push_unique(&mut out, lower);
        push_unique(&mut out, upper);
        push_unique(&mut out, money_amount(value, 0, 0));
        if int_part.len() >= 2 {
            push_unique(&mut out, digit_reading(int_part));
        }
    } else {
        let frac_lower: String = frac.iter().map(|&d| LOWER.digits[d]).collect();
        let frac_upper: String = frac.iter().map(|&d| UPPER.digits[d]).collect();
        push_unique(&mut out, format!("{lower}点{frac_lower}"));
        push_unique(&mut out, format!("{upper}点{frac_upper}"));
        if frac.len() <= 2 {
            let fen = frac.get(1).copied().unwrap_or(0);
            push_unique(&mut out, money_amount(value, frac[0], fen));
        }
    }
    push_unique(&mut out, num.to_owned());
    out
}

/// 二〇二六 (non-digits are kept).
fn digit_reading(digits: &str) -> String {
    digits
        .chars()
        .map(|c| match c.to_digit(10) {
            Some(d) => DIGIT_READING[d as usize],
            None => c,
        })
        .collect()
}

/// `n` (below 10^12) in Chinese numerals: 一百二十三, 十万零一十, 一亿零一; capitals keep the
/// leading 壹 of 壹拾.
fn integer_numeral(n: u64, style: &NumeralStyle) -> String {
    if n == 0 {
        return style.digits[0].to_string();
    }
    let mut groups = Vec::new();
    let mut rest = n;
    while rest > 0 {
        groups.push((rest % 10_000) as usize);
        rest /= 10_000;
    }
    let mut out = String::new();
    let mut zero_pending = false;
    for (index, &group) in groups.iter().enumerate().rev() {
        if group == 0 {
            zero_pending = !out.is_empty();
            continue;
        }
        if !out.is_empty() && (zero_pending || group < 1000) {
            out.push(style.digits[0]);
        }
        push_group(&mut out, group, style);
        out.push_str(GROUP_UNITS.get(index).copied().unwrap_or(""));
        zero_pending = false;
    }
    if style.drop_leading_one && out.starts_with("一十") {
        out.remove(0);
    }
    out
}

/// One group of four digits (1..=9999) without its group unit; inner zeros become one 零.
fn push_group(out: &mut String, group: usize, style: &NumeralStyle) {
    let digits = [group / 1000, group / 100 % 10, group / 10 % 10, group % 10];
    let mut started = false;
    let mut zero_pending = false;
    for (i, &d) in digits.iter().enumerate() {
        if d == 0 {
            zero_pending = started;
            continue;
        }
        if zero_pending {
            out.push(style.digits[0]);
            zero_pending = false;
        }
        out.push(style.digits[d]);
        if i < 3 {
            out.push(style.units[2 - i]);
        }
        started = true;
    }
}

/// Capital amount of money: 壹佰贰拾叁元肆角伍分, 壹佰元整, 壹元零伍分, 伍角, 零元整.
fn money_amount(yuan: u64, jiao: usize, fen: usize) -> String {
    let mut out = String::new();
    if yuan > 0 {
        out.push_str(&integer_numeral(yuan, &UPPER));
        out.push('元');
    }
    match (jiao, fen) {
        (0, 0) => {
            if yuan == 0 {
                out.push_str("零元");
            }
            out.push('整');
        }
        (jiao, 0) => {
            out.push(UPPER.digits[jiao]);
            out.push('角');
        }
        (0, fen) => {
            if yuan > 0 {
                out.push('零');
            }
            out.push(UPPER.digits[fen]);
            out.push('分');
        }
        (jiao, fen) => {
            out.push(UPPER.digits[jiao]);
            out.push('角');
            out.push(UPPER.digits[fen]);
            out.push('分');
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(year: i32, month: u8, day: u8, hour: u8, minute: u8, second: u8) -> LocalDateTime {
        LocalDateTime::new(year, month, day, hour, minute, second)
    }

    /// Wednesday, 2026-12-09 14:05:33.
    fn now() -> LocalDateTime {
        at(2026, 12, 9, 14, 5, 33)
    }

    fn texts(keys: &str, at: &LocalDateTime, phrases: &CustomPhrases) -> Vec<String> {
        quick_candidates(keys, at, phrases, QuickOptions::default())
            .into_iter()
            .map(|c| c.text)
            .collect()
    }

    fn builtin(keys: &str) -> Vec<String> {
        texts(keys, &now(), &CustomPhrases::default())
    }

    fn positions(keys: &str, phrases: &CustomPhrases) -> Vec<usize> {
        quick_candidates(keys, &now(), phrases, QuickOptions::default())
            .into_iter()
            .map(|c| c.position)
            .collect()
    }

    #[test]
    fn weekday_from_date_matches_known_days() {
        assert_eq!(day_of_week(2026, 12, 9), 3);
        assert_eq!(day_of_week(2024, 2, 29), 4);
        assert_eq!(day_of_week(2000, 1, 1), 6);
        assert_eq!(day_of_week(2026, 12, 13), 0);
        assert_eq!(day_of_week(1900, 3, 1), 4);
    }

    #[test]
    fn date_time_and_weekday_sit_behind_the_engine_top1() {
        assert_eq!(
            builtin("rq"),
            [
                "2026年12月9日",
                "2026-12-09",
                "2026/12/9",
                "二〇二六年十二月九日"
            ]
        );
        assert_eq!(positions("rq", &CustomPhrases::default()), [1, 2, 3, 4]);
        assert_eq!(builtin("sj"), ["14:05", "14:05:33", "下午2点05分"]);
        assert_eq!(builtin("xq"), ["星期三", "周三"]);
        assert_eq!(positions("xq", &CustomPhrases::default()), [1, 2]);
        assert!(builtin("r").is_empty() && builtin("rqi").is_empty() && builtin("").is_empty());
    }

    #[test]
    fn leap_day_midnight_noon_and_sunday() {
        let none = CustomPhrases::default();
        let leap = at(2024, 2, 29, 0, 5, 9);
        assert_eq!(
            texts("rq", &leap, &none),
            [
                "2024年2月29日",
                "2024-02-29",
                "2024/2/29",
                "二〇二四年二月二十九日"
            ]
        );
        assert_eq!(
            texts("sj", &leap, &none),
            ["00:05", "00:05:09", "凌晨0点05分"]
        );
        assert_eq!(texts("xq", &leap, &none), ["星期四", "周四"]);

        let noon = at(2025, 10, 10, 12, 0, 0);
        assert_eq!(
            texts("sj", &noon, &none),
            ["12:00", "12:00:00", "中午12点00分"]
        );
        assert_eq!(texts("rq", &noon, &none)[3], "二〇二五年十月十日");
        let morning = at(2025, 1, 31, 9, 30, 0);
        assert_eq!(texts("sj", &morning, &none)[2], "上午9点30分");
        assert_eq!(texts("rq", &morning, &none)[3], "二〇二五年一月三十一日");
        let night = at(2025, 1, 1, 23, 59, 59);
        assert_eq!(texts("sj", &night, &none)[2], "晚上11点59分");
        let one_pm = at(2025, 1, 1, 13, 0, 0);
        assert_eq!(texts("sj", &one_pm, &none)[2], "下午1点00分");

        let sunday = at(2026, 12, 13, 8, 0, 0);
        assert_eq!(sunday.weekday, 0);
        assert_eq!(texts("xq", &sunday, &none), ["星期日", "周日"]);
        // An out-of-range weekday from the caller is computed from the date instead.
        let unknown = LocalDateTime {
            weekday: 9,
            ..sunday
        };
        assert_eq!(texts("xq", &unknown, &none), ["星期日", "周日"]);
    }

    #[test]
    fn v_mode_detection() {
        for keys in ["v1", "v2026", "v3.14", "v0", "v10.", "v007"] {
            assert!(is_v_mode(keys), "{keys}");
        }
        for keys in ["v", "v.5", "va1", "v1.2.3", "x123", "123", "v1a"] {
            assert!(!is_v_mode(keys), "{keys}");
        }
    }

    #[test]
    fn v_digits_become_chinese_numerals() {
        assert_eq!(
            builtin("v123"),
            [
                "一百二十三",
                "壹佰贰拾叁",
                "壹佰贰拾叁元整",
                "一二三",
                "123"
            ]
        );
        assert_eq!(
            positions("v123", &CustomPhrases::default()),
            [0, 1, 2, 3, 4]
        );
        assert_eq!(builtin("v10"), ["十", "壹拾", "壹拾元整", "一〇", "10"]);
        assert_eq!(
            builtin("v2026"),
            [
                "二千零二十六",
                "贰仟零贰拾陆",
                "贰仟零贰拾陆元整",
                "二〇二六",
                "2026"
            ]
        );
        assert_eq!(builtin("v7"), ["七", "柒", "柒元整", "7"]);
        assert_eq!(builtin("v0"), ["零", "零元整", "0"]);
        assert_eq!(builtin("v007")[..2], ["七", "柒"]);
        assert_eq!(builtin("v007")[3], "〇〇七");

        let lower = |n: u64| integer_numeral(n, &LOWER);
        assert_eq!(lower(15), "十五");
        assert_eq!(lower(20), "二十");
        assert_eq!(lower(100), "一百");
        assert_eq!(lower(110), "一百一十");
        assert_eq!(lower(1001), "一千零一");
        assert_eq!(lower(1010), "一千零一十");
        assert_eq!(lower(10_000), "一万");
        assert_eq!(lower(10_001), "一万零一");
        assert_eq!(lower(100_010), "十万零一十");
        assert_eq!(lower(150_000), "十五万");
        assert_eq!(lower(10_000_000), "一千万");
        assert_eq!(lower(100_000_000), "一亿");
        assert_eq!(lower(100_000_001), "一亿零一");
        assert_eq!(lower(100_010_000), "一亿零一万");
        assert_eq!(lower(101_000_000), "一亿零一百万");
        assert_eq!(lower(110_001_000), "一亿一千万一千");
        assert_eq!(lower(1_000_000_000), "十亿");
        assert_eq!(
            lower(999_999_999_999),
            "九千九百九十九亿九千九百九十九万九千九百九十九"
        );
        assert_eq!(integer_numeral(100_010, &UPPER), "壹拾万零壹拾");
        assert_eq!(integer_numeral(200_300_004, &UPPER), "贰亿零叁拾万零肆");

        // Up to 亿 (twelve digits); longer numbers are only offered as typed.
        assert_eq!(builtin("v999999999999")[0], lower(999_999_999_999));
        assert_eq!(builtin("v1000000000000"), ["1000000000000"]);
        assert_eq!(builtin("v1000000000000.5"), ["1000000000000.5"]);
        // Leading zeros do not count.
        assert_eq!(builtin("v000999999999999")[0], lower(999_999_999_999));
    }

    #[test]
    fn v_decimals_and_money() {
        assert_eq!(
            builtin("v3.14"),
            ["三点一四", "叁点壹肆", "叁元壹角肆分", "3.14"]
        );
        assert_eq!(
            builtin("v123.45"),
            [
                "一百二十三点四五",
                "壹佰贰拾叁点肆伍",
                "壹佰贰拾叁元肆角伍分",
                "123.45"
            ]
        );
        assert_eq!(builtin("v10.05")[0], "十点零五");
        assert_eq!(builtin("v1.05")[2], "壹元零伍分");
        assert_eq!(builtin("v100.5")[2], "壹佰元伍角");
        assert_eq!(builtin("v0.5"), ["零点五", "零点伍", "伍角", "0.5"]);
        assert_eq!(builtin("v0.05")[2], "伍分");
        assert_eq!(builtin("v1000000.00")[2], "壹佰万元整");
        // More than two decimals: no amount of money.
        assert_eq!(
            builtin("v3.14159"),
            ["三点一四一五九", "叁点壹肆壹伍玖", "3.14159"]
        );
        // A trailing point is still being typed.
        assert_eq!(builtin("v12."), builtin("v12"));
    }

    #[test]
    fn custom_phrases_parse_rime_files_tolerantly() {
        let file = "\u{feff}# Rime table\r\n\
            #@/db_name\tcustom_phrase.txt\r\n\
            ---\r\n\
            name: custom_phrase\r\n\
            version: \"1\"\r\n\
            ...\r\n\
            \r\n\
            我的邮箱是 someone@example.com\tyx\t5\r\n\
            今天是$cdate，$weekday\tjt\r\n\
            现在 $time，花了 $$5，$unknown\tsj\t1\r\n\
            没有编码的坏行\r\n\
            \tyx\r\n\
            空编码\t \r\n\
            权重不对\tyx\tabc\r\n\
            低权重\tyx\t1\r\n\
            高权重\tYX\t10\r\n\
            小数权重\tyx\t2.6\r\n\
            分开写的编码\tni hao\r\n\
            # 注释\tyx\t99\r\n\
            同权重在后\tyx\t5\r\n";
        let phrases = CustomPhrases::parse(file);
        assert_eq!(phrases.len(), 8);
        assert!(!phrases.is_empty());

        assert_eq!(
            texts("yx", &now(), &phrases),
            [
                "高权重",
                "我的邮箱是 someone@example.com",
                "同权重在后",
                "小数权重",
                "低权重"
            ]
        );
        assert_eq!(positions("yx", &phrases), [0, 1, 2, 3, 4]);
        assert_eq!(
            texts("jt", &now(), &phrases),
            ["今天是2026年12月9日，星期三"]
        );
        assert_eq!(texts("nihao", &now(), &phrases), ["分开写的编码"]);
        // Exact codes only.
        assert!(texts("y", &now(), &phrases).is_empty());
        assert!(texts("yxx", &now(), &phrases).is_empty());

        // Phrases first, then the built-in times behind the engine's first candidate.
        assert_eq!(
            texts("sj", &now(), &phrases),
            [
                "现在 14:05，花了 $5，$unknown",
                "14:05",
                "14:05:33",
                "下午2点05分"
            ]
        );
        assert_eq!(positions("sj", &phrases), [0, 2, 3, 4]);
    }

    #[test]
    fn yaml_header_needs_its_end_line_and_never_eats_phrases() {
        // No `...` line: nothing is treated as a header.
        let phrases = CustomPhrases::parse("---\nname: x\n你好\tnh\n");
        assert_eq!(texts("nh", &now(), &phrases), ["你好"]);
        // Phrases before a stray `...` line are kept.
        let phrases = CustomPhrases::parse("你好\tnh\n...\n再见\tzj\n");
        assert_eq!(phrases.len(), 2);
        // LF only, no trailing newline.
        let phrases = CustomPhrases::parse("name: x\n...\n日期 $date\trq");
        assert_eq!(texts("rq", &now(), &phrases)[0], "日期 2026-12-09");
        assert_eq!(positions("rq", &phrases), [0, 2, 3, 4, 5]);
    }

    #[test]
    fn options_switch_sources_off_and_duplicates_collapse() {
        let phrases = CustomPhrases::parse("2026-12-09\trq\n一百二十三\tv123\n");
        let off = QuickOptions {
            builtin: false,
            phrases: false,
        };
        assert!(quick_candidates("rq", &now(), &phrases, off).is_empty());
        let only_phrases = QuickOptions {
            builtin: false,
            phrases: true,
        };
        let out = quick_candidates("v123", &now(), &phrases, only_phrases);
        assert_eq!(
            out,
            [QuickCandidate {
                text: "一百二十三".into(),
                position: 0
            }]
        );
        let only_builtin = QuickOptions {
            builtin: true,
            phrases: false,
        };
        assert_eq!(
            quick_candidates("rq", &now(), &phrases, only_builtin).len(),
            4
        );

        // A phrase equal to a built-in candidate is listed once, as the phrase.
        assert_eq!(
            texts("rq", &now(), &phrases),
            [
                "2026-12-09",
                "2026年12月9日",
                "2026/12/9",
                "二〇二六年十二月九日"
            ]
        );
        assert_eq!(positions("rq", &phrases), [0, 2, 3, 4]);
        assert_eq!(
            texts("v123", &now(), &phrases)[..2],
            ["一百二十三", "壹佰贰拾叁"]
        );
        assert_eq!(positions("v123", &phrases), [0, 1, 2, 3, 4]);
    }

    #[test]
    fn load_reads_files_and_treats_missing_ones_as_empty() {
        let dir = std::env::temp_dir().join(format!("pyn_quick_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        assert!(CustomPhrases::load(&dir.join("missing.txt"))
            .unwrap()
            .is_empty());
        let path = dir.join("custom_phrases.txt");
        std::fs::write(&path, "\u{feff}签名\tqm\r\n".as_bytes()).unwrap();
        let phrases = CustomPhrases::load(&path).unwrap();
        assert_eq!(texts("qm", &now(), &phrases), ["签名"]);
        assert!(CustomPhrases::load(&dir).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
