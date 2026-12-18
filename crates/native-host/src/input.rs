//! Input queue and SDL2 keyboard/mouse/R36H gamepad event mapper.
//!
//! Hardware mapping for R36H `GO-Super Gamepad` (`odroidgo3-joypad`):
//! - Left Stick (`a0/a1`)     -> Virtual Mouse Cursor (non-linear acceleration curve)
//! - Right Stick (`a2/a3`)    -> Camera Pan (Arrow Keys: Up/Down/Left/Right)
//! - `b1` = A (East  / 305)   -> Left Mouse Click (hold to drag)
//! - `b0` = B (South / 304)   -> Right Mouse Click / Cancel
//! - `b2` = X (North / 307)   -> Floor Up/Down toggle (`PageUp` / `PageDown`)
//! - `b3` = Y (West  / 308)   -> Slow Mouse (Hold for precision + OSD)
//! - `b4` = L1 / `b5` = R1    -> Game Speed Down (`3->2->1->3`) / Up (`1->2->3->1`)
//! - `b6` = L2 / `b7` = R2    -> Wall Mode Up (`Home`) / Down (`End`)
//! - `b8..b11` = D-Pad        -> Camera Panel (Up/Down = Zoom `+`/`-`, Left/Right = Rotate `,`/`.`)
//! - `b12` = Select           -> `Space` (Switch Sim / Rotate Object)
//! - `b13` = Start            -> `P` (Pause / Resume) & Skip Nostalgic Splash
//! - `Select + Start`         -> Clean Quit
//! - `Select + L2`            -> Manual Warm-Start Snapshot (`warmboot.snap`)
//! - `Select + Y`             -> Toggle 1:1 Pixel Zoom + OSD
//! - `Select + R3`            -> Toggle Guest FPS Overlay
//! - `b14` = L3               -> Permanent Cursor Speed Toggle (`NORMAL` / `FAST`, persisted to `sims.cfg`)
//! - `b15` = R3               -> Toggle On-Screen Keyboard

use crate::dialog_nav::{DialogNavShared, DialogNavState, NavScreenKind, NavTargetRole};
use crate::osk::{OskOverlay, OskPressAction, OskState, VK_BACK, VK_RETURN, VK_SHIFT};
use crate::sdl2_ffi::*;
use crate::smooth_pan::SmoothPanState;
use crate::thai_font::ThaiTextRenderer;
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

const VK_ESCAPE: u32 = 0x1B;
const VK_SPACE: u32 = 0x20;
const VK_PRIOR: u32 = 0x21; // PageUp (Floor Up)
const VK_NEXT: u32 = 0x22; // PageDown (Floor Down)
const VK_END: u32 = 0x23; // Walls Down
const VK_HOME: u32 = 0x24; // Walls Up
const VK_LEFT: u32 = 0x25;
const VK_UP: u32 = 0x26;
const VK_RIGHT: u32 = 0x27;
const VK_DOWN: u32 = 0x28;
const VK_1: u32 = 0x31;
const VK_2: u32 = 0x32;
const VK_3: u32 = 0x33;
const VK_P: u32 = 0x50;
const VK_F1: u32 = 0x70;
const VK_F5: u32 = 0x74;
const VK_OEM_PLUS: u32 = 0xBB; // Zoom In
const VK_OEM_COMMA: u32 = 0xBC; // Rotate Left
const VK_OEM_MINUS: u32 = 0xBD; // Zoom Out
const VK_OEM_PERIOD: u32 = 0xBE; // Rotate Right

const HAT_UP: u8 = 0x01;
const HAT_RIGHT: u8 = 0x02;
const HAT_DOWN: u8 = 0x04;
const HAT_LEFT: u8 = 0x08;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PadAction {
    SlowMouse,
    CursorSpeedCycle,
    SpeedDown,
    SpeedUp,
    WallDown,
    WallUp,
    FloorToggle,
    Zoom1x1,
    OnScreenKeyboard,
    SwitchSim,
    PlayPause,
    RotateLeft,
    RotateRight,
    ZoomIn,
    ZoomOut,
    Escape,
    None,
}

impl PadAction {
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "slow_mouse" | "precision" => Some(Self::SlowMouse),
            "cursor_speed" | "speed_cycle" => Some(Self::CursorSpeedCycle),
            "speed_down" => Some(Self::SpeedDown),
            "speed_up" => Some(Self::SpeedUp),
            "wall_down" => Some(Self::WallDown),
            "wall_up" => Some(Self::WallUp),
            "floor_toggle" => Some(Self::FloorToggle),
            "zoom_1x1" => Some(Self::Zoom1x1),
            "osk" | "keyboard" | "vkbd" => Some(Self::OnScreenKeyboard),
            "switch_sim" | "space" => Some(Self::SwitchSim),
            "play_pause" | "pause" => Some(Self::PlayPause),
            "rotate_left" => Some(Self::RotateLeft),
            "rotate_right" => Some(Self::RotateRight),
            "zoom_in" => Some(Self::ZoomIn),
            "zoom_out" => Some(Self::ZoomOut),
            "escape" | "esc" => Some(Self::Escape),
            "none" | "off" | "disabled" => Some(Self::None),
            _ => Option::None,
        }
    }
}

#[derive(Clone, Debug)]
pub struct PadBindings {
    pub x: PadAction,
    pub y: PadAction,
    pub l1: PadAction,
    pub r1: PadAction,
    pub l2: PadAction,
    pub r2: PadAction,
    pub l3: PadAction,
    pub r3: PadAction,
    pub select: PadAction,
    pub start: PadAction,
}

impl Default for PadBindings {
    fn default() -> Self {
        Self {
            x: PadAction::FloorToggle,
            y: PadAction::SlowMouse,
            l1: PadAction::SpeedDown,
            r1: PadAction::SpeedUp,
            l2: PadAction::WallUp,
            r2: PadAction::WallDown,
            l3: PadAction::CursorSpeedCycle,
            r3: PadAction::OnScreenKeyboard,
            select: PadAction::SwitchSim,
            start: PadAction::PlayPause,
        }
    }
}

impl PadBindings {
    pub fn load(path: Option<&std::path::Path>) -> Self {
        let mut cfg = Self::default();
        let Some(p) = path else {
            return cfg;
        };
        let Ok(content) = std::fs::read_to_string(p) else {
            return cfg;
        };
        let mut applied = 0usize;
        for line in content.lines() {
            let trimmed = line.split('#').next().unwrap_or("").trim();
            if trimmed.is_empty() {
                continue;
            }
            let Some((k, v)) = trimmed.split_once('=') else {
                continue;
            };
            let Some(act) = PadAction::parse(v) else {
                continue;
            };
            match k.trim().to_ascii_uppercase().as_str() {
                "X" => {
                    cfg.x = act;
                    applied += 1;
                }
                "Y" => {
                    cfg.y = act;
                    applied += 1;
                }
                "L1" => {
                    cfg.l1 = act;
                    applied += 1;
                }
                "R1" => {
                    cfg.r1 = act;
                    applied += 1;
                }
                "L2" => {
                    cfg.l2 = act;
                    applied += 1;
                }
                "R2" => {
                    cfg.r2 = act;
                    applied += 1;
                }
                "L3" => {
                    cfg.l3 = act;
                    applied += 1;
                }
                "R3" => {
                    cfg.r3 = act;
                    applied += 1;
                }
                "SELECT" => {
                    cfg.select = act;
                    applied += 1;
                }
                "START" => {
                    cfg.start = act;
                    applied += 1;
                }
                _ => {}
            }
        }
        if applied > 0 {
            println!(
                "[input] loaded {applied} custom button binding(s) from {}",
                p.display()
            );
        }
        cfg
    }
}

#[derive(Clone, Copy, Debug)]
pub enum InputEvent {
    Mouse { x: i32, y: i32, buttons: u32 },
    Key { vk: u32, down: bool, repeat: bool },
    Char { ch: u32 },
}

pub struct InputQueue {
    events: Mutex<VecDeque<InputEvent>>,
}

impl InputQueue {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            events: Mutex::new(VecDeque::with_capacity(64)),
        })
    }

    pub fn push(&self, ev: InputEvent) {
        if let Ok(mut q) = self.events.lock() {
            if q.len() < 256 {
                q.push_back(ev);
            }
        }
    }

    #[allow(dead_code)]
    pub fn tap_key(&self, vk: u32) {
        self.push(InputEvent::Key {
            vk,
            down: true,
            repeat: false,
        });
        self.push(InputEvent::Key {
            vk,
            down: false,
            repeat: false,
        });
    }

    pub fn drain_all(&self) -> Vec<InputEvent> {
        self.events
            .lock()
            .map(|mut q| q.drain(..).collect())
            .unwrap_or_default()
    }
}

pub struct SdlInputState {
    sdl: Arc<SdlLib>,
    joystick: *mut SDL_Joystick,
    guest_w: f32,
    guest_h: f32,
    cursor_x: f32,
    cursor_y: f32,
    cursor_speed: f32,
    cursor_speeds: [f32; 2],
    cursor_speed_tier: usize,
    slow_mouse_speed: f32,
    slow_mouse_held: bool,
    sims_cfg_path: Option<std::path::PathBuf>,
    stick_lx: f32,
    stick_ly: f32,
    stick_rx: f32,
    stick_ry: f32,
    pan_invert: bool,
    smooth_pan: Arc<SmoothPanState>,
    dialog_nav: Arc<DialogNavShared>,
    dialog_tracker: DialogNavTracker,
    help_scroll_dir: i32,
    help_scroll_timer: f32,
    slider_stick_dir: i32,
    slider_stick_timer: f32,
    pan_left: bool,
    pan_right: bool,
    pan_up: bool,
    pan_down: bool,
    pan_repeat_accum: f32,
    last_hat: u8,
    mouse_buttons: u32,
    /// `true` => B (`b0`) = Left Click, A (`b1`) = Right Click; `false` => A (`b1`) = Left Click, B (`b0`) = Right Click.
    ok_is_b: bool,
    btn_select: bool,
    btn_start: bool,
    select_combo_used: bool,
    start_combo_used: bool,
    combo_suppressed_mask: u16,
    start_just_pressed: bool,
    manual_snap_requested: bool,
    pending_status_osd: Option<String>,
    /// `0=Pause, 1=Speed1, 2=Speed2, 3=Speed3`
    game_speed: u8,
    /// Last non-paused play speed (`1`, `2`, or `3`) restored when resuming via Start.
    last_play_speed: u8,
    /// `0=Live (F1), 1=Buy (F2), 2=Build (F3)`
    ui_mode: u8,
    /// `false=Floor 1 (next press PageUp), true=Floor 2 (next press PageDown)`
    upper_floor: bool,
    bindings: PadBindings,
    /// Timed deferred key events `(remaining_secs, event)` so tapped keys stay held
    /// across multiple frames (~80 ms) and multi-key sequences (e.g. `F1` -> speed)
    /// are never dropped in the same frame by `GetAsyncKeyState` / `PeekMessageA`.
    pending_keys: Vec<(f32, InputEvent)>,
    pending_auto_osk: bool,
    osk: OskState,
    osk_dpad_mask: u8,
    osk_stick_dx: i32,
    osk_stick_dy: i32,
    osk_nav_dx: i32,
    osk_nav_dy: i32,
    osk_nav_timer: f32,
    pub zoom_1x1: bool,
    pub linear_filter: bool,
    pub show_fps: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DialogStepAction {
    None,
    MoveOnly,
    MoveAndClick { x: i32, y: i32 },
    ScrollAndClick {
        scroll_x: i32,
        scroll_y: i32,
        click_x: i32,
        click_y: i32,
    },
}

#[derive(Debug, Default)]
struct DialogNavTracker {
    active_ptr: u32,
    active_page_key: u64,
    active_btn_idx: usize,
    saved_cursor_pos: Option<(f32, f32)>,
    prev_options_cancel_pos: Option<(i32, i32)>,
    sim_focus_row_y: Option<i32>,
    help_user_interacted: bool,
    help_initial_idx: usize,
}

impl DialogNavTracker {
    fn snap_to_idx(
        &mut self,
        snap: &DialogNavState,
        idx: usize,
        cursor_x: &mut f32,
        cursor_y: &mut f32,
        max_x: f32,
        max_y: f32,
    ) {
        self.active_btn_idx = idx;
        let target = &snap.targets[idx];
        *cursor_x = (target.x as f32).clamp(0.0, max_x);
        *cursor_y = (target.y as f32).clamp(0.0, max_y);
    }

    fn sync_dialog(
        &mut self,
        snap: &DialogNavState,
        restore_cursor: bool,
        cursor_x: &mut f32,
        cursor_y: &mut f32,
        guest_w: f32,
        guest_h: f32,
    ) -> bool {
        let max_x = (guest_w - 1.0).max(0.0);
        let max_y = (guest_h - 1.0).max(0.0);
        let page_key = snap.effective_page_key();
        if snap.modal_ptr != 0 {
            if page_key != self.active_page_key && !snap.targets.is_empty() {
                if self.active_ptr == 0 {
                    self.saved_cursor_pos = if restore_cursor {
                        Some((*cursor_x, *cursor_y))
                    } else {
                        None
                    };
                }
                self.active_ptr = snap.modal_ptr;
                self.active_page_key = page_key;
                self.sim_focus_row_y = None;
                self.help_user_interacted = false;
                let mut init_idx = snap.initial_index();
                if snap.screen_kind == NavScreenKind::OptionsPanel {
                    if let Some(cancel_pos) = snap.find_role(NavTargetRole::Cancel) {
                        self.prev_options_cancel_pos = Some(cancel_pos);
                    } else if let Some((tx, ty)) = self.prev_options_cancel_pos.take() {
                        if let Some((nearest_idx, _)) = snap
                            .targets
                            .iter()
                            .enumerate()
                            .min_by_key(|(_, t)| (t.x - tx).abs() + (t.y - ty).abs())
                        {
                            init_idx = nearest_idx;
                        }
                    }
                } else {
                    self.prev_options_cancel_pos = None;
                }
                self.help_initial_idx = init_idx;
                self.active_btn_idx = init_idx;
                let target = &snap.targets[init_idx];
                *cursor_x = (target.x as f32).clamp(0.0, max_x);
                *cursor_y = (target.y as f32).clamp(0.0, max_y);
                return true;
            } else if snap.modal_ptr == self.active_ptr
                && snap.screen_kind == NavScreenKind::HelpDialog
                && !self.help_user_interacted
                && !snap.targets.is_empty()
            {
                let init_idx = snap.initial_index();
                if init_idx != self.help_initial_idx {
                    self.help_initial_idx = init_idx;
                    self.snap_to_idx(snap, init_idx, cursor_x, cursor_y, max_x, max_y);
                    return true;
                }
            }
        } else if self.active_ptr != 0 {
            self.active_ptr = 0;
            self.active_page_key = 0;
            self.active_btn_idx = 0;
            self.prev_options_cancel_pos = None;
            self.sim_focus_row_y = None;
            self.help_user_interacted = false;
            self.help_initial_idx = 0;
            let saved = self.saved_cursor_pos.take();
            if restore_cursor {
                if let Some((sx, sy)) = saved {
                    *cursor_x = sx.clamp(0.0, max_x);
                    *cursor_y = sy.clamp(0.0, max_y);
                    return true;
                }
            }
        }
        false
    }

    fn step_slider(
        &self,
        snap: &DialogNavState,
        dx: i32,
        cursor_x: f32,
        cursor_y: f32,
    ) -> Option<(i32, i32)> {
        if dx == 0 {
            return None;
        }
        let slider = snap.find_slider_on_row(cursor_x.round() as i32, cursor_y.round() as i32)?;
        let click_x = if slider.max_val > slider.min_val && slider.right_x > slider.left_x {
            let range = (slider.max_val - slider.min_val) as f32;
            let step_val = (range / 10.0).round().max(1.0) as i32;
            let next_val =
                (slider.cur_val + dx.signum() * step_val).clamp(slider.min_val, slider.max_val);
            let ratio = (next_val - slider.min_val) as f32 / range;
            slider.left_x + ((slider.right_x - slider.left_x) as f32 * ratio).round() as i32
        } else {
            let width = (slider.right_x - slider.left_x).max(1);
            let step_px = (width / 10).max(6);
            (slider.x + dx.signum() * step_px).clamp(slider.left_x, slider.right_x)
        };
        Some((click_x.clamp(slider.left_x, slider.right_x), slider.y))
    }

    fn step_dir_action(
        &mut self,
        snap: &DialogNavState,
        dx: i32,
        dy: i32,
        cursor_x: &mut f32,
        cursor_y: &mut f32,
        guest_w: f32,
        guest_h: f32,
    ) -> DialogStepAction {
        if snap.modal_ptr == 0 || snap.targets.is_empty() {
            return DialogStepAction::None;
        }
        let max_x = (guest_w - 1.0).max(0.0);
        let max_y = (guest_h - 1.0).max(0.0);

        if snap.screen_kind == NavScreenKind::HelpDialog {
            if dx != 0 || dy == 0 {
                return DialogStepAction::None;
            }
            let row_indices: Vec<usize> = snap
                .targets
                .iter()
                .enumerate()
                .filter(|(_, t)| t.role == NavTargetRole::ListRow)
                .map(|(i, _)| i)
                .collect();
            if row_indices.is_empty() {
                return DialogStepAction::None;
            }
            let cur_pos = row_indices
                .iter()
                .position(|&idx| idx == self.active_btn_idx)
                .unwrap_or(0);
            if dy < 0 {
                self.help_user_interacted = true;
                if cur_pos > 0 {
                    let next_idx = row_indices[cur_pos - 1];
                    self.snap_to_idx(snap, next_idx, cursor_x, cursor_y, max_x, max_y);
                    let t = &snap.targets[next_idx];
                    return DialogStepAction::MoveAndClick { x: t.x, y: t.y };
                }
                let top_idx = row_indices[0];
                self.snap_to_idx(snap, top_idx, cursor_x, cursor_y, max_x, max_y);
                let t = &snap.targets[top_idx];
                if let Some((sx, sy)) = snap.find_role(NavTargetRole::ScrollUp) {
                    return DialogStepAction::ScrollAndClick {
                        scroll_x: sx,
                        scroll_y: sy,
                        click_x: t.x,
                        click_y: t.y,
                    };
                }
                return DialogStepAction::MoveAndClick { x: t.x, y: t.y };
            } else {
                self.help_user_interacted = true;
                if cur_pos + 1 < row_indices.len() {
                    let next_idx = row_indices[cur_pos + 1];
                    self.snap_to_idx(snap, next_idx, cursor_x, cursor_y, max_x, max_y);
                    let t = &snap.targets[next_idx];
                    return DialogStepAction::MoveAndClick { x: t.x, y: t.y };
                }
                let bot_idx = row_indices[row_indices.len() - 1];
                self.snap_to_idx(snap, bot_idx, cursor_x, cursor_y, max_x, max_y);
                let t = &snap.targets[bot_idx];
                if let Some((sx, sy)) = snap.find_role(NavTargetRole::ScrollDown) {
                    return DialogStepAction::ScrollAndClick {
                        scroll_x: sx,
                        scroll_y: sy,
                        click_x: t.x,
                        click_y: t.y,
                    };
                }
                return DialogStepAction::MoveAndClick { x: t.x, y: t.y };
            }
        }

        let moved = self.step_dir(snap, dx, dy, cursor_x, cursor_y, guest_w, guest_h);
        if moved {
            DialogStepAction::MoveOnly
        } else {
            DialogStepAction::None
        }
    }

    fn step_dir(
        &mut self,
        snap: &DialogNavState,
        dx: i32,
        dy: i32,
        cursor_x: &mut f32,
        cursor_y: &mut f32,
        guest_w: f32,
        guest_h: f32,
    ) -> bool {
        if snap.modal_ptr == 0 || snap.targets.is_empty() {
            return false;
        }
        let max_x = (guest_w - 1.0).max(0.0);
        let max_y = (guest_h - 1.0).max(0.0);

        if snap.screen_kind == NavScreenKind::PopupDialog {
            if dy != 0 || dx == 0 {
                return false;
            }
            let next = if dx < 0 {
                self.active_btn_idx.saturating_sub(1)
            } else {
                (self.active_btn_idx + 1).min(snap.targets.len() - 1)
            };
            self.active_btn_idx = next;
            let target = &snap.targets[next];
            *cursor_x = (target.x as f32).clamp(0.0, max_x);
            *cursor_y = (target.y as f32).clamp(0.0, max_y);
            return true;
        }

        if snap.screen_kind == NavScreenKind::PickFamily {
            if let Some(row_y) = self.sim_focus_row_y {
                if dy == 0 && dx != 0 {
                    let mut row_sims: Vec<(usize, i32)> = snap
                        .targets
                        .iter()
                        .enumerate()
                        .filter(|(_, t)| {
                            t.role == NavTargetRole::SimPortrait && (t.y - row_y).abs() <= 30
                        })
                        .map(|(i, t)| (i, t.x))
                        .collect();
                    if !row_sims.is_empty() {
                        row_sims.sort_by_key(|&(_, x)| x);
                        let cur_pos = row_sims
                            .iter()
                            .position(|&(i, _)| i == self.active_btn_idx)
                            .unwrap_or(0);
                        let next_pos = if dx < 0 {
                            cur_pos.saturating_sub(1)
                        } else {
                            (cur_pos + 1).min(row_sims.len() - 1)
                        };
                        let next_idx = row_sims[next_pos].0;
                        self.active_btn_idx = next_idx;
                        let target = &snap.targets[next_idx];
                        *cursor_x = (target.x as f32).clamp(0.0, max_x);
                        *cursor_y = (target.y as f32).clamp(0.0, max_y);
                        return true;
                    }
                } else if dy != 0 {
                    // Leaving Sim portrait focus on Up/Down steps directly to the adjacent ListRow.
                    self.sim_focus_row_y = None;
                    let mut rows: Vec<(usize, i32)> = snap
                        .targets
                        .iter()
                        .enumerate()
                        .filter(|(_, t)| t.role == NavTargetRole::ListRow)
                        .map(|(i, t)| (i, t.y))
                        .collect();
                    rows.sort_by_key(|&(_, y)| y);
                    if let Some(cur_row_pos) = rows
                        .iter()
                        .enumerate()
                        .min_by_key(|(_, &(_, y))| (y - row_y).abs())
                        .map(|(pos, _)| pos)
                    {
                        let next_pos = if dy < 0 {
                            cur_row_pos.checked_sub(1)
                        } else if cur_row_pos + 1 < rows.len() {
                            Some(cur_row_pos + 1)
                        } else {
                            None
                        };
                        if let Some(np) = next_pos {
                            let next_idx = rows[np].0;
                            self.active_btn_idx = next_idx;
                            let target = &snap.targets[next_idx];
                            *cursor_x = (target.x as f32).clamp(0.0, max_x);
                            *cursor_y = (target.y as f32).clamp(0.0, max_y);
                            return true;
                        }
                    }
                }
            }
        }

        let ox = cursor_x.round() as i32;
        let oy = cursor_y.round() as i32;
        let find_best = |require_cone: bool| -> Option<(f32, usize)> {
            let mut best: Option<(f32, usize)> = None;
            for (idx, target) in snap.targets.iter().enumerate() {
                if target.role == NavTargetRole::SimPortrait {
                    continue;
                }
                let vx = target.x - ox;
                let vy = target.y - oy;
                let primary = vx * dx + vy * dy;
                if primary <= 4 {
                    continue;
                }
                let cross = (vx * dy - vy * dx).abs();
                if require_cone {
                    let max_cross = if dy == 0 {
                        primary / 2
                    } else if snap.screen_kind == NavScreenKind::OptionsPanel {
                        primary * 3
                    } else {
                        primary * 2
                    };
                    if cross > max_cross {
                        continue;
                    }
                }
                let cross_weight = if snap.screen_kind == NavScreenKind::OptionsPanel && dy != 0 {
                    1.2
                } else {
                    2.5
                };
                let score = (primary as f32) + cross_weight * (cross as f32);
                if best.map_or(true, |(best_score, _)| score < best_score) {
                    best = Some((score, idx));
                }
            }
            best
        };
        let best = find_best(true).or_else(|| if dy != 0 { find_best(false) } else { None });
        if let Some((_, next)) = best {
            self.active_btn_idx = next;
            let target = &snap.targets[next];
            *cursor_x = (target.x as f32).clamp(0.0, max_x);
            *cursor_y = (target.y as f32).clamp(0.0, max_y);
            return true;
        }
        false
    }

    fn focus_first_sim_in_clicked_row(
        &mut self,
        snap: &DialogNavState,
        cursor_x: &mut f32,
        cursor_y: &mut f32,
        guest_w: f32,
        guest_h: f32,
    ) -> bool {
        if snap.modal_ptr == 0 || snap.screen_kind != NavScreenKind::PickFamily {
            return false;
        }
        let cx = cursor_x.round() as i32;
        let cy = cursor_y.round() as i32;
        let Some(row_y) = snap
            .targets
            .iter()
            .filter(|t| t.role == NavTargetRole::ListRow)
            .min_by_key(|t| (t.x - cx).abs() + (t.y - cy).abs())
            .filter(|t| (t.x - cx).abs() <= 40 && (t.y - cy).abs() <= 28)
            .map(|t| t.y)
        else {
            return false;
        };

        let mut row_sims: Vec<(usize, i32)> = snap
            .targets
            .iter()
            .enumerate()
            .filter(|(_, t)| t.role == NavTargetRole::SimPortrait && (t.y - row_y).abs() <= 30)
            .map(|(i, t)| (i, t.x))
            .collect();
        if row_sims.is_empty() {
            return false;
        }
        row_sims.sort_by_key(|&(_, x)| x);
        let first_idx = row_sims[0].0;
        self.sim_focus_row_y = Some(row_y);
        self.active_btn_idx = first_idx;
        let max_x = (guest_w - 1.0).max(0.0);
        let max_y = (guest_h - 1.0).max(0.0);
        let target = &snap.targets[first_idx];
        *cursor_x = (target.x as f32).clamp(0.0, max_x);
        *cursor_y = (target.y as f32).clamp(0.0, max_y);
        true
    }

    fn step_list_row(
        &mut self,
        snap: &DialogNavState,
        delta: i32,
        cursor_x: &mut f32,
        cursor_y: &mut f32,
        guest_w: f32,
        guest_h: f32,
    ) -> bool {
        if snap.modal_ptr == 0 || snap.targets.is_empty() {
            return false;
        }
        let rows: Vec<usize> = snap
            .targets
            .iter()
            .enumerate()
            .filter(|(_, t)| t.role == NavTargetRole::ListRow)
            .map(|(i, _)| i)
            .collect();
        if rows.is_empty() {
            return false;
        }
        let cur_pos = rows
            .iter()
            .position(|&i| i == self.active_btn_idx)
            .unwrap_or_else(|| {
                let cy = cursor_y.round() as i32;
                rows.iter()
                    .enumerate()
                    .min_by_key(|&(_, &i)| (snap.targets[i].y - cy).abs())
                    .map(|(p, _)| p)
                    .unwrap_or(0)
            });
        let next_pos = if delta < 0 {
            cur_pos.saturating_sub(1)
        } else {
            (cur_pos + 1).min(rows.len() - 1)
        };
        let next = rows[next_pos];
        self.active_btn_idx = next;
        let max_x = (guest_w - 1.0).max(0.0);
        let max_y = (guest_h - 1.0).max(0.0);
        let target = &snap.targets[next];
        *cursor_x = (target.x as f32).clamp(0.0, max_x);
        *cursor_y = (target.y as f32).clamp(0.0, max_y);
        true
    }

    fn is_on_text_input(&self, snap: &DialogNavState, cursor_x: f32, cursor_y: f32) -> bool {
        if snap.modal_ptr == 0 || snap.targets.is_empty() {
            return false;
        }
        if let Some(t) = snap.targets.get(self.active_btn_idx) {
            if t.role == NavTargetRole::TextInput
                && (cursor_x - t.x as f32).abs() <= 160.0
                && (cursor_y - t.y as f32).abs() <= 40.0
            {
                return true;
            }
        }
        snap.targets.iter().any(|t| {
            t.role == NavTargetRole::TextInput
                && (cursor_x - t.x as f32).abs() <= 160.0
                && (cursor_y - t.y as f32).abs() <= 40.0
        })
    }
}

const CURSOR_TIER_LABELS: [&str; 2] = ["NORMAL", "FAST"];

#[inline]
fn clamp_cursor_presets(presets: [f32; 2]) -> [f32; 2] {
    [
        presets[0].clamp(120.0, 1200.0),
        presets[1].clamp(120.0, 1200.0),
    ]
}

fn resolve_initial_cursor_speed(initial: f32, presets: [f32; 2]) -> (f32, usize) {
    let clamped = initial.clamp(120.0, 1200.0);
    if let Some((idx, _)) = presets
        .iter()
        .enumerate()
        .find(|(_, p)| (*p - clamped).abs() <= 1.0)
    {
        return (presets[idx], idx);
    }
    // Custom initial speed: keep it active and toggle to FAST (1) on first L3 press.
    (clamped, 0)
}

#[inline]
fn next_cursor_speed_tier(tier: usize, presets: [f32; 2]) -> (usize, f32, &'static str) {
    let next = (tier + 1) % 2;
    (next, presets[next], CURSOR_TIER_LABELS[next])
}

/// Resolve whether `B` (`b0`) or `A` (`b1`) acts as OK / Left Mouse Click.
///
/// Priority (when `mode == "auto"`):
/// 1. playOS `playfe`: `/home/ark/.config/playfe/playfe.cfg`
///    - `swap_ab=true`  => A (`b1`) = OK / Left Click
///    - `swap_ab=false` or unset => B (`b0`) = OK / Left Click
/// 2. ArkOS / EmulationStation: `/var/cache/Switch_AB` or `es_settings.cfg` (`InvertButtons`)
///    - active => B (`b0`) = OK / Left Click; normal => A (`b1`) = OK / Left Click
/// 3. Fallback: B (`b0`) = OK / Left Click.
fn resolve_ok_is_b(mode: &str) -> (bool, &'static str) {
    let m = mode.trim().to_ascii_lowercase();
    match m.as_str() {
        "a" | "true" | "1" => return (false, "override=a"),
        "b" | "false" | "0" => return (true, "override=b"),
        _ => {}
    }

    // Priority 1: playOS playfe.cfg
    let home = std::env::var("HOME").unwrap_or_else(|_| "/home/ark".to_owned());
    let playfe_candidates = [
        "/home/ark/.config/playfe/playfe.cfg".to_owned(),
        format!("{home}/.config/playfe/playfe.cfg"),
    ];
    for path in &playfe_candidates {
        if let Ok(content) = std::fs::read_to_string(path) {
            for line in content.lines() {
                let trimmed = line.trim();
                if trimmed.is_empty() || trimmed.starts_with('#') {
                    continue;
                }
                if let Some((k, v)) = trimmed.split_once('=') {
                    if k.trim().eq_ignore_ascii_case("swap_ab") {
                        let val = v.trim().trim_matches('"').to_ascii_lowercase();
                        return if val == "true" || val == "1" {
                            (false, "playfe.cfg swap_ab=true")
                        } else {
                            (true, "playfe.cfg swap_ab=false")
                        };
                    }
                }
            }
            return (true, "playfe.cfg swap_ab=unset");
        }
    }

    // Priority 2: ArkOS / EmulationStation
    if std::path::Path::new("/var/cache/Switch_AB").exists() {
        return (true, "/var/cache/Switch_AB");
    }
    let es_candidates = [
        "/home/ark/.emulationstation/es_settings.cfg".to_owned(),
        format!("{home}/.emulationstation/es_settings.cfg"),
    ];
    for path in &es_candidates {
        if let Ok(content) = std::fs::read_to_string(path) {
            for line in content.lines() {
                if line.contains("InvertButtons") {
                    if line.to_ascii_lowercase().contains("value=\"true\"") {
                        return (true, "es_settings.cfg InvertButtons=true");
                    } else {
                        return (false, "es_settings.cfg InvertButtons=false");
                    }
                }
            }
            return (false, "es_settings.cfg default");
        }
    }

    // Fallback: B (b0) = OK / Left Click
    (true, "fallback")
}

impl SdlInputState {
    pub fn new(
        sdl: Arc<SdlLib>,
        linear_filter: bool,
        cursor_speed: f32,
        cursor_presets: [f32; 2],
        slow_mouse_speed: f32,
        sims_cfg_path: Option<&std::path::Path>,
        show_fps: bool,
        initial_thai_osk: bool,
        thai_font: Option<Arc<ThaiTextRenderer>>,
        swap_ab_mode: &str,
        controls_cfg: Option<&std::path::Path>,
        smooth_pan: Arc<SmoothPanState>,
        pan_invert: bool,
        dialog_nav: Arc<DialogNavShared>,
    ) -> Self {
        let bindings = PadBindings::load(controls_cfg);
        let (ok_is_b, ab_src) = resolve_ok_is_b(swap_ab_mode);
        println!(
            "[input] A/B mapping: {} ({ab_src})",
            if ok_is_b {
                "B(b0)=LeftClick, A(b1)=RightClick"
            } else {
                "A(b1)=LeftClick, B(b0)=RightClick"
            }
        );
        let mut joystick = std::ptr::null_mut();
        unsafe {
            let count = (sdl.num_joysticks)();
            if count > 0 {
                joystick = (sdl.joystick_open)(0);
                if !joystick.is_null() {
                    let name_ptr = (sdl.joystick_name)(joystick);
                    let name = if name_ptr.is_null() {
                        "unknown"
                    } else {
                        std::ffi::CStr::from_ptr(name_ptr)
                            .to_str()
                            .unwrap_or("unknown")
                    };
                    println!("[input] opened joystick 0: {name}");
                }
            }
        }
        let cursor_speeds = clamp_cursor_presets(cursor_presets);
        let (active_cursor_speed, cursor_speed_tier) =
            resolve_initial_cursor_speed(cursor_speed, cursor_speeds);
        Self {
            sdl,
            joystick,
            guest_w: 800.0,
            guest_h: 600.0,
            cursor_x: 400.0,
            cursor_y: 300.0,
            cursor_speed: active_cursor_speed,
            cursor_speeds,
            cursor_speed_tier,
            slow_mouse_speed: slow_mouse_speed.clamp(60.0, 1200.0),
            slow_mouse_held: false,
            sims_cfg_path: sims_cfg_path.map(std::path::Path::to_path_buf),
            stick_lx: 0.0,
            stick_ly: 0.0,
            stick_rx: 0.0,
            stick_ry: 0.0,
            pan_invert,
            smooth_pan,
            dialog_nav,
            dialog_tracker: DialogNavTracker::default(),
            help_scroll_dir: 0,
            help_scroll_timer: 0.0,
            slider_stick_dir: 0,
            slider_stick_timer: 0.0,
            pan_left: false,
            pan_right: false,
            pan_up: false,
            pan_down: false,
            pan_repeat_accum: 0.0,
            last_hat: 0,
            mouse_buttons: 0,
            ok_is_b,
            btn_select: false,
            btn_start: false,
            select_combo_used: false,
            start_combo_used: false,
            combo_suppressed_mask: 0,
            start_just_pressed: false,
            manual_snap_requested: false,
            pending_status_osd: None,
            game_speed: 1,
            last_play_speed: 1,
            ui_mode: 0,
            upper_floor: false,
            bindings,
            pending_keys: Vec::with_capacity(8),
            pending_auto_osk: false,
            osk: OskState::new(initial_thai_osk, thai_font),
            osk_dpad_mask: 0,
            osk_stick_dx: 0,
            osk_stick_dy: 0,
            osk_nav_dx: 0,
            osk_nav_dy: 0,
            osk_nav_timer: 0.0,
            zoom_1x1: false,
            linear_filter,
            show_fps,
        }
    }

    fn set_pan_key(queue: &InputQueue, state: &mut bool, active: bool, vk: u32) {
        if *state != active {
            *state = active;
            queue.push(InputEvent::Key {
                vk,
                down: active,
                repeat: false,
            });
        }
    }

    /// Schedule a key tap with explicit press delay and hold duration so the game's
    /// `PeekMessageA` and `GetAsyncKeyState` always observe the press across frames.
    fn schedule_tap(&mut self, vk: u32, delay_secs: f32, hold_secs: f32, queue: &InputQueue) {
        let down_ev = InputEvent::Key {
            vk,
            down: true,
            repeat: false,
        };
        let up_ev = InputEvent::Key {
            vk,
            down: false,
            repeat: false,
        };
        if delay_secs <= 0.0 {
            queue.push(down_ev);
        } else {
            self.pending_keys.push((delay_secs, down_ev));
        }
        self.pending_keys.push((delay_secs + hold_secs, up_ev));
    }

    /// Emit a timed Win32 virtual key tap from the On-Screen Keyboard.
    /// When `with_shift` is true, holds `VK_SHIFT` before `vk` down and releases it after `vk` up
    /// so `TranslateMessage` reliably observes the shifted state.
    fn schedule_osk_tap(&mut self, vk: u32, with_shift: bool, queue: &InputQueue) {
        if with_shift {
            queue.push(InputEvent::Key {
                vk: VK_SHIFT,
                down: true,
                repeat: false,
            });
            self.schedule_tap(vk, 0.015, 0.08, queue);
            self.pending_keys.push((
                0.115,
                InputEvent::Key {
                    vk: VK_SHIFT,
                    down: false,
                    repeat: false,
                },
            ));
        } else {
            self.schedule_tap(vk, 0.0, 0.08, queue);
        }
    }

    /// Trigger a synthetic left mouse click at `(x, y)` without permanently displacing the virtual cursor.
    fn trigger_synthetic_click(&mut self, x: i32, y: i32, queue: &InputQueue) {
        let max_x = (self.guest_w as i32 - 1).max(0);
        let max_y = (self.guest_h as i32 - 1).max(0);
        let cx = x.clamp(0, max_x);
        let cy = y.clamp(0, max_y);
        queue.push(InputEvent::Mouse {
            x: cx,
            y: cy,
            buttons: 0,
        });
        queue.push(InputEvent::Mouse {
            x: cx,
            y: cy,
            buttons: 1,
        });
        self.pending_keys.push((
            0.05,
            InputEvent::Mouse {
                x: cx,
                y: cy,
                buttons: 0,
            },
        ));
        self.pending_keys.push((
            0.06,
            InputEvent::Mouse {
                x: self.cursor_x as i32,
                y: self.cursor_y as i32,
                buttons: self.mouse_buttons,
            },
        ));
    }

    /// Schedule a synthetic left click at `(x, y)` after `delay_secs`.
    fn schedule_delayed_click(&mut self, x: i32, y: i32, delay_secs: f32) {
        let max_x = (self.guest_w as i32 - 1).max(0);
        let max_y = (self.guest_h as i32 - 1).max(0);
        let cx = x.clamp(0, max_x);
        let cy = y.clamp(0, max_y);
        self.pending_keys.push((
            delay_secs,
            InputEvent::Mouse {
                x: cx,
                y: cy,
                buttons: 0,
            },
        ));
        self.pending_keys.push((
            delay_secs + 0.01,
            InputEvent::Mouse {
                x: cx,
                y: cy,
                buttons: 1,
            },
        ));
        self.pending_keys.push((
            delay_secs + 0.06,
            InputEvent::Mouse {
                x: cx,
                y: cy,
                buttons: 0,
            },
        ));
        self.pending_keys.push((
            delay_secs + 0.07,
            InputEvent::Mouse {
                x: self.cursor_x as i32,
                y: self.cursor_y as i32,
                buttons: self.mouse_buttons,
            },
        ));
    }

    /// Auto-repeat stick deflection along a single axis (deadzone `0.35`, initial fire + `0.15s` repeat).
    fn step_repeat_stick(
        axis: f32,
        dt_secs: f32,
        prev_dir: &mut i32,
        timer: &mut f32,
    ) -> Option<i32> {
        let dir = if axis < -0.35 {
            -1
        } else if axis > 0.35 {
            1
        } else {
            0
        };
        if dir == 0 {
            *prev_dir = 0;
            *timer = 0.0;
            return None;
        }
        if dir != *prev_dir {
            *prev_dir = dir;
            *timer = 0.25;
            return Some(dir);
        }
        *timer -= dt_secs;
        if *timer <= 0.0 {
            *timer = 0.14;
            return Some(dir);
        }
        None
    }

    /// Dispatch a D-Pad directional step for `dialog_nav` and return `true` if `mouse_dirty`
    /// should be set (synthetic-click actions restore the cursor after their click completes).
    fn dispatch_dialog_dpad(
        &mut self,
        dialog_snap: &DialogNavState,
        dx: i32,
        dy: i32,
        queue: &InputQueue,
    ) -> bool {
        match self.dialog_tracker.step_dir_action(
            dialog_snap,
            dx,
            dy,
            &mut self.cursor_x,
            &mut self.cursor_y,
            self.guest_w,
            self.guest_h,
        ) {
            DialogStepAction::None => false,
            DialogStepAction::MoveOnly => true,
            DialogStepAction::MoveAndClick { x, y } => {
                self.trigger_synthetic_click(x, y, queue);
                false
            }
            DialogStepAction::ScrollAndClick {
                scroll_x,
                scroll_y,
                click_x,
                click_y,
            } => {
                self.trigger_synthetic_click(scroll_x, scroll_y, queue);
                self.schedule_delayed_click(click_x, click_y, 0.07);
                false
            }
        }
    }

    /// Toggle On-Screen Keyboard visibility, releasing any held game mouse/pan state on open.
    fn toggle_osk(&mut self, queue: &InputQueue) {
        let opened = self.osk.toggle_visible();
        self.pending_auto_osk = false;
        self.osk_dpad_mask = 0;
        self.osk_stick_dx = 0;
        self.osk_stick_dy = 0;
        self.osk_nav_dx = 0;
        self.osk_nav_dy = 0;
        self.osk_nav_timer = 0.0;
        if opened {
            if self.mouse_buttons != 0 {
                self.mouse_buttons = 0;
                queue.push(InputEvent::Mouse {
                    x: self.cursor_x as i32,
                    y: self.cursor_y as i32,
                    buttons: 0,
                });
            }
            Self::set_pan_key(queue, &mut self.pan_left, false, VK_LEFT);
            Self::set_pan_key(queue, &mut self.pan_right, false, VK_RIGHT);
            Self::set_pan_key(queue, &mut self.pan_up, false, VK_UP);
            Self::set_pan_key(queue, &mut self.pan_down, false, VK_DOWN);
            self.pan_repeat_accum = 0.0;
            let _ = self.smooth_pan.update_stick(0.0, 0.0, 0.0);
        }
    }

    fn update_osk_nav_direction(&mut self) {
        let dpad_dx = i32::from((self.osk_dpad_mask & HAT_RIGHT) != 0)
            - i32::from((self.osk_dpad_mask & HAT_LEFT) != 0);
        let dpad_dy = i32::from((self.osk_dpad_mask & HAT_DOWN) != 0)
            - i32::from((self.osk_dpad_mask & HAT_UP) != 0);
        let dx = if dpad_dx != 0 {
            dpad_dx
        } else {
            self.osk_stick_dx
        };
        let dy = if dpad_dy != 0 {
            dpad_dy
        } else {
            self.osk_stick_dy
        };
        if dx != self.osk_nav_dx || dy != self.osk_nav_dy {
            let step_dx = if dx != self.osk_nav_dx { dx } else { 0 };
            let step_dy = if dy != self.osk_nav_dy { dy } else { 0 };
            self.osk_nav_dx = dx;
            self.osk_nav_dy = dy;
            if step_dx != 0 || step_dy != 0 {
                self.osk.move_cursor(step_dx, step_dy);
                self.osk_nav_timer = 0.30; // initial hold repeat delay
            } else {
                self.osk_nav_timer = 0.0;
            }
        }
    }

    fn is_osk_bound_button(&self, btn: u8) -> bool {
        let act = match btn {
            2 => self.bindings.x,
            3 => self.bindings.y,
            4 => self.bindings.l1,
            5 => self.bindings.r1,
            6 => self.bindings.l2,
            7 => self.bindings.r2,
            12 => self.bindings.select,
            13 => self.bindings.start,
            14 => self.bindings.l3,
            15 => self.bindings.r3,
            _ => return false,
        };
        act == PadAction::OnScreenKeyboard
    }

    fn handle_osk_button(&mut self, btn: u8, down: bool, queue: &InputQueue) {
        // Track R36H D-Pad button holds (b8=Up, b9=Down, b10=Left, b11=Right)
        let dpad_bit = match btn {
            8 => HAT_UP,
            9 => HAT_DOWN,
            10 => HAT_LEFT,
            11 => HAT_RIGHT,
            _ => 0,
        };
        if dpad_bit != 0 {
            if down {
                self.osk_dpad_mask |= dpad_bit;
            } else {
                self.osk_dpad_mask &= !dpad_bit;
            }
            self.update_osk_nav_direction();
            return;
        }

        if !down {
            return;
        }

        // Pressing R3 or whichever button is bound to OnScreenKeyboard closes the OSK.
        if btn == 15 || self.is_osk_bound_button(btn) {
            self.toggle_osk(queue);
            return;
        }

        let ok_btn = if self.ok_is_b { 0 } else { 1 };
        let back_btn = if self.ok_is_b { 1 } else { 0 };

        if btn == ok_btn {
            match self.osk.press_selected() {
                OskPressAction::Tap { vk, with_shift } => {
                    self.schedule_osk_tap(vk, with_shift, queue);
                }
                OskPressAction::Char { ch } => {
                    queue.push(InputEvent::Char { ch });
                }
                OskPressAction::TapAndClose { vk } => {
                    self.schedule_osk_tap(vk, false, queue);
                }
                OskPressAction::None => {}
            }
        } else if btn == back_btn {
            self.toggle_osk(queue);
        } else if btn == 2 {
            // X (North/Top): Toggle Shift
            self.osk.toggle_shift();
        } else if btn == 3 {
            // Y (West/Left): Backspace
            self.schedule_osk_tap(VK_BACK, false, queue);
        } else if btn == 4 || btn == 5 {
            // L1 / R1: Swap OSK dock position (Bottom <-> Top)
            self.osk.toggle_dock_position();
        }
    }

    fn emit_game_speed(&mut self, delay_secs: f32, queue: &InputQueue) {
        let vk = match self.game_speed {
            0 => VK_P,
            1 => VK_1,
            2 => VK_2,
            _ => VK_3,
        };
        self.schedule_tap(vk, delay_secs, 0.08, queue);
    }

    /// Execute a remappable `PadAction` (for both press/release hold actions and tap actions).
    fn trigger_action(&mut self, action: PadAction, down: bool, is_tap: bool, queue: &InputQueue) {
        match action {
            PadAction::None => {}
            PadAction::RotateLeft => {
                if is_tap {
                    self.schedule_tap(VK_OEM_COMMA, 0.0, 0.08, queue);
                } else {
                    queue.push(InputEvent::Key {
                        vk: VK_OEM_COMMA,
                        down,
                        repeat: false,
                    });
                }
            }
            PadAction::RotateRight => {
                if is_tap {
                    self.schedule_tap(VK_OEM_PERIOD, 0.0, 0.08, queue);
                } else {
                    queue.push(InputEvent::Key {
                        vk: VK_OEM_PERIOD,
                        down,
                        repeat: false,
                    });
                }
            }
            PadAction::ZoomIn => {
                if is_tap {
                    self.schedule_tap(VK_OEM_PLUS, 0.0, 0.08, queue);
                } else {
                    queue.push(InputEvent::Key {
                        vk: VK_OEM_PLUS,
                        down,
                        repeat: false,
                    });
                }
            }
            PadAction::ZoomOut => {
                if is_tap {
                    self.schedule_tap(VK_OEM_MINUS, 0.0, 0.08, queue);
                } else {
                    queue.push(InputEvent::Key {
                        vk: VK_OEM_MINUS,
                        down,
                        repeat: false,
                    });
                }
            }
            PadAction::WallDown => {
                if is_tap {
                    self.schedule_tap(VK_END, 0.0, 0.08, queue);
                } else {
                    queue.push(InputEvent::Key {
                        vk: VK_END,
                        down,
                        repeat: false,
                    });
                }
            }
            PadAction::SlowMouse => {
                let held = down && !is_tap;
                if self.slow_mouse_held != held {
                    self.slow_mouse_held = held;
                    self.pending_status_osd = Some(if held {
                        "CURSOR SLOW".to_string()
                    } else {
                        String::new()
                    });
                }
            }
            PadAction::WallUp => {
                if is_tap {
                    self.schedule_tap(VK_HOME, 0.0, 0.08, queue);
                } else {
                    queue.push(InputEvent::Key {
                        vk: VK_HOME,
                        down,
                        repeat: false,
                    });
                }
            }
            _ => {
                if !down && !is_tap {
                    return;
                }
                match action {
                    PadAction::CursorSpeedCycle => {
                        self.cycle_cursor_speed();
                    }
                    PadAction::SpeedDown => {
                        self.game_speed = next_game_speed_down(self.game_speed);
                        self.last_play_speed = self.game_speed;
                        self.emit_game_speed(0.0, queue);
                    }
                    PadAction::SpeedUp => {
                        self.game_speed = next_game_speed_up(self.game_speed);
                        self.last_play_speed = self.game_speed;
                        self.emit_game_speed(0.0, queue);
                    }
                    PadAction::FloorToggle => {
                        self.upper_floor = !self.upper_floor;
                        let vk = if self.upper_floor { VK_PRIOR } else { VK_NEXT };
                        self.schedule_tap(vk, 0.0, 0.08, queue);
                    }
                    PadAction::Zoom1x1 => {
                        self.zoom_1x1 = !self.zoom_1x1;
                    }
                    PadAction::OnScreenKeyboard => {
                        self.toggle_osk(queue);
                    }
                    PadAction::SwitchSim => {
                        self.schedule_tap(VK_SPACE, 0.0, 0.08, queue);
                    }
                    PadAction::PlayPause => {
                        if self.ui_mode != 0 {
                            self.ui_mode = 0;
                            self.schedule_tap(VK_F1, 0.0, 0.08, queue);
                            self.game_speed = self.last_play_speed.clamp(1, 3);
                            // Wait 140 ms so the game finishes switching to Live Mode
                            // before applying the speed hotkey.
                            self.emit_game_speed(0.14, queue);
                        } else if self.game_speed == 0 {
                            // Always send F1 first so clicking into F4/F5/Buy/Build
                            // via mouse still returns cleanly to Live Mode before resuming.
                            self.schedule_tap(VK_F1, 0.0, 0.08, queue);
                            self.game_speed = self.last_play_speed.clamp(1, 3);
                            self.emit_game_speed(0.14, queue);
                        } else {
                            // Send F1 first so pressing Start from mouse-opened F4/F5
                            // exits back to Live Mode instead of being ignored.
                            self.schedule_tap(VK_F1, 0.0, 0.08, queue);
                            self.last_play_speed = self.game_speed;
                            self.game_speed = 0;
                            self.schedule_tap(VK_P, 0.14, 0.08, queue);
                        }
                    }
                    PadAction::Escape => {
                        self.schedule_tap(VK_ESCAPE, 0.0, 0.08, queue);
                    }
                    _ => {}
                }
            }
        }
    }

    /// Consume a pending manual snapshot hotkey request (`Select + L2`).
    pub fn take_manual_snap_request(&mut self) -> bool {
        std::mem::take(&mut self.manual_snap_requested)
    }

    /// Consume a pending top-left status OSD message triggered by an input hotkey.
    pub fn take_status_osd(&mut self) -> Option<String> {
        self.pending_status_osd.take()
    }

    fn cycle_cursor_speed(&mut self) {
        let (tier, speed, label) =
            next_cursor_speed_tier(self.cursor_speed_tier, self.cursor_speeds);
        self.cursor_speed_tier = tier;
        self.cursor_speed = speed;
        self.pending_status_osd = Some(format!("CURSOR {label}"));
        if let Some(ref cfg_path) = self.sims_cfg_path {
            if let Err(e) = persist_cursor_speed_in_cfg(cfg_path, speed) {
                eprintln!("[input] failed to persist SIMS_CURSOR_SPEED: {e}");
            }
        }
    }

    /// Handle a button (`btn < 16`) that has a `Select + btn` hotkey combo, suppressing
    /// its normal press/release action while the combo is active.
    fn handle_select_combo_btn(
        &mut self,
        btn: u8,
        down: bool,
        fallback_action: PadAction,
        queue: &InputQueue,
        on_combo: impl FnOnce(&mut Self),
    ) {
        let bit = 1u16 << btn;
        if down && self.btn_select {
            self.select_combo_used = true;
            self.combo_suppressed_mask |= bit;
            on_combo(self);
        } else if !down && (self.combo_suppressed_mask & bit) != 0 {
            self.combo_suppressed_mask &= !bit;
        } else if !self.btn_select {
            self.trigger_action(fallback_action, down, false, queue);
        }
    }

    /// Drain SDL2 events while a warm-start snapshot is being written:
    /// - Blocks all game mouse/key/hotkey events so accidental presses cannot fire on resume.
    /// - Keeps `Select + Start` clean quit responsive and updates button/stick release state
    ///   so releasing `Select + L2` never triggers `Select`'s release action afterwards.
    pub fn poll_while_saving(&mut self) -> bool {
        let mut ev = SDL_Event::default();
        let mut quit = false;
        unsafe {
            while (self.sdl.poll_event)(&mut ev) != 0 {
                match ev.event_type() {
                    SDL_QUIT => quit = true,
                    SDL_JOYAXISMOTION => {
                        let (axis, val) = ev.joy_axis();
                        let norm = (val as f32) / 32767.0;
                        match axis {
                            0 => self.stick_lx = norm,
                            1 => self.stick_ly = norm,
                            2 => self.stick_rx = norm,
                            3 => self.stick_ry = norm,
                            _ => {}
                        }
                    }
                    SDL_JOYBUTTONDOWN | SDL_JOYBUTTONUP => {
                        let down = ev.event_type() == SDL_JOYBUTTONDOWN;
                        match ev.joy_button() {
                            12 => {
                                if down {
                                    self.btn_select = true;
                                    self.select_combo_used = true;
                                    if self.btn_start {
                                        self.start_combo_used = true;
                                        quit = true;
                                    }
                                } else {
                                    self.btn_select = false;
                                    self.select_combo_used = false;
                                }
                            }
                            13 => {
                                if down {
                                    self.btn_start = true;
                                    self.start_combo_used = true;
                                    if self.btn_select {
                                        self.select_combo_used = true;
                                        quit = true;
                                    }
                                } else {
                                    self.btn_start = false;
                                    self.start_combo_used = false;
                                }
                            }
                            _ => {}
                        }
                    }
                    _ => {}
                }
            }
        }
        // Ensure no held mouse buttons or queued pan keys leak once snapshot finishes.
        self.mouse_buttons = 0;
        quit
    }

    /// Poll SDL2 events, update virtual mouse cursor, push `InputEvent`s, and return
    /// `true` if the user requested a clean quit.
    pub fn poll(
        &mut self,
        queue: &InputQueue,
        win_w: i32,
        win_h: i32,
        dt_secs: f32,
    ) -> bool {
        let mut ev = SDL_Event::default();
        let mut quit = false;
        let mut mouse_dirty = false;
        let dialog_snap = self.dialog_nav.snapshot();
        if self.dialog_nav.is_enabled()
            && self.dialog_tracker.sync_dialog(
                &dialog_snap,
                self.dialog_nav.restore_cursor(),
                &mut self.cursor_x,
                &mut self.cursor_y,
                self.guest_w,
                self.guest_h,
            )
        {
            mouse_dirty = true;
        }

        unsafe {
            while (self.sdl.poll_event)(&mut ev) != 0 {
                match ev.event_type() {
                    SDL_QUIT => {
                        quit = true;
                    }
                    SDL_KEYDOWN | SDL_KEYUP => {
                        let down = ev.event_type() == SDL_KEYDOWN;
                        let repeat = ev.key_repeat() != 0;
                        let sym = ev.key_sym();
                        if down && sym == 13 /* Return / Enter */ && !repeat {
                            self.start_just_pressed = true;
                        }
                        if down && sym == 0x4000_0045 /* F12 */ {
                            self.linear_filter = !self.linear_filter;
                        }
                        if let Some(vk) = sdl_sym_to_vk(sym) {
                            queue.push(InputEvent::Key { vk, down, repeat });
                        }
                    }
                    SDL_MOUSEMOTION => {
                        let (mx, my, _) = ev.mouse_motion();
                        let max_x = (self.guest_w - 1.0).max(0.0);
                        let max_y = (self.guest_h - 1.0).max(0.0);
                        self.cursor_x =
                            ((mx as f32) * self.guest_w / (win_w as f32)).clamp(0.0, max_x);
                        self.cursor_y =
                            ((my as f32) * self.guest_h / (win_h as f32)).clamp(0.0, max_y);
                        mouse_dirty = true;
                    }
                    SDL_MOUSEBUTTONDOWN | SDL_MOUSEBUTTONUP => {
                        let down = ev.event_type() == SDL_MOUSEBUTTONDOWN;
                        let (btn, mx, my) = ev.mouse_button();
                        let max_x = (self.guest_w - 1.0).max(0.0);
                        let max_y = (self.guest_h - 1.0).max(0.0);
                        self.cursor_x =
                            ((mx as f32) * self.guest_w / (win_w as f32)).clamp(0.0, max_x);
                        self.cursor_y =
                            ((my as f32) * self.guest_h / (win_h as f32)).clamp(0.0, max_y);
                        let bit = match btn {
                            1 => 1, // Left
                            3 => 2, // Right
                            2 => 4, // Middle
                            _ => 0,
                        };
                        if down {
                            self.mouse_buttons |= bit;
                        } else {
                            self.mouse_buttons &= !bit;
                        }
                        mouse_dirty = true;
                    }
                    SDL_JOYAXISMOTION => {
                        let (axis, val) = ev.joy_axis();
                        let norm = (val as f32) / 32767.0;
                        match axis {
                            0 => {
                                self.stick_lx = norm;
                                if self.osk.is_visible() {
                                    self.osk_stick_dx = if norm < -0.50 {
                                        -1
                                    } else if norm > 0.50 {
                                        1
                                    } else {
                                        0
                                    };
                                    self.update_osk_nav_direction();
                                }
                            }
                            1 => {
                                self.stick_ly = norm;
                                if self.osk.is_visible() {
                                    self.osk_stick_dy = if norm < -0.50 {
                                        -1
                                    } else if norm > 0.50 {
                                        1
                                    } else {
                                        0
                                    };
                                    self.update_osk_nav_direction();
                                }
                            }
                            2 => self.stick_rx = norm,
                            3 => self.stick_ry = norm,
                            _ => {}
                        }
                    }
                    SDL_JOYHATMOTION => {
                        let (hat, val) = ev.joy_hat();
                        if hat == 0 {
                            if self.osk.is_visible() {
                                self.osk_dpad_mask = val;
                                self.update_osk_nav_direction();
                            } else {
                                let prev = self.last_hat;
                                self.last_hat = val;
                                let dialog_dpad_active = self.dialog_nav.is_enabled()
                                    && dialog_snap.modal_ptr != 0
                                    && !dialog_snap.targets.is_empty();
                                for (bit, vk, dx, dy) in [
                                    (HAT_UP, VK_OEM_PLUS, 0, -1),
                                    (HAT_DOWN, VK_OEM_MINUS, 0, 1),
                                    (HAT_LEFT, VK_OEM_COMMA, -1, 0),
                                    (HAT_RIGHT, VK_OEM_PERIOD, 1, 0),
                                ] {
                                    let was = (prev & bit) != 0;
                                    let now = (val & bit) != 0;
                                    if dialog_dpad_active {
                                        if !was && now
                                            && self.dispatch_dialog_dpad(&dialog_snap, dx, dy, queue)
                                        {
                                            mouse_dirty = true;
                                        }
                                        continue;
                                    }
                                    if was != now {
                                        queue.push(InputEvent::Key {
                                            vk,
                                            down: now,
                                            repeat: false,
                                        });
                                    }
                                }
                            }
                        }
                    }
                    SDL_JOYBUTTONDOWN | SDL_JOYBUTTONUP => {
                        let down = ev.event_type() == SDL_JOYBUTTONDOWN;
                        let btn = ev.joy_button();
                        if self.osk.is_visible() {
                            match btn {
                                12 => {
                                    // Keep Select+Start clean quit active; single Select toggles TH/EN.
                                    if down {
                                        self.btn_select = true;
                                        if self.btn_start {
                                            self.select_combo_used = true;
                                            self.start_combo_used = true;
                                            quit = true;
                                        }
                                    } else {
                                        self.btn_select = false;
                                        if !self.select_combo_used {
                                            self.osk.toggle_language();
                                        }
                                        self.select_combo_used = false;
                                    }
                                }
                                13 => {
                                    // Start: Select+Start quits; otherwise sends Enter and closes OSK.
                                    if down {
                                        self.btn_start = true;
                                        if self.btn_select {
                                            self.select_combo_used = true;
                                            self.start_combo_used = true;
                                            quit = true;
                                        }
                                    } else {
                                        self.btn_start = false;
                                        if !self.start_combo_used {
                                            self.schedule_osk_tap(VK_RETURN, false, queue);
                                            self.toggle_osk(queue);
                                        }
                                        self.start_combo_used = false;
                                    }
                                }
                                _ => self.handle_osk_button(btn, down, queue),
                            }
                        } else {
                            let creation_active = self.dialog_nav.is_enabled()
                                && dialog_snap.screen_kind.is_creation_screen();
                            let cancel_role_active = creation_active
                                || (self.dialog_nav.is_enabled()
                                    && matches!(
                                        dialog_snap.screen_kind,
                                        NavScreenKind::HelpDialog | NavScreenKind::OptionsPanel
                                    ));
                            let ok_btn = if self.ok_is_b { 0 } else { 1 };
                            match btn {
                                // GO-Super Gamepad: b0=B, b1=A (Left/Right Click follows OS OK/Cancel setting)
                                0 | 1 => {
                                    if btn == ok_btn {
                                        if down {
                                            self.mouse_buttons |= 1;
                                            mouse_dirty = true;
                                            if self.dialog_nav.is_enabled()
                                                && self.dialog_tracker.is_on_text_input(
                                                    &dialog_snap,
                                                    self.cursor_x,
                                                    self.cursor_y,
                                                )
                                            {
                                                self.pending_auto_osk = true;
                                            }
                                        } else {
                                            self.mouse_buttons &= !1;
                                            mouse_dirty = true;
                                            if std::mem::take(&mut self.pending_auto_osk) {
                                                queue.push(InputEvent::Mouse {
                                                    x: self.cursor_x as i32,
                                                    y: self.cursor_y as i32,
                                                    buttons: self.mouse_buttons,
                                                });
                                                mouse_dirty = false;
                                                self.toggle_osk(queue);
                                            } else if self.dialog_nav.is_enabled()
                                                && self.dialog_tracker.focus_first_sim_in_clicked_row(
                                                    &dialog_snap,
                                                    &mut self.cursor_x,
                                                    &mut self.cursor_y,
                                                    self.guest_w,
                                                    self.guest_h,
                                                )
                                            {
                                                queue.push(InputEvent::Mouse {
                                                    x: self.cursor_x as i32,
                                                    y: self.cursor_y as i32,
                                                    buttons: self.mouse_buttons,
                                                });
                                                mouse_dirty = false;
                                            }
                                        }
                                    } else if cancel_role_active {
                                        if down && (self.mouse_buttons & 1) == 0 {
                                            if let Some((cx, cy)) =
                                                dialog_snap.find_role(NavTargetRole::Cancel)
                                            {
                                                self.trigger_synthetic_click(cx, cy, queue);
                                            } else if dialog_snap.screen_kind
                                                == NavScreenKind::OptionsPanel
                                            {
                                                self.ui_mode = 0;
                                                self.schedule_tap(VK_F1, 0.0, 0.08, queue);
                                            }
                                        }
                                    } else {
                                        if down {
                                            self.mouse_buttons |= 2;
                                        } else {
                                            self.mouse_buttons &= !2;
                                        }
                                        mouse_dirty = true;
                                    }
                                }
                                2 => self.handle_select_combo_btn(
                                    2,
                                    down,
                                    self.bindings.x,
                                    queue,
                                    |s| {
                                        if dialog_snap.screen_kind != NavScreenKind::OptionsPanel {
                                            s.ui_mode = 4;
                                            s.schedule_tap(VK_F5, 0.0, 0.08, queue);
                                        }
                                    },
                                ),
                                3 => self.handle_select_combo_btn(
                                    3,
                                    down,
                                    self.bindings.y,
                                    queue,
                                    |s| {
                                        s.zoom_1x1 = !s.zoom_1x1;
                                        s.pending_status_osd = Some(
                                            if s.zoom_1x1 { "ZOOM 1:1" } else { "ZOOM FIT" }
                                                .to_string(),
                                        );
                                    },
                                ),
                                4 | 5 => {
                                    if creation_active {
                                        if down {
                                            if dialog_snap.screen_kind
                                                == NavScreenKind::DesignCharacter
                                            {
                                                let role = if btn == 4 {
                                                    NavTargetRole::HeadPrev
                                                } else {
                                                    NavTargetRole::HeadNext
                                                };
                                                if let Some((hx, hy)) = dialog_snap.find_role(role) {
                                                    self.trigger_synthetic_click(hx, hy, queue);
                                                }
                                            } else if dialog_snap.screen_kind
                                                == NavScreenKind::PickFamily
                                            {
                                                let delta = if btn == 4 { -1 } else { 1 };
                                                if self.dialog_tracker.step_list_row(
                                                    &dialog_snap,
                                                    delta,
                                                    &mut self.cursor_x,
                                                    &mut self.cursor_y,
                                                    self.guest_w,
                                                    self.guest_h,
                                                ) {
                                                    mouse_dirty = true;
                                                }
                                            }
                                        }
                                    } else {
                                        let act = if btn == 4 {
                                            self.bindings.l1
                                        } else {
                                            self.bindings.r1
                                        };
                                        self.trigger_action(act, down, false, queue);
                                    }
                                }
                                6 => {
                                    // Select + L2 triggers manual warmboot.snap capture without firing L2 or Select action.
                                    if down && self.btn_select {
                                        self.select_combo_used = true;
                                        self.manual_snap_requested = true;
                                    } else if !self.btn_select {
                                        if creation_active
                                            && dialog_snap.screen_kind
                                                == NavScreenKind::DesignCharacter
                                        {
                                            if down {
                                                if let Some((bx, by)) =
                                                    dialog_snap.find_role(NavTargetRole::BodyPrev)
                                                {
                                                    self.trigger_synthetic_click(bx, by, queue);
                                                }
                                            }
                                        } else {
                                            self.trigger_action(
                                                self.bindings.l2,
                                                down,
                                                false,
                                                queue,
                                            );
                                        }
                                    }
                                }
                                7 => {
                                    if creation_active
                                        && dialog_snap.screen_kind
                                            == NavScreenKind::DesignCharacter
                                    {
                                        if down {
                                            if let Some((bx, by)) =
                                                dialog_snap.find_role(NavTargetRole::BodyNext)
                                            {
                                                self.trigger_synthetic_click(bx, by, queue);
                                            }
                                        }
                                    } else {
                                        self.trigger_action(self.bindings.r2, down, false, queue);
                                    }
                                }
                                // R36H GO-Super Gamepad D-Pad buttons (Camera panel or 2D Dialog/Screen Navigation)
                                8..=11 => {
                                    let (vk, dx, dy) = match btn {
                                        8 => (VK_OEM_PLUS, 0, -1),
                                        9 => (VK_OEM_MINUS, 0, 1),
                                        10 => (VK_OEM_COMMA, -1, 0),
                                        _ => (VK_OEM_PERIOD, 1, 0),
                                    };
                                    if self.dialog_nav.is_enabled()
                                        && dialog_snap.modal_ptr != 0
                                        && !dialog_snap.targets.is_empty()
                                    {
                                        if down
                                            && self.dispatch_dialog_dpad(&dialog_snap, dx, dy, queue)
                                        {
                                            mouse_dirty = true;
                                        }
                                    } else {
                                        queue.push(InputEvent::Key {
                                            vk,
                                            down,
                                            repeat: false,
                                        });
                                    }
                                }
                                12 => {
                                    // Select -> remappable action on release unless combo with Start (Quit) or R3 (1:1 Zoom)
                                    if down {
                                        self.btn_select = true;
                                        if self.btn_start {
                                            self.select_combo_used = true;
                                            self.start_combo_used = true;
                                            quit = true;
                                        }
                                    } else {
                                        self.btn_select = false;
                                        if !self.select_combo_used {
                                            self.trigger_action(self.bindings.select, false, true, queue);
                                        }
                                        self.select_combo_used = false;
                                    }
                                }
                                13 => {
                                    // Start -> remappable action on release unless combo with Select (Quit);
                                    //          also skips Nostalgic Splash immediately on press.
                                    if down {
                                        if !self.btn_start {
                                            self.start_just_pressed = true;
                                        }
                                        self.btn_start = true;
                                        if self.btn_select {
                                            self.select_combo_used = true;
                                            self.start_combo_used = true;
                                            quit = true;
                                        }
                                    } else {
                                        self.btn_start = false;
                                        if !self.start_combo_used {
                                            if creation_active {
                                                if let Some((cx, cy)) =
                                                    dialog_snap.find_role(NavTargetRole::Confirm)
                                                {
                                                    self.trigger_synthetic_click(cx, cy, queue);
                                                }
                                            } else {
                                                self.trigger_action(
                                                    self.bindings.start,
                                                    false,
                                                    true,
                                                    queue,
                                                );
                                            }
                                        }
                                        self.start_combo_used = false;
                                    }
                                }
                                14 => self.trigger_action(self.bindings.l3, down, false, queue),
                                15 => self.handle_select_combo_btn(
                                    15,
                                    down,
                                    self.bindings.r3,
                                    queue,
                                    |s| {
                                        s.show_fps = !s.show_fps;
                                    },
                                ),
                                _ => {}
                            }
                        }
                    }
                    _ => {}
                }
            }
        }

        // Deliver timed deferred key events (multi-frame hold & sequenced hotkeys).
        if !self.pending_keys.is_empty() {
            let mut i = 0;
            while i < self.pending_keys.len() {
                self.pending_keys[i].0 -= dt_secs;
                if self.pending_keys[i].0 <= 0.0 {
                    let (_, ev) = self.pending_keys.swap_remove(i);
                    queue.push(ev);
                } else {
                    i += 1;
                }
            }
        }

        // While OSK is open, run D-pad/Left-Stick hold auto-repeat and skip game pan/cursor.
        if self.osk.is_visible() {
            if self.osk_nav_dx != 0 || self.osk_nav_dy != 0 {
                self.osk_nav_timer -= dt_secs;
                if self.osk_nav_timer <= 0.0 {
                    self.osk.move_cursor(self.osk_nav_dx, self.osk_nav_dy);
                    self.osk_nav_timer = 0.11;
                }
            }
            return quit;
        }

        // Right Stick in HelpDialog: scroll topic list Up/Down and suppress camera pan.
        if self.dialog_nav.is_enabled()
            && dialog_snap.screen_kind == NavScreenKind::HelpDialog
        {
            if let Some(dir) = Self::step_repeat_stick(
                self.stick_ry,
                dt_secs,
                &mut self.help_scroll_dir,
                &mut self.help_scroll_timer,
            ) {
                let role = if dir < 0 {
                    NavTargetRole::ScrollUp
                } else {
                    NavTargetRole::ScrollDown
                };
                if let Some((sx, sy)) = dialog_snap.find_role(role) {
                    self.trigger_synthetic_click(sx, sy, queue);
                }
            }
            Self::set_pan_key(queue, &mut self.pan_left, false, VK_LEFT);
            Self::set_pan_key(queue, &mut self.pan_right, false, VK_RIGHT);
            Self::set_pan_key(queue, &mut self.pan_up, false, VK_UP);
            Self::set_pan_key(queue, &mut self.pan_down, false, VK_DOWN);
            self.pan_repeat_accum = 0.0;
            self.slider_stick_dir = 0;
            self.slider_stick_timer = 0.0;
        } else if self.dialog_nav.is_enabled()
            && dialog_snap.screen_kind == NavScreenKind::OptionsPanel
            && dialog_snap
                .find_slider_on_row(
                    self.cursor_x.round() as i32,
                    self.cursor_y.round() as i32,
                )
                .is_some()
        {
            if let Some(dir) = Self::step_repeat_stick(
                self.stick_rx,
                dt_secs,
                &mut self.slider_stick_dir,
                &mut self.slider_stick_timer,
            ) {
                if let Some((nx, ny)) =
                    self.dialog_tracker
                        .step_slider(&dialog_snap, dir, self.cursor_x, self.cursor_y)
                {
                    self.trigger_synthetic_click(nx, ny, queue);
                }
            }
            Self::set_pan_key(queue, &mut self.pan_left, false, VK_LEFT);
            Self::set_pan_key(queue, &mut self.pan_right, false, VK_RIGHT);
            Self::set_pan_key(queue, &mut self.pan_up, false, VK_UP);
            Self::set_pan_key(queue, &mut self.pan_down, false, VK_DOWN);
            self.pan_repeat_accum = 0.0;
            self.help_scroll_dir = 0;
            self.help_scroll_timer = 0.0;
        } else {
            self.help_scroll_dir = 0;
            self.help_scroll_timer = 0.0;
            self.slider_stick_dir = 0;
            self.slider_stick_timer = 0.0;

            // Right Stick Camera Pan:
            // - In `smooth` mode inside a Lot: advance continuous 60 Hz target_cam in `SmoothPanState`
            //   and release any held classic arrow keys.
            // - In `classic` mode OR outside a Lot (automatic fallback): emit 20 Hz arrow-key repeats.
            let (pan_rx, pan_ry) = apply_pan_axis_invert(self.stick_rx, self.stick_ry, self.pan_invert);
            let use_classic_pan = self.smooth_pan.update_stick(pan_rx, pan_ry, dt_secs);
            if use_classic_pan {
                Self::set_pan_key(queue, &mut self.pan_left, pan_rx < -0.30, VK_LEFT);
                Self::set_pan_key(queue, &mut self.pan_right, pan_rx > 0.30, VK_RIGHT);
                Self::set_pan_key(queue, &mut self.pan_up, pan_ry < -0.30, VK_UP);
                Self::set_pan_key(queue, &mut self.pan_down, pan_ry > 0.30, VK_DOWN);
                if self.pan_left || self.pan_right || self.pan_up || self.pan_down {
                    self.pan_repeat_accum += dt_secs;
                    if self.pan_repeat_accum >= 0.05 {
                        self.pan_repeat_accum %= 0.05;
                        for (active, vk) in [
                            (self.pan_left, VK_LEFT),
                            (self.pan_right, VK_RIGHT),
                            (self.pan_up, VK_UP),
                            (self.pan_down, VK_DOWN),
                        ] {
                            if active {
                                queue.push(InputEvent::Key {
                                    vk,
                                    down: true,
                                    repeat: true,
                                });
                            }
                        }
                    }
                } else {
                    self.pan_repeat_accum = 0.0;
                }
            } else {
                Self::set_pan_key(queue, &mut self.pan_left, false, VK_LEFT);
                Self::set_pan_key(queue, &mut self.pan_right, false, VK_RIGHT);
                Self::set_pan_key(queue, &mut self.pan_up, false, VK_UP);
                Self::set_pan_key(queue, &mut self.pan_down, false, VK_DOWN);
                self.pan_repeat_accum = 0.0;
            }
        }

        // Non-linear acceleration curve for Left Stick virtual mouse cursor:
        // gentle tilt gives fine pixel precision; full tilt sweeps rapidly across the screen.
        let mag = (self.stick_lx * self.stick_lx + self.stick_ly * self.stick_ly).sqrt();
        if mag > 0.14 {
            let clamped = mag.min(1.0);
            let t = ((clamped - 0.14) / 0.86).clamp(0.0, 1.0);
            let gain = 0.25 * t + 0.75 * t * t;
            let base_speed = if self.slow_mouse_held {
                self.slow_mouse_speed
            } else {
                self.cursor_speed
            };
            let step = base_speed * gain * dt_secs;
            let nx = self.stick_lx / mag;
            let ny = self.stick_ly / mag;
            let max_x = (self.guest_w - 1.0).max(0.0);
            let max_y = (self.guest_h - 1.0).max(0.0);
            self.cursor_x = (self.cursor_x + nx * step).clamp(0.0, max_x);
            self.cursor_y = (self.cursor_y + ny * step).clamp(0.0, max_y);
            mouse_dirty = true;
        }

        if mouse_dirty {
            queue.push(InputEvent::Mouse {
                x: self.cursor_x as i32,
                y: self.cursor_y as i32,
                buttons: self.mouse_buttons,
            });
        }

        quit
    }

    /// Update active guest framebuffer dimensions (`800x600`, `640x480`, etc.).
    pub fn set_guest_size(&mut self, w: u32, h: u32) {
        if w == 0 || h == 0 {
            return;
        }
        let nw = w as f32;
        let nh = h as f32;
        if (self.guest_w - nw).abs() > 0.5 || (self.guest_h - nh).abs() > 0.5 {
            self.cursor_x = (self.cursor_x * nw / self.guest_w).clamp(0.0, (nw - 1.0).max(0.0));
            self.cursor_y = (self.cursor_y * nh / self.guest_h).clamp(0.0, (nh - 1.0).max(0.0));
            self.guest_w = nw;
            self.guest_h = nh;
        }
    }

    /// Current virtual cursor position in guest framebuffer coordinates.
    pub fn cursor_pos(&self) -> (f32, f32) {
        (self.cursor_x, self.cursor_y)
    }

    pub fn is_osk_visible(&self) -> bool {
        self.osk.is_visible()
    }

    /// Borrow the On-Screen Keyboard overlay when visible (lazily re-rasterized on state change).
    pub fn osk_overlay(&mut self) -> Option<OskOverlay<'_>> {
        self.osk.overlay(self.ok_is_b)
    }

    pub fn take_start_pressed(&mut self) -> bool {
        std::mem::take(&mut self.start_just_pressed)
    }

    /// Compute `[u0, v0, u1, v1]` crop rect (`[0,0,1,1]` in normal fit mode,
    /// or `640x480` 1:1 crop centered around cursor when `zoom_1x1` is active and guest > 640x480).
    pub fn uv_rect(&self) -> [f32; 4] {
        if !self.zoom_1x1 || (self.guest_w <= 640.0 && self.guest_h <= 480.0) {
            return [0.0, 0.0, 1.0, 1.0];
        }
        let u_span = (640.0 / self.guest_w).min(1.0);
        let v_span = (480.0 / self.guest_h).min(1.0);
        let u0 = (self.cursor_x / self.guest_w - u_span * 0.5).clamp(0.0, 1.0 - u_span);
        let v0 = (self.cursor_y / self.guest_h - v_span * 0.5).clamp(0.0, 1.0 - v_span);
        [u0, v0, u0 + u_span, v0 + v_span]
    }
}

impl Drop for SdlInputState {
    fn drop(&mut self) {
        if !self.joystick.is_null() {
            unsafe {
                (self.sdl.joystick_close)(self.joystick);
            }
        }
    }
}

fn sdl_sym_to_vk(sym: i32) -> Option<u32> {
    match sym {
        0x61..=0x7a => Some((sym - 0x20) as u32), // 'a'..'z' -> VK_A..VK_Z
        0x30..=0x39 => Some(sym as u32),          // '0'..'9'
        0x08 => Some(0x08),                       // Backspace
        0x09 => Some(0x09),                       // Tab
        0x0d => Some(0x0d),                       // Return
        0x1b => Some(0x1b),                       // Escape
        0x20 => Some(0x20),                       // Space
        0x7f => Some(0x2e),                       // Delete
        0x4000_003a..=0x4000_0045 => Some(0x70 + (sym - 0x4000_003a) as u32), // F1..F12
        0x4000_004b => Some(0x21),                // PageUp
        0x4000_004e => Some(0x22),                // PageDown
        0x4000_004a => Some(0x24),                // Home
        0x4000_004d => Some(0x23),                // End
        0x4000_004f => Some(0x27),                // Right
        0x4000_0050 => Some(0x25),                // Left
        0x4000_0051 => Some(0x28),                // Down
        0x4000_0052 => Some(0x26),                // Up
        0x4000_00e1 | 0x4000_00e5 => Some(0x10),  // Shift
        0x4000_00e0 | 0x4000_00e4 => Some(0x11),  // Ctrl
        0x4000_00e2 | 0x4000_00e6 => Some(0x12),  // Alt
        0x2d => Some(0xbd),                       // '-'
        0x3d => Some(0xbb),                       // '='
        0x2c => Some(0xbc),                       // ','
        0x2e => Some(0xbe),                       // '.'
        _ => None,
    }
}

/// Apply optional X/Y inversion to raw Right Stick pan axes (`-1.0..=1.0`).
#[inline]
pub(crate) fn apply_pan_axis_invert(rx: f32, ry: f32, invert: bool) -> (f32, f32) {
    if invert {
        (-rx, -ry)
    } else {
        (rx, ry)
    }
}

#[inline]
fn next_game_speed_up(cur: u8) -> u8 {
    match cur {
        1 => 2,
        2 => 3,
        _ => 1, // 3, 0 (Paused), or out-of-range -> 1
    }
}

#[inline]
fn next_game_speed_down(cur: u8) -> u8 {
    match cur {
        3 => 2,
        2 => 1,
        _ => 3, // 1, 0 (Paused), or out-of-range -> 3
    }
}

/// Update `SIMS_CURSOR_SPEED="..."` in-place in `sims.cfg`, preserving all other lines.
fn persist_cursor_speed_in_cfg(path: &std::path::Path, speed: f32) -> std::io::Result<()> {
    let val = speed.round() as u32;
    let new_line = format!("SIMS_CURSOR_SPEED=\"{val}\"");
    let content = match std::fs::read_to_string(path) {
        Ok(c) => c,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return std::fs::write(path, format!("{new_line}\n"));
        }
        Err(e) => return Err(e),
    };
    let mut replaced = false;
    let mut out_lines: Vec<String> = Vec::new();
    for line in content.lines() {
        let trimmed = line.trim_start();
        if trimmed.starts_with("SIMS_CURSOR_SPEED=") {
            out_lines.push(new_line.clone());
            replaced = true;
        } else {
            out_lines.push(line.to_string());
        }
    }
    if !replaced {
        out_lines.push(new_line);
    }
    let mut out = out_lines.join("\n");
    out.push('\n');
    std::fs::write(path, out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pan_axis_invert_flips_both_axes_when_enabled() {
        assert_eq!(apply_pan_axis_invert(0.75, -0.5, true), (-0.75, 0.5));
        assert_eq!(apply_pan_axis_invert(-1.0, 1.0, true), (1.0, -1.0));
        assert_eq!(apply_pan_axis_invert(0.75, -0.5, false), (0.75, -0.5));
        assert_eq!(apply_pan_axis_invert(0.0, 0.0, true), (-0.0, -0.0));
    }

    #[test]
    fn osk_binding_defaults_to_r3_and_parses_aliases() {
        assert_eq!(PadBindings::default().r3, PadAction::OnScreenKeyboard);
        assert_eq!(PadAction::parse("osk"), Some(PadAction::OnScreenKeyboard));
        assert_eq!(
            PadAction::parse("keyboard"),
            Some(PadAction::OnScreenKeyboard)
        );
        assert_eq!(PadAction::parse("vkbd"), Some(PadAction::OnScreenKeyboard));
    }

    #[test]
    fn cursor_speed_presets_clamp_resolve_and_cycle_two_tiers() {
        let presets = clamp_cursor_presets([50.0, 2000.0]);
        assert_eq!(presets, [120.0, 1200.0]);

        let custom = clamp_cursor_presets([450.0, 720.0]);
        assert_eq!(resolve_initial_cursor_speed(450.0, custom), (450.0, 0));
        assert_eq!(resolve_initial_cursor_speed(500.0, custom), (500.0, 0));

        let (t1, s1, l1) = next_cursor_speed_tier(0, custom);
        assert_eq!((t1, s1, l1), (1, 720.0, "FAST"));
        let (t0, s0, l0) = next_cursor_speed_tier(t1, custom);
        assert_eq!((t0, s0, l0), (0, 450.0, "NORMAL"));
    }

    #[test]
    fn default_bindings_and_persist_cursor_speed_work() {
        let def = PadBindings::default();
        assert_eq!(def.x, PadAction::FloorToggle);
        assert_eq!(def.y, PadAction::SlowMouse);
        assert_eq!(def.l3, PadAction::CursorSpeedCycle);
        assert_eq!(PadAction::parse("build_mode"), None);
        assert_eq!(PadAction::parse("buy_mode"), None);
        assert_eq!(PadAction::parse("mode_cycle"), None);
        assert_eq!(PadAction::parse("slow_mouse"), Some(PadAction::SlowMouse));
        assert_eq!(
            PadAction::parse("cursor_speed"),
            Some(PadAction::CursorSpeedCycle)
        );

        let tmp = std::env::temp_dir().join("sims_test_persist_cursor_speed.cfg");
        let _ = std::fs::write(&tmp, "# header\nSIMS_LANG=\"Thai\"\nSIMS_CURSOR_SPEED=\"480\"\n");
        persist_cursor_speed_in_cfg(&tmp, 640.0).expect("persist speed");
        let saved = std::fs::read_to_string(&tmp).expect("read cfg");
        let _ = std::fs::remove_file(&tmp);
        assert!(saved.contains("SIMS_LANG=\"Thai\""));
        assert!(saved.contains("SIMS_CURSOR_SPEED=\"640\""));
        assert!(!saved.contains("SIMS_CURSOR_SPEED=\"480\""));
    }

    #[test]
    fn game_speed_cycles_1_2_3_without_pause() {
        // Up: 1 -> 2 -> 3 -> 1, and Paused (0) -> 1
        assert_eq!(next_game_speed_up(0), 1);
        assert_eq!(next_game_speed_up(1), 2);
        assert_eq!(next_game_speed_up(2), 3);
        assert_eq!(next_game_speed_up(3), 1);

        // Down: 3 -> 2 -> 1 -> 3, and Paused (0) -> 3
        assert_eq!(next_game_speed_down(0), 3);
        assert_eq!(next_game_speed_down(3), 2);
        assert_eq!(next_game_speed_down(2), 1);
        assert_eq!(next_game_speed_down(1), 3);
    }

    #[test]
    fn dialog_nav_tracker_snaps_clamps_and_restores_cursor() {
        use crate::dialog_nav::NavTarget;
        let mut tracker = DialogNavTracker::default();
        let mut cx = 123.0;
        let mut cy = 456.0;
        let snap = DialogNavState {
            screen_kind: NavScreenKind::PopupDialog,
            modal_ptr: 0x1_1000,
            targets: vec![
                NavTarget { x: 300, y: 400, role: NavTargetRole::Generic, is_initial: true },
                NavTarget { x: 450, y: 400, role: NavTargetRole::Generic, is_initial: false },
                NavTarget { x: 550, y: 400, role: NavTargetRole::Generic, is_initial: false },
            ],
            ..DialogNavState::default()
        };

        // Opening dialog saves (123, 456) and snaps to button 0.
        assert!(tracker.sync_dialog(&snap, true, &mut cx, &mut cy, 800.0, 600.0));
        assert_eq!((cx, cy), (300.0, 400.0));

        // Same dialog stays put on subsequent poll.
        assert!(!tracker.sync_dialog(&snap, true, &mut cx, &mut cy, 800.0, 600.0));

        // D-Pad Left at index 0 clamps at 0.
        assert!(tracker.step_dir(&snap, -1, 0, &mut cx, &mut cy, 800.0, 600.0));
        assert_eq!((cx, cy), (300.0, 400.0));

        // D-Pad Right moves 0 -> 1 -> 2, then clamps at 2.
        assert!(tracker.step_dir(&snap, 1, 0, &mut cx, &mut cy, 800.0, 600.0));
        assert_eq!((cx, cy), (450.0, 400.0));
        assert!(tracker.step_dir(&snap, 1, 0, &mut cx, &mut cy, 800.0, 600.0));
        assert_eq!((cx, cy), (550.0, 400.0));
        assert!(tracker.step_dir(&snap, 1, 0, &mut cx, &mut cy, 800.0, 600.0));
        assert_eq!((cx, cy), (550.0, 400.0));

        // Closing dialog restores original cursor position (123, 456).
        let closed = DialogNavState::default();
        assert!(tracker.sync_dialog(&closed, true, &mut cx, &mut cy, 800.0, 600.0));
        assert_eq!((cx, cy), (123.0, 456.0));
    }

    #[test]
    fn dialog_nav_tracker_2d_navigation_and_optional_restore_off() {
        use crate::dialog_nav::NavTarget;
        let mut tracker = DialogNavTracker::default();
        let mut cx = 50.0;
        let mut cy = 60.0;
        let snap = DialogNavState {
            screen_kind: NavScreenKind::DesignCharacter,
            modal_ptr: 0x2_1000,
            targets: vec![
                NavTarget { x: 100, y: 100, role: NavTargetRole::TextInput, is_initial: true },
                NavTarget { x: 300, y: 100, role: NavTargetRole::Generic, is_initial: false },
                NavTarget { x: 100, y: 300, role: NavTargetRole::Generic, is_initial: false },
                NavTarget { x: 300, y: 300, role: NavTargetRole::Generic, is_initial: false },
                NavTarget { x: 700, y: 520, role: NavTargetRole::Cancel, is_initial: false },
            ],
            ..DialogNavState::default()
        };

        // Open with restore_cursor = false: snaps to (100, 100) without saving (50, 60).
        assert!(tracker.sync_dialog(&snap, false, &mut cx, &mut cy, 800.0, 600.0));
        assert_eq!((cx, cy), (100.0, 100.0));
        assert!(tracker.is_on_text_input(&snap, cx, cy));

        // Down -> (100, 300), Right -> (300, 300), Down -> (700, 520), Up -> (300, 300), Left -> (100, 300)
        assert!(tracker.step_dir(&snap, 0, 1, &mut cx, &mut cy, 800.0, 600.0));
        assert_eq!((cx, cy), (100.0, 300.0));
        assert!(!tracker.is_on_text_input(&snap, cx, cy));
        assert!(tracker.step_dir(&snap, 1, 0, &mut cx, &mut cy, 800.0, 600.0));
        assert_eq!((cx, cy), (300.0, 300.0));
        assert!(tracker.step_dir(&snap, 0, 1, &mut cx, &mut cy, 800.0, 600.0));
        assert_eq!((cx, cy), (700.0, 520.0));
        assert!(tracker.step_dir(&snap, 0, -1, &mut cx, &mut cy, 800.0, 600.0));
        assert_eq!((cx, cy), (300.0, 300.0));
        assert!(tracker.step_dir(&snap, -1, 0, &mut cx, &mut cy, 800.0, 600.0));
        assert_eq!((cx, cy), (100.0, 300.0));

        // Closing with restore_cursor = false keeps cursor at (100, 300).
        let closed = DialogNavState::default();
        assert!(!tracker.sync_dialog(&closed, false, &mut cx, &mut cy, 800.0, 600.0));
        assert_eq!((cx, cy), (100.0, 300.0));
    }

    #[test]
    fn dialog_nav_tracker_preserves_saved_cursor_across_nested_screens_and_steps_list_rows() {
        use crate::dialog_nav::NavTarget;
        let mut tracker = DialogNavTracker::default();
        let mut cx = 77.0;
        let mut cy = 88.0;

        let pick_family = DialogNavState {
            screen_kind: NavScreenKind::PickFamily,
            modal_ptr: 0x3_1000,
            targets: vec![
                NavTarget { x: 380, y: 120, role: NavTargetRole::ListRow, is_initial: true },
                NavTarget { x: 380, y: 200, role: NavTargetRole::ListRow, is_initial: false },
                NavTarget { x: 90, y: 540, role: NavTargetRole::Cancel, is_initial: false },
            ],
            ..DialogNavState::default()
        };
        assert!(tracker.sync_dialog(&pick_family, true, &mut cx, &mut cy, 800.0, 600.0));
        assert_eq!((cx, cy), (380.0, 120.0));

        // L1/R1 steps ListRow targets.
        assert!(tracker.step_list_row(&pick_family, 1, &mut cx, &mut cy, 800.0, 600.0));
        assert_eq!((cx, cy), (380.0, 200.0));
        assert!(tracker.step_list_row(&pick_family, -1, &mut cx, &mut cy, 800.0, 600.0));
        assert_eq!((cx, cy), (380.0, 120.0));

        // Nested popup on top of PickFamily must NOT overwrite saved_cursor_pos (77, 88).
        let popup = DialogNavState {
            screen_kind: NavScreenKind::PopupDialog,
            modal_ptr: 0x3_2000,
            targets: vec![
                NavTarget { x: 315, y: 345, role: NavTargetRole::Generic, is_initial: true },
                NavTarget { x: 485, y: 345, role: NavTargetRole::Generic, is_initial: false },
            ],
            ..DialogNavState::default()
        };
        assert!(tracker.sync_dialog(&popup, true, &mut cx, &mut cy, 800.0, 600.0));
        assert_eq!((cx, cy), (315.0, 345.0));

        // Closing all modals restores (77, 88).
        let closed = DialogNavState::default();
        assert!(tracker.sync_dialog(&closed, true, &mut cx, &mut cy, 800.0, 600.0));
        assert_eq!((cx, cy), (77.0, 88.0));
    }

    #[test]
    fn dialog_nav_tracker_pick_family_focuses_sim_after_click() {
        use crate::dialog_nav::NavTarget;
        let mut tracker = DialogNavTracker::default();
        let mut cx = 0.0;
        let mut cy = 0.0;

        let pick_family = DialogNavState {
            screen_kind: NavScreenKind::PickFamily,
            modal_ptr: 0x3_1000,
            targets: vec![
                NavTarget { x: 388, y: 96, role: NavTargetRole::ListRow, is_initial: true },
                NavTarget { x: 173, y: 108, role: NavTargetRole::SimPortrait, is_initial: false },
                NavTarget { x: 223, y: 108, role: NavTargetRole::SimPortrait, is_initial: false },
                NavTarget { x: 388, y: 162, role: NavTargetRole::ListRow, is_initial: false },
            ],
            ..DialogNavState::default()
        };
        assert!(tracker.sync_dialog(&pick_family, false, &mut cx, &mut cy, 800.0, 600.0));
        assert_eq!((cx, cy), (388.0, 96.0));

        // Before clicking family, Left/Right must NOT jump to SimPortrait.
        assert!(!tracker.step_dir(&pick_family, -1, 0, &mut cx, &mut cy, 800.0, 600.0));
        assert_eq!((cx, cy), (388.0, 96.0));

        // Clicking row 1 focuses first SimPortrait in row 1.
        assert!(tracker.focus_first_sim_in_clicked_row(&pick_family, &mut cx, &mut cy, 800.0, 600.0));
        assert_eq!((cx, cy), (173.0, 108.0));

        // Now Right/Left steps across SimPortraits in row 1.
        assert!(tracker.step_dir(&pick_family, 1, 0, &mut cx, &mut cy, 800.0, 600.0));
        assert_eq!((cx, cy), (223.0, 108.0));
        assert!(tracker.step_dir(&pick_family, -1, 0, &mut cx, &mut cy, 800.0, 600.0));
        assert_eq!((cx, cy), (173.0, 108.0));

        // Pressing Down exits SimPortrait focus and moves cleanly to Row 2 (not Cancel/Back).
        let pick_family_with_back = DialogNavState {
            screen_kind: NavScreenKind::PickFamily,
            modal_ptr: 0x3_1000,
            targets: vec![
                NavTarget { x: 388, y: 96, role: NavTargetRole::ListRow, is_initial: true },
                NavTarget { x: 173, y: 108, role: NavTargetRole::SimPortrait, is_initial: false },
                NavTarget { x: 223, y: 108, role: NavTargetRole::SimPortrait, is_initial: false },
                NavTarget { x: 388, y: 162, role: NavTargetRole::ListRow, is_initial: false },
                NavTarget { x: 388, y: 426, role: NavTargetRole::ListRow, is_initial: false },
                NavTarget { x: 200, y: 550, role: NavTargetRole::Cancel, is_initial: false },
            ],
            ..DialogNavState::default()
        };
        assert!(tracker.step_dir(&pick_family_with_back, 0, 1, &mut cx, &mut cy, 800.0, 600.0));
        assert_eq!((cx, cy), (388.0, 162.0));

        // Pressing Left from empty Row 6 (388, 426) must NOT jump to Cancel/Back (200, 550).
        assert!(tracker.step_dir(&pick_family_with_back, 0, 1, &mut cx, &mut cy, 800.0, 600.0));
        assert_eq!((cx, cy), (388.0, 426.0));
        assert!(!tracker.step_dir(&pick_family_with_back, -1, 0, &mut cx, &mut cy, 800.0, 600.0));
        assert_eq!((cx, cy), (388.0, 426.0));
    }

    #[test]
    fn dialog_nav_tracker_help_dialog_auto_clicks_and_scrolls_edges() {
        use crate::dialog_nav::NavTarget;
        let mut tracker = DialogNavTracker::default();
        let mut cx = 500.0f32;
        let mut cy = 300.0f32;
        let help = DialogNavState {
            screen_kind: NavScreenKind::HelpDialog,
            modal_ptr: 0x4_1000,
            targets: vec![
                NavTarget { x: 207, y: 140, role: NavTargetRole::ListRow, is_initial: true },
                NavTarget { x: 207, y: 165, role: NavTargetRole::ListRow, is_initial: false },
                NavTarget { x: 207, y: 414, role: NavTargetRole::ListRow, is_initial: false },
                NavTarget { x: 299, y: 136, role: NavTargetRole::ScrollUp, is_initial: false },
                NavTarget { x: 299, y: 418, role: NavTargetRole::ScrollDown, is_initial: false },
                NavTarget { x: 400, y: 457, role: NavTargetRole::Cancel, is_initial: false },
            ],
            ..DialogNavState::default()
        };

        // Opening HelpDialog saves cursor and snaps to Row 0.
        assert!(tracker.sync_dialog(&help, true, &mut cx, &mut cy, 800.0, 600.0));
        assert_eq!((cx, cy), (207.0, 140.0));

        // Delayed selection update (e.g. game selects Row 2 after open) re-snaps before user input.
        let mut help_late_sel = help.clone();
        help_late_sel.targets[0].is_initial = false;
        help_late_sel.targets[2].is_initial = true;
        assert!(tracker.sync_dialog(&help_late_sel, true, &mut cx, &mut cy, 800.0, 600.0));
        assert_eq!((cx, cy), (207.0, 414.0));

        // Reset back to Row 0 for step tests below.
        assert!(tracker.sync_dialog(&help, true, &mut cx, &mut cy, 800.0, 600.0));
        assert_eq!((cx, cy), (207.0, 140.0));

        // D-Pad Left/Right is a no-op.
        assert_eq!(
            tracker.step_dir_action(&help, -1, 0, &mut cx, &mut cy, 800.0, 600.0),
            DialogStepAction::None
        );
        assert_eq!(
            tracker.step_dir_action(&help, 1, 0, &mut cx, &mut cy, 800.0, 600.0),
            DialogStepAction::None
        );

        // D-Pad Up at Row 0 triggers ScrollUp + click Row 0.
        assert_eq!(
            tracker.step_dir_action(&help, 0, -1, &mut cx, &mut cy, 800.0, 600.0),
            DialogStepAction::ScrollAndClick {
                scroll_x: 299,
                scroll_y: 136,
                click_x: 207,
                click_y: 140,
            }
        );

        // D-Pad Down moves to Row 1 and auto-clicks it.
        assert_eq!(
            tracker.step_dir_action(&help, 0, 1, &mut cx, &mut cy, 800.0, 600.0),
            DialogStepAction::MoveAndClick { x: 207, y: 165 }
        );
        assert_eq!((cx, cy), (207.0, 165.0));

        // D-Pad Down to last row, then Down again triggers ScrollDown + click last row.
        assert_eq!(
            tracker.step_dir_action(&help, 0, 1, &mut cx, &mut cy, 800.0, 600.0),
            DialogStepAction::MoveAndClick { x: 207, y: 414 }
        );
        assert_eq!(
            tracker.step_dir_action(&help, 0, 1, &mut cx, &mut cy, 800.0, 600.0),
            DialogStepAction::ScrollAndClick {
                scroll_x: 299,
                scroll_y: 418,
                click_x: 207,
                click_y: 414,
            }
        );

        // Closing HelpDialog restores original cursor position.
        let closed = DialogNavState::default();
        assert!(tracker.sync_dialog(&closed, true, &mut cx, &mut cy, 800.0, 600.0));
        assert_eq!((cx, cy), (500.0, 300.0));
    }

    #[test]
    fn dialog_nav_tracker_options_panel_subpages_and_slider_control() {
        use crate::dialog_nav::{NavTarget, SliderBounds};
        let mut tracker = DialogNavTracker::default();
        let mut cx = 120.0f32;
        let mut cy = 220.0f32;

        let main_page = DialogNavState {
            screen_kind: NavScreenKind::OptionsPanel,
            modal_ptr: 0x5_1000,
            page_key: 0x1111,
            targets: vec![
                NavTarget { x: 250, y: 500, role: NavTargetRole::Generic, is_initial: true },
                NavTarget { x: 350, y: 500, role: NavTargetRole::Generic, is_initial: false },
            ],
            ..DialogNavState::default()
        };

        // Opening OptionsPanel saves (120, 220) and snaps to button 0.
        assert!(tracker.sync_dialog(&main_page, true, &mut cx, &mut cy, 800.0, 600.0));
        assert_eq!((cx, cy), (250.0, 500.0));

        // Switching to Sound subpage (same modal_ptr, different page_key) re-snaps
        // while preserving original saved_cursor_pos (120, 220).
        let sound_page = DialogNavState {
            screen_kind: NavScreenKind::OptionsPanel,
            modal_ptr: 0x5_1000,
            page_key: 0x2222,
            targets: vec![
                NavTarget { x: 400, y: 480, role: NavTargetRole::Slider, is_initial: true },
                NavTarget { x: 400, y: 520, role: NavTargetRole::Slider, is_initial: false },
                NavTarget { x: 210, y: 550, role: NavTargetRole::Cancel, is_initial: false },
            ],
            sliders: vec![
                SliderBounds {
                    x: 400,
                    y: 480,
                    left_x: 340,
                    right_x: 460,
                    min_val: 0,
                    max_val: 100,
                    cur_val: 50,
                    horizontal: true,
                },
                SliderBounds {
                    x: 400,
                    y: 520,
                    left_x: 340,
                    right_x: 460,
                    min_val: 0,
                    max_val: 100,
                    cur_val: 50,
                    horizontal: true,
                },
            ],
            ..DialogNavState::default()
        };
        assert!(tracker.sync_dialog(&sound_page, true, &mut cx, &mut cy, 800.0, 600.0));
        assert_eq!((cx, cy), (400.0, 480.0));

        // D-Pad Left/Right moves focus horizontally on OptionsPanel (never adjusts sliders).
        assert_eq!(
            tracker.step_dir_action(&sound_page, 1, 0, &mut cx, &mut cy, 800.0, 600.0),
            DialogStepAction::None
        );
        assert_eq!((cx, cy), (400.0, 480.0));

        // Right Stick step_slider computes click position from slider.cur_val without moving cursor.
        assert_eq!(tracker.step_slider(&sound_page, 1, cx, cy), Some((412, 480)));
        assert_eq!((cx, cy), (400.0, 480.0));

        // Changing slider cur_val keeps the same page_key, so sync_dialog does not re-snap.
        assert!(!tracker.sync_dialog(&sound_page, true, &mut cx, &mut cy, 800.0, 600.0));
        assert_eq!((cx, cy), (400.0, 480.0));

        // D-Pad Down moves off the first slider to the second slider row.
        assert_eq!(
            tracker.step_dir_action(&sound_page, 0, 1, &mut cx, &mut cy, 800.0, 600.0),
            DialogStepAction::MoveOnly
        );
        assert_eq!((cx, cy), (400.0, 520.0));

        // Pressing Back to main Options page returns focus to the subpage's tab button (210, 550),
        // not the first button (250, 500).
        let main_with_tabs = DialogNavState {
            screen_kind: NavScreenKind::OptionsPanel,
            modal_ptr: 0x5_1000,
            page_key: 0x3333,
            targets: vec![
                NavTarget { x: 250, y: 500, role: NavTargetRole::Generic, is_initial: true },
                NavTarget { x: 210, y: 550, role: NavTargetRole::Generic, is_initial: false },
            ],
            ..DialogNavState::default()
        };
        assert!(tracker.sync_dialog(&main_with_tabs, true, &mut cx, &mut cy, 800.0, 600.0));
        assert_eq!((cx, cy), (210.0, 550.0));

        // Closing OptionsPanel restores original cursor position (120, 220).
        let closed = DialogNavState::default();
        assert!(tracker.sync_dialog(&closed, true, &mut cx, &mut cy, 800.0, 600.0));
        assert_eq!((cx, cy), (120.0, 220.0));
    }
}
