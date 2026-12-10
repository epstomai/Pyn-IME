//! Immediate-mode drawing helpers for the settings pages: a canvas that batches ClearType labels
//! and hit regions, plus buttons, switches, checkboxes, segmented controls, card rows, the focus
//! ring and the confirmation dialog.

use super::*;

/// Logical (96 DPI) layout metrics.
pub(crate) const PAD_X: i32 = 20;
pub(crate) const MAX_CONTENT_W: i32 = 720;
pub(crate) const ROW_H: i32 = 40;
pub(crate) const ROW_H_DESC: i32 = 54;
pub(crate) const SECTION_GAP: i32 = 18;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Btn {
    Normal,
    Primary,
    Danger,
}

pub(crate) struct Canvas<'a> {
    pub dc: HDC,
    pub px: &'a mut [u32],
    pub w: i32,
    pub h: i32,
    pub scale: f32,
    pub pal: SettingsPalette,
    pub fonts: &'a UiFonts,
    pub labels: Vec<PendingLabel>,
    pub hits: Vec<HitRegion>,
    /// Mouse clip for hit regions registered from now on (the scroll viewport); empty = none.
    pub clip: RECT,
    pub hovered: Option<ControlAction>,
}

/// Control the caller lays out in a card row.
pub(crate) enum Ctl<'a> {
    None,
    Toggle {
        on: bool,
        action: ControlAction,
    },
    /// `(label, action, style, enabled)`, laid out right-aligned, left to right.
    Buttons(Vec<(&'a str, ControlAction, Btn, bool)>),
    /// Segmented control of `width` logical px.
    Segmented {
        width: i32,
        opts: Vec<(&'a str, bool, ControlAction)>,
    },
    Stepper {
        value: String,
        dec: ControlAction,
        inc: ControlAction,
        can_dec: bool,
        can_inc: bool,
    },
    /// Drawn by the caller inside the returned row rect; `height` is logical px.
    Custom {
        height: i32,
    },
}

pub(crate) struct Row<'a> {
    pub title: String,
    pub desc: Option<String>,
    pub desc_color: Option<Rgb>,
    pub ctl: Ctl<'a>,
    pub enabled: bool,
}

impl<'a> Row<'a> {
    pub fn new(title: impl Into<String>, desc: Option<&str>, ctl: Ctl<'a>) -> Self {
        Self {
            title: title.into(),
            desc: desc.map(str::to_owned),
            desc_color: None,
            ctl,
            enabled: true,
        }
    }

    pub fn toggle(title: &str, desc: Option<&str>, on: bool, action: ControlAction) -> Self {
        Self::new(title, desc, Ctl::Toggle { on, action })
    }

    pub fn enabled(mut self, enabled: bool) -> Self {
        self.enabled = enabled;
        self
    }

    pub fn desc_color(mut self, color: Rgb) -> Self {
        self.desc_color = Some(color);
        self
    }
}

pub(crate) const TEXT_LEFT: DRAW_TEXT_FORMAT = DRAW_TEXT_FORMAT(
    DT_LEFT.0 | DT_VCENTER.0 | DT_SINGLELINE.0 | DT_NOPREFIX.0 | DT_END_ELLIPSIS.0,
);
pub(crate) const TEXT_CENTER: DRAW_TEXT_FORMAT =
    DRAW_TEXT_FORMAT(DT_CENTER.0 | DT_VCENTER.0 | DT_SINGLELINE.0 | DT_NOPREFIX.0);

impl<'a> Canvas<'a> {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        dc: HDC,
        px: &'a mut [u32],
        w: i32,
        h: i32,
        scale: f32,
        pal: SettingsPalette,
        fonts: &'a UiFonts,
        hovered: Option<ControlAction>,
    ) -> Self {
        Self {
            dc,
            px,
            w,
            h,
            scale,
            pal,
            fonts,
            labels: Vec::with_capacity(128),
            hits: Vec::with_capacity(96),
            clip: RECT::default(),
            hovered,
        }
    }

    /// Logical px to device px.
    pub fn s(&self, v: i32) -> i32 {
        ((v as f32) * self.scale).round() as i32
    }

    pub fn rrect(&mut self, rc: RECT, radius: f32, fill: Rgb, border: Option<Rgb>) {
        draw_aa_rounded_rect(
            self.px, self.w, self.h, rc.left, rc.top, rc.right, rc.bottom, radius, fill, border,
        );
    }

    pub fn fill(&mut self, rc: RECT, color: Rgb) {
        fill_rect_px(
            self.px, self.w, self.h, rc.left, rc.top, rc.right, rc.bottom, color,
        );
    }

    pub fn circle(&mut self, cx: f32, cy: f32, radius: f32, color: Rgb) {
        draw_aa_circle(self.px, self.w, self.h, cx, cy, radius, color);
    }

    pub fn text(
        &mut self,
        text: impl Into<String>,
        rc: RECT,
        color: Rgb,
        font: HFONT,
        flags: DRAW_TEXT_FORMAT,
    ) {
        let text = text.into();
        if text.is_empty() || rc.right <= rc.left || rc.bottom <= rc.top {
            return;
        }
        self.labels.push(PendingLabel {
            text,
            rc,
            color,
            font,
            flags,
        });
    }

    pub fn measure(&self, text: &str, font: HFONT) -> i32 {
        unsafe {
            let old = SelectObject(self.dc, font.into());
            let w = text_width(self.dc, text);
            SelectObject(self.dc, old);
            w
        }
    }

    pub fn hit(&mut self, rect: RECT, action: ControlAction) {
        self.hit_active(rect, action, false);
    }

    pub fn hit_active(&mut self, rect: RECT, action: ControlAction, active: bool) {
        self.hits.push(HitRegion {
            rect,
            action,
            active,
            clip: self.clip,
        });
    }

    pub fn hov(&self, action: ControlAction) -> bool {
        self.hovered == Some(action)
    }

    /// Draws the queued labels on top of the pixels written so far.
    pub unsafe fn flush(&mut self) {
        let _ = GdiFlush();
        for lbl in self.labels.drain(..) {
            SelectObject(self.dc, lbl.font.into());
            draw_text(self.dc, &lbl.text, lbl.rc, lbl.color, lbl.flags);
        }
        let _ = GdiFlush();
    }

    pub fn button_w(&self, label: &str) -> i32 {
        (self.measure(label, self.fonts.small) + self.s(28)).max(self.s(64))
    }

    /// Push button; disabled buttons are drawn muted and get no hit region.
    pub fn button(
        &mut self,
        rc: RECT,
        label: &str,
        action: ControlAction,
        style: Btn,
        enabled: bool,
    ) {
        let pal = self.pal;
        let hov = enabled && self.hov(action);
        let (bg, border, fg) = if !enabled {
            (pal.btn_bg, Some(pal.btn_border), pal.text_disabled)
        } else {
            match style {
                Btn::Normal => (
                    if hov { pal.btn_hover_bg } else { pal.btn_bg },
                    Some(pal.btn_border),
                    pal.btn_fg,
                ),
                Btn::Primary => (
                    if hov {
                        pal.primary_hover_bg
                    } else {
                        pal.primary_bg
                    },
                    None,
                    pal.primary_fg,
                ),
                Btn::Danger => (
                    if hov {
                        pal.danger_hover_bg
                    } else {
                        pal.danger_bg
                    },
                    None,
                    pal.danger_fg,
                ),
            }
        };
        self.rrect(rc, 6.0 * self.scale, bg, border);
        if enabled {
            self.hit(rc, action);
        }
        let font = self.fonts.small;
        self.text(label, rc, fg, font, TEXT_CENTER);
    }

    /// On/off switch inside `rc` (36 x 20 logical).
    pub fn switch(&mut self, rc: RECT, on: bool, enabled: bool) {
        let pal = self.pal;
        let (mut bg, mut border, mut knob) = if on {
            (pal.toggle_on_bg, None, pal.toggle_on_knob)
        } else {
            (
                pal.toggle_off_bg,
                Some(pal.toggle_off_border),
                pal.toggle_off_knob,
            )
        };
        if !enabled {
            let fade =
                |c: Rgb| Rgb::from(ime_ipc::config::mix_rgb(c.into(), pal.card_bg.into(), 0.55));
            bg = fade(bg);
            border = Some(pal.text_disabled);
            knob = if on { fade(knob) } else { pal.text_disabled };
        }
        let sh = (rc.bottom - rc.top) as f32;
        self.rrect(rc, sh * 0.5, bg, border);
        let knob_r = sh * 0.36;
        let knob_cx = if on {
            rc.right as f32 - sh * 0.5
        } else {
            rc.left as f32 + sh * 0.5
        };
        self.circle(knob_cx, (rc.top + rc.bottom) as f32 * 0.5, knob_r, knob);
    }

    /// Square check box inside `rc` (16 x 16 logical).
    pub fn checkbox(&mut self, rc: RECT, checked: bool, enabled: bool) {
        let pal = self.pal;
        let r = 4.0 * self.scale;
        if checked {
            let fill = if enabled {
                pal.toggle_on_bg
            } else {
                pal.text_disabled
            };
            self.rrect(rc, r, fill, None);
            let size = (rc.right - rc.left) as f32;
            let (x, y) = (rc.left as f32, rc.top as f32);
            let half = (0.9 * self.scale).max(0.8);
            let mark = if enabled {
                pal.toggle_on_knob
            } else {
                pal.card_bg
            };
            draw_aa_line(
                self.px,
                self.w,
                self.h,
                (x + size * 0.24, y + size * 0.52),
                (x + size * 0.43, y + size * 0.70),
                half,
                mark,
            );
            draw_aa_line(
                self.px,
                self.w,
                self.h,
                (x + size * 0.43, y + size * 0.70),
                (x + size * 0.77, y + size * 0.32),
                half,
                mark,
            );
        } else {
            let border = if enabled {
                pal.toggle_off_border
            } else {
                pal.text_disabled
            };
            self.rrect(rc, r, pal.card_bg, Some(border));
        }
    }

    pub fn segmented(&mut self, rc: RECT, opts: &[(&str, bool, ControlAction)], enabled: bool) {
        let pal = self.pal;
        self.rrect(rc, 6.0 * self.scale, pal.seg_bg, Some(pal.seg_border));
        let n = opts.len().max(1) as i32;
        let pad = self.s(3);
        let seg_w = ((rc.right - rc.left - pad * 2).max(n)) / n;
        for (i, &(label, active, action)) in opts.iter().enumerate() {
            let sx0 = rc.left + pad + (i as i32) * seg_w;
            let sx1 = if i as i32 == n - 1 {
                rc.right - pad
            } else {
                sx0 + seg_w
            };
            let seg = RECT {
                left: sx0,
                top: rc.top + pad,
                right: sx1,
                bottom: rc.bottom - pad,
            };
            if active {
                let fill = if enabled {
                    pal.seg_active_bg
                } else {
                    pal.seg_bg
                };
                self.rrect(seg, 4.5 * self.scale, fill, Some(pal.btn_border));
            } else if enabled && self.hov(action) {
                self.rrect(seg, 4.5 * self.scale, pal.seg_hover_bg, None);
            }
            if enabled {
                self.hit_active(
                    RECT {
                        left: sx0,
                        top: rc.top,
                        right: sx1,
                        bottom: rc.bottom,
                    },
                    action,
                    active,
                );
            }
            let color = if !enabled {
                pal.text_disabled
            } else if active {
                pal.seg_active_fg
            } else {
                pal.text_secondary
            };
            let font = self.fonts.small;
            self.text(label, seg, color, font, TEXT_CENTER);
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn stepper(
        &mut self,
        rc: RECT,
        value: &str,
        dec: ControlAction,
        inc: ControlAction,
        can_dec: bool,
        can_inc: bool,
        enabled: bool,
    ) {
        let pal = self.pal;
        let bw = rc.bottom - rc.top;
        let left = RECT {
            right: rc.left + bw,
            ..rc
        };
        let right = RECT {
            left: rc.right - bw,
            ..rc
        };
        for (r, action, sym, on) in [(left, dec, "−", can_dec), (right, inc, "+", can_inc)] {
            let live = enabled && on;
            let bg = if live && self.hov(action) {
                pal.btn_hover_bg
            } else {
                pal.btn_bg
            };
            self.rrect(r, 6.0 * self.scale, bg, Some(pal.btn_border));
            if enabled {
                // Both halves stay registered so the stepper keeps one focus stop at its limits.
                self.hit(r, action);
            }
            let font = self.fonts.body_med;
            self.text(
                sym,
                r,
                if live { pal.btn_fg } else { pal.text_disabled },
                font,
                TEXT_CENTER,
            );
        }
        let mid = RECT {
            left: left.right,
            right: right.left,
            ..rc
        };
        let font = self.fonts.body_med;
        self.text(
            value,
            mid,
            if enabled {
                pal.text_primary
            } else {
                pal.text_disabled
            },
            font,
            TEXT_CENTER,
        );
    }

    /// Small muted heading above a card; returns the y where the card starts.
    pub fn section(&mut self, x0: i32, x1: i32, y: i32, title: &str) -> i32 {
        let pal = self.pal;
        let font = self.fonts.section;
        self.text(
            title,
            RECT {
                left: x0 + self.s(2),
                top: y,
                right: x1,
                bottom: y + self.s(18),
            },
            pal.text_muted,
            font,
            TEXT_LEFT,
        );
        y + self.s(24)
    }

    /// Title and optional one-line description on the left of a row.
    #[allow(clippy::too_many_arguments)]
    pub fn row_text(
        &mut self,
        x0: i32,
        x1: i32,
        top: i32,
        h: i32,
        title: &str,
        desc: Option<&str>,
        enabled: bool,
        desc_color: Option<Rgb>,
    ) {
        let pal = self.pal;
        let title_color = if enabled {
            pal.text_primary
        } else {
            pal.text_disabled
        };
        let (body, small) = (self.fonts.body, self.fonts.small);
        match desc {
            None => self.text(
                title,
                RECT {
                    left: x0,
                    top,
                    right: x1,
                    bottom: top + h,
                },
                title_color,
                body,
                TEXT_LEFT,
            ),
            Some(desc) => {
                let block = self.s(36);
                let ty = top + (h - block) / 2;
                self.text(
                    title,
                    RECT {
                        left: x0,
                        top: ty,
                        right: x1,
                        bottom: ty + self.s(19),
                    },
                    title_color,
                    body,
                    TEXT_LEFT,
                );
                let color = if !enabled {
                    pal.text_disabled
                } else {
                    desc_color.unwrap_or(pal.text_muted)
                };
                self.text(
                    desc,
                    RECT {
                        left: x0,
                        top: ty + self.s(20),
                        right: x1,
                        bottom: ty + block,
                    },
                    color,
                    small,
                    TEXT_LEFT,
                );
            }
        }
    }

    pub fn row_h(&self, row: &Row) -> i32 {
        match row.ctl {
            Ctl::Custom { height } => self.s(height),
            _ if row.desc.is_some() => self.s(ROW_H_DESC),
            _ => self.s(ROW_H),
        }
    }

    /// Card with dividers between rows. Returns the card bottom and each row's rect.
    pub fn card(&mut self, x0: i32, x1: i32, y: i32, rows: &[Row]) -> (i32, Vec<RECT>) {
        let pal = self.pal;
        let heights: Vec<i32> = rows.iter().map(|r| self.row_h(r)).collect();
        let total: i32 = heights.iter().sum();
        self.rrect(
            RECT {
                left: x0,
                top: y,
                right: x1,
                bottom: y + total,
            },
            8.0 * self.scale,
            pal.card_bg,
            Some(pal.card_border),
        );
        let mut rects = Vec::with_capacity(rows.len());
        let mut ry = y;
        for (row, &rh) in rows.iter().zip(heights.iter()) {
            if ry > y {
                self.fill(
                    RECT {
                        left: x0 + 1,
                        top: ry,
                        right: x1 - 1,
                        bottom: ry + 1,
                    },
                    pal.divider,
                );
            }
            let rect = RECT {
                left: x0,
                top: ry,
                right: x1,
                bottom: ry + rh,
            };
            self.draw_row(rect, row);
            rects.push(rect);
            ry += rh;
        }
        (ry, rects)
    }

    fn draw_row(&mut self, rect: RECT, row: &Row) {
        let pad = self.s(14);
        let x0 = rect.left + pad;
        let x1 = rect.right - pad;
        let cy = (rect.top + rect.bottom) / 2;
        let ctl_h = self.s(28);
        let ctl_top = cy - ctl_h / 2;
        let mut text_right = x1;
        match &row.ctl {
            Ctl::None | Ctl::Custom { .. } => {}
            Ctl::Toggle { on, action } => {
                let sw = RECT {
                    left: x1 - self.s(36),
                    top: cy - self.s(10),
                    right: x1,
                    bottom: cy - self.s(10) + self.s(20),
                };
                self.switch(sw, *on, row.enabled);
                text_right = sw.left - self.s(12);
                if row.enabled {
                    self.hit(
                        RECT {
                            left: rect.left + self.s(6),
                            top: rect.top + 1,
                            right: rect.right - self.s(6),
                            bottom: rect.bottom - 1,
                        },
                        *action,
                    );
                }
            }
            Ctl::Buttons(btns) => {
                let widths: Vec<i32> = btns.iter().map(|b| self.button_w(b.0)).collect();
                let gap = self.s(8);
                let total: i32 =
                    widths.iter().sum::<i32>() + gap * (widths.len().max(1) as i32 - 1);
                let mut bx = x1 - total;
                text_right = bx - self.s(12);
                for (&(label, action, style, enabled), &bw) in btns.iter().zip(widths.iter()) {
                    let rc = RECT {
                        left: bx,
                        top: ctl_top,
                        right: bx + bw,
                        bottom: ctl_top + ctl_h,
                    };
                    self.button(rc, label, action, style, enabled && row.enabled);
                    bx += bw + gap;
                }
            }
            Ctl::Segmented { width, opts } => {
                let rc = RECT {
                    left: x1 - self.s(*width),
                    top: ctl_top,
                    right: x1,
                    bottom: ctl_top + ctl_h,
                };
                self.segmented(rc, opts, row.enabled);
                text_right = rc.left - self.s(12);
            }
            Ctl::Stepper {
                value,
                dec,
                inc,
                can_dec,
                can_inc,
            } => {
                let rc = RECT {
                    left: x1 - self.s(128),
                    top: ctl_top,
                    right: x1,
                    bottom: ctl_top + ctl_h,
                };
                self.stepper(rc, value, *dec, *inc, *can_dec, *can_inc, row.enabled);
                text_right = rc.left - self.s(12);
            }
        }
        if !row.title.is_empty() {
            self.row_text(
                x0,
                text_right,
                rect.top,
                rect.bottom - rect.top,
                &row.title,
                row.desc.as_deref(),
                row.enabled,
                row.desc_color,
            );
        }
    }
}

/// Anti-aliased line segment of half-width `half_w` (device px).
pub(crate) fn draw_aa_line(
    pixels: &mut [u32],
    buf_w: i32,
    buf_h: i32,
    a: (f32, f32),
    b: (f32, f32),
    half_w: f32,
    color: Rgb,
) {
    let min_x = ((a.0.min(b.0) - half_w - 1.0).floor() as i32).max(0);
    let max_x = ((a.0.max(b.0) + half_w + 1.0).ceil() as i32).min(buf_w);
    let min_y = ((a.1.min(b.1) - half_w - 1.0).floor() as i32).max(0);
    let max_y = ((a.1.max(b.1) + half_w + 1.0).ceil() as i32).min(buf_h);
    let (dx, dy) = (b.0 - a.0, b.1 - a.1);
    let len2 = (dx * dx + dy * dy).max(1e-6);
    for py in min_y..max_y {
        let row = (py * buf_w) as usize;
        for px in min_x..max_x {
            let (fx, fy) = (px as f32 + 0.5 - a.0, py as f32 + 0.5 - a.1);
            let t = ((fx * dx + fy * dy) / len2).clamp(0.0, 1.0);
            let (ex, ey) = (fx - t * dx, fy - t * dy);
            let cov = (half_w + 0.5 - (ex * ex + ey * ey).sqrt()).clamp(0.0, 1.0);
            if cov > 0.001 {
                let idx = row + px as usize;
                pixels[idx] = blend_over(
                    pixels[idx],
                    color.0 as f32,
                    color.1 as f32,
                    color.2 as f32,
                    cov,
                );
            }
        }
    }
}

/// Rounded-rect outline `thickness` px wide just inside `rc`, limited to `clip` when non-empty.
#[allow(clippy::too_many_arguments)]
pub(crate) fn draw_ring(
    pixels: &mut [u32],
    buf_w: i32,
    buf_h: i32,
    rc: RECT,
    radius: f32,
    thickness: f32,
    color: Rgb,
    clip: RECT,
) {
    if rc.right <= rc.left || rc.bottom <= rc.top {
        return;
    }
    let (cx, cy) = (
        (rc.left + rc.right) as f32 * 0.5,
        (rc.top + rc.bottom) as f32 * 0.5,
    );
    let (hw, hh) = (
        (rc.right - rc.left) as f32 * 0.5,
        (rc.bottom - rc.top) as f32 * 0.5,
    );
    let r = radius.min(hw).min(hh).max(0.0);
    let (bx, by) = ((hw - r).max(0.0), (hh - r).max(0.0));
    let has_clip = clip.right > clip.left && clip.bottom > clip.top;
    let mut min_x = (rc.left - 1).max(0);
    let mut max_x = (rc.right + 1).min(buf_w);
    let mut min_y = (rc.top - 1).max(0);
    let mut max_y = (rc.bottom + 1).min(buf_h);
    if has_clip {
        min_x = min_x.max(clip.left);
        max_x = max_x.min(clip.right);
        min_y = min_y.max(clip.top);
        max_y = max_y.min(clip.bottom);
    }
    for py in min_y..max_y {
        let dy = (py as f32 + 0.5 - cy).abs() - by;
        let row = (py * buf_w) as usize;
        for px in min_x..max_x {
            let dx = (px as f32 + 0.5 - cx).abs() - bx;
            let sd = (dx.max(0.0).powi(2) + dy.max(0.0).powi(2)).sqrt() + dx.max(dy).min(0.0) - r;
            let outer = (0.5 - sd).clamp(0.0, 1.0);
            let inner = (0.5 - (sd + thickness)).clamp(0.0, 1.0);
            let cov = outer - inner;
            if cov > 0.001 {
                let idx = row + px as usize;
                pixels[idx] = blend_over(
                    pixels[idx],
                    color.0 as f32,
                    color.1 as f32,
                    color.2 as f32,
                    cov,
                );
            }
        }
    }
}

pub(crate) fn inflate(rc: RECT, d: i32) -> RECT {
    RECT {
        left: rc.left - d,
        top: rc.top - d,
        right: rc.right + d,
        bottom: rc.bottom + d,
    }
}

pub(crate) fn union_rect(a: RECT, b: RECT) -> RECT {
    RECT {
        left: a.left.min(b.left),
        top: a.top.min(b.top),
        right: a.right.max(b.right),
        bottom: a.bottom.max(b.bottom),
    }
}

/// Height of `text` wrapped to `width` px in `font`.
pub(crate) unsafe fn wrapped_text_height(dc: HDC, text: &str, font: HFONT, width: i32) -> i32 {
    let old = SelectObject(dc, font.into());
    let mut utf16: Vec<u16> = text.encode_utf16().collect();
    let mut rc = RECT {
        left: 0,
        top: 0,
        right: width.max(1),
        bottom: 0,
    };
    DrawTextW(
        dc,
        &mut utf16,
        &mut rc,
        DT_LEFT | DT_WORDBREAK | DT_NOPREFIX | DT_CALCRECT,
    );
    SelectObject(dc, old);
    rc.bottom - rc.top
}

/// Modal yes / no dialog for destructive actions (`state.confirm`).
#[allow(clippy::too_many_arguments)]
pub(crate) unsafe fn draw_confirm_modal(
    mem_dc: HDC,
    pixels: &mut [u32],
    w: i32,
    h: i32,
    scale: f32,
    pal: &SettingsPalette,
    fonts: &UiFonts,
    state: &mut AppState,
) {
    let Some(kind) = state.confirm else {
        return;
    };
    let is_light = resolve_is_light(state.config.theme);
    dim_backdrop(
        pixels,
        w,
        h,
        if state.high_contrast {
            0.0
        } else if is_light {
            0.34
        } else {
            0.56
        },
    );
    let (title, body, ok_label) = kind.texts();
    let mut cv = Canvas::new(mem_dc, pixels, w, h, scale, *pal, fonts, state.hovered);
    let pad = cv.s(22);
    let modal_w = cv.s(420).min(w - cv.s(24));
    let text_w = modal_w - pad * 2;
    let body_h = wrapped_text_height(mem_dc, body, fonts.small, text_w).max(cv.s(18));
    let btn_h = cv.s(32);
    let modal_h = cv.s(20) + cv.s(26) + cv.s(10) + body_h + cv.s(22) + btn_h + cv.s(20);
    let mx0 = (w - modal_w) / 2;
    let my0 = ((h - modal_h) / 2).max(cv.s(8));
    let modal = RECT {
        left: mx0,
        top: my0,
        right: mx0 + modal_w,
        bottom: my0 + modal_h,
    };
    state.confirm_rect = modal;
    if !state.high_contrast {
        draw_aa_shadow(
            cv.px,
            w,
            h,
            modal.left,
            modal.top,
            modal.right,
            modal.bottom,
            12.0 * scale,
            is_light,
        );
    }
    cv.rrect(modal, 12.0 * scale, pal.card_bg, Some(pal.card_border));
    let title_rc = RECT {
        left: mx0 + pad,
        top: my0 + cv.s(20),
        right: modal.right - pad,
        bottom: my0 + cv.s(46),
    };
    cv.text(title, title_rc, pal.text_primary, fonts.title, TEXT_LEFT);
    let body_rc = RECT {
        left: mx0 + pad,
        top: title_rc.bottom + cv.s(10),
        right: modal.right - pad,
        bottom: title_rc.bottom + cv.s(10) + body_h,
    };
    cv.text(
        body,
        body_rc,
        pal.text_secondary,
        fonts.small,
        DT_LEFT | DT_WORDBREAK | DT_NOPREFIX,
    );
    let by1 = modal.bottom - cv.s(20);
    let ok_w = cv.button_w(ok_label).max(cv.s(88));
    let cancel_w = cv.button_w("取消").max(cv.s(72));
    let ok_rc = RECT {
        left: modal.right - pad - ok_w,
        top: by1 - btn_h,
        right: modal.right - pad,
        bottom: by1,
    };
    let cancel_rc = RECT {
        left: ok_rc.left - cv.s(10) - cancel_w,
        top: by1 - btn_h,
        right: ok_rc.left - cv.s(10),
        bottom: by1,
    };
    cv.button(
        cancel_rc,
        "取消",
        ControlAction::ConfirmCancel,
        Btn::Normal,
        true,
    );
    cv.button(ok_rc, ok_label, ControlAction::ConfirmOk, Btn::Danger, true);
    cv.flush();
    state.hit_regions = std::mem::take(&mut cv.hits);
}
