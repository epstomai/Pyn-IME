//! Window layout: a fixed header (page tabs) and footer (恢复默认 / status / 完成) around the
//! scrollable page content, with popovers, dialogs and the keyboard focus ring drawn on top.

use super::*;
use crate::service::SvcState;
use crate::ui::{Btn, Canvas, Ctl, Row, SECTION_GAP, TEXT_LEFT};

const HEADER_H: i32 = 56;
const FOOTER_H: i32 = 60;
const CONTENT_PAD_TOP: i32 = 4;
const CONTENT_PAD_BOTTOM: i32 = 20;

/// Horizontal extent of the content column: full width minus padding, capped and centered.
pub(crate) fn content_columns(w: i32, scale: f32) -> (i32, i32) {
    let s = |v: i32| ((v as f32) * scale).round() as i32;
    let avail = (w - 2 * s(ui::PAD_X)).max(s(160));
    let cw = avail.min(s(ui::MAX_CONTENT_W));
    let x0 = (w - cw) / 2;
    (x0, x0 + cw)
}

pub(crate) unsafe fn render_settings_surface(
    mem_dc: HDC,
    pixels: &mut [u32],
    w: i32,
    h: i32,
    scale: f32,
    state: &mut AppState,
) {
    state.scale = scale;
    let pal = settings_palette(&state.config, state.high_contrast);
    let px = |v: i32| ((v as f32) * scale).round() as i32;
    let fonts = UiFonts::create(state.fonts.auto_detected.as_str(), &px);
    let old_font = SelectObject(mem_dc, fonts.body.into());
    SetBkMode(mem_dc, TRANSPARENT);

    // Measuring the page may clamp a stale scroll offset (resize, shorter page); redraw then.
    for _ in 0..3 {
        if !draw_frame(mem_dc, pixels, w, h, scale, &pal, &fonts, state) {
            break;
        }
    }

    if state.font_picker_open {
        let _ = GdiFlush();
        let anchor = state.font_btn_rect;
        draw_font_picker_popover(
            mem_dc, pixels, w, h, scale, &pal, &fonts, anchor, state, &px,
        );
    }
    if state.color_picker_open {
        let _ = GdiFlush();
        let anchor = state.accent_btn_rect;
        draw_color_picker_popover(
            mem_dc, pixels, w, h, scale, &pal, &fonts, anchor, state, &px,
        );
    }
    if state.update_modal_open {
        let _ = GdiFlush();
        draw_update_modal(mem_dc, pixels, w, h, scale, &pal, &fonts, state, &px);
    }
    if state.confirm.is_some() {
        let _ = GdiFlush();
        ui::draw_confirm_modal(mem_dc, pixels, w, h, scale, &pal, &fonts, state);
    }
    let _ = GdiFlush();
    draw_focus_ring(pixels, w, h, scale, &pal, state);

    SelectObject(mem_dc, old_font);
    fonts.destroy();
}

/// Draws header, page and footer. Returns true when the scroll offset had to be clamped and the
/// frame must be drawn again.
#[allow(clippy::too_many_arguments)]
unsafe fn draw_frame(
    mem_dc: HDC,
    pixels: &mut [u32],
    w: i32,
    h: i32,
    scale: f32,
    pal: &SettingsPalette,
    fonts: &UiFonts,
    state: &mut AppState,
) -> bool {
    pixels.fill(pal.window_bg.to_bgra());
    let mut cv = Canvas::new(mem_dc, pixels, w, h, scale, *pal, fonts, state.hovered);
    let header_h = cv.s(HEADER_H);
    let footer_h = cv.s(FOOTER_H);
    let viewport = RECT {
        left: 0,
        top: header_h,
        right: w,
        bottom: (h - footer_h).max(header_h + 1),
    };
    state.viewport = viewport;
    let (x0, x1) = content_columns(w, scale);
    let idx = state.page.index();
    let scroll = state.scroll[idx];

    // Page content, scrolled, mouse-clipped to the viewport.
    cv.clip = viewport;
    let top = viewport.top + cv.s(CONTENT_PAD_TOP) - scroll;
    let mut y = top;
    if state.page != Page::About {
        y = draw_service_banner(&mut cv, state, x0, x1, y);
    }
    y = match state.page {
        Page::Appearance => draw_appearance_page(&mut cv, state, x0, x1, y),
        Page::Input => draw_input_page(&mut cv, state, x0, x1, y),
        Page::Dict => dict::draw_dict_page(&mut cv, state, x0, x1, y),
        Page::About => draw_about_page(&mut cv, state, x0, x1, y),
    };
    state.content_h = (y - top) + cv.s(CONTENT_PAD_TOP) + cv.s(CONTENT_PAD_BOTTOM);
    let max_scroll = state.max_scroll();
    if scroll > max_scroll {
        state.scroll[idx] = max_scroll;
        return true;
    }
    cv.flush();
    let content_hits = std::mem::take(&mut cv.hits);

    // Header: page tabs (always visible).
    cv.clip = RECT::default();
    cv.fill(
        RECT {
            left: 0,
            top: 0,
            right: w,
            bottom: header_h,
        },
        pal.window_bg,
    );
    if scroll > 0 {
        cv.fill(
            RECT {
                left: 0,
                top: header_h - 1,
                right: w,
                bottom: header_h,
            },
            pal.card_border,
        );
    }
    let tabs_top = cv.s(12);
    let tabs_rc = RECT {
        left: x0,
        top: tabs_top,
        right: x1,
        bottom: tabs_top + cv.s(32),
    };
    let tabs: Vec<(&str, bool, ControlAction)> = Page::ALL
        .iter()
        .map(|&p| (p.label(), p == state.page, ControlAction::SetPage(p)))
        .collect();
    cv.segmented(tabs_rc, &tabs, true);
    let header_hits = std::mem::take(&mut cv.hits);

    draw_footer(&mut cv, state, x0, x1, h - footer_h, scroll < max_scroll);
    let footer_hits = std::mem::take(&mut cv.hits);

    draw_main_scrollbar(&mut cv, state, viewport, scroll, max_scroll);
    cv.flush();

    let mut hits = header_hits;
    hits.extend(content_hits);
    hits.extend(footer_hits);
    state.hit_regions = hits;
    false
}

fn draw_footer(cv: &mut Canvas, state: &AppState, x0: i32, x1: i32, top: i32, more_below: bool) {
    let pal = cv.pal;
    let (w, h) = (cv.w, cv.h);
    cv.fill(
        RECT {
            left: 0,
            top,
            right: w,
            bottom: h,
        },
        pal.window_bg,
    );
    cv.fill(
        RECT {
            left: 0,
            top,
            right: w,
            bottom: top + 1,
        },
        if more_below {
            pal.card_border
        } else {
            pal.divider
        },
    );
    let btn_h = cv.s(32);
    let by = top + (h - top - btn_h) / 2;
    let reset_label = "恢复默认…";
    let reset_rc = RECT {
        left: x0,
        top: by,
        right: x0 + cv.button_w(reset_label),
        bottom: by + btn_h,
    };
    cv.button(
        reset_rc,
        reset_label,
        ControlAction::ResetDefaults,
        Btn::Normal,
        true,
    );
    let done_w = cv.button_w("完成").max(cv.s(76));
    let done_rc = RECT {
        left: x1 - done_w,
        top: by,
        right: x1,
        bottom: by + btn_h,
    };
    cv.button(
        done_rc,
        "完成",
        ControlAction::CloseWindow,
        Btn::Primary,
        true,
    );

    let up = match state.service.state {
        SvcState::Unknown => state.server_connected,
        _ => state.service.is_up(),
    };
    let dot_x = reset_rc.right + cv.s(20);
    cv.circle(
        dot_x as f32,
        (by + btn_h / 2) as f32,
        3.5 * cv.scale,
        if up { pal.status_ok } else { pal.status_warn },
    );
    let font = cv.fonts.small;
    cv.text(
        state.status_note.clone(),
        RECT {
            left: dot_x + cv.s(10),
            top: by,
            right: done_rc.left - cv.s(12),
            bottom: by + btn_h,
        },
        pal.text_secondary,
        font,
        TEXT_LEFT,
    );
}

fn draw_main_scrollbar(
    cv: &mut Canvas,
    state: &mut AppState,
    vp: RECT,
    scroll: i32,
    max_scroll: i32,
) {
    if max_scroll <= 0 {
        state.main_track = RECT::default();
        state.main_thumb = RECT::default();
        return;
    }
    let pal = cv.pal;
    let track = RECT {
        left: cv.w - cv.s(14),
        top: vp.top + cv.s(3),
        right: cv.w,
        bottom: vp.bottom - cv.s(3),
    };
    let track_h = (track.bottom - track.top).max(1);
    let view_h = (vp.bottom - vp.top).max(1);
    let content_h = view_h + max_scroll;
    let thumb_h = ((track_h as i64 * view_h as i64 / content_h as i64) as i32)
        .max(cv.s(28))
        .min(track_h);
    let usable = (track_h - thumb_h).max(1);
    let thumb_y = track.top + (usable as i64 * scroll as i64 / max_scroll as i64) as i32;
    let active = state.main_drag.is_some() || state.scroll_hover;
    let bar_w = if active { cv.s(8) } else { cv.s(5) };
    let thumb = RECT {
        left: cv.w - cv.s(4) - bar_w,
        top: thumb_y,
        right: cv.w - cv.s(4),
        bottom: thumb_y + thumb_h,
    };
    cv.rrect(
        thumb,
        bar_w as f32 * 0.5,
        if active {
            pal.scroll_thumb_active
        } else {
            pal.scroll_thumb
        },
        None,
    );
    state.main_track = track;
    state.main_thumb = RECT {
        left: track.left,
        right: track.right,
        ..thumb
    };
}

/// Status notices above the page: service not running / loading, dictionary warnings.
fn draw_service_banner(cv: &mut Canvas, state: &AppState, x0: i32, x1: i32, mut y: i32) -> i32 {
    let pal = cv.pal;
    let svc = &state.service;
    // (text, optional button, is a warning)
    type Notice<'a> = (String, Option<(&'a str, ControlAction)>, bool);
    let mut notices: Vec<Notice> = Vec::new();
    match svc.state {
        SvcState::NotRunning => notices.push((
            svc.note
                .clone()
                .unwrap_or_else(|| "服务没在运行。设置会先保存，服务启动后生效。".to_owned()),
            Some(("启动服务", ControlAction::StartService)),
            true,
        )),
        SvcState::Starting => notices.push(("正在启动服务…".to_owned(), None, false)),
        SvcState::Loading => notices.push(("服务正在加载模型，稍等几秒…".to_owned(), None, false)),
        SvcState::Unresponsive => notices.push((
            "服务没有响应，可以打开日志看看。".to_owned(),
            Some(("打开日志", ControlAction::OpenServerLog)),
            true,
        )),
        SvcState::Unknown | SvcState::Running => {}
    }
    if let Some(warning) = &svc.warning {
        notices.push((
            format!("词库没能正常读取：{warning}"),
            Some(("打开位置", ControlAction::OpenDictWarning)),
            true,
        ));
    }
    for (text, button, warn) in notices {
        let bh = cv.s(44);
        let rc = RECT {
            left: x0,
            top: y,
            right: x1,
            bottom: y + bh,
        };
        let (bg, border, dot) = if warn {
            (pal.warn_bg, pal.warn_border, pal.status_warn)
        } else {
            (pal.stage_bg, pal.card_border, pal.text_muted)
        };
        cv.rrect(rc, 8.0 * cv.scale, bg, Some(border));
        cv.circle(
            (x0 + cv.s(16)) as f32,
            (y + bh / 2) as f32,
            3.5 * cv.scale,
            dot,
        );
        let mut text_right = x1 - cv.s(14);
        if let Some((label, action)) = button {
            let bw = cv.button_w(label);
            let btn_h = cv.s(28);
            let brc = RECT {
                left: x1 - cv.s(8) - bw,
                top: y + (bh - btn_h) / 2,
                right: x1 - cv.s(8),
                bottom: y + (bh - btn_h) / 2 + btn_h,
            };
            cv.button(brc, label, action, Btn::Normal, true);
            text_right = brc.left - cv.s(10);
        }
        let font = cv.fonts.small;
        cv.text(
            text,
            RECT {
                left: x0 + cv.s(28),
                top: y,
                right: text_right,
                bottom: y + bh,
            },
            pal.text_primary,
            font,
            TEXT_LEFT,
        );
        y += bh + cv.s(12);
    }
    y
}

unsafe fn draw_appearance_page(
    cv: &mut Canvas,
    state: &mut AppState,
    x0: i32,
    x1: i32,
    mut y: i32,
) -> i32 {
    let pal = cv.pal;
    let scale = cv.scale;
    let px = |v: i32| ((v as f32) * scale).round() as i32;

    // Live preview stage.
    let stage = RECT {
        left: x0,
        top: y,
        right: x1,
        bottom: y + cv.s(112),
    };
    cv.rrect(stage, 8.0 * scale, pal.stage_bg, Some(pal.card_border));
    if pal.stage_dot != pal.stage_bg {
        let step = cv.s(12);
        let mut dy = stage.top + cv.s(8);
        while dy < stage.bottom - cv.s(6) {
            let mut dx = stage.left + cv.s(10);
            while dx < stage.right - cv.s(8) {
                cv.fill(
                    RECT {
                        left: dx,
                        top: dy,
                        right: dx + 1,
                        bottom: dy + 1,
                    },
                    pal.stage_dot,
                );
                dx += step;
            }
            dy += step;
        }
    }
    let small = cv.fonts.small;
    cv.text(
        "实时预览",
        RECT {
            left: x0 + cv.s(12),
            top: y + cv.s(7),
            right: x0 + cv.s(120),
            bottom: y + cv.s(23),
        },
        pal.text_muted,
        small,
        TEXT_LEFT,
    );
    let font_name = state.effective_font_name().to_owned();
    draw_candidate_preview_in_stage(
        cv.dc,
        cv.px,
        cv.w,
        cv.h,
        scale,
        stage,
        &state.config,
        &font_name,
        &px,
    );
    y = stage.bottom + cv.s(SECTION_GAP);

    let c = &state.config;
    let accent_on = c.accent_rgb().is_some();
    y = cv.section(x0, x1, y, "候选窗");
    let rows = vec![
        Row::new(
            "界面主题",
            None,
            Ctl::Segmented {
                width: 186,
                opts: vec![
                    (
                        "自动",
                        c.theme == ThemeMode::Auto,
                        ControlAction::SetTheme(ThemeMode::Auto),
                    ),
                    (
                        "深色",
                        c.theme == ThemeMode::Dark,
                        ControlAction::SetTheme(ThemeMode::Dark),
                    ),
                    (
                        "浅色",
                        c.theme == ThemeMode::Light,
                        ControlAction::SetTheme(ThemeMode::Light),
                    ),
                ],
            },
        ),
        Row::new(
            "候选布局",
            None,
            Ctl::Segmented {
                width: 132,
                opts: vec![
                    (
                        "横排",
                        c.layout == CandidateLayout::Horizontal,
                        ControlAction::SetLayout(CandidateLayout::Horizontal),
                    ),
                    (
                        "竖排",
                        c.layout == CandidateLayout::Vertical,
                        ControlAction::SetLayout(CandidateLayout::Vertical),
                    ),
                ],
            },
        ),
        Row::new(
            "首选高亮",
            None,
            Ctl::Segmented {
                width: 164,
                opts: vec![
                    (
                        "极简边框",
                        c.highlight_style == HighlightStyle::Subtle,
                        ControlAction::SetHighlight(HighlightStyle::Subtle),
                    ),
                    (
                        if accent_on {
                            "实色填充"
                        } else {
                            "黑白反色"
                        },
                        c.highlight_style == HighlightStyle::Inverted,
                        ControlAction::SetHighlight(HighlightStyle::Inverted),
                    ),
                ],
            },
        ),
        Row::new("", None, Ctl::Custom { height: ui::ROW_H }),
        Row::new("", None, Ctl::Custom { height: ui::ROW_H }),
        Row::new(
            "字号",
            None,
            Ctl::Stepper {
                value: format!("{} px", c.font_size),
                dec: ControlAction::FontSizeDec,
                inc: ControlAction::FontSizeInc,
                can_dec: c.font_size > 12,
                can_inc: c.font_size < 22,
            },
        ),
        Row::new(
            "首选字重",
            None,
            Ctl::Segmented {
                width: 228,
                opts: vec![
                    (
                        "常规 400",
                        c.selected_weight == 400,
                        ControlAction::SetSelectedWeight(400),
                    ),
                    (
                        "中等 500",
                        c.selected_weight == 500,
                        ControlAction::SetSelectedWeight(500),
                    ),
                    (
                        "半粗 600",
                        c.selected_weight == 600,
                        ControlAction::SetSelectedWeight(600),
                    ),
                ],
            },
        ),
        Row::new(
            "每页候选数",
            None,
            Ctl::Stepper {
                value: format!("{} 个", c.page_size),
                dec: ControlAction::PageSizeDec,
                inc: ControlAction::PageSizeInc,
                can_dec: c.page_size > 3,
                can_inc: c.page_size < 9,
            },
        ),
        Row::toggle(
            "显示拼音光标",
            None,
            c.show_preedit_caret,
            ControlAction::ToggleCaret,
        ),
    ];
    let (bottom, rects) = cv.card(x0, x1, y, &rows);
    draw_accent_row(cv, state, rects[3]);
    draw_font_row(cv, state, rects[4]);
    bottom
}

/// 主题色: monochrome default, preset swatches and the custom-color button.
fn draw_accent_row(cv: &mut Canvas, state: &mut AppState, row: RECT) {
    let pal = cv.pal;
    let scale = cv.scale;
    let pad = cv.s(14);
    let (rx0, rx1) = (row.left + pad, row.right - pad);
    let cy = (row.top + row.bottom) / 2;
    let current = state.config.accent_rgb();
    let preset_idx = current.and_then(|c| {
        ACCENT_PRESETS
            .iter()
            .position(|&(_, hex)| parse_hex_color(hex) == Some(c))
    });
    let is_custom = current.is_some() && preset_idx.is_none();

    let custom_rc = RECT {
        left: rx1 - cv.s(66),
        top: cy - cv.s(13),
        right: rx1,
        bottom: cy + cv.s(13),
    };
    state.accent_btn_rect = custom_rc;
    let slot = cv.s(24);
    let swatch_r = 7.5 * scale;
    let count = ACCENT_PRESETS.len() + 1;
    let start_x = custom_rc.left - cv.s(8) - slot * (count as i32);
    for i in 0..count {
        let cx_i = start_x + slot * (i as i32) + slot / 2;
        let cx = cx_i as f32;
        let (color, selected) = if i == 0 {
            (pal.text_primary, current.is_none())
        } else {
            let c = parse_hex_color(ACCENT_PRESETS[i - 1].1).unwrap_or((0, 0, 0));
            (Rgb::from(c), preset_idx == Some(i - 1))
        };
        let action = ControlAction::SetAccent(i);
        if selected || cv.hov(action) {
            let ring = if selected {
                pal.text_primary
            } else {
                pal.text_muted
            };
            cv.circle(cx, cy as f32, swatch_r + 3.5 * scale, ring);
            cv.circle(cx, cy as f32, swatch_r + 2.0 * scale, pal.card_bg);
        }
        cv.circle(cx, cy as f32, swatch_r, color);
        cv.hit_active(
            RECT {
                left: cx_i - slot / 2,
                top: row.top + cv.s(4),
                right: cx_i + slot / 2,
                bottom: row.bottom - cv.s(4),
            },
            action,
            selected,
        );
    }

    let hov_custom = cv.hov(ControlAction::PickCustomAccent);
    cv.rrect(
        custom_rc,
        6.0 * scale,
        if hov_custom {
            pal.btn_hover_bg
        } else {
            pal.btn_bg
        },
        Some(if is_custom || state.color_picker_open {
            pal.text_primary
        } else {
            pal.btn_border
        }),
    );
    let mut custom_label_rc = custom_rc;
    if let (true, Some(c)) = (is_custom, current) {
        cv.circle(
            (custom_rc.left + cv.s(13)) as f32,
            cy as f32,
            4.5 * scale,
            Rgb::from(c),
        );
        custom_label_rc.left += cv.s(20);
        custom_label_rc.right -= cv.s(4);
    }
    let (body, small) = (cv.fonts.body, cv.fonts.small);
    cv.text(
        "自定义",
        custom_label_rc,
        pal.btn_fg,
        small,
        ui::TEXT_CENTER,
    );
    cv.hit(custom_rc, ControlAction::PickCustomAccent);

    let title = "主题色";
    let title_w = cv.measure(title, body);
    cv.text(
        title,
        RECT {
            left: rx0,
            top: row.top,
            right: rx0 + title_w + cv.s(4),
            bottom: row.bottom,
        },
        pal.text_primary,
        body,
        TEXT_LEFT,
    );
    let note = match (current, preset_idx) {
        (None, _) => "默认黑白".to_owned(),
        (Some(_), Some(idx)) => format!("{} · {}", ACCENT_PRESETS[idx].0, ACCENT_PRESETS[idx].1),
        (Some(_), None) => state.config.accent_color.clone(),
    };
    cv.text(
        note,
        RECT {
            left: rx0 + title_w + cv.s(10),
            top: row.top,
            right: start_x - cv.s(4),
            bottom: row.bottom,
        },
        pal.text_muted,
        small,
        TEXT_LEFT,
    );
}

fn draw_font_row(cv: &mut Canvas, state: &mut AppState, row: RECT) {
    let pal = cv.pal;
    let pad = cv.s(14);
    let (rx0, rx1) = (row.left + pad, row.right - pad);
    let cy = (row.top + row.bottom) / 2;
    let (body, small) = (cv.fonts.body, cv.fonts.small);
    let title = "字体";
    let title_w = cv.measure(title, body);
    let btn_w = cv.s(236).min(rx1 - rx0 - title_w - cv.s(16)).max(cv.s(120));
    let btn_rc = RECT {
        left: rx1 - btn_w,
        top: cy - cv.s(14),
        right: rx1,
        bottom: cy + cv.s(14),
    };
    state.font_btn_rect = btn_rc;
    let hov = cv.hov(ControlAction::PickFont);
    cv.rrect(
        btn_rc,
        6.0 * cv.scale,
        if hov { pal.btn_hover_bg } else { pal.btn_bg },
        Some(if state.font_picker_open {
            pal.text_primary
        } else {
            pal.btn_border
        }),
    );
    cv.hit(btn_rc, ControlAction::PickFont);
    let label = if state.config.font_family.is_empty() {
        format!("自动（{}）", state.fonts.auto_detected)
    } else {
        state.config.font_family.clone()
    };
    cv.text(
        label,
        RECT {
            left: btn_rc.left + cv.s(10),
            top: btn_rc.top,
            right: btn_rc.right - cv.s(22),
            bottom: btn_rc.bottom,
        },
        pal.btn_fg,
        small,
        TEXT_LEFT,
    );
    cv.text(
        "▾",
        RECT {
            left: btn_rc.right - cv.s(20),
            top: btn_rc.top,
            right: btn_rc.right - cv.s(8),
            bottom: btn_rc.bottom,
        },
        pal.text_muted,
        small,
        ui::TEXT_CENTER,
    );
    cv.text(
        title,
        RECT {
            left: rx0,
            top: row.top,
            right: btn_rc.left - cv.s(8),
            bottom: row.bottom,
        },
        pal.text_primary,
        body,
        TEXT_LEFT,
    );
}

fn draw_input_page(cv: &mut Canvas, state: &AppState, x0: i32, x1: i32, mut y: i32) -> i32 {
    let c = &state.config;
    let gap = cv.s(SECTION_GAP);
    use ControlAction as A;

    y = cv.section(x0, x1, y, "标点");
    let rows = vec![
        Row::toggle(
            "默认用中文标点",
            Some("Ctrl+. 临时切换，Ctrl+Shift+. 始终用中文标点"),
            c.default_chinese_punct,
            A::ToggleDefaultPunct,
        ),
        Row::toggle(
            "数字和英文后用半角符号",
            Some("比如 3.14、example.com 里的点"),
            c.smart_english_punct,
            A::ToggleSmartEnglishPunct,
        ),
        Row::toggle(
            "_ 键直接输出下划线",
            Some("关掉后，中文标点下会输出破折号 ——"),
            c.underscore_halfwidth,
            A::ToggleUnderscoreHalfwidth,
        ),
    ];
    y = cv.card(x0, x1, y, &rows).0 + gap;

    y = cv.section(x0, x1, y, "中英文切换");
    let key = c.shift_toggle_key;
    let rows = vec![
        Row::toggle(
            "单击 Shift 切换中英文",
            None,
            c.shift_toggle,
            A::ToggleShift,
        ),
        Row::new(
            "用哪个 Shift",
            None,
            Ctl::Segmented {
                width: 228,
                opts: vec![
                    (
                        "左右都行",
                        key == ShiftToggleKey::Both,
                        A::SetShiftKey(ShiftToggleKey::Both),
                    ),
                    (
                        "左 Shift",
                        key == ShiftToggleKey::Left,
                        A::SetShiftKey(ShiftToggleKey::Left),
                    ),
                    (
                        "右 Shift",
                        key == ShiftToggleKey::Right,
                        A::SetShiftKey(ShiftToggleKey::Right),
                    ),
                ],
            },
        )
        .enabled(c.shift_toggle),
        Row::toggle(
            "大写字母开头时直接打英文",
            Some("比如输入 Hello 不会被当成拼音"),
            c.initial_upper_english,
            A::ToggleInitialUpper,
        ),
        Row::toggle(
            "切换时显示中 / 英提示",
            None,
            c.show_mode_toast,
            A::ToggleToast,
        ),
    ];
    y = cv.card(x0, x1, y, &rows).0 + gap;

    y = cv.section(x0, x1, y, "选词与翻页");
    let rows = vec![
        Row::toggle(
            "; ' 选第 2、3 个候选",
            Some("打开后，' 不能再用来分隔拼音"),
            c.semicolon_quote_select,
            A::ToggleSemicolonSelect,
        ),
        Row::toggle(
            ", . 翻页",
            Some("打拼音时用逗号、句号翻页"),
            c.comma_period_paging,
            A::ToggleCommaPaging,
        ),
        Row::toggle(
            "计算机和 AI 术语优先",
            Some("写代码、看技术文档时更顺手"),
            c.cs_ai_boost,
            A::ToggleCsAiBoost,
        ),
    ];
    y = cv.card(x0, x1, y, &rows).0 + gap;

    y = cv.section(x0, x1, y, "模糊音与纠错");
    let inner_w = x1 - x0 - cv.s(28);
    let cols = if inner_w >= cv.s(500) {
        4
    } else if inner_w >= cv.s(330) {
        3
    } else {
        2
    };
    let grid_rows = FUZZY_RULES.len().div_ceil(cols) as i32;
    let rows = vec![
        Row::new(
            "",
            None,
            Ctl::Custom {
                height: 36 + grid_rows * 32 + 8,
            },
        ),
        Row::toggle(
            "拼音纠错",
            Some("按错相邻键或字母打反时，也能出正确的字"),
            c.typo_correction,
            A::ToggleTypoCorrection,
        ),
    ];
    let (bottom, rects) = cv.card(x0, x1, y, &rows);
    draw_fuzzy_grid(cv, state, rects[0], cols);
    y = bottom + gap;

    y = cv.section(x0, x1, y, "快捷输入");
    let rows = vec![
        Row::toggle(
            "快捷输入",
            Some("rq 日期、sj 时间、xq 星期，v 加数字出中文数字"),
            c.quick_input,
            A::ToggleQuickInput,
        ),
        Row::toggle(
            "自定义短语",
            Some("用自己设的编码打出常用的话"),
            c.custom_phrases,
            A::ToggleCustomPhrases,
        ),
        Row::new(
            "短语文件",
            Some("每行一条：文本、Tab、编码，可以用 $date 等占位符"),
            Ctl::Buttons(vec![("编辑短语", A::EditCustomPhrases, Btn::Normal, true)]),
        ),
    ];
    cv.card(x0, x1, y, &rows).0
}

fn draw_fuzzy_grid(cv: &mut Canvas, state: &AppState, rect: RECT, cols: usize) {
    let pal = cv.pal;
    let pad = cv.s(14);
    let (x0, x1) = (rect.left + pad, rect.right - pad);
    let (body, small) = (cv.fonts.body, cv.fonts.small);
    cv.text(
        "打错声母或韵母也能出字，候选可能变多。",
        RECT {
            left: x0,
            top: rect.top + cv.s(8),
            right: x1,
            bottom: rect.top + cv.s(32),
        },
        pal.text_muted,
        small,
        TEXT_LEFT,
    );
    let cell_w = (x1 - x0) / cols as i32;
    let cell_h = cv.s(32);
    let grid_top = rect.top + cv.s(36);
    for (i, &(id, label)) in FUZZY_RULES.iter().enumerate() {
        let (r, col) = ((i / cols) as i32, (i % cols) as i32);
        let cell = RECT {
            left: x0 + col * cell_w - cv.s(6),
            top: grid_top + r * cell_h,
            right: x0 + (col + 1) * cell_w - cv.s(8),
            bottom: grid_top + (r + 1) * cell_h,
        };
        let action = ControlAction::ToggleFuzzy(i);
        if cv.hov(action) {
            cv.rrect(cell, 6.0 * cv.scale, pal.btn_hover_bg, None);
        }
        let checked = state.config.fuzzy_rules.iter().any(|r| r == id);
        let bx = cell.left + cv.s(6);
        let by = (cell.top + cell.bottom) / 2 - cv.s(8);
        cv.checkbox(
            RECT {
                left: bx,
                top: by,
                right: bx + cv.s(16),
                bottom: by + cv.s(16),
            },
            checked,
            true,
        );
        cv.text(
            label,
            RECT {
                left: bx + cv.s(24),
                top: cell.top,
                right: cell.right,
                bottom: cell.bottom,
            },
            pal.text_primary,
            body,
            TEXT_LEFT,
        );
        cv.hit(cell, action);
    }
}

fn draw_about_page(cv: &mut Canvas, state: &AppState, x0: i32, x1: i32, mut y: i32) -> i32 {
    let pal = cv.pal;
    let gap = cv.s(SECTION_GAP);
    let svc = &state.service;
    use ControlAction as A;

    y = cv.section(x0, x1, y, "输入法服务");
    let (status, color) = match svc.state {
        SvcState::Unknown => ("正在检查…".to_owned(), pal.text_muted),
        SvcState::NotRunning => (
            svc.note.clone().unwrap_or_else(|| "没在运行".to_owned()),
            pal.status_warn,
        ),
        SvcState::Starting => ("正在启动…".to_owned(), pal.text_muted),
        SvcState::Loading => ("正在加载模型…".to_owned(), pal.text_secondary),
        SvcState::Running if svc.version.is_empty() => ("运行中".to_owned(), pal.status_ok),
        SvcState::Running => (format!("运行中 · v{}", svc.version), pal.status_ok),
        SvcState::Unresponsive => ("没有响应".to_owned(), pal.status_warn),
    };
    let mut rows = Vec::new();
    let status_ctl = if svc.state == SvcState::NotRunning {
        Ctl::Buttons(vec![("启动服务", A::StartService, Btn::Primary, true)])
    } else {
        Ctl::None
    };
    rows.push(Row::new("服务状态", Some(&status), status_ctl).desc_color(color));
    rows.push(Row::new(
        "服务日志",
        Some("遇到问题时可以看看这里"),
        Ctl::Buttons(vec![("打开日志", A::OpenServerLog, Btn::Normal, true)]),
    ));
    if let Some(warning) = &svc.warning {
        rows.push(
            Row::new(
                "词库提醒",
                Some(warning),
                Ctl::Buttons(vec![("打开位置", A::OpenDictWarning, Btn::Normal, true)]),
            )
            .desc_color(pal.status_warn),
        );
    }
    rows.push(Row::new(
        "数据文件夹",
        Some("设置、词库和日志都存在这里"),
        Ctl::Buttons(vec![("打开", A::OpenDataDir, Btn::Normal, true)]),
    ));
    y = cv.card(x0, x1, y, &rows).0 + gap;

    y = cv.section(x0, x1, y, "更新");
    let (phase, latest) = state.update_snapshot();
    let (label, color) = match (&phase, &latest) {
        (UpdatePhase::Available, Some(rel)) => {
            (format!("发现新版本 v{}", rel.version), pal.status_ok)
        }
        (UpdatePhase::Downloading { .. } | UpdatePhase::Verifying | UpdatePhase::Launching, _) => {
            ("正在准备更新…".to_owned(), pal.text_primary)
        }
        (UpdatePhase::Checking, _) => ("正在检查更新…".to_owned(), pal.text_secondary),
        (UpdatePhase::UpToDate, _) => ("已经是最新版".to_owned(), pal.text_secondary),
        (UpdatePhase::Error(_), _) => ("检查更新失败，稍后再试".to_owned(), pal.status_warn),
        _ => ("有新版本时会在这里显示".to_owned(), pal.text_muted),
    };
    let button = if latest.is_some() {
        ("立即更新", A::OpenUpdateModal, Btn::Primary, true)
    } else if matches!(phase, UpdatePhase::Checking) {
        ("检查中…", A::CheckUpdatesNow, Btn::Normal, false)
    } else {
        ("检查更新", A::CheckUpdatesNow, Btn::Normal, true)
    };
    let rows = vec![
        Row::new(
            format!("Pyn v{CURRENT_VERSION}"),
            Some(&label),
            Ctl::Buttons(vec![button]),
        )
        .desc_color(color),
        Row::toggle(
            "自动检查更新",
            Some("有新版本时提醒你，不会自动安装"),
            state.config.auto_check_updates,
            A::ToggleAutoCheckUpdates,
        ),
    ];
    cv.card(x0, x1, y, &rows).0
}

/// Keyboard focus indicator around the focused control (only after keyboard use).
fn draw_focus_ring(
    pixels: &mut [u32],
    w: i32,
    h: i32,
    scale: f32,
    pal: &SettingsPalette,
    state: &AppState,
) {
    if !state.focus_visible {
        return;
    }
    let Some(key) = state.focus else {
        return;
    };
    let Some((rect, clip)) = state.focus_rect(key) else {
        return;
    };
    let thickness = (2.0 * scale).round().max(2.0);
    let gap = ((2.0 * scale).round() as i32).max(2);
    let ring = ui::inflate(rect, gap + thickness as i32);
    ui::draw_ring(
        pixels,
        w,
        h,
        ring,
        8.0 * scale,
        thickness,
        pal.focus_ring,
        clip,
    );
}
