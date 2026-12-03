//! Original GDI handle/selection contracts; no unimplemented font or bitmap drawing is advertised.
use super::*;
use crate::{Error, GuestMemory, Process, Result};
impl Gdi {
    pub(super) fn new_object(&mut self, object: objects::Object) -> Result<u32> {
        if self.objects.len() >= 4096 {
            return Err(Error::OutOfMemory);
        }
        self.object_serial = self
            .object_serial
            .checked_add(1)
            .filter(|n| *n < 0x1000000)
            .ok_or(Error::OutOfMemory)?;
        let handle = 0x0f000000 | self.object_serial;
        self.objects.insert(handle, object);
        Ok(handle)
    }
    pub fn compatibility<M: GuestMemory>(
        &mut self,
        p: &mut Process<M>,
        name: &str,
        a: &[u32],
        thread: u32,
    ) -> Result<u32> {
        match name {
            "CreateDIBSection" => self.create_dib(p, a),
            "CreateCompatibleDC" => {
                let handle = self
                    .acquire(0, thread)
                    .map_err(|e| Error::Host(format!("DC allocation error {e}")))?;
                self.contexts.get_mut(&handle).unwrap().compatible = true;
                Ok(handle)
            }
            "DeleteDC" => {
                if self.contexts.get(&a[0]).is_some_and(|dc| dc.compatible) {
                    self.contexts.remove(&a[0]);
                    Ok(1)
                } else {
                    Ok(0)
                }
            }
            "SelectObject" => {
                let fallback = self.stock_object(4).map_err(|_| Error::InvalidAllocation)?;
                enum Slot {
                    Bitmap,
                    Font,
                    Brush,
                    Pen,
                    Other,
                }
                let slot = match self.objects.get(&a[1]) {
                    Some(objects::Object::Bitmap(_)) => Slot::Bitmap,
                    Some(objects::Object::Font(_)) => Slot::Font,
                    Some(objects::Object::Brush { .. }) => Slot::Brush,
                    Some(objects::Object::Pen { .. }) => Slot::Pen,
                    _ => Slot::Other,
                };
                let Some(dc) = self.contexts.get_mut(&a[0]) else {
                    return Ok(0);
                };
                let target = match slot {
                    Slot::Bitmap => &mut dc.selected_bitmap,
                    Slot::Font => &mut dc.selected_font,
                    Slot::Brush => &mut dc.selected_brush,
                    Slot::Pen => &mut dc.selected_pen,
                    Slot::Other => &mut dc.selected,
                };
                let previous = if *target == 0 { fallback } else { *target };
                if a[1] != 0 {
                    *target = a[1];
                }
                Ok(previous)
            }
            "CreateFontA" => {
                let face_name = if a.get(13).copied().unwrap_or(0) != 0 {
                    p.read_c_string(a[13], 64)
                        .map(|b| String::from_utf8_lossy(&b).into_owned())
                        .unwrap_or_default()
                } else {
                    String::new()
                };
                let spec = objects::FontSpec {
                    height: a.first().copied().unwrap_or(0) as i32,
                    width: a.get(1).copied().unwrap_or(0) as i32,
                    weight: a.get(4).copied().unwrap_or(400) as i32,
                    italic: a.get(5).copied().unwrap_or(0) != 0,
                    underline: a.get(6).copied().unwrap_or(0) != 0,
                    charset: a.get(8).copied().unwrap_or(0),
                    face_name,
                };
                self.new_object(objects::Object::Font(spec))
            }
            "CreateSolidBrush" => self.new_object(objects::Object::Brush {
                style: 0,
                color: a[0],
            }),
            "UnrealizeObject" => Ok(1),
            "GetSystemPaletteEntries" => Ok(0),
            "DPtoLP" => Ok(u32::from(a[2] == 0 || a[1] != 0)),
            _ => Err(Error::Host(format!(
                "unknown GDI compatibility call {name}"
            ))),
        }
    }
}
