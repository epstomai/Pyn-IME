//! Hidden test hooks that never show a window:
//! * `--render-preview PATH` draws the settings window off-screen with the real drawing code and
//!   saves a BMP (size, DPI, page, scroll, focus, dialogs and fake service / word-list states
//!   are selectable on the command line);
//! * `--ipc-probe PATH --pipe NAME` runs the background requests against a (test) server and
//!   writes what the window would show.

use ime_ipc::protocol::WireUserWord;

use super::*;
use crate::dict::{ListState, PAGE_ROWS};
use crate::service::{Failure, Job, Outcome, Ping, SvcState};

pub(crate) struct SnapshotOpts {
    pub path: String,
    /// Logical client size; `height == 0` renders the whole page.
    pub width: i32,
    pub height: i32,
    pub dpi: u32,
    pub page: Page,
    /// Logical px.
    pub scroll: i32,
    pub theme: Option<ThemeMode>,
    pub layout: Option<CandidateLayout>,
    pub highlight: Option<HighlightStyle>,
    pub accent: Option<String>,
    pub open_font_picker: bool,
    pub open_color_picker: bool,
    pub open_update_modal: bool,
    pub confirm: Option<ConfirmKind>,
    pub high_contrast: bool,
    pub service: SvcState,
    pub dict_warning: bool,
    pub dict_sample: bool,
    pub dict_failure: Option<Failure>,
    pub dict_query: Option<String>,
    pub dict_checked: usize,
    /// Press Tab this many times before drawing (shows the focus ring).
    pub tabs: usize,
    pub hover: Option<(i32, i32)>,
    /// Ask the (test) server given with `--pipe` for the status and word list instead of using
    /// fake states.
    pub live: bool,
}

impl Default for SnapshotOpts {
    fn default() -> Self {
        Self {
            path: String::new(),
            width: INITIAL_W,
            height: 720,
            dpi: 144,
            page: Page::Appearance,
            scroll: 0,
            theme: None,
            layout: None,
            highlight: None,
            accent: None,
            open_font_picker: false,
            open_color_picker: false,
            open_update_modal: false,
            confirm: None,
            high_contrast: false,
            service: SvcState::Running,
            dict_warning: false,
            dict_sample: false,
            dict_failure: None,
            dict_query: None,
            dict_checked: 0,
            tabs: 0,
            hover: None,
            live: false,
        }
    }
}

fn sample_words() -> Vec<WireUserWord> {
    let rows: [(&str, &str, &str, f32, bool); 12] = [
        ("策略模式", "ce lve mo shi", "phrase", 12.0, true),
        ("协程", "xie cheng", "phrase", 8.4, true),
        ("Pyn", "", "english", 6.0, true),
        ("显存", "xian cun", "phrase", 3.2, true),
        ("跳表", "tiao biao", "new_word", 1.6, false),
        ("知识蒸馏", "zhi shi zheng liu", "phrase", 2.0, true),
        ("GitHub", "", "english", 4.0, true),
        ("向量库", "xiang liang ku", "new_word", 0.8, false),
        ("梯度裁剪", "ti du cai jian", "phrase", 2.5, true),
        ("嗯嗯", "en en", "phrase", 15.0, true),
        ("Rust", "", "english", 9.0, true),
        ("拼音输入法", "pin yin shu ru fa", "phrase", 1.0, true),
    ];
    rows.iter()
        .map(|&(text, pinyin, kind, count, active)| WireUserWord {
            text: text.to_owned(),
            pinyin: pinyin.to_owned(),
            kind: kind.to_owned(),
            count,
            active,
        })
        .collect()
}

fn sample_release() -> ReleaseInfo {
    ReleaseInfo {
        tag_name: "v0.3.0".to_owned(),
        version: "0.3.0".to_owned(),
        name: "Pyn 0.3.0".to_owned(),
        body: "## 更新内容\n- 新增词库管理\n- 设置窗口可以缩放和滚动".to_owned(),
        html_url: RELEASES_PAGE_URL.to_owned(),
        windows_zip_url: Some("https://example.invalid/Pyn-0.3.0-windows.zip".to_owned()),
        windows_zip_name: Some("Pyn-0.3.0-windows.zip".to_owned()),
        windows_zip_size: 96_501_669,
        sha256sums_url: None,
    }
}

fn build_state(o: &SnapshotOpts) -> AppState {
    let (mut cfg, connected) = load_initial_config(true);
    if let Some(t) = o.theme {
        cfg.theme = t;
    }
    if let Some(l) = o.layout {
        cfg.layout = l;
    }
    if let Some(h) = o.highlight {
        cfg.highlight_style = h;
    }
    if let Some(accent) = &o.accent {
        cfg.accent_color = accent.clone();
        cfg = cfg.normalized();
    }
    let mut state = AppState::new(cfg, connected);
    state.offline = true;
    state.high_contrast = o.high_contrast;
    HC_SAMPLE_COLORS.store(
        o.high_contrast && !sys::high_contrast_enabled(),
        Ordering::Relaxed,
    );
    state.page = o.page;
    state.service.state = o.service;
    state.service.version = CURRENT_VERSION.to_owned();
    state.server_connected = state.service.is_up();
    state.status_note = if state.server_connected {
        "改动会立即生效".to_owned()
    } else {
        "改动会自动保存".to_owned()
    };
    if o.dict_warning {
        state.service.warning =
            Some("user_dict.tsv 第 12 行格式不对，已备份为 user_dict.tsv.bak".to_owned());
    }
    if o.service == SvcState::Running {
        if let Some(f) = &o.dict_failure {
            state.dict.list = ListState::Failed(f.clone());
        } else if o.dict_sample {
            state.dict.items = sample_words();
            state.dict.total = 57;
            state.dict.list = ListState::Ready;
            for w in state.dict.items.iter().take(o.dict_checked) {
                state.dict.checked.insert(w.text.clone());
            }
        } else {
            state.dict.list = ListState::Ready;
        }
    }
    if let Some(q) = &o.dict_query {
        state.dict.query = q.clone();
        if o.dict_sample {
            state
                .dict
                .items
                .retain(|w| w.text.contains(q.as_str()) || w.pinyin.contains(q.as_str()));
            state.dict.total = state.dict.items.len();
        }
    }
    if o.live {
        if let Outcome::Ping(ping) = service::run(Job::Ping) {
            state.service = service::ServiceView::default();
            state.service.apply_ping(ping);
            state.server_connected = state.service.is_up();
        }
        state.dict = dict::DictView {
            query: o.dict_query.clone().unwrap_or_default(),
            seq: 1,
            ..Default::default()
        };
        if state.service.state == SvcState::Running {
            let outcome = service::run(Job::ListWords {
                seq: 1,
                query: state.dict.query.trim().to_owned(),
                offset: 0,
                limit: PAGE_ROWS,
            });
            state.dict_on_outcome(outcome);
        }
    }
    if o.open_font_picker {
        state.open_font_picker();
    }
    if o.open_color_picker {
        state.open_color_picker();
    }
    if o.open_update_modal {
        let mut guard = state.update_shared.lock().unwrap();
        guard.phase = UpdatePhase::Available;
        guard.latest = Some(sample_release());
        drop(guard);
        state.update_modal_open = true;
    }
    state.confirm = o.confirm;
    if o.confirm.is_some() {
        state.focus = Some(nav::FocusKey::Action(ControlAction::ConfirmCancel));
    }
    state
}

struct Surface {
    sdc: HDC,
    mdc: HDC,
    dib: windows::Win32::Graphics::Gdi::HBITMAP,
    old: windows::Win32::Graphics::Gdi::HGDIOBJ,
    bits: *mut u32,
    w: i32,
    h: i32,
}

impl Surface {
    unsafe fn new(w: i32, h: i32) -> Result<Self, String> {
        let sdc = GetDC(None);
        if sdc.is_invalid() {
            return Err("GetDC failed".into());
        }
        let mdc = CreateCompatibleDC(Some(sdc));
        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                biHeight: -h,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits: *mut core::ffi::c_void = null_mut();
        let dib = CreateDIBSection(Some(sdc), &bmi, DIB_RGB_COLORS, &mut bits, None, 0)
            .map_err(|e| format!("CreateDIBSection: {e}"))?;
        let old = SelectObject(mdc, dib.into());
        Ok(Self {
            sdc,
            mdc,
            dib,
            old,
            bits: bits.cast(),
            w,
            h,
        })
    }

    unsafe fn render(&mut self, state: &mut AppState, scale: f32) {
        let pixels = std::slice::from_raw_parts_mut(self.bits, (self.w * self.h) as usize);
        pages::render_settings_surface(self.mdc, pixels, self.w, self.h, scale, state);
        let _ = GdiFlush();
    }

    unsafe fn save_bmp(&self, path: &str) -> Result<(), String> {
        let pixels = std::slice::from_raw_parts(self.bits, (self.w * self.h) as usize);
        let row_bytes = (self.w * 4) as u32;
        let img_bytes = row_bytes * (self.h as u32);
        let file_size = 54 + img_bytes;
        let mut bmp = Vec::with_capacity(file_size as usize);
        bmp.extend_from_slice(b"BM");
        bmp.extend_from_slice(&file_size.to_le_bytes());
        bmp.extend_from_slice(&0u32.to_le_bytes());
        bmp.extend_from_slice(&54u32.to_le_bytes());
        bmp.extend_from_slice(&40u32.to_le_bytes());
        bmp.extend_from_slice(&self.w.to_le_bytes());
        bmp.extend_from_slice(&(-self.h).to_le_bytes());
        bmp.extend_from_slice(&1u16.to_le_bytes());
        bmp.extend_from_slice(&32u16.to_le_bytes());
        bmp.extend_from_slice(&0u32.to_le_bytes());
        bmp.extend_from_slice(&img_bytes.to_le_bytes());
        bmp.extend_from_slice(&0i32.to_le_bytes());
        bmp.extend_from_slice(&0i32.to_le_bytes());
        bmp.extend_from_slice(&0u32.to_le_bytes());
        bmp.extend_from_slice(&0u32.to_le_bytes());
        for &p in pixels {
            bmp.extend_from_slice(&p.to_le_bytes());
        }
        std::fs::write(path, bmp).map_err(|e| format!("write {path}: {e}"))
    }
}

impl Drop for Surface {
    fn drop(&mut self) {
        unsafe {
            SelectObject(self.mdc, self.old);
            let _ = DeleteObject(self.dib.into());
            let _ = DeleteDC(self.mdc);
            ReleaseDC(None, self.sdc);
        }
    }
}

pub(crate) fn render_snapshot(o: &SnapshotOpts) -> Result<(), String> {
    let mut state = build_state(o);
    let scale = o.dpi.max(48) as f32 / 96.0;
    let px = |v: i32| ((v as f32) * scale).round() as i32;
    let w = px(o.width.max(200));
    unsafe {
        let h = if o.height > 0 {
            px(o.height)
        } else {
            // Measure the whole page, then draw it without scrolling.
            let mut probe = Surface::new(w, px(3000))?;
            probe.render(&mut state, scale);
            let chrome = probe.h - (state.viewport.bottom - state.viewport.top);
            chrome + state.content_h
        };
        let mut surface = Surface::new(w, h.max(px(200)))?;
        state.scroll[state.page.index()] = px(o.scroll);
        surface.render(&mut state, scale);
        if o.tabs > 0 {
            for _ in 0..o.tabs {
                state.move_focus(true);
            }
            surface.render(&mut state, scale);
        }
        if let Some((x, y)) = o.hover {
            state.hovered = state.hit_at(px(x), px(y));
            surface.render(&mut state, scale);
        }
        surface.save_bmp(&o.path)
    }
}

fn describe_ping(ping: &Ping) -> String {
    match ping {
        Ping::Up {
            version,
            model_loaded,
            warning,
        } => format!("up version={version} model_loaded={model_loaded} warning={warning:?}"),
        Ping::Down => "down".to_owned(),
        Ping::NoAnswer => "no answer".to_owned(),
    }
}

/// Runs the background requests against the server on `service::pipe_name()` and writes the
/// results plus the text the word-list page would show. Only read-only / harmless requests.
pub(crate) fn ipc_probe(
    out_path: &str,
    export_path: Option<&str>,
    import_path: Option<&str>,
) -> Result<(), String> {
    let mut lines = vec![format!("pipe: {}", service::pipe_name())];
    let mut state = AppState::new(ImeConfig::default(), false);
    state.offline = true;
    state.page = Page::Dict;

    let Outcome::Ping(ping) = service::run(Job::Ping) else {
        return Err("unexpected outcome".into());
    };
    lines.push(format!("ping: {}", describe_ping(&ping)));
    state.service.apply_ping(ping);
    lines.push(format!("service state: {:?}", state.service.state));

    let words = service::run(Job::ListWords {
        seq: 1,
        query: String::new(),
        offset: 0,
        limit: 5,
    });
    if let Outcome::Words { result, .. } = &words {
        match result {
            Ok((total, items)) => lines.push(format!(
                "list: total={total} first={:?}",
                items.first().map(|w| &w.text)
            )),
            Err(f) => lines.push(format!("list: failed {f:?} -> {}", f.describe())),
        }
    }
    state.dict.seq = 1;
    state.dict_on_outcome(words);
    match state.dict_block_reason() {
        Some((msg, button)) => lines.push(format!(
            "page shows: {msg} button={:?}",
            button.map(|b| b.0)
        )),
        None => lines.push(format!(
            "page shows: list with {} rows",
            state.dict.items.len()
        )),
    }

    if let Outcome::Forgot { removed, failure } = service::run(Job::Forget {
        texts: vec!["这个词肯定没学过".to_owned()],
    }) {
        lines.push(format!("forget: removed={removed} failure={failure:?}"));
    }
    if let Some(path) = export_path {
        if let Outcome::Exported { result, .. } = service::run(Job::Export {
            path: PathBuf::from(path),
        }) {
            lines.push(format!("export: {result:?}"));
        }
    }
    if let Outcome::Imported(result) = service::run(Job::Import {
        path: PathBuf::from(r"C:\definitely\missing\pyn_dict.tsv"),
    }) {
        lines.push(format!("import missing file: {result:?}"));
    }
    if let Some(path) = import_path {
        let outcome = service::run(Job::Import {
            path: PathBuf::from(path),
        });
        if let Outcome::Imported(result) = &outcome {
            lines.push(format!("import {path}: {result:?}"));
        }
        state.dict_on_outcome(outcome);
        lines.push(format!("page note: {:?}", state.dict.note));
        if let Outcome::Words { result, .. } = service::run(Job::ListWords {
            seq: 2,
            query: String::new(),
            offset: 0,
            limit: PAGE_ROWS,
        }) {
            match result {
                Ok((total, items)) => {
                    lines.push(format!("list after import: total={total}"));
                    for w in items {
                        lines.push(format!(
                            "  {} | {} | {} | {} | {}",
                            w.text,
                            w.pinyin,
                            dict::kind_label(&w.kind),
                            dict::format_count(w.count),
                            if w.active { "生效" } else { "未生效" }
                        ));
                    }
                }
                Err(f) => lines.push(format!("list after import failed: {f:?}")),
            }
        }
        let search = service::run(Job::ListWords {
            seq: 3,
            query: "xie".to_owned(),
            offset: 0,
            limit: PAGE_ROWS,
        });
        if let Outcome::Words {
            result: Ok((total, items)),
            ..
        } = search
        {
            let texts: Vec<&str> = items.iter().map(|w| w.text.as_str()).collect();
            lines.push(format!("search 'xie': total={total} {texts:?}"));
        }
    }
    let request = service::request(&IpcRequest::GetConfig, service::CONFIG_TIMEOUT);
    lines.push(format!(
        "get_config ok: {}",
        matches!(request, Ok(IpcResponse::Config { .. }))
    ));
    std::fs::write(out_path, lines.join("\n") + "\n").map_err(|e| format!("write {out_path}: {e}"))
}
