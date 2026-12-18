//! Guest memory inspection for dialog & modal screen button auto-snap and D-Pad navigation.
//!
//! Reads `gWinMgr` (`0x006f_e8f4`) -> active modal window (`+0x24` / `+0x28`) and traverses its
//! `cWinBase` child window list (`+0x38`) in `SharedGuestMemory` to locate visible, enabled
//! interactive targets for `SIMS_AUTO_DIALOG_MOUSE`.

use crate::host_memory::SharedGuestMemory;
use std::sync::{Arc, Mutex};

const G_WIN_MGR_PTR: u32 = 0x006f_e8f4;
const G_WIN_MGR_MODAL_CUR_OFF: u32 = 0x24;
const G_WIN_MGR_MODAL_ROOT_OFF: u32 = 0x28;
const G_WIN_MGR_ROOT_WIN_OFF: u32 = 0x2c;

// `cWinBase` layout offsets verified in Sims.exe (Complete Collection v1.9.1.0).
const CWIN_SCREEN_RECT_OFF: u32 = 0x0c; // left, top, right, bottom (4 x i32)
const CWIN_CHILDREN_SENTINEL_OFF: u32 = 0x38;
const CWIN_FLAGS_OFF: u32 = 0x9c;

const CWIN_FLAG_VISIBLE: u32 = 0x01;
const CWIN_FLAG_ENABLED: u32 = 0x02;
const CWIN_FLAG_ACTIVE_MASK: u32 = CWIN_FLAG_VISIBLE | CWIN_FLAG_ENABLED;

const RDATA_START: u32 = 0x0066_6000;
const RDATA_END: u32 = 0x006c_0000;
const CWIN_BASE_SLOT0: u32 = 0x005d_c8b5;
const CWIN_BASE_SLOT57_MOUSEDOWN: u32 = 0x005d_d76b;
const CWIN_BTN_SLOT76: u32 = 0x005e_4f36;
const CWIN_BUTTON_VT: u32 = 0x0067_3ff4;
const CTSWIN_BUTTON_VT: u32 = 0x0067_5ccc;
const CWIN_EDIT_DT_LOT_DESC_VT: u32 = 0x0066_b59c;

/// Maximum child/tree nodes walked per update to guard against transient torn pointers.
const MAX_WALK_NODES: usize = 512;

/// Modal popup dialog vtables (Priority 1, 1D Left/Right navigation).
pub const POPUP_DIALOG_VTABLES: &[u32] = &[
    0x0067_41a4, 0x0067_4194, // cTSWinMsgBox
    0x0066_ad20, 0x0066_ab80, // cTSWinDlg
    0x0067_45e8, 0x0067_45b8, // cTSWinGenDlg
    0x0066_cd10, 0x0066_cd00, 0x0066_6ddc, // cWinPictureDialog (incl. Help / Tutorial)
    0x0066_d074, 0x0066_d064, // cWinPictureSplashDialog
    0x0066_d224, 0x0066_d214, // cWinProgressPictureDialog
    0x0066_d3d4, 0x0066_d3c4, // cWinRadioDialogBox
    0x0066_9fd4,              // cWinBudgetDlg
    0x0066_b59c,              // cWinEditDTLotDesc
];

pub const PICK_FAMILY_VTABLES: &[u32] = &[0x0067_0c70, 0x0067_0c40]; // cWinPickFamily
pub const DESIGN_FAMILY_VTABLES: &[u32] = &[0x0066_fd08, 0x0066_fcd8]; // cWinDesignFamily
pub const DESIGN_CHARACTER_VTABLES: &[u32] = &[0x0066_fb24, 0x0066_faf4]; // cWinDesignCharacter

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum NavScreenKind {
    #[default]
    None,
    PopupDialog,
    PickFamily,      // cWinPickFamily
    DesignFamily,    // cWinDesignFamily
    DesignCharacter, // cWinDesignCharacter
}

impl NavScreenKind {
    pub fn is_creation_screen(self) -> bool {
        matches!(
            self,
            Self::PickFamily | Self::DesignFamily | Self::DesignCharacter
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NavTargetRole {
    Generic,
    TextInput, // Pressing A focuses input and auto-opens OSK
    Confirm,   // Start shortcut target (Done / Move In)
    Cancel,    // B/Cancel shortcut target
    ListRow,     // Family row in PickFamily (L1/R1 steps up/down)
    SimPortrait, // Sim portrait inside a PickFamily row (focused after clicking family)
    HeadPrev,    // L1 shortcut in DesignCharacter
    HeadNext,  // R1 shortcut in DesignCharacter
    BodyPrev,  // L2 shortcut in DesignCharacter
    BodyNext,  // R2 shortcut in DesignCharacter
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NavTarget {
    pub x: i32,
    pub y: i32,
    pub role: NavTargetRole,
    pub is_initial: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DialogNavState {
    pub screen_kind: NavScreenKind,
    /// Guest pointer of the currently active modal/dialog window (`0` when none).
    pub modal_ptr: u32,
    /// Interactive navigation targets in guest screen space.
    pub targets: Vec<NavTarget>,
}

impl DialogNavState {
    pub fn find_role(&self, role: NavTargetRole) -> Option<(i32, i32)> {
        self.targets
            .iter()
            .find(|t| t.role == role)
            .map(|t| (t.x, t.y))
    }

    pub fn initial_index(&self) -> usize {
        self.targets
            .iter()
            .position(|t| t.is_initial)
            .unwrap_or(0)
    }
}

/// Thread-safe bridge between the guest scheduler thread and the SDL input thread.
pub struct DialogNavShared {
    enabled: bool,
    restore_cursor: bool,
    state: Mutex<DialogNavState>,
}

impl DialogNavShared {
    pub fn new(enabled: bool, restore_cursor: bool) -> Arc<Self> {
        Arc::new(Self {
            enabled,
            restore_cursor,
            state: Mutex::new(DialogNavState::default()),
        })
    }

    pub fn is_enabled(&self) -> bool {
        self.enabled
    }

    pub fn restore_cursor(&self) -> bool {
        self.restore_cursor
    }

    /// Refresh active dialog/screen and target coordinates from guest memory.
    /// No-op when disabled.
    pub fn update(&self, mem: &SharedGuestMemory) {
        if !self.enabled {
            return;
        }
        let next = scan_active_popup_dialog(mem);
        let mut guard = self.state.lock().unwrap();
        if *guard != next {
            *guard = next;
        }
    }

    /// Snapshot current navigation state for `SdlInputState`.
    pub fn snapshot(&self) -> DialogNavState {
        if !self.enabled {
            return DialogNavState::default();
        }
        self.state.lock().unwrap().clone()
    }
}

#[derive(Debug, Clone, Copy)]
struct Rect {
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
}

impl Rect {
    fn width(self) -> i32 {
        self.right.saturating_sub(self.left)
    }

    fn height(self) -> i32 {
        self.bottom.saturating_sub(self.top)
    }

    fn center(self) -> (i32, i32) {
        (
            self.left.saturating_add(self.width() / 2),
            self.top.saturating_add(self.height() / 2),
        )
    }
}

fn read_rect(mem: &SharedGuestMemory, win_ptr: u32) -> Option<Rect> {
    let base = win_ptr.checked_add(CWIN_SCREEN_RECT_OFF)?;
    let left = mem.read_u32(base).ok()? as i32;
    let top = mem.read_u32(base.wrapping_add(4)).ok()? as i32;
    let right = mem.read_u32(base.wrapping_add(8)).ok()? as i32;
    let bottom = mem.read_u32(base.wrapping_add(12)).ok()? as i32;
    Some(Rect {
        left,
        top,
        right,
        bottom,
    })
}

fn is_popup_dialog_vtable(vt: u32) -> bool {
    POPUP_DIALOG_VTABLES.contains(&vt)
}

fn creation_screen_kind_for_vtable(vt: u32) -> Option<NavScreenKind> {
    if PICK_FAMILY_VTABLES.contains(&vt) {
        Some(NavScreenKind::PickFamily)
    } else if DESIGN_FAMILY_VTABLES.contains(&vt) {
        Some(NavScreenKind::DesignFamily)
    } else if DESIGN_CHARACTER_VTABLES.contains(&vt) {
        Some(NavScreenKind::DesignCharacter)
    } else {
        None
    }
}

/// Detect active navigation screen with Priority 1 = PopupDialog, Priority 2 = Family/CAS screens.
fn active_nav_screen(mem: &SharedGuestMemory) -> Option<(NavScreenKind, u32)> {
    let win_mgr = mem.read_u32(G_WIN_MGR_PTR).ok()?;
    if win_mgr == 0 {
        return None;
    }
    let modal_cur = mem
        .read_u32(win_mgr.wrapping_add(G_WIN_MGR_MODAL_CUR_OFF))
        .unwrap_or(0);
    let modal_root = mem
        .read_u32(win_mgr.wrapping_add(G_WIN_MGR_MODAL_ROOT_OFF))
        .unwrap_or(0);

    // Priority 1a: Active modal popup dialog (`modal_cur`, then `modal_root`).
    for ptr in [modal_cur, modal_root] {
        if ptr != 0 {
            if let Ok(vt) = mem.read_u32(ptr) {
                if is_popup_dialog_vtable(vt) {
                    return Some((NavScreenKind::PopupDialog, ptr));
                }
            }
        }
    }

    // Priority 1b: Visible modeless popup dialogs under `gWinMgr + 0x2c` (root window),
    // such as the in-lot Tutorial / Help System or nested modeless confirmation dialog.
    let root_win = mem
        .read_u32(win_mgr.wrapping_add(G_WIN_MGR_ROOT_WIN_OFF))
        .unwrap_or(0);
    let mut found_creation: Option<(NavScreenKind, u32)> = None;
    if root_win != 0 {
        let mut stack = vec![root_win];
        let mut visited = Vec::with_capacity(32);
        let mut found: Option<u32> = None;
        while let Some(win_ptr) = stack.pop() {
            if visited.len() >= MAX_WALK_NODES || visited.contains(&win_ptr) {
                continue;
            }
            visited.push(win_ptr);

            if win_ptr != root_win {
                let flags = mem
                    .read_u32(win_ptr.wrapping_add(CWIN_FLAGS_OFF))
                    .unwrap_or(0);
                if (flags & CWIN_FLAG_VISIBLE) == 0 {
                    continue;
                }
                if let Ok(vt) = mem.read_u32(win_ptr) {
                    if is_popup_dialog_vtable(vt) {
                        found = Some(win_ptr);
                    } else if found_creation.is_none() {
                        if let Some(kind) = creation_screen_kind_for_vtable(vt) {
                            found_creation = Some((kind, win_ptr));
                        }
                    }
                }
            }

            let sentinel = mem
                .read_u32(win_ptr.wrapping_add(CWIN_CHILDREN_SENTINEL_OFF))
                .unwrap_or(0);
            if sentinel == 0 {
                continue;
            }
            let mut node = mem.read_u32(sentinel).unwrap_or(0);
            let mut steps = 0usize;
            while node != 0 && node != sentinel && steps < MAX_WALK_NODES {
                steps += 1;
                let child = mem.read_u32(node.wrapping_add(8)).unwrap_or(0);
                if child != 0 && !visited.contains(&child) {
                    stack.push(child);
                }
                node = mem.read_u32(node).unwrap_or(0);
            }
        }
        if let Some(ptr) = found {
            return Some((NavScreenKind::PopupDialog, ptr));
        }
    }

    // Priority 2: Full-screen modal family/character creation screens (`modal_cur`, then `modal_root`).
    for ptr in [modal_cur, modal_root] {
        if ptr != 0 {
            if let Ok(vt) = mem.read_u32(ptr) {
                if let Some(kind) = creation_screen_kind_for_vtable(vt) {
                    return Some((kind, ptr));
                }
            }
        }
    }

    found_creation
}

fn is_interactive_widget(
    mem: &SharedGuestMemory,
    child_ptr: u32,
    dlg_rect: Option<Rect>,
) -> Option<Rect> {
    let vt = mem.read_u32(child_ptr).ok()?;
    if !(RDATA_START..RDATA_END).contains(&vt) || vt == CWIN_EDIT_DT_LOT_DESC_VT {
        return None;
    }

    let is_known_btn = vt == CWIN_BUTTON_VT || vt == CTSWIN_BUTTON_VT;
    if !is_known_btn {
        let slot0 = mem.read_u32(vt).ok()?;
        if slot0 != CWIN_BASE_SLOT0 {
            return None;
        }
        let slot57 = mem.read_u32(vt.wrapping_add(57 * 4)).ok()?;
        let slot76 = mem.read_u32(vt.wrapping_add(76 * 4)).ok()?;
        if slot57 == CWIN_BASE_SLOT57_MOUSEDOWN && slot76 != CWIN_BTN_SLOT76 {
            return None;
        }
    }

    let flags = mem.read_u32(child_ptr.wrapping_add(CWIN_FLAGS_OFF)).ok()?;
    if (flags & CWIN_FLAG_ACTIVE_MASK) != CWIN_FLAG_ACTIVE_MASK {
        return None;
    }

    let rect = read_rect(mem, child_ptr)?;
    let w = rect.width();
    let h = rect.height();
    if w < 16 || h < 14 {
        return None;
    }
    if let Some(dlg) = dlg_rect {
        let dw = dlg.width();
        let dh = dlg.height();
        if dw > 0 && dh > 0 {
            if w > (dw * 9) / 10 || h > (dh * 45) / 100 {
                return None;
            }
            if rect.left < dlg.left - 4
                || rect.top < dlg.top - 4
                || rect.right > dlg.right + 4
                || rect.bottom > dlg.bottom + 4
            {
                return None;
            }
        }
    }

    Some(rect)
}

fn collect_widget_rects(
    mem: &SharedGuestMemory,
    modal_ptr: u32,
    dlg_rect: Option<Rect>,
) -> Vec<Rect> {
    let mut stack = vec![modal_ptr];
    let mut visited = Vec::with_capacity(64);
    let mut rects: Vec<Rect> = Vec::new();

    while let Some(win_ptr) = stack.pop() {
        if visited.len() >= MAX_WALK_NODES || visited.contains(&win_ptr) {
            continue;
        }
        visited.push(win_ptr);

        if win_ptr != modal_ptr {
            if let Some(rect) = is_interactive_widget(mem, win_ptr, dlg_rect) {
                let c = rect.center();
                if !rects.iter().any(|r| r.center() == c) {
                    rects.push(rect);
                }
            }
        }

        let sentinel = mem
            .read_u32(win_ptr.wrapping_add(CWIN_CHILDREN_SENTINEL_OFF))
            .unwrap_or(0);
        if sentinel == 0 {
            continue;
        }
        let mut node = mem.read_u32(sentinel).unwrap_or(0);
        let mut steps = 0usize;
        while node != 0 && node != sentinel && steps < MAX_WALK_NODES {
            steps += 1;
            let child = mem.read_u32(node.wrapping_add(8)).unwrap_or(0);
            if child != 0 && !visited.contains(&child) {
                stack.push(child);
            }
            node = mem.read_u32(node).unwrap_or(0);
        }
    }

    // Sort top-to-bottom (grouping widgets within 12px vertically as one row), then left-to-right.
    rects.sort_by(|a, b| {
        let (ax, ay) = a.center();
        let (bx, by) = b.center();
        if (ay - by).abs() <= 12 {
            ax.cmp(&bx).then_with(|| ay.cmp(&by))
        } else {
            ay.cmp(&by).then_with(|| ax.cmp(&bx))
        }
    });
    rects
}

fn supplement_targets(
    targets: &mut Vec<NavTarget>,
    fallbacks: &[(i32, i32, NavTargetRole)],
    tol_x: i32,
    tol_y: i32,
) {
    for &(fx, fy, role) in fallbacks {
        if let Some(existing) = targets
            .iter_mut()
            .find(|t| (t.x - fx).abs() <= tol_x && (t.y - fy).abs() <= tol_y)
        {
            if existing.role == NavTargetRole::Generic && role != NavTargetRole::Generic {
                existing.role = role;
            }
        } else {
            targets.push(NavTarget {
                x: fx,
                y: fy,
                role,
                is_initial: false,
            });
        }
    }
}

fn assign_bottom_confirm_cancel(targets: &mut [NavTarget], confirm_on_left: bool) {
    let mut bottom_indices: Vec<(usize, i32)> = targets
        .iter()
        .enumerate()
        .filter(|(_, t)| t.y >= 490)
        .map(|(i, t)| (i, t.x))
        .collect();
    if bottom_indices.is_empty() {
        return;
    }
    bottom_indices.sort_by_key(|&(_, x)| x);
    let left_idx = bottom_indices[0].0;
    let right_idx = bottom_indices[bottom_indices.len() - 1].0;
    if confirm_on_left {
        targets[left_idx].role = NavTargetRole::Confirm;
        if right_idx != left_idx {
            targets[right_idx].role = NavTargetRole::Cancel;
        }
    } else {
        targets[left_idx].role = NavTargetRole::Cancel;
        if right_idx != left_idx {
            targets[right_idx].role = NavTargetRole::Confirm;
        }
    }
}

fn build_targets(kind: NavScreenKind, rects: &[Rect]) -> Vec<NavTarget> {
    let mut targets: Vec<NavTarget> = Vec::with_capacity(rects.len() + 8);

    match kind {
        NavScreenKind::None => {}
        NavScreenKind::PopupDialog => {
            for (idx, r) in rects.iter().enumerate() {
                let (x, y) = r.center();
                targets.push(NavTarget {
                    x,
                    y,
                    role: NavTargetRole::Generic,
                    is_initial: idx == 0,
                });
            }
        }
        NavScreenKind::PickFamily => {
            for r in rects {
                let (x, y) = r.center();
                if (40..=720).contains(&x) && (60..=460).contains(&y) {
                    let role = if r.width() < 200 {
                        NavTargetRole::SimPortrait
                    } else {
                        NavTargetRole::ListRow
                    };
                    targets.push(NavTarget {
                        x,
                        y,
                        role,
                        is_initial: false,
                    });
                } else {
                    targets.push(NavTarget {
                        x,
                        y,
                        role: NavTargetRole::Generic,
                        is_initial: false,
                    });
                }
            }
            // Ensure all 6 family slots (including empty slots) share the same X column
            // so D-Pad Up/Down steps cleanly 1..6 without jumping to the bottom bar.
            let row_x = targets
                .iter()
                .find(|t| t.role == NavTargetRole::ListRow)
                .map(|t| t.x)
                .unwrap_or(388);
            let pick_family_rows: [(i32, i32, NavTargetRole); 6] = [
                (row_x, 96, NavTargetRole::ListRow),
                (row_x, 162, NavTargetRole::ListRow),
                (row_x, 228, NavTargetRole::ListRow),
                (row_x, 294, NavTargetRole::ListRow),
                (row_x, 360, NavTargetRole::ListRow),
                (row_x, 426, NavTargetRole::ListRow),
            ];
            const PICK_FAMILY_BOTTOM: &[(i32, i32, NavTargetRole)] = &[
                (200, 550, NavTargetRole::Cancel),
                (370, 550, NavTargetRole::Generic),
                (455, 550, NavTargetRole::Generic),
                (590, 550, NavTargetRole::Confirm),
            ];
            supplement_targets(&mut targets, &pick_family_rows, 260, 30);
            supplement_targets(&mut targets, PICK_FAMILY_BOTTOM, 32, 28);

            // Bottom bar: Cancel (leftmost), +Family, Trash, Move In / Confirm (rightmost).
            assign_bottom_confirm_cancel(&mut targets, false);

            // Sort ListRow targets top-to-bottom so Row 1 is always initial and L1/R1 step in order.
            targets.sort_by_key(|t| (t.y, t.x));
            if let Some(first_row) = targets.iter_mut().find(|t| t.role == NavTargetRole::ListRow) {
                first_row.is_initial = true;
            } else if let Some(add_btn) = targets
                .iter_mut()
                .find(|t| t.y >= 490 && t.role == NavTargetRole::Generic)
            {
                add_btn.is_initial = true;
            } else if let Some(first) = targets.first_mut() {
                first.is_initial = true;
            }
        }
        NavScreenKind::DesignFamily => {
            for r in rects {
                let (x, y) = r.center();
                let role = if y < 100 {
                    NavTargetRole::TextInput
                } else {
                    NavTargetRole::Generic
                };
                targets.push(NavTarget {
                    x,
                    y,
                    role,
                    is_initial: false,
                });
            }
            const DESIGN_FAMILY_FALLBACKS: &[(i32, i32, NavTargetRole)] = &[
                (400, 68, NavTargetRole::TextInput),
                (665, 155, NavTargetRole::Generic),
                (665, 255, NavTargetRole::Generic),
                (665, 360, NavTargetRole::Generic),
                (200, 550, NavTargetRole::Confirm),
                (600, 550, NavTargetRole::Cancel),
            ];
            supplement_targets(&mut targets, DESIGN_FAMILY_FALLBACKS, 40, 28);

            // Bottom bar: Done / Confirm (left), Cancel (right).
            assign_bottom_confirm_cancel(&mut targets, true);

            if let Some(first_input) = targets
                .iter_mut()
                .find(|t| t.role == NavTargetRole::TextInput)
            {
                first_input.is_initial = true;
            } else if let Some(first) = targets.first_mut() {
                first.is_initial = true;
            }
        }
        NavScreenKind::DesignCharacter => {
            for r in rects {
                let (x, y) = r.center();
                // 5 personality bars on the left (x: 200..310, y: 145..310):
                // emit left (decrease) and right (increase) snap targets per bar.
                if (195..=340).contains(&x) && (140..=320).contains(&y) && r.width() >= 40 {
                    let offset = (r.width() / 4).max(12);
                    targets.push(NavTarget {
                        x: r.left.saturating_add(offset),
                        y,
                        role: NavTargetRole::Generic,
                        is_initial: false,
                    });
                    targets.push(NavTarget {
                        x: r.right.saturating_sub(offset),
                        y,
                        role: NavTargetRole::Generic,
                        is_initial: false,
                    });
                    continue;
                }

                let role = if y < 100 || ((400..=490).contains(&y) && x < 565) {
                    NavTargetRole::TextInput
                } else {
                    NavTargetRole::Generic
                };
                targets.push(NavTarget {
                    x,
                    y,
                    role,
                    is_initial: false,
                });
            }

            // Bottom bar: Done / Confirm (left), Cancel (right).
            assign_bottom_confirm_cancel(&mut targets, true);

            const DESIGN_CHAR_FALLBACKS: &[(i32, i32, NavTargetRole)] = &[
                (400, 68, NavTargetRole::TextInput),
                (235, 155, NavTargetRole::Generic),
                (285, 155, NavTargetRole::Generic),
                (235, 184, NavTargetRole::Generic),
                (285, 184, NavTargetRole::Generic),
                (235, 213, NavTargetRole::Generic),
                (285, 213, NavTargetRole::Generic),
                (235, 242, NavTargetRole::Generic),
                (285, 242, NavTargetRole::Generic),
                (235, 271, NavTargetRole::Generic),
                (285, 271, NavTargetRole::Generic),
                (460, 155, NavTargetRole::Generic),
                (525, 155, NavTargetRole::Generic),
                (435, 238, NavTargetRole::Generic),
                (485, 238, NavTargetRole::Generic),
                (535, 238, NavTargetRole::Generic),
                (455, 325, NavTargetRole::Generic),
                (525, 325, NavTargetRole::Generic),
                (605, 178, NavTargetRole::HeadPrev),
                (725, 178, NavTargetRole::HeadNext),
                (665, 265, NavTargetRole::Generic),
                (590, 335, NavTargetRole::BodyPrev),
                (740, 335, NavTargetRole::BodyNext),
                (400, 445, NavTargetRole::TextInput),
                (200, 550, NavTargetRole::Confirm),
                (600, 550, NavTargetRole::Cancel),
            ];
            supplement_targets(&mut targets, DESIGN_CHAR_FALLBACKS, 24, 14);

            // Right Sim preview area (x >= 565, y < 490): identify Head </> and Body </>.
            let mut preview_small: Vec<(usize, i32, i32)> = targets
                .iter()
                .enumerate()
                .filter(|(_, t)| t.x >= 565 && t.y < 490)
                .filter_map(|(idx, t)| {
                    let matching_rect = rects.iter().find(|r| r.center() == (t.x, t.y))?;
                    if matching_rect.width() < 80 && matching_rect.height() < 60 {
                        Some((idx, t.x, t.y))
                    } else {
                        None
                    }
                })
                .collect();
            preview_small.sort_by_key(|&(_, x, y)| (y, x));
            if !preview_small.is_empty() {
                let min_y = preview_small.first().unwrap().2;
                let max_y = preview_small.last().unwrap().2;
                let split_y = (min_y + max_y) / 2;

                let mut head_row: Vec<(usize, i32)> = preview_small
                    .iter()
                    .filter(|&&(_, _, y)| y <= split_y)
                    .map(|&(i, x, _)| (i, x))
                    .collect();
                head_row.sort_by_key(|&(_, x)| x);
                if head_row.len() >= 2 {
                    targets[head_row[0].0].role = NavTargetRole::HeadPrev;
                    targets[head_row[head_row.len() - 1].0].role = NavTargetRole::HeadNext;
                }

                let mut body_row: Vec<(usize, i32)> = preview_small
                    .iter()
                    .filter(|&&(_, _, y)| y > split_y)
                    .map(|&(i, x, _)| (i, x))
                    .collect();
                body_row.sort_by_key(|&(_, x)| x);
                if body_row.len() >= 2 {
                    targets[body_row[0].0].role = NavTargetRole::BodyPrev;
                    targets[body_row[body_row.len() - 1].0].role = NavTargetRole::BodyNext;
                }
            }

            if let Some(first_input) = targets
                .iter_mut()
                .find(|t| t.role == NavTargetRole::TextInput && t.y < 100)
            {
                first_input.is_initial = true;
            } else if let Some(first_input) = targets
                .iter_mut()
                .find(|t| t.role == NavTargetRole::TextInput)
            {
                first_input.is_initial = true;
            } else if let Some(first) = targets.first_mut() {
                first.is_initial = true;
            }
        }
    }

    targets
}

/// Scan `gWinMgr` for an active dialog or family/CAS modal screen and return its targets.
pub fn scan_active_popup_dialog(mem: &SharedGuestMemory) -> DialogNavState {
    let Some((screen_kind, modal_ptr)) = active_nav_screen(mem) else {
        return DialogNavState::default();
    };
    let dlg_rect = read_rect(mem, modal_ptr);
    let rects = collect_widget_rects(mem, modal_ptr, dlg_rect);
    let targets = build_targets(screen_kind, &rects);

    DialogNavState {
        screen_kind,
        modal_ptr,
        targets,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn setup_mock_mem() -> Arc<SharedGuestMemory> {
        SharedGuestMemory::new(8 * 1024 * 1024).expect("mock shared memory")
    }

    fn write_win(
        mem: &SharedGuestMemory,
        win_ptr: u32,
        vt: u32,
        rect: [i32; 4],
        flags: u32,
        sentinel: u32,
    ) {
        mem.write_u32(win_ptr, vt).unwrap();
        for (i, val) in rect.iter().enumerate() {
            mem.write_u32(win_ptr + CWIN_SCREEN_RECT_OFF + (i as u32) * 4, *val as u32)
                .unwrap();
        }
        mem.write_u32(win_ptr + CWIN_CHILDREN_SENTINEL_OFF, sentinel)
            .unwrap();
        mem.write_u32(win_ptr + CWIN_FLAGS_OFF, flags).unwrap();
    }

    fn write_empty_sentinel(mem: &SharedGuestMemory, sentinel: u32) {
        mem.write_u32(sentinel, sentinel).unwrap();
        mem.write_u32(sentinel + 4, sentinel).unwrap();
    }

    fn link_children(mem: &SharedGuestMemory, sentinel: u32, node_base: u32, children: &[u32]) {
        if children.is_empty() {
            write_empty_sentinel(mem, sentinel);
            return;
        }
        for (i, &child) in children.iter().enumerate() {
            let node = node_base + (i as u32) * 0x20;
            let next = if i + 1 < children.len() {
                node_base + ((i + 1) as u32) * 0x20
            } else {
                sentinel
            };
            if i == 0 {
                mem.write_u32(sentinel, node).unwrap();
            }
            mem.write_u32(node, next).unwrap();
            mem.write_u32(node + 8, child).unwrap();
        }
    }

    #[test]
    fn scans_popup_dialog_buttons_sorted_and_filters_hidden_or_static() {
        let mem = setup_mock_mem();
        let win_mgr = 0x1_0000u32;
        let dlg = 0x1_1000u32;
        let dlg_sentinel = 0x1_1200u32;
        let btn_cancel = 0x1_2000u32;
        let btn_ok = 0x1_2200u32;
        let btn_hidden = 0x1_2400u32;
        let static_lbl = 0x1_2600u32;
        let empty_sent = 0x1_2800u32;
        write_empty_sentinel(&mem, empty_sent);

        mem.write_u32(G_WIN_MGR_PTR, win_mgr).unwrap();
        mem.write_u32(win_mgr + G_WIN_MGR_MODAL_CUR_OFF, dlg)
            .unwrap();

        write_win(
            &mem,
            dlg,
            0x0067_41a4,
            [200, 150, 600, 450],
            CWIN_FLAG_ACTIVE_MASK,
            dlg_sentinel,
        );
        link_children(
            &mem,
            dlg_sentinel,
            0x1_1220,
            &[btn_cancel, btn_ok, btn_hidden, static_lbl],
        );

        write_win(
            &mem,
            btn_cancel,
            CTSWIN_BUTTON_VT,
            [408, 319, 508, 352],
            0x4053,
            empty_sent,
        );
        write_win(
            &mem,
            btn_ok,
            CTSWIN_BUTTON_VT,
            [291, 319, 391, 352],
            0x4053,
            empty_sent,
        );
        write_win(
            &mem,
            btn_hidden,
            CTSWIN_BUTTON_VT,
            [380, 390, 420, 420],
            CWIN_FLAG_ENABLED,
            empty_sent,
        );
        let static_vt = 0x0067_3b40;
        mem.write_u32(static_vt, CWIN_BASE_SLOT0).unwrap();
        mem.write_u32(static_vt + 57 * 4, CWIN_BASE_SLOT57_MOUSEDOWN)
            .unwrap();
        write_win(
            &mem,
            static_lbl,
            static_vt,
            [220, 180, 580, 260],
            0x4053,
            empty_sent,
        );

        let nav = scan_active_popup_dialog(&mem);
        assert_eq!(nav.screen_kind, NavScreenKind::PopupDialog);
        assert_eq!(nav.modal_ptr, dlg);
        let coords: Vec<(i32, i32)> = nav.targets.iter().map(|t| (t.x, t.y)).collect();
        assert_eq!(coords, vec![(341, 335), (458, 335)]);
    }

    #[test]
    fn scans_pick_family_design_family_and_design_character_roles() {
        let mem = setup_mock_mem();
        let win_mgr = 0x1_0000u32;
        let screen = 0x1_1000u32;
        let screen_sent = 0x1_1200u32;
        let empty_sent = 0x1_2800u32;
        write_empty_sentinel(&mem, empty_sent);

        mem.write_u32(G_WIN_MGR_PTR, win_mgr).unwrap();
        mem.write_u32(win_mgr + G_WIN_MGR_MODAL_CUR_OFF, screen)
            .unwrap();

        // 1. PickFamily: row + Cancel + +Family + Confirm
        let w1 = 0x1_3000u32;
        let w2 = 0x1_3100u32;
        let w3 = 0x1_3200u32;
        let w4 = 0x1_3300u32;
        write_win(
            &mem,
            screen,
            PICK_FAMILY_VTABLES[0],
            [0, 0, 800, 600],
            CWIN_FLAG_ACTIVE_MASK,
            screen_sent,
        );
        link_children(&mem, screen_sent, 0x1_1300, &[w1, w2, w3, w4]);
        write_win(&mem, w1, CTSWIN_BUTTON_VT, [60, 100, 700, 150], 0x4053, empty_sent); // ListRow
        write_win(&mem, w2, CTSWIN_BUTTON_VT, [40, 520, 140, 560], 0x4053, empty_sent); // Cancel
        write_win(&mem, w3, CTSWIN_BUTTON_VT, [220, 520, 320, 560], 0x4053, empty_sent); // +Family
        write_win(&mem, w4, CTSWIN_BUTTON_VT, [640, 520, 760, 560], 0x4053, empty_sent); // Confirm

        let nav = scan_active_popup_dialog(&mem);
        assert_eq!(nav.screen_kind, NavScreenKind::PickFamily);
        assert_eq!(
            nav.targets
                .iter()
                .filter(|t| t.role == NavTargetRole::ListRow)
                .count(),
            6
        );
        assert_eq!(nav.find_role(NavTargetRole::ListRow), Some((380, 125)));
        assert_eq!(nav.find_role(NavTargetRole::Cancel), Some((90, 540)));
        assert_eq!(nav.find_role(NavTargetRole::Confirm), Some((700, 540)));
        assert_eq!(nav.targets[nav.initial_index()].role, NavTargetRole::ListRow);

        // 2. DesignFamily: Surname TextInput + Confirm (left) + Cancel (right)
        write_win(
            &mem,
            screen,
            DESIGN_FAMILY_VTABLES[0],
            [0, 0, 800, 600],
            CWIN_FLAG_ACTIVE_MASK,
            screen_sent,
        );
        link_children(&mem, screen_sent, 0x1_1300, &[w1, w2, w3]);
        write_win(&mem, w1, CTSWIN_BUTTON_VT, [200, 40, 500, 76], 0x4053, empty_sent); // TextInput
        write_win(&mem, w2, CTSWIN_BUTTON_VT, [40, 520, 160, 560], 0x4053, empty_sent); // Confirm
        write_win(&mem, w3, CTSWIN_BUTTON_VT, [640, 520, 760, 560], 0x4053, empty_sent); // Cancel

        let nav = scan_active_popup_dialog(&mem);
        assert_eq!(nav.screen_kind, NavScreenKind::DesignFamily);
        assert_eq!(nav.find_role(NavTargetRole::TextInput), Some((350, 58)));
        assert_eq!(nav.find_role(NavTargetRole::Confirm), Some((100, 540)));
        assert_eq!(nav.find_role(NavTargetRole::Cancel), Some((700, 540)));
        assert_eq!(nav.targets[nav.initial_index()].role, NavTargetRole::TextInput);

        // 3. DesignCharacter: Name TextInput + personality bar + Head </> + Body </> + Confirm/Cancel
        let w5 = 0x1_3400u32;
        let w6 = 0x1_3500u32;
        let w7 = 0x1_3600u32;
        let w8 = 0x1_3700u32;
        write_win(
            &mem,
            screen,
            DESIGN_CHARACTER_VTABLES[0],
            [0, 0, 800, 600],
            CWIN_FLAG_ACTIVE_MASK,
            screen_sent,
        );
        link_children(
            &mem,
            screen_sent,
            0x1_1300,
            &[w1, w2, w3, w4, w5, w6, w7, w8],
        );
        write_win(&mem, w1, CTSWIN_BUTTON_VT, [200, 40, 460, 76], 0x4053, empty_sent); // Name TextInput
        write_win(&mem, w2, CTSWIN_BUTTON_VT, [200, 150, 310, 174], 0x4053, empty_sent); // Trait bar -> 2 targets
        write_win(&mem, w3, CTSWIN_BUTTON_VT, [580, 150, 610, 180], 0x4053, empty_sent); // HeadPrev
        write_win(&mem, w4, CTSWIN_BUTTON_VT, [740, 150, 770, 180], 0x4053, empty_sent); // HeadNext
        write_win(&mem, w5, CTSWIN_BUTTON_VT, [580, 320, 610, 350], 0x4053, empty_sent); // BodyPrev
        write_win(&mem, w6, CTSWIN_BUTTON_VT, [740, 320, 770, 350], 0x4053, empty_sent); // BodyNext
        write_win(&mem, w7, CTSWIN_BUTTON_VT, [40, 520, 160, 560], 0x4053, empty_sent); // Confirm
        write_win(&mem, w8, CTSWIN_BUTTON_VT, [640, 520, 760, 560], 0x4053, empty_sent); // Cancel

        let nav = scan_active_popup_dialog(&mem);
        assert_eq!(nav.screen_kind, NavScreenKind::DesignCharacter);
        assert_eq!(nav.find_role(NavTargetRole::TextInput), Some((330, 58)));
        assert_eq!(nav.find_role(NavTargetRole::HeadPrev), Some((595, 165)));
        assert_eq!(nav.find_role(NavTargetRole::HeadNext), Some((755, 165)));
        assert_eq!(nav.find_role(NavTargetRole::BodyPrev), Some((595, 335)));
        assert_eq!(nav.find_role(NavTargetRole::BodyNext), Some((755, 335)));
        assert_eq!(nav.find_role(NavTargetRole::Confirm), Some((100, 540)));
        assert_eq!(nav.find_role(NavTargetRole::Cancel), Some((700, 540)));
        // Live scanned widgets plus supplemented 800x600 layout targets
        assert!(nav.targets.len() >= 26);

        // Top-level neighborhood screen (cWinNeighborhood) must still be ignored.
        write_win(
            &mem,
            screen,
            0x0067_0714,
            [0, 0, 800, 600],
            CWIN_FLAG_ACTIVE_MASK,
            empty_sent,
        );
        let nav = scan_active_popup_dialog(&mem);
        assert_eq!(nav, DialogNavState::default());
    }

    #[test]
    fn popup_dialog_takes_priority_over_creation_screen() {
        let mem = setup_mock_mem();
        let win_mgr = 0x1_0000u32;
        let root_win = 0x1_0800u32;
        let root_sent = 0x1_0900u32;
        let creation = 0x1_1000u32;
        let popup = 0x1_1500u32;
        let empty_sent = 0x1_2800u32;
        write_empty_sentinel(&mem, empty_sent);

        mem.write_u32(G_WIN_MGR_PTR, win_mgr).unwrap();
        mem.write_u32(win_mgr + G_WIN_MGR_MODAL_ROOT_OFF, creation)
            .unwrap();
        mem.write_u32(win_mgr + G_WIN_MGR_MODAL_CUR_OFF, popup)
            .unwrap();
        mem.write_u32(win_mgr + G_WIN_MGR_ROOT_WIN_OFF, root_win)
            .unwrap();

        write_win(
            &mem,
            creation,
            PICK_FAMILY_VTABLES[0],
            [0, 0, 800, 600],
            CWIN_FLAG_ACTIVE_MASK,
            empty_sent,
        );
        write_win(
            &mem,
            popup,
            0x0067_41a4,
            [200, 150, 600, 450],
            CWIN_FLAG_ACTIVE_MASK,
            empty_sent,
        );

        let nav = scan_active_popup_dialog(&mem);
        assert_eq!(nav.screen_kind, NavScreenKind::PopupDialog);
        assert_eq!(nav.modal_ptr, popup);

        // Modeless popup under root_win also takes priority over creation modal_cur.
        mem.write_u32(win_mgr + G_WIN_MGR_MODAL_CUR_OFF, creation)
            .unwrap();
        write_win(
            &mem,
            root_win,
            0x0067_3b40,
            [0, 0, 800, 600],
            CWIN_FLAG_ACTIVE_MASK,
            root_sent,
        );
        link_children(&mem, root_sent, 0x1_0920, &[popup]);
        let nav = scan_active_popup_dialog(&mem);
        assert_eq!(nav.screen_kind, NavScreenKind::PopupDialog);
        assert_eq!(nav.modal_ptr, popup);
    }

    #[test]
    fn shared_bridge_is_noop_when_disabled() {
        let mem = setup_mock_mem();
        let win_mgr = 0x1_0000u32;
        let dlg = 0x1_1000u32;
        let empty_sent = 0x1_2800u32;
        write_empty_sentinel(&mem, empty_sent);

        mem.write_u32(G_WIN_MGR_PTR, win_mgr).unwrap();
        mem.write_u32(win_mgr + G_WIN_MGR_MODAL_CUR_OFF, dlg)
            .unwrap();
        write_win(
            &mem,
            dlg,
            0x0067_41a4,
            [200, 150, 600, 450],
            CWIN_FLAG_ACTIVE_MASK,
            empty_sent,
        );

        let shared = DialogNavShared::new(false, true);
        shared.update(&mem);
        assert_eq!(shared.snapshot(), DialogNavState::default());
    }

    #[test]
    fn finds_visible_modeless_popup_dialog_under_root_window() {
        let mem = setup_mock_mem();
        let win_mgr = 0x1_0000u32;
        let root_win = 0x1_0800u32;
        let root_sentinel = 0x1_0900u32;
        let dlg = 0x1_1000u32;
        let dlg_sentinel = 0x1_1200u32;
        let btn_yes = 0x1_2000u32;
        let btn_no = 0x1_2200u32;
        let empty_sent = 0x1_2800u32;
        write_empty_sentinel(&mem, empty_sent);

        mem.write_u32(G_WIN_MGR_PTR, win_mgr).unwrap();
        mem.write_u32(win_mgr + G_WIN_MGR_ROOT_WIN_OFF, root_win)
            .unwrap();
        write_win(
            &mem,
            root_win,
            0x0067_3b40,
            [0, 0, 800, 600],
            CWIN_FLAG_ACTIVE_MASK,
            root_sentinel,
        );
        link_children(&mem, root_sentinel, 0x1_0920, &[dlg]);

        write_win(
            &mem,
            dlg,
            0x0067_41a4,
            [180, 180, 620, 380],
            0x4053,
            dlg_sentinel,
        );
        link_children(&mem, dlg_sentinel, 0x1_1220, &[btn_yes, btn_no]);

        write_win(
            &mem,
            btn_yes,
            CTSWIN_BUTTON_VT,
            [270, 330, 360, 360],
            0x4053,
            empty_sent,
        );
        write_win(
            &mem,
            btn_no,
            CTSWIN_BUTTON_VT,
            [440, 330, 530, 360],
            0x4053,
            empty_sent,
        );

        let nav = scan_active_popup_dialog(&mem);
        assert_eq!(nav.screen_kind, NavScreenKind::PopupDialog);
        assert_eq!(nav.modal_ptr, dlg);
        let coords: Vec<(i32, i32)> = nav.targets.iter().map(|t| (t.x, t.y)).collect();
        assert_eq!(coords, vec![(315, 345), (485, 345)]);

        // Sub-window/focus widget in modal_cur must still fall back to PickFamily in modal_root.
        let pick_family = 0x1_3400u32;
        let focus_sub = 0x1_3500u32;
        write_win(
            &mem,
            pick_family,
            PICK_FAMILY_VTABLES[0],
            [0, 0, 800, 600],
            CWIN_FLAG_ACTIVE_MASK,
            empty_sent,
        );
        write_win(
            &mem,
            focus_sub,
            CTSWIN_BUTTON_VT,
            [60, 70, 700, 120],
            CWIN_FLAG_ACTIVE_MASK,
            empty_sent,
        );
        mem.write_u32(win_mgr + G_WIN_MGR_ROOT_WIN_OFF, 0).unwrap();
        mem.write_u32(win_mgr + G_WIN_MGR_MODAL_CUR_OFF, focus_sub)
            .unwrap();
        mem.write_u32(win_mgr + G_WIN_MGR_MODAL_ROOT_OFF, pick_family)
            .unwrap();
        let nav = scan_active_popup_dialog(&mem);
        assert_eq!(nav.screen_kind, NavScreenKind::PickFamily);
        assert_eq!(nav.modal_ptr, pick_family);
    }
}
