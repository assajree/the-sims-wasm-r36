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
const CWIN_BUTTON_VT: u32 = 0x0067_3ff4; // cTSWinCheck
const CTSWIN_BTN_VT: u32 = 0x0067_3e38; // cTSWinBtn
const CTSWIN_BUTTON_VT: u32 = 0x0067_5ccc; // cTSSystemButton
const CCUST_BUTTON_VT: u32 = 0x0066_a4d4; // cCustButton
const CWIN_TRI_RADIO_VT: u32 = 0x0066_eee0; // cWinTriRadio (3-button container)
const CTSWIN_SLIDER_VT: u32 = 0x0067_58d4; // cTSWinSlider
const CWIN_EDIT_DT_LOT_DESC_VT: u32 = 0x0066_b59c;
const CTSWIN_TEXT_LIST_VT: u32 = 0x0067_5734;
const CTSWIN_TEXT_LIST_TOP_OFF: u32 = 0xec;
const CTSWIN_TEXT_LIST_SEL_OFF: u32 = 0xf8;

// `cWinOptions` (`0x0066_c428`) layout offsets verified in Sims.exe (`0x517545`).
const CWIN_OPTIONS_PAGE_OFF: u32 = 0xdc;
const CWIN_OPTIONS_TAB_BTNS_OFF: [u32; 3] = [0xec, 0xf0, 0xf4];
const CWIN_OPTIONS_SUBPANELS_OFF: [u32; 3] = [0x188, 0x18c, 0x190];

// `cTSWinSlider` (`0x0067_58d4`) layout offsets verified in Sims.exe (`0x5f5fea`, `0x5f60e2`, `0x5f634a`).
const SLIDER_ORIENT_OFF: u32 = 0xd4;
const SLIDER_MIN_OFF: u32 = 0xd8;
const SLIDER_MAX_OFF: u32 = 0xdc;
const SLIDER_CUR_OFF: u32 = 0xe0;
const SLIDER_TRACK_START_OFF: u32 = 0xe4;
const SLIDER_TRACK_END_OFF: u32 = 0xec;
const SLIDER_ENABLED_OFF: u32 = 0x11c;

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

pub const HELP_DIALOG_VTABLES: &[u32] = &[0x0066_b8f8, 0x0066_b928]; // cWinHelp
pub const PICTURE_DIALOG_VTABLES: &[u32] = &[0x0066_cd10, 0x0066_cd00, 0x0066_6ddc]; // cWinPictureDialog (incl. Tutorial)
pub const PICK_FAMILY_VTABLES: &[u32] = &[0x0067_0c70, 0x0067_0c40]; // cWinPickFamily
pub const DESIGN_FAMILY_VTABLES: &[u32] = &[0x0066_fd08, 0x0066_fcd8]; // cWinDesignFamily
pub const DESIGN_CHARACTER_VTABLES: &[u32] = &[0x0066_fb24, 0x0066_faf4]; // cWinDesignCharacter
pub const OPTIONS_PANEL_VTABLES: &[u32] = &[0x0066_c428]; // cWinOptions

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum NavScreenKind {
    #[default]
    None,
    PopupDialog,
    HelpDialog,      // cWinPictureDialog with topic list + scrollbar + OK button
    PickFamily,      // cWinPickFamily
    DesignFamily,    // cWinDesignFamily
    DesignCharacter, // cWinDesignCharacter
    OptionsPanel,    // cWinOptions (Main Options + Graphic/Sound/Play subpages)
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
    TextInput,      // Pressing A focuses input and auto-opens OSK
    AddSim,         // Create New Sim button in DesignFamily
    PersonalityBar, // Centered personality trait bar in DesignCharacter (Right Stick -/+)
    Confirm,        // Start shortcut target (Done / Move In)
    Cancel,    // B/Cancel shortcut target
    ListRow,     // Family row in PickFamily (L1/R1) or Help topic row in HelpDialog (D-Pad Up/Down)
    ScrollUp,    // Scrollbar up arrow in HelpDialog
    ScrollDown,  // Scrollbar down arrow in HelpDialog
    SimPortrait, // Sim portrait inside a PickFamily row (focused after clicking family)
    HeadPrev,    // L1 shortcut in DesignCharacter
    HeadNext,  // R1 shortcut in DesignCharacter
    BodyPrev,  // L2 shortcut in DesignCharacter
    BodyNext,  // R2 shortcut in DesignCharacter
    Slider,    // cTSWinSlider in OptionsPanel (D-Pad/Right-Stick Left/Right adjusts value)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SliderBounds {
    pub x: i32,
    pub y: i32,
    pub left_x: i32,
    pub right_x: i32,
    pub min_val: i32,
    pub max_val: i32,
    pub cur_val: i32,
    pub horizontal: bool,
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
    /// Page identity key (`modal_ptr` for standard screens, or subpage fingerprint for `OptionsPanel`).
    pub page_key: u64,
    /// Interactive navigation targets in guest screen space.
    pub targets: Vec<NavTarget>,
    /// `(center_y, dec_x, inc_x)` bounds for `PersonalityBar` widgets in `DesignCharacter`.
    pub personality_bounds: Vec<(i32, i32, i32)>,
    /// Bounds and live values for `cTSWinSlider` widgets in `OptionsPanel`.
    pub sliders: Vec<SliderBounds>,
}

impl DialogNavState {
    pub fn find_role(&self, role: NavTargetRole) -> Option<(i32, i32)> {
        self.targets
            .iter()
            .find(|t| t.role == role)
            .map(|t| (t.x, t.y))
    }

    pub fn find_slider(&self, x: i32, y: i32) -> Option<&SliderBounds> {
        self.sliders.iter().find(|s| {
            (y - s.y).abs() <= 20
                && x >= s.left_x.saturating_sub(8)
                && x <= s.right_x.saturating_add(8)
        })
    }

    pub fn find_slider_on_row(&self, x: i32, y: i32) -> Option<&SliderBounds> {
        self.find_slider(x, y).or_else(|| {
            if self.screen_kind == NavScreenKind::OptionsPanel {
                self.sliders.iter().find(|s| (y - s.y).abs() <= 14)
            } else {
                None
            }
        })
    }

    pub fn effective_page_key(&self) -> u64 {
        if self.page_key != 0 {
            self.page_key
        } else {
            u64::from(self.modal_ptr)
        }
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
    POPUP_DIALOG_VTABLES.contains(&vt) || HELP_DIALOG_VTABLES.contains(&vt)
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
    let mut found_options: Option<u32> = None;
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
                        } else if found_options.is_none() && OPTIONS_PANEL_VTABLES.contains(&vt) {
                            found_options = Some(win_ptr);
                        }
                    } else if found_options.is_none() && OPTIONS_PANEL_VTABLES.contains(&vt) {
                        found_options = Some(win_ptr);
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

    found_creation.or_else(|| found_options.map(|ptr| (NavScreenKind::OptionsPanel, ptr)))
}

fn is_known_button_vtable(vt: u32) -> bool {
    matches!(
        vt,
        CWIN_BUTTON_VT | CTSWIN_BTN_VT | CTSWIN_BUTTON_VT | CCUST_BUTTON_VT
    )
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

    let is_known_btn = is_known_button_vtable(vt);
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

fn build_targets(
    kind: NavScreenKind,
    rects: &[Rect],
) -> (Vec<NavTarget>, Vec<(i32, i32, i32)>) {
    let mut targets: Vec<NavTarget> = Vec::with_capacity(rects.len() + 8);
    let mut personality_bounds = Vec::new();

    match kind {
        NavScreenKind::None => {}
        NavScreenKind::PopupDialog | NavScreenKind::HelpDialog => {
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

            // Topmost button in the right column (x >= 565, 100 <= y < 490) is Add Sim.
            if let Some(add_sim) = targets
                .iter_mut()
                .filter(|t| t.x >= 565 && (100..490).contains(&t.y))
                .min_by_key(|t| (t.y, t.x))
            {
                add_sim.role = NavTargetRole::AddSim;
            }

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
                // 5 personality bars on the left (x: 160..360, y: 140..320):
                // emit a single centered snap target per bar; ignore narrow labels/buttons in that band.
                if x < 360 && (140..=320).contains(&y) {
                    if r.width() >= 40 && x >= 160 {
                        targets.push(NavTarget {
                            x,
                            y,
                            role: NavTargetRole::PersonalityBar,
                            is_initial: false,
                        });
                        personality_bounds.push((
                            y,
                            r.left.saturating_add(4),
                            r.right.saturating_sub(4),
                        ));
                    }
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

            // Topmost button in the right column (x >= 565, 100 <= y < 490) is Add Sim.
            if let Some(add_sim) = targets
                .iter_mut()
                .filter(|t| t.x >= 565 && (100..490).contains(&t.y))
                .min_by_key(|t| (t.y, t.x))
            {
                add_sim.role = NavTargetRole::AddSim;
            }

            const DESIGN_CHAR_FALLBACKS: &[(i32, i32, NavTargetRole)] = &[
                (400, 68, NavTargetRole::TextInput),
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
            for &fy in &[155, 184, 213, 242, 271] {
                if !targets
                    .iter()
                    .any(|t| t.role == NavTargetRole::PersonalityBar && (t.y - fy).abs() <= 14)
                {
                    targets.push(NavTarget {
                        x: 260,
                        y: fy,
                        role: NavTargetRole::PersonalityBar,
                        is_initial: false,
                    });
                    personality_bounds.push((fy, 204, 316));
                }
            }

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
        NavScreenKind::OptionsPanel => {}
    }

    (targets, personality_bounds)
}

fn collect_active_children(
    mem: &SharedGuestMemory,
    modal_ptr: u32,
    dlg_rect: Option<Rect>,
) -> Vec<(u32, Rect)> {
    let mut stack = vec![modal_ptr];
    let mut visited = Vec::with_capacity(64);
    let mut children = Vec::new();

    while let Some(win_ptr) = stack.pop() {
        if visited.len() >= MAX_WALK_NODES || visited.contains(&win_ptr) {
            continue;
        }
        visited.push(win_ptr);

        if win_ptr != modal_ptr {
            let flags = mem
                .read_u32(win_ptr.wrapping_add(CWIN_FLAGS_OFF))
                .unwrap_or(0);
            if (flags & CWIN_FLAG_VISIBLE) != 0 {
                if let Some(rect) = read_rect(mem, win_ptr) {
                    let inside = dlg_rect.map_or(true, |dlg| {
                        rect.left >= dlg.left - 4
                            && rect.top >= dlg.top - 4
                            && rect.right <= dlg.right + 4
                            && rect.bottom <= dlg.bottom + 4
                    });
                    if inside {
                        children.push((win_ptr, rect));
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
    children
}

fn try_build_help_dialog_targets(
    mem: &SharedGuestMemory,
    modal_ptr: u32,
    dlg: Rect,
) -> Option<Vec<NavTarget>> {
    let vt = mem.read_u32(modal_ptr).ok()?;
    let is_cwin_help = HELP_DIALOG_VTABLES.contains(&vt);
    if dlg.width() < 400 || dlg.height() < 300 {
        return None;
    }

    let children = collect_active_children(mem, modal_ptr, Some(dlg));
    let dlg_cx = dlg.center().0;
    let bottom_band_y = dlg.top + (dlg.height() * 70) / 100;

    // Locate `cTSWinTextList` if present so we get exact list bounds and active/selected row.
    let text_list = children
        .iter()
        .find(|&&(ptr, r)| {
            mem.read_u32(ptr).ok() == Some(CTSWIN_TEXT_LIST_VT)
                && r.width() >= 100
                && r.height() >= 150
        })
        .copied();

    // Locate the bottom OK ("ตกลง") button.
    let ok_btn = children
        .iter()
        .filter(|&&(ptr, r)| {
            is_interactive_widget(mem, ptr, Some(dlg)).is_some()
                && r.width() >= 40
                && r.height() >= 16
                && r.center().1 >= bottom_band_y
        })
        .min_by_key(|&&(_, r)| (r.center().0 - dlg_cx).abs())
        .map(|&(_, r)| r)
        .or_else(|| {
            (is_cwin_help || text_list.is_some()).then_some(Rect {
                left: dlg_cx - 45,
                top: dlg.bottom - 55,
                right: dlg_cx + 45,
                bottom: dlg.bottom - 31,
            })
        })?;

    // Locate the vertical scrollbar on the left half of the dialog:
    // either a pair of small Up/Down arrow buttons or a single tall narrow scrollbar widget.
    let small_left: Vec<Rect> = children
        .iter()
        .map(|&(_, r)| r)
        .filter(|r| {
            (10..=32).contains(&r.width())
                && (10..=32).contains(&r.height())
                && r.center().0 < dlg_cx
        })
        .collect();

    let mut best_pair: Option<(Rect, Rect)> = None;
    let mut best_span = 0i32;
    for (i, &a) in small_left.iter().enumerate() {
        for &b in &small_left[i + 1..] {
            if (a.center().0 - b.center().0).abs() <= 8 {
                let (top_r, bot_r) = if a.center().1 <= b.center().1 {
                    (a, b)
                } else {
                    (b, a)
                };
                let span = bot_r.center().1 - top_r.center().1;
                if span >= 150 && span > best_span {
                    best_span = span;
                    best_pair = Some((top_r, bot_r));
                }
            }
        }
    }

    let (scroll_up, scroll_down, sb_left, sb_top, sb_bottom) =
        if let Some((top_r, bot_r)) = best_pair {
            (
                top_r.center(),
                bot_r.center(),
                top_r.left.min(bot_r.left),
                top_r.top,
                bot_r.bottom,
            )
        } else if let Some(sb) = children
            .iter()
            .map(|&(_, r)| r)
            .filter(|r| {
                (10..=32).contains(&r.width()) && r.height() >= 150 && r.center().0 < dlg_cx
            })
            .max_by_key(|r| r.height())
        {
            let sx = sb.center().0;
            (
                (sx, sb.top + 8),
                (sx, sb.bottom - 8),
                sb.left,
                sb.top,
                sb.bottom,
            )
        } else if let Some((_, list_r)) = text_list {
            let sx = list_r.right + 10;
            (
                (sx, list_r.top + 8),
                (sx, list_r.bottom - 8),
                list_r.right + 2,
                list_r.top,
                list_r.bottom,
            )
        } else if is_cwin_help {
            let sx = dlg.left + 190;
            let top = dlg.top + 16;
            let bottom = dlg.bottom - 74;
            ((sx, top + 8), (sx, bottom - 8), sx - 8, top, bottom)
        } else {
            return None;
        };

    // Locate the left topic ListBox (or derive it from the dialog & scrollbar bounds).
    let list_rect = text_list
        .map(|(_, r)| r)
        .or_else(|| {
            children
                .iter()
                .map(|&(_, r)| r)
                .filter(|r| {
                    r.width() >= 100
                        && r.height() >= 150
                        && r.right <= sb_left + 8
                        && r.left >= dlg.left - 4
                })
                .max_by_key(|r| r.width() * r.height())
        })
        .unwrap_or(Rect {
            left: dlg.left + 16,
            top: sb_top,
            right: (sb_left - 2).max(dlg.left + 120),
            bottom: sb_bottom,
        });

    const HELP_VISIBLE_ROWS: i32 = 12;
    let initial_row = text_list
        .and_then(|(ptr, _)| {
            let top_idx = mem.read_u32(ptr.wrapping_add(CTSWIN_TEXT_LIST_TOP_OFF)).ok()? as i32;
            let sel_idx = mem.read_u32(ptr.wrapping_add(CTSWIN_TEXT_LIST_SEL_OFF)).ok()? as i32;
            if sel_idx >= top_idx && (sel_idx - top_idx) < HELP_VISIBLE_ROWS {
                Some(sel_idx - top_idx)
            } else {
                None
            }
        })
        .unwrap_or(0);

    let row_x = list_rect.center().0;
    let list_h = list_rect.height().max(HELP_VISIBLE_ROWS);
    let mut targets = Vec::with_capacity(HELP_VISIBLE_ROWS as usize + 3);
    for i in 0..HELP_VISIBLE_ROWS {
        let y = list_rect.top + ((i * 2 + 1) * list_h) / (HELP_VISIBLE_ROWS * 2);
        targets.push(NavTarget {
            x: row_x,
            y,
            role: NavTargetRole::ListRow,
            is_initial: i == initial_row,
        });
    }
    targets.push(NavTarget {
        x: scroll_up.0,
        y: scroll_up.1,
        role: NavTargetRole::ScrollUp,
        is_initial: false,
    });
    targets.push(NavTarget {
        x: scroll_down.0,
        y: scroll_down.1,
        role: NavTargetRole::ScrollDown,
        is_initial: false,
    });
    let (ok_x, ok_y) = ok_btn.center();
    targets.push(NavTarget {
        x: ok_x,
        y: ok_y,
        role: NavTargetRole::Cancel,
        is_initial: false,
    });

    Some(targets)
}

fn read_slider_bounds(mem: &SharedGuestMemory, win_ptr: u32, rect: Rect) -> Option<SliderBounds> {
    let enabled_byte = mem
        .read_u32(win_ptr.wrapping_add(SLIDER_ENABLED_OFF))
        .unwrap_or(1)
        & 0xff;
    if enabled_byte == 0 {
        return None;
    }
    let horizontal = mem.read_u32(win_ptr.wrapping_add(SLIDER_ORIENT_OFF)).unwrap_or(1) == 1;
    let min_val = mem.read_u32(win_ptr.wrapping_add(SLIDER_MIN_OFF)).unwrap_or(0) as i32;
    let max_val = mem.read_u32(win_ptr.wrapping_add(SLIDER_MAX_OFF)).unwrap_or(100) as i32;
    let cur_val = mem.read_u32(win_ptr.wrapping_add(SLIDER_CUR_OFF)).unwrap_or(0) as i32;
    let track_start = mem.read_u32(win_ptr.wrapping_add(SLIDER_TRACK_START_OFF)).unwrap_or(4) as i32;
    let track_end = mem.read_u32(win_ptr.wrapping_add(SLIDER_TRACK_END_OFF)).unwrap_or(0) as i32;

    let default_left = rect.left.saturating_add(6).min(rect.right);
    let default_right = rect.right.saturating_sub(6).max(default_left);
    let (left_x, right_x) = if track_end > track_start + 8
        && track_start >= 0
        && track_end <= rect.width()
    {
        (
            rect.left.saturating_add(track_start),
            rect.left.saturating_add(track_end),
        )
    } else {
        (default_left, default_right)
    };
    let (cx, cy) = rect.center();

    Some(SliderBounds {
        x: cx,
        y: cy,
        left_x,
        right_x,
        min_val,
        max_val,
        cur_val,
        horizontal,
    })
}

fn build_options_state(mem: &SharedGuestMemory, options_ptr: u32, panel_rect: Option<Rect>) -> DialogNavState {
    let page_id = mem
        .read_u32(options_ptr.wrapping_add(CWIN_OPTIONS_PAGE_OFF))
        .unwrap_or(0);
    let (active_tab_btn, active_subpanel) = if (1..=3).contains(&page_id) {
        let idx = (page_id - 1) as usize;
        (
            mem.read_u32(options_ptr.wrapping_add(CWIN_OPTIONS_TAB_BTNS_OFF[idx]))
                .unwrap_or(0),
            mem.read_u32(options_ptr.wrapping_add(CWIN_OPTIONS_SUBPANELS_OFF[idx]))
                .unwrap_or(0),
        )
    } else {
        (0, 0)
    };

    let mut stack = vec![(options_ptr, false)];
    let mut visited = Vec::with_capacity(64);
    let mut items: Vec<(NavTarget, Option<SliderBounds>, bool)> = Vec::new();

    while let Some((win_ptr, parent_in_sub)) = stack.pop() {
        if visited.len() >= MAX_WALK_NODES || visited.contains(&win_ptr) {
            continue;
        }
        visited.push(win_ptr);

        let in_subpanel = parent_in_sub || (active_subpanel != 0 && win_ptr == active_subpanel);

        if win_ptr != options_ptr {
            let flags = mem
                .read_u32(win_ptr.wrapping_add(CWIN_FLAGS_OFF))
                .unwrap_or(0);
            if (flags & CWIN_FLAG_VISIBLE) == 0 {
                continue;
            }
            if let Ok(vt) = mem.read_u32(win_ptr) {
                if vt == CTSWIN_SLIDER_VT {
                    if (flags & CWIN_FLAG_ACTIVE_MASK) == CWIN_FLAG_ACTIVE_MASK {
                        if let Some(rect) = read_rect(mem, win_ptr) {
                            if rect.width() >= 20 && rect.height() >= 10 {
                                if let Some(slider) = read_slider_bounds(mem, win_ptr, rect) {
                                    let pos = (slider.x, slider.y);
                                    if !items.iter().any(|(t, _, _)| (t.x, t.y) == pos) {
                                        items.push((
                                            NavTarget {
                                                x: slider.x,
                                                y: slider.y,
                                                role: NavTargetRole::Slider,
                                                is_initial: false,
                                            },
                                            Some(slider),
                                            in_subpanel,
                                        ));
                                    }
                                }
                            }
                        }
                    }
                } else if vt != CWIN_TRI_RADIO_VT && (flags & CWIN_FLAG_ACTIVE_MASK) == CWIN_FLAG_ACTIVE_MASK {
                    let widget_rect = if is_known_button_vtable(vt) {
                        read_rect(mem, win_ptr).filter(|r| r.width() >= 16 && r.height() >= 14)
                    } else {
                        is_interactive_widget(mem, win_ptr, None).filter(|r| {
                            if let Some(pr) = panel_rect {
                                let pw = pr.width();
                                let ph = pr.height();
                                pw <= 0 || ph <= 0 || (r.width() <= (pw * 9) / 10 && r.height() <= (ph * 85) / 100)
                            } else {
                                true
                            }
                        })
                    };
                    if let Some(rect) = widget_rect {
                        let (cx, cy) = rect.center();
                        let role = if active_tab_btn != 0 && win_ptr == active_tab_btn {
                            NavTargetRole::Cancel
                        } else {
                            NavTargetRole::Generic
                        };
                        if !items.iter().any(|(t, _, _)| (t.x, t.y) == (cx, cy)) {
                            items.push((
                                NavTarget {
                                    x: cx,
                                    y: cy,
                                    role,
                                    is_initial: false,
                                },
                                None,
                                in_subpanel,
                            ));
                        }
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
                stack.push((child, in_subpanel));
            }
            node = mem.read_u32(node).unwrap_or(0);
        }
    }

    items.sort_by(|(a, _, _), (b, _, _)| {
        if (a.y - b.y).abs() <= 12 {
            a.x.cmp(&b.x).then_with(|| a.y.cmp(&b.y))
        } else {
            a.y.cmp(&b.y).then_with(|| a.x.cmp(&b.x))
        }
    });

    // If a subpage (`page_id = 1..=3`) is active, wait until its subpanel container
    // has at least one visible interactive child before transitioning `page_key` and
    // snapping focus to the first element inside that subpanel (never to Save).
    let first_subpanel_idx = items.iter().position(|(_, _, in_sub)| *in_sub);
    let effective_page_id = if active_subpanel != 0 && first_subpanel_idx.is_none() {
        0
    } else {
        page_id
    };
    let initial_idx = first_subpanel_idx.unwrap_or(0);

    // Key solely on `(options_ptr, effective_page_id)` so toggling checkboxes/options
    // (e.g., Shadows) or adjusting sliders never re-snaps the cursor.
    let page_key = (u64::from(options_ptr) << 32) | u64::from(effective_page_id) | (1u64 << 63);

    let mut targets = Vec::with_capacity(items.len());
    let mut sliders = Vec::new();
    for (idx, (mut target, slider, _)) in items.into_iter().enumerate() {
        if idx == initial_idx {
            target.is_initial = true;
        }
        if let Some(s) = slider {
            sliders.push(s);
        }
        targets.push(target);
    }

    DialogNavState {
        screen_kind: NavScreenKind::OptionsPanel,
        modal_ptr: options_ptr,
        page_key,
        targets,
        personality_bounds: Vec::new(),
        sliders,
    }
}

/// Scan `gWinMgr` for an active dialog or family/CAS modal screen and return its targets.
pub fn scan_active_popup_dialog(mem: &SharedGuestMemory) -> DialogNavState {
    let Some((mut screen_kind, modal_ptr)) = active_nav_screen(mem) else {
        return DialogNavState::default();
    };
    let dlg_rect = read_rect(mem, modal_ptr);
    if screen_kind == NavScreenKind::OptionsPanel {
        return build_options_state(mem, modal_ptr, dlg_rect);
    }
    if screen_kind == NavScreenKind::PopupDialog {
        if let Some(dlg) = dlg_rect {
            if let Some(help_targets) = try_build_help_dialog_targets(mem, modal_ptr, dlg) {
                screen_kind = NavScreenKind::HelpDialog;
                return DialogNavState {
                    screen_kind,
                    modal_ptr,
                    page_key: u64::from(modal_ptr),
                    targets: help_targets,
                    personality_bounds: Vec::new(),
                    sliders: Vec::new(),
                };
            }
        }
    }
    let rects = collect_widget_rects(mem, modal_ptr, dlg_rect);
    let (targets, personality_bounds) = build_targets(screen_kind, &rects);

    DialogNavState {
        screen_kind,
        modal_ptr,
        page_key: u64::from(modal_ptr),
        targets,
        personality_bounds,
        sliders: Vec::new(),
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
        write_win(&mem, w2, CTSWIN_BUTTON_VT, [200, 150, 310, 174], 0x4053, empty_sent); // Trait bar -> centered target
        write_win(&mem, w3, CTSWIN_BUTTON_VT, [580, 150, 610, 180], 0x4053, empty_sent); // HeadPrev
        write_win(&mem, w4, CTSWIN_BUTTON_VT, [740, 150, 770, 180], 0x4053, empty_sent); // HeadNext
        write_win(&mem, w5, CTSWIN_BUTTON_VT, [580, 320, 610, 350], 0x4053, empty_sent); // BodyPrev
        write_win(&mem, w6, CTSWIN_BUTTON_VT, [740, 320, 770, 350], 0x4053, empty_sent); // BodyNext
        write_win(&mem, w7, CTSWIN_BUTTON_VT, [40, 520, 160, 560], 0x4053, empty_sent); // Confirm
        write_win(&mem, w8, CTSWIN_BUTTON_VT, [640, 520, 760, 560], 0x4053, empty_sent); // Cancel

        let nav = scan_active_popup_dialog(&mem);
        assert_eq!(nav.screen_kind, NavScreenKind::DesignCharacter);
        assert_eq!(nav.find_role(NavTargetRole::TextInput), Some((330, 58)));
        assert_eq!(nav.find_role(NavTargetRole::PersonalityBar), Some((255, 162)));
        assert_eq!(nav.find_role(NavTargetRole::HeadPrev), Some((595, 165)));
        assert_eq!(nav.find_role(NavTargetRole::HeadNext), Some((755, 165)));
        assert_eq!(nav.find_role(NavTargetRole::BodyPrev), Some((595, 335)));
        assert_eq!(nav.find_role(NavTargetRole::BodyNext), Some((755, 335)));
        assert_eq!(nav.find_role(NavTargetRole::Confirm), Some((100, 540)));
        assert_eq!(nav.find_role(NavTargetRole::Cancel), Some((700, 540)));
        // Live scanned widgets plus supplemented 800x600 layout targets
        assert!(nav.targets.len() >= 21);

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

    #[test]
    fn detects_help_dialog_with_scrollbar_and_falls_back_for_normal_picture_dialog() {
        let mem = setup_mock_mem();
        let win_mgr = 0x1_0000u32;
        let root_win = 0x1_0800u32;
        let root_sentinel = 0x1_0900u32;
        let dlg = 0x1_1000u32;
        let dlg_sentinel = 0x1_1200u32;
        let list_box = 0x1_2000u32;
        let sb_up = 0x1_2200u32;
        let sb_down = 0x1_2400u32;
        let ok_btn = 0x1_2600u32;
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
            HELP_DIALOG_VTABLES[0],
            [109, 112, 685, 500],
            CWIN_FLAG_ACTIVE_MASK,
            dlg_sentinel,
        );
        link_children(
            &mem,
            dlg_sentinel,
            0x1_1220,
            &[list_box, sb_up, sb_down, ok_btn],
        );
        write_win(
            &mem,
            list_box,
            0x0067_3b40,
            [125, 128, 289, 426],
            CWIN_FLAG_ACTIVE_MASK,
            empty_sent,
        );
        write_win(
            &mem,
            sb_up,
            CTSWIN_BUTTON_VT,
            [291, 128, 307, 144],
            CWIN_FLAG_ACTIVE_MASK,
            empty_sent,
        );
        write_win(
            &mem,
            sb_down,
            CTSWIN_BUTTON_VT,
            [291, 410, 307, 426],
            CWIN_FLAG_ACTIVE_MASK,
            empty_sent,
        );
        write_win(
            &mem,
            ok_btn,
            CTSWIN_BUTTON_VT,
            [355, 445, 445, 469],
            CWIN_FLAG_ACTIVE_MASK,
            empty_sent,
        );

        let nav = scan_active_popup_dialog(&mem);
        assert_eq!(nav.screen_kind, NavScreenKind::HelpDialog);
        assert_eq!(nav.modal_ptr, dlg);
        let list_rows: Vec<&NavTarget> = nav
            .targets
            .iter()
            .filter(|t| t.role == NavTargetRole::ListRow)
            .collect();
        assert_eq!(list_rows.len(), 12);
        assert!(list_rows[0].is_initial);
        assert_eq!(list_rows[0].x, 207);
        assert_eq!(nav.find_role(NavTargetRole::ScrollUp), Some((299, 136)));
        assert_eq!(nav.find_role(NavTargetRole::ScrollDown), Some((299, 418)));
        assert_eq!(nav.find_role(NavTargetRole::Cancel), Some((400, 457)));

        // Single-widget scrollbar variant (no separate arrow buttons) also works.
        let sb_single = 0x1_2a00u32;
        link_children(&mem, dlg_sentinel, 0x1_1220, &[sb_single, ok_btn]);
        write_win(
            &mem,
            sb_single,
            0x0067_3b40,
            [291, 128, 307, 426],
            CWIN_FLAG_ACTIVE_MASK,
            empty_sent,
        );
        let nav_single = scan_active_popup_dialog(&mem);
        assert_eq!(nav_single.screen_kind, NavScreenKind::HelpDialog);
        assert_eq!(
            nav_single.find_role(NavTargetRole::ScrollUp),
            Some((299, 136))
        );
        assert_eq!(
            nav_single.find_role(NavTargetRole::ScrollDown),
            Some((299, 418))
        );

        // cTSWinGenDlg wrapping cTSWinTextList with active row (top=2, sel=7 -> row 5).
        write_win(
            &mem,
            dlg,
            0x0067_45e8,
            [109, 112, 685, 500],
            CWIN_FLAG_ACTIVE_MASK,
            dlg_sentinel,
        );
        write_win(
            &mem,
            list_box,
            CTSWIN_TEXT_LIST_VT,
            [125, 128, 289, 426],
            CWIN_FLAG_ACTIVE_MASK,
            empty_sent,
        );
        mem.write_u32(list_box + CTSWIN_TEXT_LIST_TOP_OFF, 2)
            .unwrap();
        mem.write_u32(list_box + CTSWIN_TEXT_LIST_SEL_OFF, 7)
            .unwrap();
        link_children(&mem, dlg_sentinel, 0x1_1220, &[list_box, ok_btn]);
        let nav_active = scan_active_popup_dialog(&mem);
        assert_eq!(nav_active.screen_kind, NavScreenKind::HelpDialog);
        assert_eq!(nav_active.initial_index(), 5);

        // Regular cWinPictureDialog with only an OK button stays PopupDialog.
        write_win(
            &mem,
            dlg,
            PICTURE_DIALOG_VTABLES[2],
            [109, 112, 685, 500],
            CWIN_FLAG_ACTIVE_MASK,
            dlg_sentinel,
        );
        link_children(&mem, dlg_sentinel, 0x1_1220, &[ok_btn]);
        let nav_plain = scan_active_popup_dialog(&mem);
        assert_eq!(nav_plain.screen_kind, NavScreenKind::PopupDialog);
        assert_eq!(nav_plain.targets.len(), 1);
    }

    #[test]
    fn options_panel_priority_subpage_triradio_and_slider() {
        let mem = setup_mock_mem();
        let win_mgr = 0x2_0000;
        let root_win = 0x2_0200;
        let root_sentinel = 0x2_0300;
        let options = 0x2_0400;
        let options_sentinel = 0x2_0500;
        let tab_btn = 0x2_0600;
        let hidden_sub = 0x2_0700;
        let hidden_sentinel = 0x2_0780;
        let hidden_btn = 0x2_07c0;
        let tri_radio = 0x2_0800;
        let tri_sentinel = 0x2_0880;
        let tri_low = 0x2_0900;
        let tri_med = 0x2_0980;
        let tri_high = 0x2_0a00;
        let slider = 0x2_0b00;
        let popup = 0x2_0c00;
        let empty_sent = 0x2_0f00;

        mem.write_u32(G_WIN_MGR_PTR, win_mgr).unwrap();
        mem.write_u32(win_mgr + G_WIN_MGR_ROOT_WIN_OFF, root_win)
            .unwrap();
        mem.write_u32(empty_sent, empty_sent).unwrap();

        write_win(
            &mem,
            root_win,
            0x0067_3b40,
            [0, 0, 800, 600],
            CWIN_FLAG_VISIBLE,
            root_sentinel,
        );
        write_win(
            &mem,
            options,
            OPTIONS_PANEL_VTABLES[0],
            [200, 450, 800, 600],
            CWIN_FLAG_VISIBLE,
            options_sentinel,
        );
        // Subpage 2 (e.g. Sound/Graphic) with active tab button at +0xf0.
        mem.write_u32(options + CWIN_OPTIONS_PAGE_OFF, 2).unwrap();
        mem.write_u32(options + CWIN_OPTIONS_TAB_BTNS_OFF[1], tab_btn)
            .unwrap();

        write_win(
            &mem,
            tab_btn,
            CTSWIN_BUTTON_VT,
            [210, 500, 260, 540],
            CWIN_FLAG_ACTIVE_MASK,
            empty_sent,
        );
        // Hidden container whose child still has VISIBLE set must be skipped.
        write_win(
            &mem,
            hidden_sub,
            0x0067_3b40,
            [300, 460, 600, 590],
            0,
            hidden_sentinel,
        );
        write_win(
            &mem,
            hidden_btn,
            CTSWIN_BUTTON_VT,
            [310, 470, 350, 500],
            CWIN_FLAG_ACTIVE_MASK,
            empty_sent,
        );
        link_children(&mem, hidden_sentinel, 0x2_1100, &[hidden_btn]);

        // cWinTriRadio container + 3 child buttons.
        write_win(
            &mem,
            tri_radio,
            CWIN_TRI_RADIO_VT,
            [300, 470, 450, 500],
            CWIN_FLAG_ACTIVE_MASK,
            tri_sentinel,
        );
        write_win(
            &mem,
            tri_low,
            CTSWIN_BTN_VT,
            [302, 472, 342, 498],
            CWIN_FLAG_ACTIVE_MASK,
            empty_sent,
        );
        write_win(
            &mem,
            tri_med,
            CTSWIN_BTN_VT,
            [352, 472, 392, 498],
            CWIN_FLAG_ACTIVE_MASK,
            empty_sent,
        );
        write_win(
            &mem,
            tri_high,
            CTSWIN_BTN_VT,
            [402, 472, 442, 498],
            CWIN_FLAG_ACTIVE_MASK,
            empty_sent,
        );
        link_children(&mem, tri_sentinel, 0x2_1200, &[tri_low, tri_med, tri_high]);

        // cTSWinSlider (horizontal, 0..100, cur=50).
        write_win(
            &mem,
            slider,
            CTSWIN_SLIDER_VT,
            [480, 475, 620, 495],
            CWIN_FLAG_ACTIVE_MASK,
            empty_sent,
        );
        mem.write_u32(slider + SLIDER_ORIENT_OFF, 1).unwrap();
        mem.write_u32(slider + SLIDER_MIN_OFF, 0).unwrap();
        mem.write_u32(slider + SLIDER_MAX_OFF, 100).unwrap();
        mem.write_u32(slider + SLIDER_CUR_OFF, 50).unwrap();
        mem.write_u32(slider + SLIDER_TRACK_START_OFF, 10).unwrap();
        mem.write_u32(slider + SLIDER_TRACK_END_OFF, 130).unwrap();
        mem.write_u32(slider + SLIDER_ENABLED_OFF, 1).unwrap();

        let subpanel = 0x2_0d00;
        let subpanel_sentinel = 0x2_0d80;
        let save_btn = 0x2_0e00;
        mem.write_u32(options + CWIN_OPTIONS_SUBPANELS_OFF[1], subpanel)
            .unwrap();
        write_win(
            &mem,
            save_btn,
            CTSWIN_BUTTON_VT,
            [205, 455, 250, 485],
            CWIN_FLAG_ACTIVE_MASK,
            empty_sent,
        );
        // Visible subpanel container holding tri_radio and slider (to the right/below save_btn).
        write_win(
            &mem,
            subpanel,
            0x0067_3b40,
            [295, 465, 650, 595],
            CWIN_FLAG_VISIBLE,
            subpanel_sentinel,
        );
        link_children(&mem, subpanel_sentinel, 0x2_1400, &[tri_radio, slider]);

        link_children(
            &mem,
            options_sentinel,
            0x2_1000,
            &[save_btn, tab_btn, hidden_sub, subpanel],
        );
        link_children(&mem, root_sentinel, 0x2_1300, &[options]);

        let nav = scan_active_popup_dialog(&mem);
        assert_eq!(nav.screen_kind, NavScreenKind::OptionsPanel);
        assert_eq!(nav.modal_ptr, options);
        assert_eq!(nav.targets.len(), 6); // save_btn + tab_btn + 3 tri-radio + 1 slider
        assert_eq!(nav.sliders.len(), 1);
        assert_eq!(nav.find_role(NavTargetRole::Cancel), Some((235, 520)));
        assert!(nav.targets.iter().all(|t| t.x != 330)); // hidden_btn skipped
        // Initial focus must target the first element inside subpanel (tri_low at x=322), NOT save_btn (x=227).
        assert_eq!(nav.targets[nav.initial_index()].x, 322);

        // Moving slider cur_val or toggling a widget keeps page_key stable (never re-snaps to Save).
        mem.write_u32(slider + SLIDER_CUR_OFF, 80).unwrap();
        let nav_moved = scan_active_popup_dialog(&mem);
        assert_eq!(nav_moved.page_key, nav.page_key);

        // While subpanel is still animating (not yet visible), page_key stays on page 0.
        write_win(
            &mem,
            subpanel,
            0x0067_3b40,
            [295, 465, 650, 595],
            0,
            subpanel_sentinel,
        );
        let nav_animating = scan_active_popup_dialog(&mem);

        // Changing page_id to 0 matches the animating pre-open page_key and clears Cancel.
        mem.write_u32(options + CWIN_OPTIONS_PAGE_OFF, 0).unwrap();
        let nav_main = scan_active_popup_dialog(&mem);
        assert_eq!(nav_animating.page_key, nav_main.page_key);
        assert_ne!(nav_main.page_key, nav.page_key);
        assert_eq!(nav_main.find_role(NavTargetRole::Cancel), None);

        // PopupDialog takes priority over OptionsPanel.
        write_win(
            &mem,
            popup,
            POPUP_DIALOG_VTABLES[0],
            [250, 200, 550, 400],
            CWIN_FLAG_ACTIVE_MASK,
            empty_sent,
        );
        link_children(&mem, root_sentinel, 0x2_1300, &[options, popup]);
        let nav_popup = scan_active_popup_dialog(&mem);
        assert_eq!(nav_popup.screen_kind, NavScreenKind::PopupDialog);
    }
}
