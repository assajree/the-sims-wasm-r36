//! Guest memory inspection for popup dialog button auto-snap and D-Pad navigation.
//!
//! Reads `gWinMgr` (`0x006f_e8f4`) -> active modal window (`+0x24` / `+0x28`) and traverses its
//! `cWinBase` child window list (`+0x38`) in `SharedGuestMemory` to locate visible, enabled
//! interactive buttons for `SIMS_AUTO_DIALOG_MOUSE`.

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
const MAX_WALK_NODES: usize = 128;

/// Popup dialog vtables eligible for auto-snap & D-Pad Left/Right button selection.
/// Full-screen modal screens (`cWinPickFamily`, `cWinDesignFamily`, `cWinDesignCharacter`,
/// `cWinPetSelectDlg`, `cWinClothingChoiceDlg`, `cWinTransformMeDlg`) are intentionally excluded.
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

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DialogNavState {
    /// Guest pointer of the currently active popup dialog (`0` when none).
    pub modal_ptr: u32,
    /// Center coordinates `(x, y)` in guest screen space, sorted top-to-bottom, left-to-right.
    pub buttons: Vec<(i32, i32)>,
}

/// Thread-safe bridge between the guest scheduler thread and the SDL input thread.
pub struct DialogNavShared {
    enabled: bool,
    state: Mutex<DialogNavState>,
}

impl DialogNavShared {
    pub fn new(enabled: bool) -> Arc<Self> {
        Arc::new(Self {
            enabled,
            state: Mutex::new(DialogNavState::default()),
        })
    }

    pub fn is_enabled(&self) -> bool {
        self.enabled
    }

    /// Refresh active popup dialog and button coordinates from guest memory.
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

    /// Snapshot current popup dialog pointer and button list for `SdlInputState`.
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

fn active_popup_dialog_ptr(mem: &SharedGuestMemory) -> Option<u32> {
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
    let ptr = if modal_cur != 0 {
        modal_cur
    } else {
        modal_root
    };
    if ptr != 0 {
        if let Ok(vt) = mem.read_u32(ptr) {
            if is_popup_dialog_vtable(vt) {
                return Some(ptr);
            }
        }
    }

    // Fallback: scan visible modeless popup dialogs under `gWinMgr + 0x2c` (root window),
    // such as the in-lot Tutorial / Help System dialog.
    let root_win = mem
        .read_u32(win_mgr.wrapping_add(G_WIN_MGR_ROOT_WIN_OFF))
        .unwrap_or(0);
    if root_win == 0 {
        return None;
    }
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
    found
}

fn is_interactive_button(mem: &SharedGuestMemory, child_ptr: u32, dlg_rect: Option<Rect>) -> Option<(i32, i32)> {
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

    Some(rect.center())
}

/// Scan `gWinMgr` for an active popup dialog and return its sorted button centers.
pub fn scan_active_popup_dialog(mem: &SharedGuestMemory) -> DialogNavState {
    let Some(modal_ptr) = active_popup_dialog_ptr(mem) else {
        return DialogNavState::default();
    };
    let dlg_rect = read_rect(mem, modal_ptr);

    let mut stack = vec![modal_ptr];
    let mut visited = Vec::with_capacity(32);
    let mut buttons = Vec::new();

    while let Some(win_ptr) = stack.pop() {
        if visited.len() >= MAX_WALK_NODES || visited.contains(&win_ptr) {
            continue;
        }
        visited.push(win_ptr);

        if win_ptr != modal_ptr {
            if let Some(center) = is_interactive_button(mem, win_ptr, dlg_rect) {
                if !buttons.contains(&center) {
                    buttons.push(center);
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

    // Sort top-to-bottom (grouping buttons within 12px vertically as one row), then left-to-right.
    buttons.sort_by(|&(ax, ay), &(bx, by)| {
        if (ay - by).abs() <= 12 {
            ax.cmp(&bx).then_with(|| ay.cmp(&by))
        } else {
            ay.cmp(&by).then_with(|| ax.cmp(&bx))
        }
    });

    DialogNavState { modal_ptr, buttons }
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

    #[test]
    fn scans_popup_dialog_buttons_sorted_and_filters_hidden_or_static() {
        let mem = setup_mock_mem();
        let win_mgr = 0x1_0000u32;
        let dlg = 0x1_1000u32;
        let dlg_sentinel = 0x1_1200u32;
        let node1 = 0x1_1220u32;
        let node2 = 0x1_1240u32;
        let node3 = 0x1_1260u32;
        let node4 = 0x1_1280u32;

        let btn_cancel = 0x1_2000u32;
        let btn_ok = 0x1_2200u32;
        let btn_hidden = 0x1_2400u32;
        let static_lbl = 0x1_2600u32;
        let empty_sent = 0x1_2800u32;
        write_empty_sentinel(&mem, empty_sent);

        // Set up gWinMgr -> modal_cur = dlg (cTSWinMsgBox)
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

        // Children list: cancel (right), ok (left), hidden, static label
        mem.write_u32(dlg_sentinel, node1).unwrap();
        mem.write_u32(node1, node2).unwrap();
        mem.write_u32(node1 + 8, btn_cancel).unwrap();
        mem.write_u32(node2, node3).unwrap();
        mem.write_u32(node2 + 8, btn_ok).unwrap();
        mem.write_u32(node3, node4).unwrap();
        mem.write_u32(node3 + 8, btn_hidden).unwrap();
        mem.write_u32(node4, dlg_sentinel).unwrap();
        mem.write_u32(node4 + 8, static_lbl).unwrap();

        // Cancel button on the right, OK button on the left (same row)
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
        // Hidden button (missing CWIN_FLAG_VISIBLE)
        write_win(
            &mem,
            btn_hidden,
            CTSWIN_BUTTON_VT,
            [380, 390, 420, 420],
            CWIN_FLAG_ENABLED,
            empty_sent,
        );
        // Non-button child with passthrough vtable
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
        assert_eq!(nav.modal_ptr, dlg);
        // OK (center 341, 335) must come before Cancel (center 458, 335).
        assert_eq!(nav.buttons, vec![(341, 335), (458, 335)]);
    }

    #[test]
    fn excludes_fullscreen_modal_screens() {
        let mem = setup_mock_mem();
        let win_mgr = 0x1_0000u32;
        let cas = 0x1_1000u32;
        let empty_sent = 0x1_2800u32;
        write_empty_sentinel(&mem, empty_sent);

        mem.write_u32(G_WIN_MGR_PTR, win_mgr).unwrap();
        mem.write_u32(win_mgr + G_WIN_MGR_MODAL_CUR_OFF, cas)
            .unwrap();
        // cWinDesignCharacter (Create-A-Sim) -> must be ignored.
        write_win(
            &mem,
            cas,
            0x0066_fb24,
            [0, 0, 800, 600],
            CWIN_FLAG_ACTIVE_MASK,
            empty_sent,
        );

        let nav = scan_active_popup_dialog(&mem);
        assert_eq!(nav, DialogNavState::default());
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

        let shared = DialogNavShared::new(false);
        shared.update(&mem);
        assert_eq!(shared.snapshot(), DialogNavState::default());
    }

    #[test]
    fn finds_visible_modeless_popup_dialog_under_root_window() {
        let mem = setup_mock_mem();
        let win_mgr = 0x1_0000u32;
        let root_win = 0x1_0800u32;
        let root_sentinel = 0x1_0900u32;
        let root_node = 0x1_0920u32;

        let dlg = 0x1_1000u32;
        let dlg_sentinel = 0x1_1200u32;
        let dlg_node1 = 0x1_1220u32;
        let dlg_node2 = 0x1_1240u32;

        let btn_yes = 0x1_2000u32;
        let btn_no = 0x1_2200u32;
        let empty_sent = 0x1_2800u32;
        write_empty_sentinel(&mem, empty_sent);

        mem.write_u32(G_WIN_MGR_PTR, win_mgr).unwrap();
        // modal_cur == 0 (in-lot modeless), root_win == 0x10800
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
        mem.write_u32(root_sentinel, root_node).unwrap();
        mem.write_u32(root_node, root_sentinel).unwrap();
        mem.write_u32(root_node + 8, dlg).unwrap();

        write_win(
            &mem,
            dlg,
            0x0067_41a4,
            [180, 180, 620, 380],
            0x4053,
            dlg_sentinel,
        );
        mem.write_u32(dlg_sentinel, dlg_node1).unwrap();
        mem.write_u32(dlg_node1, dlg_node2).unwrap();
        mem.write_u32(dlg_node1 + 8, btn_yes).unwrap();
        mem.write_u32(dlg_node2, dlg_sentinel).unwrap();
        mem.write_u32(dlg_node2 + 8, btn_no).unwrap();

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
        assert_eq!(nav.modal_ptr, dlg);
        assert_eq!(nav.buttons, vec![(315, 345), (485, 345)]);
    }
}
