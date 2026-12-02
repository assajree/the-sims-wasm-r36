//! Input queue and SDL2 keyboard/mouse/R36H gamepad event mapper.
//!
//! Hardware mapping for R36H `GO-Super Gamepad` (`odroidgo3-joypad`):
//! - `b0` = B (South / 304) -> Right Mouse Click
//! - `b1` = A (East  / 305) -> Left Mouse Click
//! - `b2` = X (North / 307) -> Space (switch Sim / rotate)
//! - `b3` = Y (West  / 308) -> Toggle 1:1 Pixel Zoom preview
//! - Left Stick -> Virtual Mouse Cursor
//! - `Select + Start` (or `Esc` / window close) -> Clean quit

use crate::sdl2_ffi::*;
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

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
    cursor_x: f32,
    cursor_y: f32,
    stick_lx: f32,
    stick_ly: f32,
    mouse_buttons: u32,
    btn_select: bool,
    btn_start: bool,
    start_just_pressed: bool,
    pub zoom_1x1: bool,
    pub linear_filter: bool,
}

impl SdlInputState {
    pub fn new(sdl: Arc<SdlLib>, linear_filter: bool) -> Self {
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
            cursor_x: 400.0,
            cursor_y: 300.0,
            stick_lx: 0.0,
            stick_ly: 0.0,
            mouse_buttons: 0,
            btn_select: false,
            btn_start: false,
            start_just_pressed: false,
            zoom_1x1: false,
            linear_filter,
        }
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
                        self.cursor_x = ((mx as f32) * 800.0 / (win_w as f32)).clamp(0.0, 799.0);
                        self.cursor_y = ((my as f32) * 600.0 / (win_h as f32)).clamp(0.0, 599.0);
                        mouse_dirty = true;
                    }
                    SDL_MOUSEBUTTONDOWN | SDL_MOUSEBUTTONUP => {
                        let down = ev.event_type() == SDL_MOUSEBUTTONDOWN;
                        let (btn, mx, my) = ev.mouse_button();
                        self.cursor_x = ((mx as f32) * 800.0 / (win_w as f32)).clamp(0.0, 799.0);
                        self.cursor_y = ((my as f32) * 600.0 / (win_h as f32)).clamp(0.0, 599.0);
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
                        let dead = if norm.abs() < 0.15 { 0.0 } else { norm };
                        match axis {
                            0 => self.stick_lx = dead,
                            1 => self.stick_ly = dead,
                            _ => {}
                        }
                    }
                    SDL_JOYBUTTONDOWN | SDL_JOYBUTTONUP => {
                        let down = ev.event_type() == SDL_JOYBUTTONDOWN;
                        let btn = ev.joy_button();
                        match btn {
                            // GO-Super Gamepad: b0=B (right click), b1=A (left click)
                            0 => {
                                if down {
                                    self.mouse_buttons |= 2;
                                } else {
                                    self.mouse_buttons &= !2;
                                }
                                mouse_dirty = true;
                            }
                            1 => {
                                if down {
                                    self.mouse_buttons |= 1;
                                } else {
                                    self.mouse_buttons &= !1;
                                }
                                mouse_dirty = true;
                            }
                            2 => {
                                // X -> Space
                                queue.push(InputEvent::Key {
                                    vk: 0x20,
                                    down,
                                    repeat: false,
                                });
                            }
                            3 => {
                                // Y -> toggle 1:1 Zoom preview
                                if down {
                                    self.zoom_1x1 = !self.zoom_1x1;
                                }
                            }
                            8 | 12 => {
                                // Select
                                self.btn_select = down;
                            }
                            9 | 13 => {
                                // Start
                                if down && !self.btn_start {
                                    self.start_just_pressed = true;
                                }
                                self.btn_start = down;
                            }
                            _ => {}
                        }
                        if self.btn_select && self.btn_start {
                            quit = true;
                        }
                    }
                    _ => {}
                }
            }
        }

        if self.stick_lx != 0.0 || self.stick_ly != 0.0 {
            let speed = 420.0 * dt_secs;
            self.cursor_x = (self.cursor_x + self.stick_lx * speed).clamp(0.0, 799.0);
            self.cursor_y = (self.cursor_y + self.stick_ly * speed).clamp(0.0, 599.0);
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

    /// Current virtual cursor position in guest `800x600` coordinates.
    pub fn cursor_pos(&self) -> (f32, f32) {
        (self.cursor_x, self.cursor_y)
    }

    pub fn take_start_pressed(&mut self) -> bool {
        std::mem::take(&mut self.start_just_pressed)
    }

    /// Compute `[u0, v0, u1, v1]` crop rect (`[0,0,1,1]` in normal 0.8x mode,
    /// or `640x480` 1:1 crop centered around cursor when `zoom_1x1` is active).
    pub fn uv_rect(&self) -> [f32; 4] {
        if !self.zoom_1x1 {
            return [0.0, 0.0, 1.0, 1.0];
        }
        let u_span = 640.0 / 800.0;
        let v_span = 480.0 / 600.0;
        let u0 = (self.cursor_x / 800.0 - u_span * 0.5).clamp(0.0, 1.0 - u_span);
        let v0 = (self.cursor_y / 600.0 - v_span * 0.5).clamp(0.0, 1.0 - v_span);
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
