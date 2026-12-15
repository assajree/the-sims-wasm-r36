//! Input queue and SDL2 keyboard/mouse/R36H gamepad event mapper.
//!
//! Hardware mapping for R36H `GO-Super Gamepad` (`odroidgo3-joypad`):
//! - Left Stick (`a0/a1`)     -> Virtual Mouse Cursor (non-linear acceleration curve)
//! - Right Stick (`a2/a3`)    -> Camera Pan (Arrow Keys: Up/Down/Left/Right)
//! - `b1` = A (East  / 305)   -> Left Mouse Click (hold to drag)
//! - `b0` = B (South / 304)   -> Right Mouse Click / Cancel
//! - `b2` = X (North / 307)   -> Toggle Build Mode (`F3` <-> `F1` Live)
//! - `b3` = Y (West  / 308)   -> Toggle Buy Mode (`F2` <-> `F1` Live)
//! - `b4` = L1 / `b5` = R1    -> Game Speed Down (`3->2->1->P`) / Up (`P->1->2->3`)
//! - `b6` = L2 / `b7` = R2    -> Wall Mode Up (`Home`) / Down (`End`)
//! - `b8..b11` = D-Pad        -> Camera Panel (Up/Down = Zoom `+`/`-`, Left/Right = Rotate `,`/`.`)
//! - `b12` = Select           -> `Space` (Switch Sim / Rotate Object)
//! - `b13` = Start            -> `P` (Pause / Resume) & Skip Nostalgic Splash
//! - `Select + Start`         -> Clean Quit
//! - `Select + L2`            -> Manual Warm-Start Snapshot (`warmboot.snap`)
//! - `b14` = L3               -> Floor Up/Down toggle (`PageUp` / `PageDown`)
//! - `b15` = R3               -> Toggle On-Screen Keyboard (`Select + R3` = 1:1 Pixel Zoom)

use crate::osk::{OskOverlay, OskPressAction, OskState, VK_BACK, VK_RETURN, VK_SHIFT};
use crate::sdl2_ffi::*;
use crate::smooth_pan::SmoothPanState;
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
const VK_F2: u32 = 0x71;
const VK_F3: u32 = 0x72;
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
    BuildMode,
    BuyMode,
    ModeCycle,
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
            "build_mode" => Some(Self::BuildMode),
            "buy_mode" => Some(Self::BuyMode),
            "mode_cycle" => Some(Self::ModeCycle),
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
            x: PadAction::BuildMode,
            y: PadAction::BuyMode,
            l1: PadAction::SpeedDown,
            r1: PadAction::SpeedUp,
            l2: PadAction::WallUp,
            r2: PadAction::WallDown,
            l3: PadAction::FloorToggle,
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
    stick_lx: f32,
    stick_ly: f32,
    stick_rx: f32,
    stick_ry: f32,
    pan_invert: bool,
    smooth_pan: Arc<SmoothPanState>,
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
    start_just_pressed: bool,
    manual_snap_requested: bool,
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
    osk: OskState,
    osk_dpad_mask: u8,
    osk_stick_dx: i32,
    osk_stick_dy: i32,
    osk_nav_dx: i32,
    osk_nav_dy: i32,
    osk_nav_timer: f32,
    pub zoom_1x1: bool,
    pub linear_filter: bool,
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
        swap_ab_mode: &str,
        controls_cfg: Option<&std::path::Path>,
        smooth_pan: Arc<SmoothPanState>,
        pan_invert: bool,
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
        Self {
            sdl,
            joystick,
            guest_w: 800.0,
            guest_h: 600.0,
            cursor_x: 400.0,
            cursor_y: 300.0,
            cursor_speed: cursor_speed.clamp(120.0, 1200.0),
            stick_lx: 0.0,
            stick_ly: 0.0,
            stick_rx: 0.0,
            stick_ry: 0.0,
            pan_invert,
            smooth_pan,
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
            start_just_pressed: false,
            manual_snap_requested: false,
            game_speed: 1,
            last_play_speed: 1,
            ui_mode: 0,
            upper_floor: false,
            bindings,
            pending_keys: Vec::with_capacity(8),
            osk: OskState::new(),
            osk_dpad_mask: 0,
            osk_stick_dx: 0,
            osk_stick_dy: 0,
            osk_nav_dx: 0,
            osk_nav_dy: 0,
            osk_nav_timer: 0.0,
            zoom_1x1: false,
            linear_filter,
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

    /// Toggle On-Screen Keyboard visibility, releasing any held game mouse/pan state on open.
    fn toggle_osk(&mut self, queue: &InputQueue) {
        let opened = self.osk.toggle_visible();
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
                    PadAction::BuildMode => {
                        if self.ui_mode == 2 {
                            self.ui_mode = 0;
                            self.schedule_tap(VK_F1, 0.0, 0.08, queue);
                        } else {
                            self.ui_mode = 2;
                            self.schedule_tap(VK_F3, 0.0, 0.08, queue);
                        }
                    }
                    PadAction::BuyMode => {
                        if self.ui_mode == 1 {
                            self.ui_mode = 0;
                            self.schedule_tap(VK_F1, 0.0, 0.08, queue);
                        } else {
                            self.ui_mode = 1;
                            self.schedule_tap(VK_F2, 0.0, 0.08, queue);
                        }
                    }
                    PadAction::ModeCycle => {
                        self.ui_mode = (self.ui_mode + 1) % 3;
                        let vk = match self.ui_mode {
                            0 => VK_F1,
                            1 => VK_F2,
                            _ => VK_F3,
                        };
                        self.schedule_tap(vk, 0.0, 0.08, queue);
                    }
                    PadAction::SpeedDown => {
                        if self.game_speed > 0 {
                            self.game_speed -= 1;
                            if self.game_speed >= 1 {
                                self.last_play_speed = self.game_speed;
                            }
                            self.emit_game_speed(0.0, queue);
                        }
                    }
                    PadAction::SpeedUp => {
                        if self.game_speed < 3 {
                            self.game_speed += 1;
                            self.last_play_speed = self.game_speed;
                            self.emit_game_speed(0.0, queue);
                        }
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
                                for (bit, vk) in [
                                    (HAT_UP, VK_OEM_PLUS),
                                    (HAT_DOWN, VK_OEM_MINUS),
                                    (HAT_LEFT, VK_OEM_COMMA),
                                    (HAT_RIGHT, VK_OEM_PERIOD),
                                ] {
                                    let was = (prev & bit) != 0;
                                    let now = (val & bit) != 0;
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
                                    // Keep Select+Start clean quit active while OSK is open.
                                    if down {
                                        self.btn_select = true;
                                        if self.btn_start {
                                            self.select_combo_used = true;
                                            self.start_combo_used = true;
                                            quit = true;
                                        }
                                    } else {
                                        self.btn_select = false;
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
                            match btn {
                                // GO-Super Gamepad: b0=B, b1=A (Left/Right Click follows OS OK/Cancel setting)
                                0 => {
                                    let bit = if self.ok_is_b { 1 } else { 2 };
                                    if down {
                                        self.mouse_buttons |= bit;
                                    } else {
                                        self.mouse_buttons &= !bit;
                                    }
                                    mouse_dirty = true;
                                }
                                1 => {
                                    let bit = if self.ok_is_b { 2 } else { 1 };
                                    if down {
                                        self.mouse_buttons |= bit;
                                    } else {
                                        self.mouse_buttons &= !bit;
                                    }
                                    mouse_dirty = true;
                                }
                                2 => self.trigger_action(self.bindings.x, down, false, queue),
                                3 => self.trigger_action(self.bindings.y, down, false, queue),
                                4 => self.trigger_action(self.bindings.l1, down, false, queue),
                                5 => self.trigger_action(self.bindings.r1, down, false, queue),
                                6 => {
                                    // Select + L2 triggers manual warmboot.snap capture without firing L2 or Select action.
                                    if down && self.btn_select {
                                        self.select_combo_used = true;
                                        self.manual_snap_requested = true;
                                    } else if !self.btn_select {
                                        self.trigger_action(self.bindings.l2, down, false, queue);
                                    }
                                }
                                7 => self.trigger_action(self.bindings.r2, down, false, queue),
                                // R36H GO-Super Gamepad D-Pad buttons (Camera panel: Up/Down=Zoom, Left/Right=Rotate)
                                8 => {
                                    queue.push(InputEvent::Key {
                                        vk: VK_OEM_PLUS,
                                        down,
                                        repeat: false,
                                    });
                                }
                                9 => {
                                    queue.push(InputEvent::Key {
                                        vk: VK_OEM_MINUS,
                                        down,
                                        repeat: false,
                                    });
                                }
                                10 => {
                                    queue.push(InputEvent::Key {
                                        vk: VK_OEM_COMMA,
                                        down,
                                        repeat: false,
                                    });
                                }
                                11 => {
                                    queue.push(InputEvent::Key {
                                        vk: VK_OEM_PERIOD,
                                        down,
                                        repeat: false,
                                    });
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
                                            self.trigger_action(self.bindings.start, false, true, queue);
                                        }
                                        self.start_combo_used = false;
                                    }
                                }
                                14 => self.trigger_action(self.bindings.l3, down, false, queue),
                                15 => {
                                    // Select + R3 toggles 1:1 Pixel Zoom without opening OSK or firing Select action.
                                    if down && self.btn_select {
                                        self.select_combo_used = true;
                                        self.zoom_1x1 = !self.zoom_1x1;
                                    } else {
                                        self.trigger_action(self.bindings.r3, down, false, queue);
                                    }
                                }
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

        // Non-linear acceleration curve for Left Stick virtual mouse cursor:
        // gentle tilt gives fine pixel precision; full tilt sweeps rapidly across the screen.
        let mag = (self.stick_lx * self.stick_lx + self.stick_ly * self.stick_ly).sqrt();
        if mag > 0.14 {
            let clamped = mag.min(1.0);
            let t = ((clamped - 0.14) / 0.86).clamp(0.0, 1.0);
            let gain = 0.25 * t + 0.75 * t * t;
            let zoom_scale = if self.zoom_1x1 { 0.70 } else { 1.0 };
            let step = self.cursor_speed * gain * zoom_scale * dt_secs;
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
}
