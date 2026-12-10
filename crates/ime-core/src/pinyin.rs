//! Standard Mandarin pinyin syllable inventory, key packing, and ambiguous DAG segmentation.

pub type SyllableId = u16;

/// Complete 415 standard toneless Mandarin syllables (ü written as `v`), sorted lexicographically.
/// Standalone nasal interjections (`hm`, `m`, `n`, `ng`) are excluded so abbreviations stay unambiguous.
pub const SYLLABLES: [&str; 415] = [
    "a", "ai", "an", "ang", "ao", "ba", "bai", "ban", "bang", "bao", "bei", "ben", "beng", "bi",
    "bian", "biang", "biao", "bie", "bin", "bing", "bo", "bu", "ca", "cai", "can", "cang", "cao", "ce",
    "cei", "cen", "ceng", "cha", "chai", "chan", "chang", "chao", "che", "chen", "cheng", "chi", "chong", "chou",
    "chu", "chua", "chuai", "chuan", "chuang", "chui", "chun", "chuo", "ci", "cong", "cou", "cu", "cuan", "cui",
    "cun", "cuo", "da", "dai", "dan", "dang", "dao", "de", "dei", "den", "deng", "di", "dia", "dian",
    "diao", "die", "ding", "diu", "dong", "dou", "du", "duan", "dui", "dun", "duo", "e", "ei", "en",
    "eng", "er", "fa", "fan", "fang", "fei", "fen", "feng", "fiao", "fo", "fou", "fu", "ga", "gai",
    "gan", "gang", "gao", "ge", "gei", "gen", "geng", "gong", "gou", "gu", "gua", "guai", "guan", "guang",
    "gui", "gun", "guo", "ha", "hai", "han", "hang", "hao", "he", "hei", "hen", "heng", "hong", "hou",
    "hu", "hua", "huai", "huan", "huang", "hui", "hun", "huo", "ji", "jia", "jian", "jiang", "jiao", "jie",
    "jin", "jing", "jiong", "jiu", "ju", "juan", "jue", "jun", "ka", "kai", "kan", "kang", "kao", "ke",
    "kei", "ken", "keng", "kong", "kou", "ku", "kua", "kuai", "kuan", "kuang", "kui", "kun", "kuo", "la",
    "lai", "lan", "lang", "lao", "le", "lei", "leng", "li", "lia", "lian", "liang", "liao", "lie", "lin",
    "ling", "liu", "lo", "long", "lou", "lu", "luan", "lun", "luo", "lv", "lve", "ma", "mai", "man",
    "mang", "mao", "me", "mei", "men", "meng", "mi", "mian", "miao", "mie", "min", "ming", "miu", "mo",
    "mou", "mu", "na", "nai", "nan", "nang", "nao", "ne", "nei", "nen", "neng", "ni", "nian", "niang",
    "niao", "nie", "nin", "ning", "niu", "nong", "nou", "nu", "nuan", "nun", "nuo", "nv", "nve", "o",
    "ou", "pa", "pai", "pan", "pang", "pao", "pei", "pen", "peng", "pi", "pian", "piao", "pie", "pin",
    "ping", "po", "pou", "pu", "qi", "qia", "qian", "qiang", "qiao", "qie", "qin", "qing", "qiong", "qiu",
    "qu", "quan", "que", "qun", "ran", "rang", "rao", "re", "ren", "reng", "ri", "rong", "rou", "ru",
    "rua", "ruan", "rui", "run", "ruo", "sa", "sai", "san", "sang", "sao", "se", "sen", "seng", "sha",
    "shai", "shan", "shang", "shao", "she", "shei", "shen", "sheng", "shi", "shou", "shu", "shua", "shuai", "shuan",
    "shuang", "shui", "shun", "shuo", "si", "song", "sou", "su", "suan", "sui", "sun", "suo", "ta", "tai",
    "tan", "tang", "tao", "te", "tei", "teng", "ti", "tian", "tiao", "tie", "ting", "tong", "tou", "tu",
    "tuan", "tui", "tun", "tuo", "wa", "wai", "wan", "wang", "wei", "wen", "weng", "wo", "wu", "xi",
    "xia", "xian", "xiang", "xiao", "xie", "xin", "xing", "xiong", "xiu", "xu", "xuan", "xue", "xun", "ya",
    "yan", "yang", "yao", "ye", "yi", "yin", "ying", "yo", "yong", "you", "yu", "yuan", "yue", "yun",
    "za", "zai", "zan", "zang", "zao", "ze", "zei", "zen", "zeng", "zha", "zhai", "zhan", "zhang", "zhao",
    "zhe", "zhei", "zhen", "zheng", "zhi", "zhong", "zhou", "zhu", "zhua", "zhuai", "zhuan", "zhuang", "zhui", "zhun",
    "zhuo", "zi", "zong", "zou", "zu", "zuan", "zui", "zun", "zuo",
];

/// Everyday keyboard spellings of `ü` syllables accepted as aliases of the canonical `v` spelling
/// (`lue` = `lve` 略, `nue` = `nve` 虐), as mainstream pinyin IMEs do. Unambiguous: no standard
/// syllable is spelled `lue` / `nue`.
const SYLLABLE_ALIASES: [(&str, &str); 2] = [("lue", "lve"), ("nue", "nve")];

pub fn syllable_id(syl: &str) -> Option<SyllableId> {
    let canonical = match SYLLABLES.binary_search(&syl) {
        Ok(idx) => return Some((idx + 1) as u16),
        Err(_) => SYLLABLE_ALIASES.iter().find(|(alias, _)| *alias == syl)?.1,
    };
    SYLLABLES
        .binary_search(&canonical)
        .ok()
        .map(|idx| (idx + 1) as u16)
}

pub fn syllable_str(id: SyllableId) -> &'static str {
    SYLLABLES.get(id.saturating_sub(1) as usize).copied().unwrap_or("")
}

/// Enabled fuzzy-pinyin equivalences, as a bit set over [`FuzzyRules::IDS`]. The ids are the
/// stable config values (`ime_ipc::config::FUZZY_RULES`). Empty = exact pinyin only.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Hash)]
pub struct FuzzyRules(u16);

impl FuzzyRules {
    /// Stable rule ids, in bit order.
    pub const IDS: [&'static str; 11] = [
        "z_zh", "c_ch", "s_sh", "n_l", "f_h", "r_l", "an_ang", "en_eng", "in_ing", "ian_iang",
        "uan_uang",
    ];

    pub const NONE: Self = Self(0);

    /// Builds the set from rule ids; unknown ids are ignored.
    pub fn from_ids<'a>(ids: impl IntoIterator<Item = &'a str>) -> Self {
        let mut bits = 0u16;
        for id in ids {
            if let Some(i) = Self::IDS.iter().position(|known| *known == id) {
                bits |= 1 << i;
            }
        }
        Self(bits)
    }

    /// Every rule.
    pub const ALL: Self = Self((1 << Self::IDS.len()) - 1);

    pub fn contains(self, id: &str) -> bool {
        Self::IDS
            .iter()
            .position(|known| *known == id)
            .is_some_and(|i| self.has_bit(i))
    }

    #[inline]
    fn has_bit(self, bit: usize) -> bool {
        self.0 & (1 << bit) != 0
    }

    pub fn is_empty(self) -> bool {
        self.0 == 0
    }

    /// Enabled ids, in bit order.
    pub fn ids(self) -> impl Iterator<Item = &'static str> {
        Self::IDS
            .iter()
            .enumerate()
            .filter(move |(i, _)| self.0 & (1 << i) != 0)
            .map(|(_, id)| *id)
    }
}

pub(crate) fn has_syllable_prefix(prefix: &str) -> bool {
    if prefix.is_empty() {
        return false;
    }
    let idx = SYLLABLES.partition_point(|&s| s < prefix);
    SYLLABLES.get(idx).is_some_and(|s| s.starts_with(prefix))
}

/// Returns `true` if `keys` can be segmented as zero or more standard exact syllables followed by
/// an optional valid syllable prefix. Excludes rare mid-word dialect `"lo"` as a completed syllable
/// while still allowing `"lo"` as a trailing prefix (e.g. `kulo` -> `kulong`).
pub(crate) fn is_standard_pinyin_prefix(keys: &str) -> bool {
    let mut norm = Vec::with_capacity(keys.len());
    for &b in keys.as_bytes() {
        if b == b'\'' {
            continue;
        }
        if b.is_ascii_alphabetic() {
            norm.push(b.to_ascii_lowercase());
        } else {
            return false;
        }
    }
    let n = norm.len();
    if n == 0 {
        return false;
    }
    let mut dp = vec![false; n + 1];
    dp[0] = true;
    for i in 0..n {
        if !dp[i] {
            continue;
        }
        let max_len = 6.min(n - i);
        for len in 1..=max_len {
            if let Ok(sub) = std::str::from_utf8(&norm[i..i + len]) {
                if sub != "lo" && syllable_id(sub).is_some() {
                    dp[i + len] = true;
                }
                if i + len == n && has_syllable_prefix(sub) {
                    return true;
                }
            }
        }
    }
    dp[n]
}

pub fn letter_index(b: u8) -> Option<u8> {
    let lower = b.to_ascii_lowercase();
    if lower.is_ascii_lowercase() {
        Some(lower - b'a')
    } else {
        None
    }
}

pub fn is_valid_initial_letter(letter_idx: u8) -> bool {
    letter_idx < 26 && !matches!(letter_idx + b'a', b'i' | b'u' | b'v')
}

pub fn syllable_first_letter(id: SyllableId) -> u8 {
    let s = syllable_str(id);
    s.as_bytes().first().map(|b| b - b'a').unwrap_or(0)
}

/// Packs `1..=6` exact `SyllableId`s into a unique `u64` (9 bits each + 3-bit length at bit 54).
pub fn pack_exact(syls: &[SyllableId]) -> Option<u64> {
    let len = syls.len();
    if !(1..=6).contains(&len) {
        return None;
    }
    let mut key = (len as u64) << 54;
    for (i, &id) in syls.iter().enumerate() {
        if id == 0 || id as usize > SYLLABLES.len() {
            return None;
        }
        key |= (id as u64) << (i * 9);
    }
    Some(key)
}

/// Packs `1..=5` full leading syllables plus 1 trailing initial letter (`total len in 2..=6`).
pub fn pack_abbrev_tail(prefix_syls: &[SyllableId], last_letter: u8) -> Option<u64> {
    let plen = prefix_syls.len();
    if !(1..=5).contains(&plen) || last_letter >= 26 {
        return None;
    }
    let total_len = plen + 1;
    let mut key = (total_len as u64) << 54;
    for (i, &id) in prefix_syls.iter().enumerate() {
        if id == 0 || id as usize > SYLLABLES.len() {
            return None;
        }
        key |= (id as u64) << (i * 9);
    }
    key |= (last_letter as u64) << 45;
    Some(key)
}

/// Packs `2..=6` pure first-letter indices (`0..26`) into a unique `u64`.
pub fn pack_initials(letters: &[u8]) -> Option<u64> {
    let len = letters.len();
    if !(2..=6).contains(&len) {
        return None;
    }
    let mut key = (len as u64) << 30;
    for (i, &lt) in letters.iter().enumerate() {
        if lt >= 26 {
            return None;
        }
        key |= (lt as u64) << (i * 5);
    }
    Some(key)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DigraphInitial {
    Zh,
    Ch,
    Sh,
}

impl DigraphInitial {
    #[inline]
    pub fn first_letter(self) -> u8 {
        self.first_byte() - b'a'
    }

    #[inline]
    pub fn first_byte(self) -> u8 {
        match self {
            Self::Zh => b'z',
            Self::Ch => b'c',
            Self::Sh => b's',
        }
    }
}

#[inline]
pub fn syllable_matches_digraph(id: SyllableId, di: DigraphInitial) -> bool {
    let bytes = syllable_str(id).as_bytes();
    bytes.len() >= 2 && bytes[0] == di.first_byte() && bytes[1] == b'h'
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DagEdgeKind {
    Exact(SyllableId),
    Abbrev(u8),
    Abbrev2(DigraphInitial),
}

#[inline]
pub fn unit_first_letter(unit: DagEdgeKind) -> u8 {
    match unit {
        DagEdgeKind::Exact(id) => syllable_first_letter(id),
        DagEdgeKind::Abbrev(lt) => lt,
        DagEdgeKind::Abbrev2(di) => di.first_letter(),
    }
}

#[inline]
pub fn syllable_matches_unit(id: SyllableId, unit: DagEdgeKind) -> bool {
    match unit {
        DagEdgeKind::Exact(target) => id == target,
        DagEdgeKind::Abbrev(lt) => syllable_first_letter(id) == lt,
        DagEdgeKind::Abbrev2(di) => syllable_matches_digraph(id, di),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpanPron {
    Exact {
        len: u8,
        syls: [SyllableId; 6],
    },
    AbbrevTail {
        prefix_len: u8,
        prefix: [SyllableId; 5],
        last_letter: u8,
    },
    AbbrevInit {
        len: u8,
        letters: [u8; 6],
    },
    Mixed {
        len: u8,
        units: [DagEdgeKind; 6],
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DagEdge {
    pub start: usize,
    pub end: usize,
    pub kind: DagEdgeKind,
}

/// Which mechanism proposed an [`AltEdge`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AltKind {
    /// Fuzzy-pinyin reading of the typed span (`zi` read as `zhi` under `z_zh`).
    Fuzzy,
    /// Typo correction of the typed span (adjacent key, swapped letters, one missing letter).
    Typo,
}

/// An alternative reading of `start..end` that exact pinyin does not give: a fuzzy-pinyin variant
/// or a typo correction. Alternatives are kept apart from `edges_from`, so a DAG without them
/// decodes exactly as before; every use of one is charged `penalty`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AltEdge {
    pub start: usize,
    pub end: usize,
    pub syl: SyllableId,
    pub kind: AltKind,
    /// Score penalty (natural-log units, `>= 0`) charged once per use.
    pub penalty: f32,
}

#[derive(Debug, Clone)]
pub struct PinyinDag {
    pub len: usize,
    pub raw_len: usize,
    pub exact_only: bool,
    pub edges_from: Vec<Vec<DagEdge>>,
    pub norm_byte_starts: Vec<usize>,
    pub explicit_boundary_before: Vec<bool>,
    /// Fuzzy / typo alternatives by start position; empty (not `len` empty lists) when none.
    pub alt_from: Vec<Vec<AltEdge>>,
}

impl PinyinDag {
    #[inline]
    pub fn has_alts(&self) -> bool {
        !self.alt_from.is_empty()
    }

    #[inline]
    pub fn alts_from(&self, pos: usize) -> &[AltEdge] {
        self.alt_from.get(pos).map_or(&[], Vec::as_slice)
    }

    /// Adds an alternative; a duplicate of an existing one (same span and syllable) keeps the
    /// lower penalty.
    fn push_alt(&mut self, edge: AltEdge) {
        if edge.start >= self.len || edge.end > self.len || edge.end <= edge.start {
            return;
        }
        if self.alt_from.is_empty() {
            self.alt_from = vec![Vec::new(); self.len];
        }
        let list = &mut self.alt_from[edge.start];
        if let Some(old) = list.iter_mut().find(|e| e.end == edge.end && e.syl == edge.syl) {
            if edge.penalty < old.penalty {
                *old = edge;
            }
            return;
        }
        list.push(edge);
    }

    /// The lower-cased letters the DAG positions refer to.
    fn letters(&self, keys: &str) -> Vec<u8> {
        let bytes = keys.as_bytes();
        self.norm_byte_starts
            .iter()
            .map(|&i| bytes.get(i).map_or(b'?', u8::to_ascii_lowercase))
            .collect()
    }

    /// Maps normalized DAG position `pos` (`0..=self.len`) to consumed byte length in original `keys`,
    /// skipping any `'` separators immediately following `pos`.
    pub fn raw_consumed_len(&self, pos: usize) -> usize {
        if pos == 0 {
            0
        } else if pos >= self.len {
            self.raw_len
        } else {
            self.norm_byte_starts[pos]
        }
    }
}

/// Builds an ambiguous pinyin segmentation DAG for raw keystrokes.
/// Apostrophes (`'`) act as hard syllable boundaries without advancing key positions.
/// Whenever at least one full exact-syllable path reaches the end, `Abbrev` edges are omitted
/// completely so abbreviated matches can never outrank exact pinyin.
pub fn build_dag(keys: &str) -> PinyinDag {
    build_dag_impl(keys, false)
}

pub(crate) fn build_dag_with_abbrev(keys: &str) -> PinyinDag {
    build_dag_impl(keys, true)
}

fn build_dag_impl(keys: &str, force_abbrev: bool) -> PinyinDag {
    let raw_len = keys.len();
    let mut norm = Vec::with_capacity(raw_len);
    let mut norm_byte_starts = Vec::with_capacity(raw_len);
    let mut boundary_before = Vec::with_capacity(raw_len);
    let mut pending_sep = false;

    for (byte_idx, &b) in keys.as_bytes().iter().enumerate() {
        if b == b'\'' {
            if !norm.is_empty() {
                pending_sep = true;
            }
            continue;
        }
        if b.is_ascii_alphabetic() {
            norm.push(b.to_ascii_lowercase());
            norm_byte_starts.push(byte_idx);
            boundary_before.push(pending_sep);
            pending_sep = false;
        } else {
            return PinyinDag {
                len: 0,
                raw_len,
                exact_only: true,
                edges_from: Vec::new(),
                norm_byte_starts: Vec::new(),
                explicit_boundary_before: Vec::new(),
                alt_from: Vec::new(),
            };
        }
    }

    let n = norm.len();
    if n == 0 {
        return PinyinDag {
            len: 0,
            raw_len,
            exact_only: true,
            edges_from: Vec::new(),
            norm_byte_starts: Vec::new(),
            explicit_boundary_before: Vec::new(),
            alt_from: Vec::new(),
        };
    }

    let mut edges_from = vec![Vec::new(); n];
    let mut can_reach = vec![false; n + 1];
    can_reach[0] = true;

    for i in 0..n {
        let max_len = 6.min(n - i);
        for len in 1..=max_len {
            if len > 1 && boundary_before[i + len - 1] {
                break;
            }
            if let Ok(sub) = std::str::from_utf8(&norm[i..i + len]) {
                if let Some(id) = syllable_id(sub) {
                    edges_from[i].push(DagEdge {
                        start: i,
                        end: i + len,
                        kind: DagEdgeKind::Exact(id),
                    });
                    if can_reach[i] {
                        can_reach[i + len] = true;
                    }
                }
            }
        }
    }

    let exact_only = can_reach[n];
    if !exact_only || force_abbrev {
        for i in 0..n {
            let letter = norm[i] - b'a';
            if is_valid_initial_letter(letter) {
                edges_from[i].push(DagEdge {
                    start: i,
                    end: i + 1,
                    kind: DagEdgeKind::Abbrev(letter),
                });
            }
            if i + 2 <= n && !boundary_before[i + 1] {
                let digraph = match &norm[i..i + 2] {
                    b"zh" => Some(DigraphInitial::Zh),
                    b"ch" => Some(DigraphInitial::Ch),
                    b"sh" => Some(DigraphInitial::Sh),
                    _ => None,
                };
                if let Some(di) = digraph {
                    edges_from[i].push(DagEdge {
                        start: i,
                        end: i + 2,
                        kind: DagEdgeKind::Abbrev2(di),
                    });
                }
            }
        }
    }

    PinyinDag {
        len: n,
        raw_len,
        exact_only,
        edges_from,
        norm_byte_starts,
        explicit_boundary_before: boundary_before,
        alt_from: Vec::new(),
    }
}

// ---------------------------------------------------------------------------------------------
// Fuzzy pinyin and typo correction: alternative readings added next to the exact DAG.

/// Initials in longest-match order (`zh` before `z`); `y` / `w` count as initials by spelling.
const INITIALS: [&str; 23] = [
    "zh", "ch", "sh", "b", "p", "m", "f", "d", "t", "n", "l", "g", "k", "h", "j", "q", "x", "r",
    "z", "c", "s", "y", "w",
];

/// `(rule bit in FuzzyRules::IDS, a, b)`: initials `a` and `b` are interchangeable.
const FUZZY_INITIAL_PAIRS: [(usize, &str, &str); 6] = [
    (0, "z", "zh"),
    (1, "c", "ch"),
    (2, "s", "sh"),
    (3, "n", "l"),
    (4, "f", "h"),
    (5, "r", "l"),
];

/// `(rule bit in FuzzyRules::IDS, a, b)`: finals `a` and `b` are interchangeable.
const FUZZY_FINAL_PAIRS: [(usize, &str, &str); 5] = [
    (6, "an", "ang"),
    (7, "en", "eng"),
    (8, "in", "ing"),
    (9, "ian", "iang"),
    (10, "uan", "uang"),
];
const RULE_IAN_IANG: usize = 9;
const RULE_UAN_UANG: usize = 10;

/// Splits a spelling (standard or not) into initial and final: `zhuang` -> (`zh`, `uang`),
/// `an` -> (``, `an`).
fn split_initial(syl: &str) -> (&str, &str) {
    for ini in INITIALS {
        if syl.len() > ini.len() && syl.starts_with(ini) {
            return syl.split_at(ini.len());
        }
    }
    ("", syl)
}

fn push_fuzzy_part<'a>(list: &mut [(&'a str, u8); 3], n: &mut usize, alt: &'a str) {
    if *n < list.len() && !list[..*n].iter().any(|x| x.0 == alt) {
        list[*n] = (alt, 1);
        *n += 1;
    }
}

/// Standard syllables that `typed` reads as under `rules`, each with the number of rules applied
/// (1, or 2 when both initial and final change). `typed` itself is never included and need not be
/// a standard syllable: `din` reads as `ding` under `in_ing`.
pub fn fuzzy_variants(typed: &str, rules: FuzzyRules, out: &mut Vec<(SyllableId, u8)>) {
    out.clear();
    if rules.is_empty() || typed.is_empty() || typed.len() > 6 {
        return;
    }
    let own = syllable_id(typed);
    let (ini, fin) = split_initial(typed);

    let mut inis: [(&str, u8); 3] = [(ini, 0); 3];
    let mut n_ini = 1;
    for (bit, a, b) in FUZZY_INITIAL_PAIRS {
        if !rules.has_bit(bit) {
            continue;
        }
        if ini == a {
            push_fuzzy_part(&mut inis, &mut n_ini, b);
        } else if ini == b {
            push_fuzzy_part(&mut inis, &mut n_ini, a);
        }
    }

    let mut fins: [(&str, u8); 3] = [(fin, 0); 3];
    let mut n_fin = 1;
    for (bit, a, b) in FUZZY_FINAL_PAIRS {
        if !rules.has_bit(bit) {
            continue;
        }
        if fin == a {
            push_fuzzy_part(&mut fins, &mut n_fin, b);
        } else if fin == b {
            push_fuzzy_part(&mut fins, &mut n_fin, a);
        }
    }
    // Zero-initial spellings: `yan`/`yang` are i-an/i-ang and `wan`/`wang` are u-an/u-ang.
    let zero_initial_rule = match ini {
        "y" => Some(RULE_IAN_IANG),
        "w" => Some(RULE_UAN_UANG),
        _ => None,
    };
    if zero_initial_rule.is_some_and(|bit| rules.has_bit(bit)) {
        if fin == "an" {
            push_fuzzy_part(&mut fins, &mut n_fin, "ang");
        } else if fin == "ang" {
            push_fuzzy_part(&mut fins, &mut n_fin, "an");
        }
    }

    let mut buf = [0u8; 8];
    for &(i2, ci) in &inis[..n_ini] {
        for &(f2, cf) in &fins[..n_fin] {
            let len = i2.len() + f2.len();
            if ci + cf == 0 || len > 6 {
                continue;
            }
            buf[..i2.len()].copy_from_slice(i2.as_bytes());
            buf[i2.len()..len].copy_from_slice(f2.as_bytes());
            let Some(id) = syllable_of_bytes(&buf[..len]) else {
                continue;
            };
            if Some(id) != own && !out.iter().any(|x| x.0 == id) {
                out.push((id, ci + cf));
            }
        }
    }
}

/// Adds fuzzy-pinyin alternatives for every key span (up to 6 letters, not across `'`) that reads
/// as other standard syllables under `rules`, charging `penalty` per rule applied.
pub fn add_fuzzy_edges(dag: &mut PinyinDag, keys: &str, rules: FuzzyRules, penalty: f32) {
    if rules.is_empty() || dag.len == 0 {
        return;
    }
    let letters = dag.letters(keys);
    let n = dag.len;
    let mut variants = Vec::new();
    for start in 0..n {
        for len in 1..=6.min(n - start) {
            if len > 1 && dag.explicit_boundary_before[start + len - 1] {
                break;
            }
            let Ok(typed) = std::str::from_utf8(&letters[start..start + len]) else {
                break;
            };
            fuzzy_variants(typed, rules, &mut variants);
            for &(syl, cost) in &variants {
                dag.push_alt(AltEdge {
                    start,
                    end: start + len,
                    syl,
                    kind: AltKind::Fuzzy,
                    penalty: penalty * f32::from(cost),
                });
            }
        }
    }
}

/// QWERTY neighbours of each letter (same row, and the rows above and below).
const QWERTY_NEIGHBORS: [&[u8]; 26] = [
    b"qwsz",   // a
    b"vghn",   // b
    b"xdfv",   // c
    b"serfcx", // d
    b"wsdr",   // e
    b"drtgvc", // f
    b"ftyhbv", // g
    b"gyujnb", // h
    b"ujko",   // i
    b"huikmn", // j
    b"jiolm",  // k
    b"kop",    // l
    b"njk",    // m
    b"bhjm",   // n
    b"iklp",   // o
    b"ol",     // p
    b"wa",     // q
    b"edft",   // r
    b"awedxz", // s
    b"rfgy",   // t
    b"yhji",   // u
    b"cfgb",   // v
    b"qase",   // w
    b"zsdc",   // x
    b"tghu",   // y
    b"asx",    // z
];

/// Letters most often left out of a syllable: vowels, the `h` of zh/ch/sh, the `n`/`g` of nasals.
const TYPO_MISSING_LETTERS: &[u8] = b"aeiouvhng";

fn syllable_of_bytes(bytes: &[u8]) -> Option<SyllableId> {
    std::str::from_utf8(bytes).ok().and_then(syllable_id)
}

fn is_vowel_letter(b: u8) -> bool {
    matches!(b, b'a' | b'e' | b'i' | b'o' | b'u' | b'v')
}

/// Standard syllables one edit away from the typed letters: one letter replaced by a QWERTY
/// neighbour, two neighbouring letters swapped, or one missing letter restored. `typed` itself is
/// never included. Letters without a vowel are more likely an abbreviation (`tj` in `mingtj`)
/// than a slip, so they only get a missing vowel back, and only from three letters on (`zhng`).
pub fn typo_variants(typed: &[u8], out: &mut Vec<SyllableId>) {
    out.clear();
    let len = typed.len();
    if len == 0 || len > 6 || !typed.iter().all(u8::is_ascii_lowercase) {
        return;
    }
    let has_vowel = typed.iter().any(|&b| is_vowel_letter(b));
    if !has_vowel && len < 3 {
        return;
    }
    let own = syllable_of_bytes(typed);
    let push = |cand: &[u8], out: &mut Vec<SyllableId>| {
        if let Some(id) = syllable_of_bytes(cand) {
            if Some(id) != own && !out.contains(&id) {
                out.push(id);
            }
        }
    };
    let mut buf = [0u8; 8];
    if has_vowel {
        for i in 0..len - 1 {
            if typed[i] != typed[i + 1] {
                buf[..len].copy_from_slice(typed);
                buf.swap(i, i + 1);
                push(&buf[..len], out);
            }
        }
        for i in 0..len {
            for &c in QWERTY_NEIGHBORS[usize::from(typed[i] - b'a')] {
                buf[..len].copy_from_slice(typed);
                buf[i] = c;
                push(&buf[..len], out);
            }
        }
    }
    if len < 6 {
        for i in 0..=len {
            for &c in TYPO_MISSING_LETTERS {
                if !has_vowel && !is_vowel_letter(c) {
                    continue;
                }
                buf[..i].copy_from_slice(&typed[..i]);
                buf[i] = c;
                buf[i + 1..=len].copy_from_slice(&typed[i..]);
                push(&buf[..=len], out);
            }
        }
    }
}

/// Whether typo correction may look at `keys` at all: only letters (and `'`), 2..=32 of them, and
/// at least one vowel (all-consonant input is an abbreviation such as `bjdx`). Whether a
/// correction is needed is decided on the DAG by [`add_typo_edges`].
pub fn typo_correction_applicable(keys: &str) -> bool {
    let mut letters = 0usize;
    let mut has_vowel = false;
    for b in keys.bytes() {
        if b == b'\'' {
            continue;
        }
        if !b.is_ascii_alphabetic() {
            return false;
        }
        letters += 1;
        has_vowel |= is_vowel_letter(b.to_ascii_lowercase());
    }
    (2..=32).contains(&letters) && has_vowel
}

/// Adds the typo corrections on the readings of `keys` as standard syllables that need the fewest
/// corrections (at most 1 for up to 5 letters, else 2), each charged `penalty`. Nothing is added
/// when exact pinyin reads the keys cleanly: complete syllables, optionally ending in a partial
/// one (`zhongg`). A vowel-initial syllable glued to the previous one (`pengyuo` = peng-yu-o) counts
/// like one correction, so such a reading is "clearly bad" and competes with the corrections.
/// Fuzzy alternatives do not count as clean readings: a junk fuzzy reading must not hide a slip.
/// Corrections are only proposed for spans that are not standard syllables themselves.
pub fn add_typo_edges(dag: &mut PinyinDag, keys: &str, penalty: f32) {
    const INF: u8 = u8::MAX;
    let n = dag.len;
    if n < 2 {
        return;
    }
    let letters = dag.letters(keys);
    let max_edits: u8 = if n <= 5 { 1 } else { 2 };

    // A vowel-initial syllable (or partial one) glued to the previous syllable costs 1.
    let glued_vowel = |pos: usize, first: Option<u8>| {
        pos > 0 && !dag.explicit_boundary_before[pos] && matches!(first, Some(b'a' | b'e' | b'o'))
    };
    // Cost of ending in the partial syllable `k..n`, if it is one.
    let tail_cost = |k: usize| {
        let partial = k > 0
            && k < n
            && n - k < 6
            && !(k + 1..n).any(|p| dag.explicit_boundary_before[p])
            && std::str::from_utf8(&letters[k..n]).is_ok_and(has_syllable_prefix);
        partial.then(|| u8::from(glued_vowel(k, Some(letters[k]))))
    };
    // Exact edges from `pos` as (end, cost).
    let exact_steps = |pos: usize| {
        dag.edges_from[pos].iter().filter_map(move |e| match e.kind {
            DagEdgeKind::Exact(syl) => {
                let first = syllable_str(syl).as_bytes().first().copied();
                Some((e.end, u8::from(glued_vowel(pos, first))))
            }
            _ => None,
        })
    };

    // Cheap exit for clean exact pinyin, before any correction is generated.
    let mut exact_fwd = vec![INF; n + 1];
    exact_fwd[0] = 0;
    for i in 0..n {
        if exact_fwd[i] == INF {
            continue;
        }
        for (end, cost) in exact_steps(i) {
            exact_fwd[end] = exact_fwd[end].min(exact_fwd[i] + cost);
        }
    }
    let ending_cost = |fwd: &[u8]| {
        (1..n)
            .filter(|&k| fwd[k] != INF)
            .filter_map(|k| tail_cost(k).map(|c| fwd[k] + c))
            .fold(fwd[n], u8::min)
    };
    let exact_best = ending_cost(&exact_fwd);
    if exact_best == 0 {
        return;
    }

    let mut cands: Vec<AltEdge> = Vec::new();
    let mut variants = Vec::new();
    for start in 0..n {
        for len in 1..=6.min(n - start) {
            if len > 1 && dag.explicit_boundary_before[start + len - 1] {
                break;
            }
            let typed = &letters[start..start + len];
            if syllable_of_bytes(typed).is_some() {
                continue;
            }
            typo_variants(typed, &mut variants);
            for &syl in &variants {
                cands.push(AltEdge {
                    start,
                    end: start + len,
                    syl,
                    kind: AltKind::Typo,
                    penalty,
                });
            }
        }
    }
    if cands.is_empty() {
        return;
    }

    let mut fwd = vec![INF; n + 1];
    fwd[0] = 0;
    for i in 0..n {
        let d = fwd[i];
        if d == INF {
            continue;
        }
        for (end, cost) in exact_steps(i) {
            fwd[end] = fwd[end].min(d + cost);
        }
        for c in cands.iter().filter(|c| c.start == i) {
            fwd[c.end] = fwd[c.end].min(d + 1);
        }
    }
    let best = ending_cost(&fwd);
    if best == 0 || best > max_edits {
        return;
    }

    let mut bwd = vec![INF; n + 1];
    bwd[n] = 0;
    for i in (0..n).rev() {
        let mut d = tail_cost(i).unwrap_or(INF);
        for (end, cost) in exact_steps(i) {
            if bwd[end] != INF {
                d = d.min(bwd[end] + cost);
            }
        }
        for c in cands.iter().filter(|c| c.start == i) {
            if bwd[c.end] != INF {
                d = d.min(bwd[c.end] + 1);
            }
        }
        bwd[i] = d;
    }
    for c in cands {
        let (f, b) = (fwd[c.start], bwd[c.end]);
        if f != INF && b != INF && f + 1 + b == best {
            dag.push_alt(c);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(list: &[(SyllableId, u8)]) -> Vec<(&'static str, u8)> {
        let mut out: Vec<_> = list.iter().map(|&(id, cost)| (syllable_str(id), cost)).collect();
        out.sort_unstable();
        out
    }

    #[test]
    fn fuzzy_variants_follow_the_enabled_rules_both_ways() {
        let mut out = Vec::new();
        let z_zh = FuzzyRules::from_ids(["z_zh"]);
        fuzzy_variants("zi", z_zh, &mut out);
        assert_eq!(names(&out), [("zhi", 1)]);
        fuzzy_variants("zhi", z_zh, &mut out);
        assert_eq!(names(&out), [("zi", 1)]);
        fuzzy_variants("zi", FuzzyRules::NONE, &mut out);
        assert!(out.is_empty());
        fuzzy_variants("zi", FuzzyRules::from_ids(["c_ch", "an_ang"]), &mut out);
        assert!(out.is_empty());

        // Initial and final rules combine; the cost counts the rules applied.
        fuzzy_variants("lan", FuzzyRules::from_ids(["n_l", "an_ang"]), &mut out);
        assert_eq!(names(&out), [("lang", 1), ("nan", 1), ("nang", 2)]);
        // `l` takes part in both n_l and r_l.
        fuzzy_variants("lu", FuzzyRules::from_ids(["n_l", "r_l"]), &mut out);
        assert_eq!(names(&out), [("nu", 1), ("ru", 1)]);
        // A non-standard spelling can read as a standard syllable.
        fuzzy_variants("din", FuzzyRules::from_ids(["in_ing"]), &mut out);
        assert_eq!(names(&out), [("ding", 1)]);
        // Finals match whole: an_ang leaves ian / uan alone, which have their own rules.
        fuzzy_variants("jian", FuzzyRules::from_ids(["an_ang"]), &mut out);
        assert!(out.is_empty());
        fuzzy_variants("jian", FuzzyRules::from_ids(["ian_iang"]), &mut out);
        assert_eq!(names(&out), [("jiang", 1)]);
        fuzzy_variants("guang", FuzzyRules::from_ids(["uan_uang"]), &mut out);
        assert_eq!(names(&out), [("guan", 1)]);
        fuzzy_variants("feng", FuzzyRules::from_ids(["en_eng", "f_h"]), &mut out);
        assert_eq!(names(&out), [("fen", 1), ("hen", 2), ("heng", 1)]);
        // Zero-initial y-an / w-an are i-an / u-an.
        fuzzy_variants("yan", FuzzyRules::from_ids(["ian_iang"]), &mut out);
        assert_eq!(names(&out), [("yang", 1)]);
        fuzzy_variants("wang", FuzzyRules::from_ids(["uan_uang"]), &mut out);
        assert_eq!(names(&out), [("wan", 1)]);
        // `lue` is the everyday spelling of `lve`.
        fuzzy_variants("lue", FuzzyRules::from_ids(["n_l"]), &mut out);
        assert_eq!(names(&out), [("nve", 1)]);

        assert_eq!(FuzzyRules::ALL.ids().count(), FuzzyRules::IDS.len());
        assert_eq!(FuzzyRules::from_ids(FuzzyRules::IDS), FuzzyRules::ALL);
        assert!(FuzzyRules::ALL.contains("uan_uang") && !FuzzyRules::NONE.contains("z_zh"));
    }

    #[test]
    fn fuzzy_edges_sit_beside_the_exact_dag() {
        let mut dag = build_dag("zongguo");
        let exact = dag.edges_from.clone();
        add_fuzzy_edges(&mut dag, "zongguo", FuzzyRules::from_ids(["z_zh"]), 6.5);
        assert_eq!(dag.edges_from, exact);
        let zhong = syllable_id("zhong").unwrap();
        assert!(dag.alts_from(0).iter().any(|a| a.end == 4
            && a.syl == zhong
            && a.kind == AltKind::Fuzzy
            && a.penalty == 6.5));

        let mut plain = build_dag("zongguo");
        add_fuzzy_edges(&mut plain, "zongguo", FuzzyRules::NONE, 6.5);
        assert!(!plain.has_alts());

        // Two rules on one syllable cost twice.
        let mut zan = build_dag("zan");
        add_fuzzy_edges(&mut zan, "zan", FuzzyRules::ALL, 1.5);
        let zhang = syllable_id("zhang").unwrap();
        assert!(zan.alts_from(0).iter().any(|a| a.syl == zhang && a.penalty == 3.0));

        // Separators bound fuzzy spans like exact ones.
        let mut sep = build_dag("xi'an");
        add_fuzzy_edges(&mut sep, "xi'an", FuzzyRules::from_ids(["an_ang"]), 1.0);
        let ang = syllable_id("ang").unwrap();
        assert!(sep.alts_from(2).iter().any(|a| a.syl == ang && a.end == 4));
        assert!(sep.alts_from(0).iter().all(|a| a.end <= 2));
    }

    #[test]
    fn typo_variants_cover_swaps_neighbour_keys_and_missing_letters() {
        let mut out = Vec::new();
        let has = |out: &Vec<SyllableId>, s: &str| out.contains(&syllable_id(s).unwrap());
        typo_variants(b"zhogn", &mut out);
        assert!(has(&out, "zhong"));
        typo_variants(b"hoa", &mut out);
        assert!(has(&out, "hao"));
        typo_variants(b"jo", &mut out);
        assert!(has(&out, "ji"));
        typo_variants(b"zhng", &mut out);
        assert!(has(&out, "zhong") && has(&out, "zheng") && has(&out, "zhang"));
        typo_variants(b"zhong", &mut out);
        assert!(!has(&out, "zhong"));
        // Two consonants look like an abbreviation (`tj` in `mingtj`), not a slip.
        typo_variants(b"tj", &mut out);
        assert!(out.is_empty());
    }

    #[test]
    fn typo_edges_only_where_exact_pinyin_reads_badly() {
        let typo_dag = |keys: &str| {
            let mut dag = build_dag(keys);
            if typo_correction_applicable(keys) {
                add_typo_edges(&mut dag, keys, 10.0);
            }
            dag
        };
        let has_typo = |dag: &PinyinDag, start: usize, end: usize, syl: &str| {
            let id = syllable_id(syl).unwrap();
            dag.alts_from(start)
                .iter()
                .any(|a| a.end == end && a.syl == id && a.kind == AltKind::Typo && a.penalty == 10.0)
        };
        assert!(has_typo(&typo_dag("nihoa"), 2, 5, "hao"));
        assert!(has_typo(&typo_dag("zhognguo"), 0, 5, "zhong"));
        assert!(has_typo(&typo_dag("zhngguo"), 0, 4, "zhong"));
        assert!(has_typo(&typo_dag("zhogng"), 0, 5, "zhong"));
        // A vowel-initial syllable glued on (peng-yu-o) reads badly too.
        assert!(has_typo(&typo_dag("pengyuo"), 4, 7, "you"));
        // Clean pinyin, partial last syllables, separators and abbreviations are left alone.
        for keys in ["zhongguo", "zhongg", "nih", "xian", "fangan", "xi'an", "mingtj", "xiexn"] {
            assert!(!typo_dag(keys).has_alts(), "{keys}");
        }
        assert!(!typo_correction_applicable("bjdx"));
        assert!(!typo_correction_applicable("zgrm"));
        assert!(!typo_correction_applicable("ni3hao"));
    }
}
