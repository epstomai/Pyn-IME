//! The learned-word manager on the 词库 page: search, paged list, delete, clear, export and
//! import. All requests go through `service` worker threads; the page also explains why it is
//! unavailable (service not running / still loading / too old).

use std::collections::HashSet;

use ime_ipc::protocol::WireUserWord;
use windows::Win32::UI::WindowsAndMessaging::{KillTimer, SetTimer};

use super::*;
use crate::service::{Failure, Job, SvcState};
use crate::ui::{Btn, Canvas, Ctl, Row, SECTION_GAP, TEXT_CENTER, TEXT_LEFT};

/// Words per page.
pub(crate) const PAGE_ROWS: usize = 12;
const SEARCH_DELAY_MS: u32 = 300;
const MAX_QUERY_CHARS: usize = 40;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ListState {
    /// Not requested yet.
    Idle,
    Loading,
    Ready,
    Failed(Failure),
}

pub(crate) struct DictView {
    pub query: String,
    /// 0-based page.
    pub page: usize,
    pub total: usize,
    pub items: Vec<WireUserWord>,
    /// Texts ticked on the current page.
    pub checked: HashSet<String>,
    /// Keyboard row cursor in `items`.
    pub cursor: usize,
    pub list: ListState,
    /// Id of the newest list request; older answers are ignored.
    pub seq: u64,
    /// Running delete / clear / export / import, shown instead of the buttons.
    pub busy: Option<&'static str>,
    /// Result of the last operation: (message, is_error).
    pub note: Option<(String, bool)>,
    /// Search box rect from the last frame.
    pub search_rect: RECT,
    /// Text caret in the search box from the last frame (system caret / IME window position).
    pub caret: Option<RECT>,
}

impl Default for DictView {
    fn default() -> Self {
        Self {
            query: String::new(),
            page: 0,
            total: 0,
            items: Vec::new(),
            checked: HashSet::new(),
            cursor: 0,
            list: ListState::Idle,
            seq: 0,
            busy: None,
            note: None,
            search_rect: RECT::default(),
            caret: None,
        }
    }
}

impl DictView {
    pub fn page_count(&self) -> usize {
        self.total.div_ceil(PAGE_ROWS).max(1)
    }
}

pub(crate) fn kind_label(kind: &str) -> &str {
    match kind {
        "phrase" => "词组",
        "new_word" => "新词",
        "english" => "英文",
        other => other,
    }
}

pub(crate) fn format_count(count: f32) -> String {
    if !count.is_finite() || count <= 0.0 {
        return "0".to_owned();
    }
    if count >= 10.0 || (count - count.round()).abs() < 0.05 {
        format!("{}", count.round() as i64)
    } else {
        format!("{count:.1}")
    }
}

/// Default export file name, e.g. `Pyn词库-20261209.tsv`.
pub(crate) fn export_file_name(date: (u16, u16, u16)) -> String {
    format!("Pyn词库-{:04}{:02}{:02}.tsv", date.0, date.1, date.2)
}

impl AppState {
    pub(crate) fn spawn_job(&self, job: Job) {
        if self.offline {
            return;
        }
        service::spawn(
            job,
            self.ipc_tx.clone(),
            self.hwnd.0 as isize,
            WM_APP_IPC_DONE,
        );
    }

    /// Why the word list cannot be used right now, with an optional action button.
    pub(crate) fn dict_block_reason(
        &self,
    ) -> Option<(String, Option<(&'static str, ControlAction)>)> {
        match self.service.state {
            SvcState::NotRunning => {
                return Some((
                    "服务没在运行，启动后才能管理词库。".to_owned(),
                    Some(("启动服务", ControlAction::DictStartService)),
                ))
            }
            SvcState::Starting => return Some(("正在启动服务…".to_owned(), None)),
            SvcState::Loading => return Some(("服务正在加载，稍等一下…".to_owned(), None)),
            SvcState::Unknown => return Some(("正在连接服务…".to_owned(), None)),
            SvcState::Unresponsive => {
                return Some((
                    "服务没有响应，稍后再试。".to_owned(),
                    Some(("重试", ControlAction::DictRetry)),
                ))
            }
            SvcState::Running => {}
        }
        match &self.dict.list {
            ListState::Failed(Failure::Unsupported) => Some((
                "服务版本过旧，暂不支持词库管理。更新 Pyn 后就能用了。".to_owned(),
                None,
            )),
            ListState::Failed(Failure::NotRunning) => Some((
                "服务没在运行，启动后才能管理词库。".to_owned(),
                Some(("启动服务", ControlAction::DictStartService)),
            )),
            ListState::Failed(Failure::Loading) => {
                Some(("服务正在加载，稍等一下…".to_owned(), None))
            }
            ListState::Failed(Failure::TimedOut) => Some((
                "服务没有响应，稍后再试。".to_owned(),
                Some(("重试", ControlAction::DictRetry)),
            )),
            ListState::Failed(Failure::Server(msg)) => Some((
                format!("读取词库失败：{msg}"),
                Some(("重试", ControlAction::DictRetry)),
            )),
            _ => None,
        }
    }

    pub(crate) fn dict_usable(&self) -> bool {
        self.dict_block_reason().is_none()
    }

    /// Requests the current page of words (search query and page from `self.dict`).
    pub(crate) fn dict_reload(&mut self) {
        if self.offline {
            return;
        }
        self.dict.seq += 1;
        self.dict.list = ListState::Loading;
        self.spawn_job(Job::ListWords {
            seq: self.dict.seq,
            query: self.dict.query.trim().to_owned(),
            offset: self.dict.page * PAGE_ROWS,
            limit: PAGE_ROWS,
        });
    }

    /// Loads the list when the 词库 page is showing and the service just became usable.
    pub(crate) fn dict_reload_if_needed(&mut self) {
        // Never loaded, or failed for a reason that a running service has since fixed.
        let needs = matches!(
            self.dict.list,
            ListState::Idle
                | ListState::Failed(Failure::NotRunning | Failure::Loading | Failure::TimedOut)
        );
        if self.page == Page::Dict && self.service.state == SvcState::Running && needs {
            self.dict_reload();
        }
    }

    pub(crate) fn dict_on_words(&mut self, seq: u64, result: Result<service::WordPage, Failure>) {
        if seq != self.dict.seq {
            return;
        }
        match result {
            Ok((total, items)) => {
                if items.is_empty() && total > 0 && self.dict.page > 0 {
                    // The page ran past the end (words were deleted): show the last page.
                    self.dict.page = (total - 1) / PAGE_ROWS;
                    self.dict_reload();
                    return;
                }
                self.dict.total = total;
                let texts: HashSet<&str> = items.iter().map(|w| w.text.as_str()).collect();
                self.dict.checked.retain(|t| texts.contains(t.as_str()));
                self.dict.cursor = self.dict.cursor.min(items.len().saturating_sub(1));
                self.dict.items = items;
                self.dict.list = ListState::Ready;
            }
            Err(failure) => {
                if failure == Failure::NotRunning {
                    self.service.state = SvcState::NotRunning;
                }
                self.dict.list = ListState::Failed(failure);
            }
        }
    }

    fn dict_finish(&mut self, note: String, is_error: bool) {
        self.dict.busy = None;
        self.dict.note = Some((note, is_error));
    }

    pub(crate) fn dict_on_outcome(&mut self, outcome: service::Outcome) {
        use service::Outcome as O;
        match outcome {
            O::Ping(_) => {}
            O::Words { seq, result } => self.dict_on_words(seq, result),
            O::Forgot { removed, failure } => {
                self.dict.checked.clear();
                match failure {
                    None => self.dict_finish(format!("已删除 {removed} 个词"), false),
                    Some(f) if removed > 0 => self.dict_finish(
                        format!("删掉了 {removed} 个，其余没删成：{}", f.describe()),
                        true,
                    ),
                    Some(f) => self.dict_finish(format!("删除失败：{}", f.describe()), true),
                }
                self.dict_reload();
            }
            O::Cleared(result) => {
                match result {
                    Ok(()) => {
                        self.dict.page = 0;
                        self.dict_finish("词库已清空，原来的词库已自动备份".to_owned(), false);
                    }
                    Err(f) => self.dict_finish(format!("清空失败：{}", f.describe()), true),
                }
                self.dict_reload();
            }
            O::Exported { path, result } => match result {
                Ok(()) => self.dict_finish(format!("已导出到 {}", path.display()), false),
                Err(f) => self.dict_finish(format!("导出失败：{}", f.describe()), true),
            },
            O::Imported(result) => {
                match result {
                    Ok((added, merged, skipped)) => self.dict_finish(
                        format!("导入完成：新增 {added} 个，合并 {merged} 个，跳过 {skipped} 个"),
                        false,
                    ),
                    Err(f) => self.dict_finish(format!("导入失败：{}", f.describe()), true),
                }
                self.dict_reload();
            }
        }
    }

    fn dict_start(&mut self, busy: &'static str, job: Job) {
        self.dict.busy = Some(busy);
        self.dict.note = None;
        self.spawn_job(job);
    }

    pub(crate) fn dict_delete_checked(&mut self) {
        if self.dict.busy.is_some() || self.dict.checked.is_empty() || !self.dict_usable() {
            return;
        }
        let texts: Vec<String> = self
            .dict
            .items
            .iter()
            .filter(|w| self.dict.checked.contains(&w.text))
            .map(|w| w.text.clone())
            .collect();
        if !texts.is_empty() {
            self.dict_start("正在删除…", Job::Forget { texts });
        }
    }

    pub(crate) fn dict_clear_confirmed(&mut self) {
        if self.dict.busy.is_none() && self.dict_usable() {
            self.dict_start("正在清空…", Job::Clear);
        }
    }

    pub(crate) fn dict_export(&mut self) {
        if self.dict.busy.is_some() || !self.dict_usable() {
            return;
        }
        let name = export_file_name(sys::local_date());
        if let Some(path) = sys::pick_dict_file(self.hwnd, true, &name) {
            self.dict_start("正在导出…", Job::Export { path });
        }
    }

    pub(crate) fn dict_import(&mut self) {
        if self.dict.busy.is_some() || !self.dict_usable() {
            return;
        }
        if let Some(path) = sys::pick_dict_file(self.hwnd, false, "") {
            self.dict_start("正在导入…", Job::Import { path });
        }
    }

    /// Typing into the search box; the search itself runs shortly after the last key.
    pub(crate) fn dict_search_input(&mut self, ch: char) -> bool {
        if ch == '\u{8}' {
            if self.dict.query.pop().is_none() {
                return false;
            }
        } else if !ch.is_control() && self.dict.query.chars().count() < MAX_QUERY_CHARS {
            self.dict.query.push(ch);
        } else {
            return false;
        }
        self.schedule_dict_search();
        true
    }

    pub(crate) fn schedule_dict_search(&mut self) {
        self.dict.page = 0;
        self.dict.cursor = 0;
        if !self.hwnd.0.is_null() {
            unsafe {
                SetTimer(Some(self.hwnd), TIMER_DICT_SEARCH, SEARCH_DELAY_MS, None);
            }
        }
    }

    pub(crate) fn dict_search_now(&mut self) {
        if !self.hwnd.0.is_null() {
            unsafe {
                let _ = KillTimer(Some(self.hwnd), TIMER_DICT_SEARCH);
            }
        }
        if self.dict_usable() || matches!(self.dict.list, ListState::Failed(_)) {
            self.dict_reload();
        }
    }
}

/// 词库 page: learning switches plus the learned-word manager.
pub(crate) fn draw_dict_page(
    cv: &mut Canvas,
    state: &mut AppState,
    x0: i32,
    x1: i32,
    mut y: i32,
) -> i32 {
    let gap = cv.s(SECTION_GAP);
    let c = &state.config;
    use ControlAction as A;

    y = cv.section(x0, x1, y, "学习");
    let rows = vec![
        Row::toggle(
            "使用已学词",
            Some("按你的输入习惯调整候选顺序"),
            c.learning_enabled,
            A::ToggleLearning,
        ),
        Row::toggle(
            "暂停记录新词",
            Some(if c.learning_enabled {
                "已学的词照常用，只是先不记新的"
            } else {
                "要先打开「使用已学词」"
            }),
            c.learning_paused,
            A::ToggleLearningPaused,
        )
        .enabled(c.learning_enabled),
        Row::new(
            "词库文件",
            Some(USER_DICT_FILE),
            Ctl::Buttons(vec![(
                "打开位置",
                A::OpenUserDictLocation,
                Btn::Normal,
                true,
            )]),
        ),
    ];
    y = cv.card(x0, x1, y, &rows).0 + gap;

    y = cv.section(x0, x1, y, "已学的词");
    y = draw_word_manager(cv, state, x0, x1, y);
    y
}

fn draw_word_manager(cv: &mut Canvas, state: &mut AppState, x0: i32, x1: i32, y: i32) -> i32 {
    use ControlAction as A;
    let pal = cv.pal;
    let scale = cv.scale;
    let (body, small) = (cv.fonts.body, cv.fonts.small);
    let block = state.dict_block_reason();
    let usable = block.is_none();
    let busy = state.dict.busy;
    let idle = usable && busy.is_none();
    let dict = &state.dict;
    let rows_shown = if usable && dict.list != ListState::Idle {
        dict.items.len()
    } else {
        0
    };
    let empty_h = cv.s(132);

    let toolbar_h = cv.s(52);
    let header_h = cv.s(32);
    let row_h = cv.s(34);
    let pager_h = cv.s(46);
    let actions_h = cv.s(50);
    let body_h = if rows_shown > 0 {
        header_h + row_h * rows_shown as i32
    } else {
        empty_h
    };
    let card = RECT {
        left: x0,
        top: y,
        right: x1,
        bottom: y + toolbar_h + body_h + pager_h + actions_h,
    };
    cv.rrect(card, 8.0 * scale, pal.card_bg, Some(pal.card_border));
    let pad = cv.s(14);
    let (ix0, ix1) = (x0 + pad, x1 - pad);
    let divider = |cv: &mut Canvas, yy: i32| {
        cv.fill(
            RECT {
                left: x0 + 1,
                top: yy,
                right: x1 - 1,
                bottom: yy + 1,
            },
            pal.divider,
        );
    };

    // Toolbar: search box + delete.
    let ctl_h = cv.s(30);
    let ty = y + (toolbar_h - ctl_h) / 2;
    let del_label = if dict.checked.is_empty() {
        "删除选中".to_owned()
    } else {
        format!("删除选中（{}）", dict.checked.len())
    };
    let del_w = cv.button_w(&del_label);
    let del_rc = RECT {
        left: ix1 - del_w,
        top: ty,
        right: ix1,
        bottom: ty + ctl_h,
    };
    let search_rc = RECT {
        left: ix0,
        top: ty,
        right: (ix0 + cv.s(300)).min(del_rc.left - cv.s(12)),
        bottom: ty + ctl_h,
    };
    let focused = state.focus == Some(nav::FocusKey::Action(A::DictSearchBox));
    cv.rrect(
        search_rc,
        6.0 * scale,
        pal.seg_bg,
        Some(if focused && usable {
            pal.text_primary
        } else {
            pal.seg_border
        }),
    );
    if usable {
        cv.hit(search_rc, A::DictSearchBox);
    }
    let mut text_right = search_rc.right - cv.s(8);
    if !dict.query.is_empty() && usable {
        let clear_rc = RECT {
            left: search_rc.right - cv.s(26),
            ..search_rc
        };
        let hov = cv.hov(A::DictClearSearch);
        cv.text(
            "×",
            clear_rc,
            if hov {
                pal.text_primary
            } else {
                pal.text_muted
            },
            body,
            TEXT_CENTER,
        );
        cv.hit(clear_rc, A::DictClearSearch);
        text_right = clear_rc.left;
    }
    let text_rc = RECT {
        left: search_rc.left + cv.s(10),
        top: search_rc.top,
        right: text_right,
        bottom: search_rc.bottom,
    };
    if dict.query.is_empty() {
        cv.text(
            "搜索词或拼音",
            text_rc,
            if usable {
                pal.text_muted
            } else {
                pal.text_disabled
            },
            small,
            TEXT_LEFT,
        );
    } else {
        cv.text(
            dict.query.clone(),
            text_rc,
            pal.text_primary,
            small,
            TEXT_LEFT,
        );
    }
    let mut caret = None;
    if focused && usable {
        let tw = cv.measure(&dict.query, small);
        let caret_x = (text_rc.left + tw + cv.s(1)).min(text_right - cv.s(2));
        let ch = cv.s(14);
        let cy0 = search_rc.top + (search_rc.bottom - search_rc.top - ch) / 2;
        let caret_rc = RECT {
            left: caret_x,
            top: cy0,
            right: caret_x + cv.s(1).max(1),
            bottom: cy0 + ch,
        };
        cv.fill(caret_rc, pal.text_primary);
        let vp = cv.clip;
        if caret_rc.top >= vp.top && caret_rc.bottom <= vp.bottom {
            caret = Some(caret_rc);
        }
    }
    let can_delete = idle && !dict.checked.is_empty();
    cv.button(
        del_rc,
        &del_label,
        A::DictDeleteSelected,
        Btn::Normal,
        can_delete,
    );
    let search_rect = search_rc;

    // Word table or an explanation.
    let mut yy = y + toolbar_h;
    divider(cv, yy);
    let col_check = cv.s(30);
    let col_state = cv.s(56);
    let col_count = cv.s(52);
    let col_kind = cv.s(52);
    let flex = (ix1 - ix0 - col_check - col_state - col_count - col_kind).max(cv.s(80));
    let col_text = flex * 55 / 100;
    let cx_text = ix0 + col_check;
    let cx_pinyin = cx_text + col_text;
    let cx_kind = ix1 - col_state - col_count - col_kind;
    let cx_count = ix1 - col_state - col_count;
    let cx_state = ix1 - col_state;
    let cell_gap = cv.s(8);
    let cell = |l: i32, r: i32, top: i32, h: i32| RECT {
        left: l,
        top,
        right: r - cell_gap,
        bottom: top + h,
    };
    if rows_shown > 0 {
        let all_checked = dict.items.iter().all(|w| dict.checked.contains(&w.text));
        let hy = yy;
        let box_top = hy + (header_h - cv.s(16)) / 2;
        let head_box = RECT {
            left: ix0,
            top: box_top,
            right: ix0 + cv.s(16),
            bottom: box_top + cv.s(16),
        };
        cv.checkbox(head_box, all_checked, idle);
        if idle {
            cv.hit(ui::inflate(head_box, cv.s(6)), A::DictToggleAll);
        }
        for (label, l, r) in [
            ("词", cx_text, cx_pinyin),
            ("拼音", cx_pinyin, cx_kind),
            ("类型", cx_kind, cx_count),
            ("次数", cx_count, cx_state),
            ("状态", cx_state, ix1 + cv.s(8)),
        ] {
            cv.text(
                label,
                cell(l, r, hy, header_h),
                pal.text_muted,
                small,
                TEXT_LEFT,
            );
        }
        yy += header_h;
        divider(cv, yy);
        for (i, word) in dict.items.iter().enumerate() {
            let ry = yy + i as i32 * row_h;
            let row_rc = RECT {
                left: x0 + cv.s(4),
                top: ry + 1,
                right: x1 - cv.s(4),
                bottom: ry + row_h - 1,
            };
            let checked = dict.checked.contains(&word.text);
            let action = A::DictToggleRow(i);
            if checked {
                cv.rrect(row_rc, 5.0 * scale, pal.seg_bg, None);
            } else if idle && cv.hov(action) {
                cv.rrect(row_rc, 5.0 * scale, pal.btn_hover_bg, None);
            }
            let box_top = ry + (row_h - cv.s(16)) / 2;
            cv.checkbox(
                RECT {
                    left: ix0,
                    top: box_top,
                    right: ix0 + cv.s(16),
                    bottom: box_top + cv.s(16),
                },
                checked,
                idle,
            );
            if idle {
                cv.hit(row_rc, action);
            }
            let text_color = if word.active {
                pal.text_primary
            } else {
                pal.text_secondary
            };
            cv.text(
                word.text.clone(),
                cell(cx_text, cx_pinyin, ry, row_h),
                text_color,
                body,
                TEXT_LEFT,
            );
            let pinyin = if word.pinyin.is_empty() {
                "—"
            } else {
                word.pinyin.as_str()
            };
            cv.text(
                pinyin,
                cell(cx_pinyin, cx_kind, ry, row_h),
                pal.text_secondary,
                small,
                TEXT_LEFT,
            );
            cv.text(
                kind_label(&word.kind),
                cell(cx_kind, cx_count, ry, row_h),
                pal.text_secondary,
                small,
                TEXT_LEFT,
            );
            cv.text(
                format_count(word.count),
                cell(cx_count, cx_state, ry, row_h),
                pal.text_secondary,
                small,
                TEXT_LEFT,
            );
            let (state_text, state_color) = if word.active {
                ("生效", pal.status_ok)
            } else {
                ("未生效", pal.text_muted)
            };
            cv.text(
                state_text,
                cell(cx_state, ix1 + cv.s(8), ry, row_h),
                state_color,
                small,
                TEXT_LEFT,
            );
        }
        yy += row_h * rows_shown as i32;
    } else {
        let (message, button) = match (&block, &dict.list) {
            (Some((msg, button)), _) => (msg.clone(), *button),
            (None, ListState::Idle | ListState::Loading) => ("正在读取…".to_owned(), None),
            (None, _) if dict.query.trim().is_empty() => {
                ("还没有学到的词，多打打字就有了。".to_owned(), None)
            }
            (None, _) => (
                format!("没有找到和「{}」有关的词。", dict.query.trim()),
                None,
            ),
        };
        let msg_top = if button.is_some() {
            yy + cv.s(30)
        } else {
            yy + (empty_h - cv.s(24)) / 2
        };
        cv.text(
            message,
            RECT {
                left: ix0,
                top: msg_top,
                right: ix1,
                bottom: msg_top + cv.s(24),
            },
            if usable {
                pal.text_muted
            } else {
                pal.text_secondary
            },
            small,
            TEXT_CENTER,
        );
        if let Some((label, action)) = button {
            let bw = cv.button_w(label);
            let by = msg_top + cv.s(36);
            let cxm = (ix0 + ix1) / 2;
            cv.button(
                RECT {
                    left: cxm - bw / 2,
                    top: by,
                    right: cxm - bw / 2 + bw,
                    bottom: by + cv.s(30),
                },
                label,
                action,
                Btn::Normal,
                true,
            );
        }
        yy += empty_h;
    }

    // Pager.
    divider(cv, yy);
    let py = yy + (pager_h - ctl_h) / 2;
    let summary = if !usable || dict.list == ListState::Idle {
        String::new()
    } else if dict.list == ListState::Loading && dict.items.is_empty() {
        "正在读取…".to_owned()
    } else if dict.query.trim().is_empty() {
        format!(
            "共 {} 个词 · 第 {}/{} 页",
            dict.total,
            dict.page + 1,
            dict.page_count()
        )
    } else {
        format!(
            "找到 {} 个 · 第 {}/{} 页",
            dict.total,
            dict.page + 1,
            dict.page_count()
        )
    };
    let next_w = cv.button_w("下一页");
    let prev_w = cv.button_w("上一页");
    let next_rc = RECT {
        left: ix1 - next_w,
        top: py,
        right: ix1,
        bottom: py + ctl_h,
    };
    let prev_rc = RECT {
        left: next_rc.left - cv.s(8) - prev_w,
        top: py,
        right: next_rc.left - cv.s(8),
        bottom: py + ctl_h,
    };
    cv.text(
        summary,
        RECT {
            left: ix0,
            top: py,
            right: prev_rc.left - cv.s(8),
            bottom: py + ctl_h,
        },
        pal.text_secondary,
        small,
        TEXT_LEFT,
    );
    let has_prev = dict.page > 0;
    let has_next = dict.page + 1 < dict.page_count();
    cv.button(
        prev_rc,
        "上一页",
        A::DictPrevPage,
        Btn::Normal,
        idle && has_prev,
    );
    cv.button(
        next_rc,
        "下一页",
        A::DictNextPage,
        Btn::Normal,
        idle && has_next,
    );
    yy += pager_h;

    // Actions.
    divider(cv, yy);
    let ay = yy + (actions_h - ctl_h) / 2;
    if let Some(busy) = busy {
        cv.text(
            busy,
            RECT {
                left: ix0,
                top: ay,
                right: ix1,
                bottom: ay + ctl_h,
            },
            pal.text_secondary,
            small,
            TEXT_LEFT,
        );
    } else {
        let import_w = cv.button_w("导入…");
        let export_w = cv.button_w("导出…");
        let clear_w = cv.button_w("清空词库…");
        let import_rc = RECT {
            left: ix0,
            top: ay,
            right: ix0 + import_w,
            bottom: ay + ctl_h,
        };
        let export_rc = RECT {
            left: import_rc.right + cv.s(8),
            top: ay,
            right: import_rc.right + cv.s(8) + export_w,
            bottom: ay + ctl_h,
        };
        let clear_rc = RECT {
            left: ix1 - clear_w,
            top: ay,
            right: ix1,
            bottom: ay + ctl_h,
        };
        cv.button(import_rc, "导入…", A::DictImport, Btn::Normal, idle);
        cv.button(export_rc, "导出…", A::DictExport, Btn::Normal, idle);
        cv.button(
            clear_rc,
            "清空词库…",
            A::DictClear,
            Btn::Normal,
            idle && dict.total > 0,
        );
    }
    let mut bottom = card.bottom;
    if let Some((note, is_error)) = &dict.note {
        let ny = card.bottom + cv.s(8);
        cv.text(
            note.clone(),
            RECT {
                left: x0 + cv.s(2),
                top: ny,
                right: x1,
                bottom: ny + cv.s(20),
            },
            if *is_error {
                pal.status_warn
            } else {
                pal.text_secondary
            },
            small,
            TEXT_LEFT,
        );
        bottom = ny + cv.s(20);
    }
    state.dict.search_rect = search_rect;
    state.dict.caret = caret;
    bottom
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_counts_and_labels() {
        assert_eq!(format_count(3.0), "3");
        assert_eq!(format_count(2.96), "3");
        assert_eq!(format_count(3.7), "3.7");
        assert_eq!(format_count(12.4), "12");
        assert_eq!(format_count(0.0), "0");
        assert_eq!(format_count(f32::NAN), "0");
        assert_eq!(kind_label("new_word"), "新词");
        assert_eq!(kind_label("english"), "英文");
        assert_eq!(kind_label("phrase"), "词组");
        assert_eq!(export_file_name((2026, 12, 9)), "Pyn词库-20261209.tsv");
    }

    #[test]
    fn page_count_never_zero() {
        let mut view = DictView::default();
        assert_eq!(view.page_count(), 1);
        view.total = PAGE_ROWS;
        assert_eq!(view.page_count(), 1);
        view.total = PAGE_ROWS + 1;
        assert_eq!(view.page_count(), 2);
    }
}
