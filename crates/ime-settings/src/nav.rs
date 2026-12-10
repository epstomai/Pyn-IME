//! Keyboard navigation: focus stops derived from the hit regions (in drawing order), Tab /
//! Shift+Tab between them, arrow keys inside segmented groups and steppers, Space / Enter to
//! activate, and scrolling the focused control into view.

use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetKeyState, VK_CONTROL, VK_DELETE, VK_END, VK_F5, VK_HOME, VK_LEFT, VK_RIGHT, VK_SHIFT,
    VK_SPACE, VK_TAB,
};

use super::*;

/// Controls that share one Tab stop; arrow keys move inside the group.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FocusGroup {
    Tabs,
    Theme,
    Layout,
    Highlight,
    Accent,
    FontSize,
    Weight,
    PageSize,
    ShiftKey,
    FontScope,
    DictList,
}

impl FocusGroup {
    fn is_stepper(self) -> bool {
        matches!(self, FocusGroup::FontSize | FocusGroup::PageSize)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FocusKey {
    Action(ControlAction),
    Group(FocusGroup),
}

/// The Tab stop an action belongs to; `None` for drag areas and list items handled elsewhere.
pub(crate) fn focus_key(action: ControlAction) -> Option<FocusKey> {
    use ControlAction as A;
    let group = match action {
        A::SetPage(_) => FocusGroup::Tabs,
        A::SetTheme(_) => FocusGroup::Theme,
        A::SetLayout(_) => FocusGroup::Layout,
        A::SetHighlight(_) => FocusGroup::Highlight,
        A::SetAccent(_) => FocusGroup::Accent,
        A::FontSizeDec | A::FontSizeInc => FocusGroup::FontSize,
        A::SetSelectedWeight(_) => FocusGroup::Weight,
        A::PageSizeDec | A::PageSizeInc => FocusGroup::PageSize,
        A::SetShiftKey(_) => FocusGroup::ShiftKey,
        A::SetFontCjkOnly(_) => FocusGroup::FontScope,
        A::DictToggleRow(_) => FocusGroup::DictList,
        A::ColorPickerSatVal | A::ColorPickerHue | A::SelectFontItem(_) => return None,
        other => return Some(FocusKey::Action(other)),
    };
    Some(FocusKey::Group(group))
}

fn key_down(vk: u16) -> bool {
    unsafe { GetKeyState(vk as i32) < 0 }
}

fn has_area(rc: RECT) -> bool {
    rc.right > rc.left && rc.bottom > rc.top
}

impl AppState {
    /// Tab stops in drawing order (header, page content, footer; or the open dialog's buttons).
    pub(crate) fn focus_stops(&self) -> Vec<FocusKey> {
        let mut out: Vec<FocusKey> = Vec::new();
        for region in &self.hit_regions {
            if let Some(key) = focus_key(region.action) {
                if !out.contains(&key) {
                    out.push(key);
                }
            }
        }
        out
    }

    fn group_members(&self, group: FocusGroup) -> Vec<HitRegion> {
        self.hit_regions
            .iter()
            .filter(|r| focus_key(r.action) == Some(FocusKey::Group(group)))
            .copied()
            .collect()
    }

    /// Bounds of the focused control and the clip it lives in (empty = not scrollable).
    pub(crate) fn focus_rect(&self, key: FocusKey) -> Option<(RECT, RECT)> {
        if key == FocusKey::Group(FocusGroup::DictList) {
            let row = self
                .hit_regions
                .iter()
                .find(|r| r.action == ControlAction::DictToggleRow(self.dict.cursor))?;
            return Some((row.rect, row.clip));
        }
        let mut found: Option<(RECT, RECT)> = None;
        for region in self
            .hit_regions
            .iter()
            .filter(|r| focus_key(r.action) == Some(key))
        {
            found = Some(match found {
                None => (region.rect, region.clip),
                Some((rc, clip)) => (ui::union_rect(rc, region.rect), clip),
            });
        }
        found
    }

    pub(crate) fn max_scroll(&self) -> i32 {
        (self.content_h - (self.viewport.bottom - self.viewport.top)).max(0)
    }

    pub(crate) fn scroll_by(&mut self, dy: i32) -> bool {
        let idx = self.page.index();
        let next = (self.scroll[idx] + dy).clamp(0, self.max_scroll());
        let changed = next != self.scroll[idx];
        self.scroll[idx] = next;
        changed
    }

    /// Scrolls the page so the focused control is fully visible.
    pub(crate) fn ensure_focus_visible(&mut self) {
        let Some(key) = self.focus else {
            return;
        };
        let Some((rect, clip)) = self.focus_rect(key) else {
            return;
        };
        if !has_area(clip) {
            return;
        }
        let margin = ((12.0 * self.scale).round() as i32).max(4);
        let vp = self.viewport;
        if rect.top < vp.top + margin {
            self.scroll_by(rect.top - (vp.top + margin));
        } else if rect.bottom > vp.bottom - margin {
            let need = rect.bottom - (vp.bottom - margin);
            let room = rect.top - (vp.top + margin);
            self.scroll_by(need.min(room.max(0)));
        }
    }

    pub(crate) fn move_focus(&mut self, forward: bool) {
        let stops = self.focus_stops();
        if stops.is_empty() {
            self.focus = None;
            return;
        }
        let n = stops.len();
        let next = match self.focus.and_then(|f| stops.iter().position(|s| *s == f)) {
            None if forward => 0,
            None => n - 1,
            Some(i) if forward => (i + 1) % n,
            Some(i) => (i + n - 1) % n,
        };
        self.focus = Some(stops[next]);
        self.focus_visible = true;
        self.ensure_focus_visible();
    }

    /// Focus the first stop when the current focus is gone (dialog opened / closed, page switch).
    fn ensure_focus_valid(&mut self) {
        let stops = self.focus_stops();
        if self.focus.is_some_and(|f| !stops.contains(&f)) {
            self.focus = None;
        }
    }

    fn switch_page_by(&mut self, delta: i32) {
        let pages = Page::ALL;
        let cur = self.page.index() as i32;
        let n = pages.len() as i32;
        let next = pages[((cur + delta).rem_euclid(n)) as usize];
        self.set_page(next);
        self.focus = Some(FocusKey::Group(FocusGroup::Tabs));
        self.focus_visible = true;
    }
}

unsafe fn invalidate(hwnd: HWND) {
    if !hwnd.0.is_null() {
        let _ = InvalidateRect(Some(hwnd), None, false);
    }
}

/// Activates the focused control like a click (Space / Enter).
unsafe fn activate_focus(hwnd: HWND, state: &mut AppState) {
    match state.focus {
        Some(FocusKey::Action(action)) => perform_action(hwnd, state, action),
        Some(FocusKey::Group(FocusGroup::DictList))
            if state.dict.cursor < state.dict.items.len() =>
        {
            perform_action(hwnd, state, ControlAction::DictToggleRow(state.dict.cursor));
        }
        _ => {}
    }
}

/// Arrow keys inside the focused group. Returns false when the focus is not a group.
unsafe fn arrow_in_group(hwnd: HWND, state: &mut AppState, vk: u16) -> bool {
    let Some(FocusKey::Group(group)) = state.focus else {
        return false;
    };
    let back = vk == VK_LEFT.0 || vk == VK_UP.0;
    if group == FocusGroup::DictList {
        let len = state.dict.items.len();
        if vk == VK_UP.0 || vk == VK_DOWN.0 {
            if len > 0 {
                let cur = state.dict.cursor.min(len - 1);
                state.dict.cursor = if back {
                    cur.saturating_sub(1)
                } else {
                    (cur + 1).min(len - 1)
                };
                state.focus_visible = true;
                state.ensure_focus_visible();
                invalidate(hwnd);
            }
            return true;
        }
        return false;
    }
    let members = state.group_members(group);
    if members.is_empty() {
        return false;
    }
    if group.is_stepper() {
        // Members are [decrement, increment].
        let target = if back {
            members[0]
        } else {
            members[members.len() - 1]
        };
        perform_action(hwnd, state, target.action);
        return true;
    }
    let cur = members.iter().position(|r| r.active);
    let next = match (cur, back) {
        (None, _) => 0,
        (Some(i), true) => i.saturating_sub(1),
        (Some(i), false) => (i + 1).min(members.len() - 1),
    };
    if cur != Some(next) {
        perform_action(hwnd, state, members[next].action);
    }
    true
}

unsafe fn font_picker_key(hwnd: HWND, state: &mut AppState, vk: u16) -> bool {
    let total = state.font_total_items;
    let vis = state.font_visible_rows.max(1);
    let page = vis.saturating_sub(1).max(1);
    let cursor = state.font_cursor.min(total.saturating_sub(1));
    let new_cursor = if vk == VK_ESCAPE.0 || vk == VK_TAB.0 {
        state.font_picker_open = false;
        state.hovered = None;
        state.dragging_scrollbar = false;
        state.focus = Some(FocusKey::Action(ControlAction::PickFont));
        invalidate(hwnd);
        return true;
    } else if vk == VK_RETURN.0 {
        let items = state.filtered_font_items();
        if let Some((_, chosen, _)) = items.get(cursor) {
            state.config.font_family = chosen.clone();
            state.font_picker_open = false;
            state.hovered = None;
            state.dragging_scrollbar = false;
            state.focus = Some(FocusKey::Action(ControlAction::PickFont));
            state.persist_and_push();
        }
        return true;
    } else if vk == VK_UP.0 {
        cursor.saturating_sub(1)
    } else if vk == VK_DOWN.0 {
        (cursor + 1).min(total.saturating_sub(1))
    } else if vk == VK_PRIOR.0 {
        cursor.saturating_sub(page)
    } else if vk == VK_NEXT.0 {
        (cursor + page).min(total.saturating_sub(1))
    } else if vk == VK_HOME.0 {
        0
    } else if vk == VK_END.0 {
        total.saturating_sub(1)
    } else {
        return false;
    };
    state.font_cursor = new_cursor;
    state.focus_visible = true;
    // Keep the cursor row inside the visible window of the list.
    if new_cursor < state.font_scroll {
        state.font_scroll = new_cursor;
    } else if new_cursor >= state.font_scroll + vis {
        state.font_scroll = new_cursor + 1 - vis;
    }
    invalidate(hwnd);
    true
}

/// WM_KEYDOWN. Returns true when the key was handled.
pub(crate) unsafe fn handle_key(hwnd: HWND, state: &mut AppState, vk: u16) -> bool {
    let shift = key_down(VK_SHIFT.0);
    let ctrl = key_down(VK_CONTROL.0);

    // Dialogs and popovers own the keyboard while open.
    if state.confirm.is_some() {
        if vk == VK_ESCAPE.0 {
            perform_action(hwnd, state, ControlAction::ConfirmCancel);
        } else if vk == VK_TAB.0 || vk == VK_LEFT.0 || vk == VK_RIGHT.0 {
            state.move_focus(!(shift || vk == VK_LEFT.0));
            invalidate(hwnd);
        } else if vk == VK_RETURN.0 || vk == VK_SPACE.0 {
            activate_focus(hwnd, state);
        }
        return true;
    }
    if state.update_modal_open {
        if vk == VK_ESCAPE.0 {
            perform_action(hwnd, state, ControlAction::CloseUpdateModal);
        } else if vk == VK_TAB.0 {
            state.move_focus(!shift);
            invalidate(hwnd);
        } else if vk == VK_RETURN.0 || vk == VK_SPACE.0 {
            activate_focus(hwnd, state);
        }
        return true;
    }
    if state.color_picker_open {
        if vk == VK_ESCAPE.0 || vk == VK_RETURN.0 {
            if state.picker_drag.take().is_some() {
                let _ = ReleaseCapture();
            }
            state.close_color_picker(vk == VK_RETURN.0);
            state.focus = Some(FocusKey::Action(ControlAction::PickCustomAccent));
            invalidate(hwnd);
            return true;
        }
        if vk == VK_TAB.0 {
            state.move_focus(!shift);
            invalidate(hwnd);
            return true;
        }
        if vk == VK_SPACE.0 {
            activate_focus(hwnd, state);
        }
        return true;
    }
    if state.font_picker_open {
        return font_picker_key(hwnd, state, vk);
    }

    state.ensure_focus_valid();
    let search_focused = state.focus == Some(FocusKey::Action(ControlAction::DictSearchBox));
    let list_focused = state.focus == Some(FocusKey::Group(FocusGroup::DictList));
    let line = ((40.0 * state.scale).round() as i32).max(1);
    let page_h = ((state.viewport.bottom - state.viewport.top) - line).max(line);

    let handled = if vk == VK_TAB.0 {
        if ctrl {
            state.switch_page_by(if shift { -1 } else { 1 });
        } else {
            state.move_focus(!shift);
        }
        true
    } else if ctrl && (vk == VK_PRIOR.0 || vk == VK_NEXT.0) {
        state.switch_page_by(if vk == VK_PRIOR.0 { -1 } else { 1 });
        true
    } else if vk == VK_RETURN.0 && search_focused {
        state.dict_search_now();
        true
    } else if vk == VK_SPACE.0 && search_focused {
        false // typed into the box via WM_CHAR
    } else if vk == VK_SPACE.0 || vk == VK_RETURN.0 {
        state.focus_visible = true;
        activate_focus(hwnd, state);
        true
    } else if vk == VK_ESCAPE.0 && search_focused {
        if state.dict.query.is_empty() {
            state.focus = None;
        } else {
            perform_action(hwnd, state, ControlAction::DictClearSearch);
        }
        true
    } else if vk == VK_LEFT.0 || vk == VK_RIGHT.0 || vk == VK_UP.0 || vk == VK_DOWN.0 {
        if search_focused {
            // The box has no movable caret; Down jumps into the list below it.
            if vk == VK_DOWN.0 && !state.dict.items.is_empty() {
                state.focus = Some(FocusKey::Group(FocusGroup::DictList));
                state.focus_visible = true;
                state.ensure_focus_visible();
            }
            true
        } else if arrow_in_group(hwnd, state, vk) {
            true
        } else if vk == VK_UP.0 || vk == VK_DOWN.0 {
            state.scroll_by(if vk == VK_UP.0 { -line } else { line });
            true
        } else {
            false
        }
    } else if vk == VK_PRIOR.0 || vk == VK_NEXT.0 {
        if list_focused {
            perform_action(
                hwnd,
                state,
                if vk == VK_PRIOR.0 {
                    ControlAction::DictPrevPage
                } else {
                    ControlAction::DictNextPage
                },
            );
        } else {
            state.scroll_by(if vk == VK_PRIOR.0 { -page_h } else { page_h });
        }
        true
    } else if (vk == VK_HOME.0 || vk == VK_END.0) && !search_focused {
        if list_focused {
            state.dict.cursor = if vk == VK_HOME.0 {
                0
            } else {
                state.dict.items.len().saturating_sub(1)
            };
            state.ensure_focus_visible();
        } else {
            let idx = state.page.index();
            state.scroll[idx] = if vk == VK_HOME.0 {
                0
            } else {
                state.max_scroll()
            };
        }
        true
    } else if vk == VK_DELETE.0 && list_focused {
        perform_action(hwnd, state, ControlAction::DictDeleteSelected);
        true
    } else if vk == VK_F5.0 {
        state.refresh_now();
        true
    } else {
        false
    };
    if handled {
        invalidate(hwnd);
    }
    handled
}
