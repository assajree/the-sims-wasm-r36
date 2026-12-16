//! Minimal dynamic `dlopen("libSDL2-2.0.so.0")` FFI bindings for SDL2 Video (GLES2),
//! Audio (F32 stereo), Events, and Joystick.
//!
//! Loading SDL2 dynamically avoids compile-time cross-sysroot C dependency issues
//! while working cleanly on both desktop Linux (`x86_64`) and R36H (`playOS` ARM64 KMSDRM).

#![allow(dead_code, non_camel_case_types, non_snake_case)]

use anyhow::{Context, Result};
use std::ffi::{c_char, c_int, c_void, CStr, CString};
use std::ptr::NonNull;

pub const SDL_INIT_AUDIO: u32 = 0x0000_0010;
pub const SDL_INIT_VIDEO: u32 = 0x0000_0020;
pub const SDL_INIT_JOYSTICK: u32 = 0x0000_0200;
pub const SDL_INIT_EVENTS: u32 = 0x0000_4000;

pub const SDL_WINDOW_OPENGL: u32 = 0x0000_0002;
pub const SDL_WINDOW_SHOWN: u32 = 0x0000_0004;
pub const SDL_WINDOW_RESIZABLE: u32 = 0x0000_0020;
pub const SDL_WINDOW_FULLSCREEN_DESKTOP: u32 = 0x0000_1001;
pub const SDL_WINDOWPOS_CENTERED: c_int = 0x2FFF_0000;

pub const SDL_GL_DOUBLEBUFFER: c_int = 5;
pub const SDL_GL_CONTEXT_MAJOR_VERSION: c_int = 17;
pub const SDL_GL_CONTEXT_MINOR_VERSION: c_int = 18;
pub const SDL_GL_CONTEXT_PROFILE_MASK: c_int = 21;
pub const SDL_GL_CONTEXT_PROFILE_ES: c_int = 0x0004;

pub const AUDIO_F32LSB: u16 = 0x8120;

pub const SDL_QUIT: u32 = 0x100;
pub const SDL_KEYDOWN: u32 = 0x300;
pub const SDL_KEYUP: u32 = 0x301;
pub const SDL_MOUSEMOTION: u32 = 0x400;
pub const SDL_MOUSEBUTTONDOWN: u32 = 0x401;
pub const SDL_MOUSEBUTTONUP: u32 = 0x402;
pub const SDL_JOYAXISMOTION: u32 = 0x600;
pub const SDL_JOYHATMOTION: u32 = 0x602;
pub const SDL_JOYBUTTONDOWN: u32 = 0x603;
pub const SDL_JOYBUTTONUP: u32 = 0x604;

#[repr(C)]
pub struct SDL_Window {
    _private: [u8; 0],
}

#[repr(C)]
pub struct SDL_Joystick {
    _private: [u8; 0],
}

pub type SDL_GLContext = *mut c_void;
pub type SDL_AudioDeviceID = u32;
pub type SDL_AudioCallback =
    Option<unsafe extern "C" fn(userdata: *mut c_void, stream: *mut u8, len: c_int)>;

#[repr(C)]
#[derive(Clone, Copy)]
pub struct SDL_AudioSpec {
    pub freq: c_int,
    pub format: u16,
    pub channels: u8,
    pub silence: u8,
    pub samples: u16,
    pub padding: u16,
    pub size: u32,
    pub callback: SDL_AudioCallback,
    pub userdata: *mut c_void,
}

impl Default for SDL_AudioSpec {
    fn default() -> Self {
        Self {
            freq: 0,
            format: 0,
            channels: 0,
            silence: 0,
            samples: 0,
            padding: 0,
            size: 0,
            callback: None,
            userdata: std::ptr::null_mut(),
        }
    }
}

/// 64-byte aligned buffer covering the 56-byte `SDL_Event` union on 64-bit Linux.
#[repr(C, align(8))]
#[derive(Clone, Copy)]
pub struct SDL_Event {
    pub raw: [u8; 64],
}

impl Default for SDL_Event {
    fn default() -> Self {
        Self { raw: [0; 64] }
    }
}

impl SDL_Event {
    #[inline]
    pub fn event_type(&self) -> u32 {
        u32::from_ne_bytes(self.raw[0..4].try_into().unwrap())
    }
    #[inline]
    pub fn key_repeat(&self) -> u8 {
        self.raw[13]
    }
    #[inline]
    pub fn key_scancode(&self) -> u32 {
        u32::from_ne_bytes(self.raw[16..20].try_into().unwrap())
    }
    #[inline]
    pub fn key_sym(&self) -> i32 {
        i32::from_ne_bytes(self.raw[20..24].try_into().unwrap())
    }
    #[inline]
    pub fn mouse_motion(&self) -> (i32, i32, u32) {
        let state = u32::from_ne_bytes(self.raw[16..20].try_into().unwrap());
        let x = i32::from_ne_bytes(self.raw[20..24].try_into().unwrap());
        let y = i32::from_ne_bytes(self.raw[24..28].try_into().unwrap());
        (x, y, state)
    }
    #[inline]
    pub fn mouse_button(&self) -> (u8, i32, i32) {
        let button = self.raw[16];
        let x = i32::from_ne_bytes(self.raw[20..24].try_into().unwrap());
        let y = i32::from_ne_bytes(self.raw[24..28].try_into().unwrap());
        (button, x, y)
    }
    #[inline]
    pub fn joy_axis(&self) -> (u8, i16) {
        let axis = self.raw[12];
        let value = i16::from_ne_bytes(self.raw[16..18].try_into().unwrap());
        (axis, value)
    }
    #[inline]
    pub fn joy_hat(&self) -> (u8, u8) {
        (self.raw[12], self.raw[13])
    }
    #[inline]
    pub fn joy_button(&self) -> u8 {
        self.raw[12]
    }
}

pub struct SdlLib {
    handle: NonNull<c_void>,
    pub init: unsafe extern "C" fn(u32) -> c_int,
    pub quit: unsafe extern "C" fn(),
    pub get_error: unsafe extern "C" fn() -> *const c_char,
    pub set_hint: unsafe extern "C" fn(*const c_char, *const c_char) -> c_int,
    pub get_current_video_driver: unsafe extern "C" fn() -> *const c_char,
    pub create_window:
        unsafe extern "C" fn(*const c_char, c_int, c_int, c_int, c_int, u32) -> *mut SDL_Window,
    pub destroy_window: unsafe extern "C" fn(*mut SDL_Window),
    pub get_window_size: unsafe extern "C" fn(*mut SDL_Window, *mut c_int, *mut c_int),
    pub show_cursor: unsafe extern "C" fn(c_int) -> c_int,
    pub gl_set_attribute: unsafe extern "C" fn(c_int, c_int) -> c_int,
    pub gl_create_context: unsafe extern "C" fn(*mut SDL_Window) -> SDL_GLContext,
    pub gl_delete_context: unsafe extern "C" fn(SDL_GLContext),
    pub gl_set_swap_interval: unsafe extern "C" fn(c_int) -> c_int,
    pub gl_swap_window: unsafe extern "C" fn(*mut SDL_Window),
    pub gl_get_proc_address: unsafe extern "C" fn(*const c_char) -> *mut c_void,
    pub gl_get_drawable_size: unsafe extern "C" fn(*mut SDL_Window, *mut c_int, *mut c_int),
    pub poll_event: unsafe extern "C" fn(*mut SDL_Event) -> c_int,
    pub open_audio_device: unsafe extern "C" fn(
        *const c_char,
        c_int,
        *const SDL_AudioSpec,
        *mut SDL_AudioSpec,
        c_int,
    ) -> SDL_AudioDeviceID,
    pub pause_audio_device: unsafe extern "C" fn(SDL_AudioDeviceID, c_int),
    pub close_audio_device: unsafe extern "C" fn(SDL_AudioDeviceID),
    pub num_joysticks: unsafe extern "C" fn() -> c_int,
    pub joystick_open: unsafe extern "C" fn(c_int) -> *mut SDL_Joystick,
    pub joystick_close: unsafe extern "C" fn(*mut SDL_Joystick),
    pub joystick_name: unsafe extern "C" fn(*mut SDL_Joystick) -> *const c_char,
}

unsafe impl Send for SdlLib {}
unsafe impl Sync for SdlLib {}

unsafe fn load_sym<T>(handle: *mut c_void, name: &[u8]) -> Result<T> {
    let ptr = libc::dlsym(handle, name.as_ptr() as *const c_char);
    if ptr.is_null() {
        let sym = std::str::from_utf8(&name[..name.len() - 1]).unwrap_or("?");
        anyhow::bail!("dlsym({sym}) failed in libSDL2");
    }
    Ok(std::mem::transmute_copy(&ptr))
}

impl SdlLib {
    pub fn load() -> Result<Self> {
        let candidates = [b"libSDL2-2.0.so.0\0".as_slice(), b"libSDL2.so\0".as_slice()];
        let mut handle = std::ptr::null_mut();
        for name in candidates {
            handle = unsafe { libc::dlopen(name.as_ptr() as *const c_char, libc::RTLD_LAZY) };
            if !handle.is_null() {
                break;
            }
        }
        let handle = NonNull::new(handle)
            .context("could not dlopen libSDL2-2.0.so.0 (install libsdl2 or run with --headless-out)")?;
        let raw = handle.as_ptr();
        unsafe {
            Ok(Self {
                handle,
                init: load_sym(raw, b"SDL_Init\0")?,
                quit: load_sym(raw, b"SDL_Quit\0")?,
                get_error: load_sym(raw, b"SDL_GetError\0")?,
                set_hint: load_sym(raw, b"SDL_SetHint\0")?,
                get_current_video_driver: load_sym(raw, b"SDL_GetCurrentVideoDriver\0")?,
                create_window: load_sym(raw, b"SDL_CreateWindow\0")?,
                destroy_window: load_sym(raw, b"SDL_DestroyWindow\0")?,
                get_window_size: load_sym(raw, b"SDL_GetWindowSize\0")?,
                show_cursor: load_sym(raw, b"SDL_ShowCursor\0")?,
                gl_set_attribute: load_sym(raw, b"SDL_GL_SetAttribute\0")?,
                gl_create_context: load_sym(raw, b"SDL_GL_CreateContext\0")?,
                gl_delete_context: load_sym(raw, b"SDL_GL_DeleteContext\0")?,
                gl_set_swap_interval: load_sym(raw, b"SDL_GL_SetSwapInterval\0")?,
                gl_swap_window: load_sym(raw, b"SDL_GL_SwapWindow\0")?,
                gl_get_proc_address: load_sym(raw, b"SDL_GL_GetProcAddress\0")?,
                gl_get_drawable_size: load_sym(raw, b"SDL_GL_GetDrawableSize\0")?,
                poll_event: load_sym(raw, b"SDL_PollEvent\0")?,
                open_audio_device: load_sym(raw, b"SDL_OpenAudioDevice\0")?,
                pause_audio_device: load_sym(raw, b"SDL_PauseAudioDevice\0")?,
                close_audio_device: load_sym(raw, b"SDL_CloseAudioDevice\0")?,
                num_joysticks: load_sym(raw, b"SDL_NumJoysticks\0")?,
                joystick_open: load_sym(raw, b"SDL_JoystickOpen\0")?,
                joystick_close: load_sym(raw, b"SDL_JoystickClose\0")?,
                joystick_name: load_sym(raw, b"SDL_JoystickName\0")?,
            })
        }
    }

    pub fn last_error(&self) -> String {
        unsafe {
            let p = (self.get_error)();
            if p.is_null() {
                String::new()
            } else {
                CStr::from_ptr(p).to_string_lossy().into_owned()
            }
        }
    }

    pub fn set_hint_str(&self, name: &str, value: &str) {
        if let (Ok(n), Ok(v)) = (CString::new(name), CString::new(value)) {
            unsafe {
                (self.set_hint)(n.as_ptr(), v.as_ptr());
            }
        }
    }
}

impl Drop for SdlLib {
    fn drop(&mut self) {
        unsafe {
            libc::dlclose(self.handle.as_ptr());
        }
    }
}

/// GLES 2.0 function table loaded via `SDL_GL_GetProcAddress`.
pub const GL_COLOR_BUFFER_BIT: u32 = 0x0000_4000;
pub const GL_TRIANGLE_STRIP: u32 = 0x0005;
pub const GL_TEXTURE_2D: u32 = 0x0DE1;
pub const GL_UNSIGNED_BYTE: u32 = 0x1401;
pub const GL_FLOAT: u32 = 0x1406;
pub const GL_UNSIGNED_SHORT_5_6_5: u32 = 0x8363;
pub const GL_RGB: u32 = 0x1907;
pub const GL_RGBA: u32 = 0x1908;
pub const GL_LUMINANCE: u32 = 0x1909;
pub const GL_TEXTURE_MAG_FILTER: u32 = 0x2800;
pub const GL_TEXTURE_MIN_FILTER: u32 = 0x2801;
pub const GL_TEXTURE_WRAP_S: u32 = 0x2802;
pub const GL_TEXTURE_WRAP_T: u32 = 0x2803;
pub const GL_NEAREST: i32 = 0x2600;
pub const GL_LINEAR: i32 = 0x2601;
pub const GL_CLAMP_TO_EDGE: i32 = 0x812F;
pub const GL_UNPACK_ALIGNMENT: u32 = 0x0CF5;
pub const GL_FRAGMENT_SHADER: u32 = 0x8B30;
pub const GL_VERTEX_SHADER: u32 = 0x8B31;
pub const GL_COMPILE_STATUS: u32 = 0x8B81;
pub const GL_LINK_STATUS: u32 = 0x8B82;
pub const GL_ARRAY_BUFFER: u32 = 0x8892;
pub const GL_STATIC_DRAW: u32 = 0x88E4;
pub const GL_DYNAMIC_DRAW: u32 = 0x88E8;
pub const GL_TEXTURE0: u32 = 0x84C0;
pub const GL_TEXTURE1: u32 = 0x84C1;
pub const GL_TEXTURE2: u32 = 0x84C2;
pub const GL_BLEND: u32 = 0x0BE2;
pub const GL_SRC_ALPHA: u32 = 0x0302;
pub const GL_ONE_MINUS_SRC_ALPHA: u32 = 0x0303;
pub const GL_RENDERER: u32 = 0x1F01;
pub const GL_VERSION: u32 = 0x1F02;

pub struct Gles2 {
    pub viewport: unsafe extern "C" fn(i32, i32, i32, i32),
    pub clear_color: unsafe extern "C" fn(f32, f32, f32, f32),
    pub clear: unsafe extern "C" fn(u32),
    pub enable: unsafe extern "C" fn(u32),
    pub disable: unsafe extern "C" fn(u32),
    pub blend_func: unsafe extern "C" fn(u32, u32),
    pub get_string: unsafe extern "C" fn(u32) -> *const u8,
    pub create_shader: unsafe extern "C" fn(u32) -> u32,
    pub shader_source: unsafe extern "C" fn(u32, i32, *const *const c_char, *const i32),
    pub compile_shader: unsafe extern "C" fn(u32),
    pub get_shader_iv: unsafe extern "C" fn(u32, u32, *mut i32),
    pub get_shader_info_log: unsafe extern "C" fn(u32, i32, *mut i32, *mut c_char),
    pub delete_shader: unsafe extern "C" fn(u32),
    pub create_program: unsafe extern "C" fn() -> u32,
    pub attach_shader: unsafe extern "C" fn(u32, u32),
    pub link_program: unsafe extern "C" fn(u32),
    pub get_program_iv: unsafe extern "C" fn(u32, u32, *mut i32),
    pub get_program_info_log: unsafe extern "C" fn(u32, i32, *mut i32, *mut c_char),
    pub use_program: unsafe extern "C" fn(u32),
    pub delete_program: unsafe extern "C" fn(u32),
    pub get_attrib_location: unsafe extern "C" fn(u32, *const c_char) -> i32,
    pub get_uniform_location: unsafe extern "C" fn(u32, *const c_char) -> i32,
    pub uniform_1i: unsafe extern "C" fn(i32, i32),
    pub uniform_4f: unsafe extern "C" fn(i32, f32, f32, f32, f32),
    pub gen_buffers: unsafe extern "C" fn(i32, *mut u32),
    pub bind_buffer: unsafe extern "C" fn(u32, u32),
    pub buffer_data: unsafe extern "C" fn(u32, isize, *const c_void, u32),
    pub buffer_sub_data: unsafe extern "C" fn(u32, isize, isize, *const c_void),
    pub delete_buffers: unsafe extern "C" fn(i32, *const u32),
    pub enable_vertex_attrib_array: unsafe extern "C" fn(u32),
    pub vertex_attrib_pointer: unsafe extern "C" fn(u32, i32, u32, u8, i32, *const c_void),
    pub gen_textures: unsafe extern "C" fn(i32, *mut u32),
    pub delete_textures: unsafe extern "C" fn(i32, *const u32),
    pub active_texture: unsafe extern "C" fn(u32),
    pub bind_texture: unsafe extern "C" fn(u32, u32),
    pub tex_parameter_i: unsafe extern "C" fn(u32, u32, i32),
    pub pixel_store_i: unsafe extern "C" fn(u32, i32),
    pub tex_image_2d:
        unsafe extern "C" fn(u32, i32, i32, i32, i32, i32, u32, u32, *const c_void),
    pub tex_sub_image_2d:
        unsafe extern "C" fn(u32, i32, i32, i32, i32, i32, u32, u32, *const c_void),
    pub draw_arrays: unsafe extern "C" fn(u32, i32, i32),
}

unsafe fn load_gl<T>(sdl: &SdlLib, name: &[u8]) -> Result<T> {
    let ptr = (sdl.gl_get_proc_address)(name.as_ptr() as *const c_char);
    if ptr.is_null() {
        let sym = std::str::from_utf8(&name[..name.len() - 1]).unwrap_or("?");
        anyhow::bail!("SDL_GL_GetProcAddress({sym}) returned null");
    }
    Ok(std::mem::transmute_copy(&ptr))
}

impl Gles2 {
    pub fn load(sdl: &SdlLib) -> Result<Self> {
        unsafe {
            Ok(Self {
                viewport: load_gl(sdl, b"glViewport\0")?,
                clear_color: load_gl(sdl, b"glClearColor\0")?,
                clear: load_gl(sdl, b"glClear\0")?,
                enable: load_gl(sdl, b"glEnable\0")?,
                disable: load_gl(sdl, b"glDisable\0")?,
                blend_func: load_gl(sdl, b"glBlendFunc\0")?,
                get_string: load_gl(sdl, b"glGetString\0")?,
                create_shader: load_gl(sdl, b"glCreateShader\0")?,
                shader_source: load_gl(sdl, b"glShaderSource\0")?,
                compile_shader: load_gl(sdl, b"glCompileShader\0")?,
                get_shader_iv: load_gl(sdl, b"glGetShaderiv\0")?,
                get_shader_info_log: load_gl(sdl, b"glGetShaderInfoLog\0")?,
                delete_shader: load_gl(sdl, b"glDeleteShader\0")?,
                create_program: load_gl(sdl, b"glCreateProgram\0")?,
                attach_shader: load_gl(sdl, b"glAttachShader\0")?,
                link_program: load_gl(sdl, b"glLinkProgram\0")?,
                get_program_iv: load_gl(sdl, b"glGetProgramiv\0")?,
                get_program_info_log: load_gl(sdl, b"glGetProgramInfoLog\0")?,
                use_program: load_gl(sdl, b"glUseProgram\0")?,
                delete_program: load_gl(sdl, b"glDeleteProgram\0")?,
                get_attrib_location: load_gl(sdl, b"glGetAttribLocation\0")?,
                get_uniform_location: load_gl(sdl, b"glGetUniformLocation\0")?,
                uniform_1i: load_gl(sdl, b"glUniform1i\0")?,
                uniform_4f: load_gl(sdl, b"glUniform4f\0")?,
                gen_buffers: load_gl(sdl, b"glGenBuffers\0")?,
                bind_buffer: load_gl(sdl, b"glBindBuffer\0")?,
                buffer_data: load_gl(sdl, b"glBufferData\0")?,
                buffer_sub_data: load_gl(sdl, b"glBufferSubData\0")?,
                delete_buffers: load_gl(sdl, b"glDeleteBuffers\0")?,
                enable_vertex_attrib_array: load_gl(sdl, b"glEnableVertexAttribArray\0")?,
                vertex_attrib_pointer: load_gl(sdl, b"glVertexAttribPointer\0")?,
                gen_textures: load_gl(sdl, b"glGenTextures\0")?,
                delete_textures: load_gl(sdl, b"glDeleteTextures\0")?,
                active_texture: load_gl(sdl, b"glActiveTexture\0")?,
                bind_texture: load_gl(sdl, b"glBindTexture\0")?,
                tex_parameter_i: load_gl(sdl, b"glTexParameteri\0")?,
                pixel_store_i: load_gl(sdl, b"glPixelStorei\0")?,
                tex_image_2d: load_gl(sdl, b"glTexImage2D\0")?,
                tex_sub_image_2d: load_gl(sdl, b"glTexSubImage2D\0")?,
                draw_arrays: load_gl(sdl, b"glDrawArrays\0")?,
            })
        }
    }

    pub fn string(&self, name: u32) -> String {
        unsafe {
            let p = (self.get_string)(name);
            if p.is_null() {
                "unknown".to_string()
            } else {
                CStr::from_ptr(p as *const c_char)
                    .to_string_lossy()
                    .into_owned()
            }
        }
    }
}
