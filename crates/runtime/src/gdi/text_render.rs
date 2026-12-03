//! Pluggable GDI text shaping & rasterization contract (used for Thai / Unicode DrawTextA).

#[derive(Debug, Clone)]
pub struct DrawTextRequest<'a> {
    pub text: &'a str,
    pub font_height: i32,
    pub font_weight: i32,
    pub font_italic: bool,
    pub font_charset: u32,
    pub font_face: &'a str,
    pub rect: [i32; 4],
    pub flags: u32,
    pub calc_only: bool,
}

#[derive(Debug, Clone, Default)]
pub struct DrawTextOutput {
    pub width: i32,
    pub height: i32,
    pub origin_x: i32,
    pub origin_y: i32,
    pub buf_width: u32,
    pub buf_height: u32,
    pub alpha: Vec<u8>,
}

pub trait TextRenderer: Send + Sync {
    fn draw_text(&self, req: &DrawTextRequest<'_>) -> DrawTextOutput;
}
