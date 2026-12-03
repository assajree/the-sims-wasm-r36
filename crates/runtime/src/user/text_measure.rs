//! DrawTextA measurement and optional host-backed GDI text rasterization (Thai / Unicode).
use super::*;
use crate::gdi::DrawTextRequest;

fn strip_prefix(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '&' {
            if let Some(&next) = chars.peek() {
                if next == '&' {
                    out.push('&');
                    chars.next();
                }
                // Otherwise skip single '&' mnemonic prefix.
            }
        } else {
            out.push(c);
        }
    }
    out
}

pub(super) fn draw_text<M: GuestMemory>(
    user: &User,
    process: &mut Process<M>,
    a: &[u32],
) -> Result<u32> {
    let count = a[2] as i32;
    if count == 0 {
        return Ok(0);
    }
    if a[1] == 0 {
        return Ok(16);
    }
    let limit = if count == -1 {
        65536
    } else {
        count.max(0) as u32
    };
    if limit > 1_048_576 {
        return Err(Error::InvalidRange);
    }
    let mut text = Vec::new();
    while text.len() < limit as usize {
        let address = a[1]
            .checked_add(text.len() as u32)
            .ok_or(Error::InvalidRange)?;
        let mut bytes = [0; 128];
        let count = bytes.len().min(limit as usize - text.len());
        let count = if process.read(address, &mut bytes[..count]).is_ok() {
            count
        } else {
            process.read(address, &mut bytes[..1])?;
            1
        };
        if let Some(end) = bytes[..count].iter().position(|b| *b == 0) {
            text.extend_from_slice(&bytes[..end]);
            break;
        }
        text.extend_from_slice(&bytes[..count]);
    }
    let flags = a[4];
    let calculate = flags & 0x400 != 0;

    if let Some(renderer) = user.text_renderer.as_ref() {
        let (bmp, font, text_color, bk_color, bk_opaque) = user
            .gdi
            .draw_text_context(a[0])
            .unwrap_or((None, Default::default(), 0, 0x00ff_ffff, false));
        let cp = if user.ansi_codepage == 874 || font.charset == 222 {
            874
        } else {
            1252
        };
        let decoded = crate::kernel::decode_ansi_bytes(&text, cp);
        let prepared = if flags & 0x0800 != 0 {
            decoded
        } else {
            strip_prefix(&decoded)
        };
        let raw_rect = if a[3] != 0 {
            words::<_, 4>(process, a[3])?
        } else {
            [0; 4]
        };
        let rect = [
            raw_rect[0] as i32,
            raw_rect[1] as i32,
            raw_rect[2] as i32,
            raw_rect[3] as i32,
        ];
        let req = DrawTextRequest {
            text: &prepared,
            font_height: font.height,
            font_weight: font.weight,
            font_italic: font.italic,
            font_charset: font.charset,
            font_face: &font.face_name,
            rect,
            flags,
            calc_only: calculate || bmp.is_none(),
        };
        let out = renderer.draw_text(&req);
        if calculate && a[3] != 0 {
            write_words(
                process,
                a[3],
                &[
                    rect[0] as u32,
                    rect[1] as u32,
                    rect[0].wrapping_add(out.width) as u32,
                    rect[1].wrapping_add(out.height) as u32,
                ],
            )?;
        } else if !calculate {
            if let Some(bitmap) = bmp {
                bitmap.blit_text(
                    process,
                    rect,
                    flags,
                    text_color,
                    bk_color,
                    bk_opaque,
                    &out,
                )?;
            }
        }
        return Ok(out.height.max(1) as u32);
    }

    let single = flags & 0x20 != 0;
    let (mut lines, mut widest, mut columns, mut offset) = (1u32, 0u32, 0u32, 0);
    while offset < text.len() {
        let ch = text[offset];
        if !single && matches!(ch, 10 | 13) {
            widest = widest.max(columns);
            if offset + 1 < text.len()
                && text[offset + 1] != ch
                && matches!(text[offset + 1], 10 | 13)
            {
                offset += 1;
            }
            lines += 1;
            columns = 0;
        } else {
            columns += 1;
        }
        offset += 1;
    }
    widest = widest.max(columns);
    let height = if text.is_empty() {
        u32::from(single) * 16
    } else {
        lines * 16
    };
    if calculate {
        let [left, top, _, _] = words::<_, 4>(process, a[3])?;
        write_words(
            process,
            a[3],
            &[
                left,
                top,
                left.wrapping_add(widest * 8),
                top.wrapping_add(height),
            ],
        )?;
    }
    Ok(if text.is_empty() { 16 } else { height })
}
