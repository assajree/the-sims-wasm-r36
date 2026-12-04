//! Software DirectDraw: Rust-owned COM metadata and pixels, bulk guest locks and frames.
mod attachments;
mod blit_flags;
mod clipper;
mod com;
mod d3d;
mod dc;
mod device;
mod format;
mod palette;
mod raster;
mod surface;
#[cfg(test)]
#[path = "../../tests/unit/graphics/mod.rs"]
mod tests;
use crate::{
    modules::{ModuleCatalog, Symbol},
    Error, GuestMemory, Process, Result,
};
use std::{collections::BTreeMap, rc::Rc};
const INVALID: u32 = 0x80070057;
const NO_INTERFACE: u32 = 0x80004002;
const NOT_IMPLEMENTED: u32 = 0x80004001;
const BUSY: u32 = 0x887601ae;
const MAX_BYTES: usize = 64 * 1024 * 1024;
mod rc_vec_serde {
    use serde::{Deserialize, Deserializer, Serialize, Serializer};
    use std::rc::Rc;
    pub fn serialize<S: Serializer>(v: &Rc<Vec<u8>>, s: S) -> std::result::Result<S::Ok, S::Error> {
        v.as_ref().serialize(s)
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> std::result::Result<Rc<Vec<u8>>, D::Error> {
        Vec::<u8>::deserialize(d).map(Rc::new)
    }
}
mod palette_entries_serde {
    use serde::{Deserialize, Deserializer, Serialize, Serializer};
    pub fn serialize<S: Serializer>(v: &[[u8; 4]; 256], s: S) -> std::result::Result<S::Ok, S::Error> {
        v.as_slice().serialize(s)
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> std::result::Result<[[u8; 4]; 256], D::Error> {
        let vec = Vec::<[u8; 4]>::deserialize(d)?;
        let mut out = [[0u8; 4]; 256];
        for (dst, src) in out.iter_mut().zip(vec.into_iter()) {
            *dst = src;
        }
        Ok(out)
    }
}
mod opt_palette_entries_serde {
    use serde::{Deserialize, Deserializer, Serialize, Serializer};
    pub fn serialize<S: Serializer>(
        v: &Option<[[u8; 4]; 256]>,
        s: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        v.as_ref().map(|a| a.as_slice()).serialize(s)
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(
        d: D,
    ) -> std::result::Result<Option<[[u8; 4]; 256]>, D::Error> {
        let opt = Option::<Vec<[u8; 4]>>::deserialize(d)?;
        Ok(opt.map(|vec| {
            let mut out = [[0u8; 4]; 256];
            for (dst, src) in out.iter_mut().zip(vec.into_iter()) {
                *dst = src;
            }
            out
        }))
    }
}
#[derive(Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
enum Kind {
    Device(u32),
    Surface,
    Palette,
    Clipper,
    D3d(d3d::Interface),
}
#[derive(serde::Serialize, serde::Deserialize)]
struct Object {
    references: u32,
    kind: Kind,
}
fn default_true() -> bool {
    true
}
#[derive(Clone, serde::Serialize, serde::Deserialize)]
struct Surface {
    width: u32,
    height: u32,
    pitch: u32,
    format: format::Format,
    caps: u32,
    primary: bool,
    // Runtime writes go through pixels_mut/replace_pixels to invalidate the guest copy.
    #[serde(with = "rc_vec_serde")]
    pixels: Rc<Vec<u8>>,
    lock: Option<bool>,
    guest_pixels: u32,
    guest_pixels_current: bool,
    #[serde(default = "default_true")]
    host_pixels_current: bool,
    dc: u32,
    palette: u32,
    clipper: u32,
    back: u32,
    front: u32,
    depth: u32,
    pixel_format: Option<[u8; 32]>,
    source_key: Option<(u32, u32)>,
    destination_key: Option<(u32, u32)>,
    source_overlay_key: Option<(u32, u32)>,
    destination_overlay_key: Option<(u32, u32)>,
}
impl Surface {
    fn pixels_mut(&mut self) -> &mut Vec<u8> {
        self.guest_pixels_current = false;
        self.host_pixels_current = true;
        Rc::make_mut(&mut self.pixels)
    }

    fn replace_pixels(&mut self, pixels: Rc<Vec<u8>>) -> Rc<Vec<u8>> {
        self.guest_pixels_current = false;
        self.host_pixels_current = true;
        std::mem::replace(&mut self.pixels, pixels)
    }
}

#[derive(serde::Serialize, serde::Deserialize)]
struct Palette {
    flags: u32,
    count: usize,
    #[serde(with = "palette_entries_serde")]
    entries: [[u8; 4]; 256],
}
/// One completed frame; the host owns it after take_frame and can discard older frames.
pub struct Frame {
    pub width: u32,
    pub height: u32,
    pub pixels: Vec<u8>,
}
/// Completed image without RGB565 expansion; format is 16 (little-endian RGB565) or 32 (RGBA8).
pub struct PackedFrame {
    pub width: u32,
    pub height: u32,
    pub pitch: u32,
    pub format: u32,
    pub pixels: Rc<Vec<u8>>,
}
// Preserve the completed image and palette even if the surface is subsequently
// changed or released. Pixel conversion happens only when the host takes it.
#[derive(serde::Serialize, serde::Deserialize)]
struct PendingFrame {
    surface: Surface,
    #[serde(with = "opt_palette_entries_serde")]
    palette: Option<[[u8; 4]; 256]>,
    pixels: Vec<u8>,
}
#[derive(Default, serde::Serialize, serde::Deserialize)]
pub(crate) struct Graphics {
    d3d: d3d::State,
    objects: BTreeMap<u32, Object>,
    vtables: BTreeMap<String, u32>,
    devices: BTreeMap<u32, u32>,
    surfaces: BTreeMap<u32, Surface>,
    palettes: BTreeMap<u32, Palette>,
    clippers: BTreeMap<u32, clipper::Clipper>,
    #[serde(skip)]
    lazy_unlock: bool,
    display: crate::display::Display,
    cooperative: u32,
    frame: Option<PendingFrame>,
    // One retired, uniquely owned image can receive a subsequent full Unlock.
    // Never recycle a buffer still referenced by a surface or a returned frame.
    #[serde(skip)]
    recycled_pixels: Option<Vec<u8>>,
    enumeration_buffers: Vec<u32>,
}
impl Graphics {
    pub(crate) fn with_display(display: crate::display::Display) -> Self {
        Self {
            display,
            ..Self::default()
        }
    }
    pub(crate) fn display_handle(&self) -> crate::display::Display {
        self.display.clone()
    }
    pub(crate) fn set_display(&mut self, display: crate::display::Display) {
        self.display = display;
    }
    pub fn take_frame(&mut self) -> Option<Frame> {
        let PendingFrame {
            surface,
            palette,
            mut pixels,
        } = self.frame.take()?;
        let size = (surface.width as usize)
            .checked_mul(surface.height as usize)
            .and_then(|n| n.checked_mul(4))
            .filter(|&n| n <= MAX_BYTES)?;
        pixels.clear();
        if pixels.capacity() < size {
            pixels.try_reserve_exact(size).ok()?;
        }
        if surface.format == format::Format::new(16).unwrap() {
            let colors = &*format::RGB565;
            pixels.resize(size, 0);
            let width = surface.width as usize;
            for y in 0..surface.height as usize {
                let start = y * surface.pitch as usize;
                let source = &surface.pixels[start..start + width * 2];
                let destination = &mut pixels[y * width * 4..(y + 1) * width * 4];
                for (dst, src) in destination
                    .as_chunks_mut::<4>()
                    .0
                    .iter_mut()
                    .zip(source.as_chunks::<2>().0)
                {
                    *dst = colors[usize::from(u16::from_le_bytes(*src))];
                }
            }
        } else {
            for y in 0..surface.height {
                for x in 0..surface.width {
                    let value = format::read_pixel(&surface, x, y);
                    pixels.extend(surface.format.rgba(value, palette.as_ref()));
                }
            }
        }
        Some(Frame {
            width: surface.width,
            height: surface.height,
            pixels,
        })
    }
    pub fn take_packed_frame(&mut self) -> Option<PackedFrame> {
        if self.frame.as_ref()?.surface.format == format::Format::new(16).unwrap() {
            let surface = self.frame.take()?.surface;
            Some(PackedFrame {
                width: surface.width,
                height: surface.height,
                pitch: surface.pitch,
                format: 16,
                pixels: surface.pixels,
            })
        } else {
            self.take_frame().map(|frame| PackedFrame {
                width: frame.width,
                height: frame.height,
                pitch: frame.width * 4,
                format: 32,
                pixels: Rc::new(frame.pixels),
            })
        }
    }
    pub fn call<M: GuestMemory>(
        &mut self,
        process: &mut Process<M>,
        modules: &ModuleCatalog,
        name: &str,
        args: &[u32],
    ) -> Result<u32> {
        if name == "Surface_GetDDInterface" {
            if !self.surfaces.contains_key(&args[0]) {
                return Ok(INVALID);
            }
            if args[1] != 0 {
                let device = self.device(process, modules, 1)?;
                write_u32(process, args[1], device)?;
            }
            return Ok(0);
        }
        if name.ends_with("QueryInterface") {
            return self.query(process, modules, args);
        }
        if name.ends_with("AddRef") {
            return Ok(self.add_ref(args[0]));
        }
        if name.ends_with("Release") {
            return self.release(process, args[0]);
        }
        if name.starts_with("D3D") {
            return self.d3d_call(process, modules, name, args);
        }
        if name.starts_with("Clipper_") {
            return self.clipper_call(process, name, args);
        }
        if name.starts_with("Palette_") {
            return self.palette_call(process, name, args);
        }
        if name.starts_with("Surface_") {
            return self.surface_call(process, name, args);
        }
        self.device_call(process, modules, name, args)
    }
    pub(crate) fn set_lazy_unlock(&mut self, enabled: bool) {
        self.lazy_unlock = enabled;
    }

    pub(crate) fn sync_surface_from_guest<M: GuestMemory>(
        &mut self,
        p: &Process<M>,
        id: u32,
    ) -> Result<()> {
        let Some(s) = self.surfaces.get_mut(&id) else {
            return Ok(());
        };
        if s.host_pixels_current || s.guest_pixels == 0 {
            return Ok(());
        }
        s.guest_pixels_current = false;
        if Rc::strong_count(&s.pixels) > 1
            && self
                .recycled_pixels
                .as_ref()
                .is_some_and(|pixels| pixels.len() == s.pixels.len())
        {
            let mut pixels = self.recycled_pixels.take().unwrap();
            if let Err(error) = p.read(s.guest_pixels, &mut pixels) {
                self.recycled_pixels = Some(pixels);
                return Err(error);
            }
            s.pixels = Rc::new(pixels);
        } else {
            p.read(s.guest_pixels, Rc::make_mut(&mut s.pixels).as_mut_slice())?;
        }
        s.host_pixels_current = true;
        s.guest_pixels_current = true;
        Ok(())
    }

    pub(crate) fn sync_all_surfaces<M: GuestMemory>(&mut self, p: &Process<M>) -> Result<()> {
        let dirty: Vec<u32> = self
            .surfaces
            .iter()
            .filter(|(_, s)| !s.host_pixels_current && s.guest_pixels != 0)
            .map(|(&id, _)| id)
            .collect();
        for id in dirty {
            self.sync_surface_from_guest(p, id)?;
        }
        Ok(())
    }

    fn present(&mut self, id: u32) -> Result<()> {
        let Some(surface) = self.surfaces.get(&id) else {
            return Ok(());
        };
        if !surface.primary {
            return Ok(());
        }
        let palette = self.palettes.get(&surface.palette).map(|p| p.entries);
        let _size = (surface.width as usize)
            .checked_mul(surface.height as usize)
            .and_then(|n| n.checked_mul(4))
            .filter(|&n| n <= MAX_BYTES)
            .ok_or(Error::OutOfMemory)?;
        // Defer the 4-byte/pixel RGBA32 buffer reservation until `take_frame()` actually
        // needs RGBA conversion; `take_packed_frame()` on 16-bit RGB565 surfaces never
        // touches `PendingFrame.pixels` (avoids 1.92 MiB alloc/free churn every frame).
        let pixels = self
            .frame
            .as_mut()
            .map(|f| std::mem::take(&mut f.pixels))
            .unwrap_or_default();
        let previous = self.frame.replace(PendingFrame {
            surface: surface.clone(),
            palette,
            pixels,
        });
        if let Some(previous) = previous {
            if self.recycled_pixels.is_none() {
                self.recycled_pixels = Rc::try_unwrap(previous.surface.pixels).ok();
            }
        }
        Ok(())
    }
}
fn read_u32<M: GuestMemory>(process: &Process<M>, address: u32) -> Result<u32> {
    let mut b = [0; 4];
    process.read(address, &mut b)?;
    Ok(u32::from_le_bytes(b))
}
fn write_u32<M: GuestMemory>(process: &mut Process<M>, address: u32, value: u32) -> Result<()> {
    process.write(address, &value.to_le_bytes())
}
fn zero_bytes(size: usize) -> Result<Vec<u8>> {
    if size > MAX_BYTES {
        return Err(Error::OutOfMemory);
    }
    let mut bytes = Vec::new();
    bytes
        .try_reserve_exact(size)
        .map_err(|_| Error::OutOfMemory)?;
    bytes.resize(size, 0);
    Ok(bytes)
}
