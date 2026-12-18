//! In-game Graphic Options & Live Picture-in-Picture (PiP) configuration bridge.
//!
//! Maps `sims.cfg` keys (`SIMS_GFX_*`) to `Sims.exe` command-line flags
//! (`cOptionsMgr::ParseCommandLine` at `0x4e69a6`) and reads back any in-game
//! changes from guest memory on clean exit to persist them into `sims.cfg`.

use std::io;
use std::path::Path;

/// Detail level for Terrain (`-terrdtl`) and Character (`-chardtl`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DetailLevel {
    Low = 0,
    Med = 1,
    High = 2,
}

impl DetailLevel {
    pub fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "low" | "0" => Self::Low,
            "high" | "2" => Self::High,
            _ => Self::Med,
        }
    }

    pub fn parse_char_default_low(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "med" | "medium" | "1" => Self::Med,
            "high" | "2" => Self::High,
            _ => Self::Low,
        }
    }

    pub fn from_u32(val: u32) -> Option<Self> {
        match val {
            0 => Some(Self::Low),
            1 => Some(Self::Med),
            2 => Some(Self::High),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Low => "low",
            Self::Med => "med",
            Self::High => "high",
        }
    }
}

/// In-game graphic options + Live PiP toggle.
///
/// Defaults match the R36H reference configuration:
/// - Shadows: OFF (`0`)
/// - Lighting: OFF (`0`)
/// - UI Transparency: OFF (`0`)
/// - Terrain Detail: Medium (`med`)
/// - Character Detail: Low (`low`)
/// - Live PiP: OFF (`0`)
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GfxOptions {
    pub shadows: bool,
    pub lighting: bool,
    pub trans_ui: bool,
    pub terrain: DetailLevel,
    pub character: DetailLevel,
    pub live_pip: bool,
}

impl Default for GfxOptions {
    fn default() -> Self {
        Self {
            shadows: false,
            lighting: false,
            trans_ui: false,
            terrain: DetailLevel::Med,
            character: DetailLevel::Low,
            live_pip: false,
        }
    }
}

impl GfxOptions {
    pub fn parse_bool_flag(raw: &str) -> bool {
        matches!(
            raw.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "on" | "yes"
        )
    }

    /// Format as `Sims.exe` command-line flags for `cOptionsMgr::ParseCommandLine`.
    pub fn to_cli_flags(self) -> String {
        let on_off = |b: bool| if b { "on" } else { "off" };
        format!(
            "-shadows {} -lighting {} -transui {} -terrdtl {} -chardtl {} -livepip {}",
            on_off(self.shadows),
            on_off(self.lighting),
            on_off(self.trans_ui),
            self.terrain.as_str(),
            self.character.as_str(),
            on_off(self.live_pip),
        )
    }

    /// Compact canonical signature stored in `SnapshotHeader` to detect config changes.
    pub fn signature(self) -> String {
        let bit = |b: bool| if b { '1' } else { '0' };
        format!(
            "{},{},{},{},{},{}",
            bit(self.shadows),
            bit(self.lighting),
            bit(self.trans_ui),
            self.terrain.as_str(),
            self.character.as_str(),
            bit(self.live_pip),
        )
    }
}

// Verified `Sims.exe` (Complete Collection v1.9.1.0) guest virtual addresses:
const VA_SHADOWS: usize = 0x006f_0138;
const VA_LIGHTING: usize = 0x006f_013a;
const VA_OPTIONS_MGR_TRANS_UI: usize = 0x006f_25d9; // cOptionsMgr (0x6f25d8) + 0x1
const VA_OPTIONS_MGR_LIVE_PIP: usize = 0x006f_25dc; // cOptionsMgr (0x6f25d8) + 0x4
const VA_CHAR_DETAIL: usize = 0x006d_6360;
const VA_G_P_APP: usize = 0x006e_486c;

fn read_u8(mem: &[u8], addr: usize) -> Option<u8> {
    mem.get(addr).copied()
}

fn read_u32(mem: &[u8], addr: usize) -> Option<u32> {
    let bytes = mem.get(addr..addr.checked_add(4)?)?;
    Some(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
}

/// Read current Graphic Options & Live PiP state from `Sims.exe` guest memory.
///
/// Falls back to `fallback.terrain` if the terrain manager pointer is not yet initialized
/// (e.g., before entering a Lot or when terrain detail is `-1`).
pub fn read_from_guest_memory(mem: &[u8], fallback: GfxOptions) -> Option<GfxOptions> {
    let shadows = read_u8(mem, VA_SHADOWS)? != 0;
    let lighting = read_u8(mem, VA_LIGHTING)? != 0;
    let trans_ui = read_u8(mem, VA_OPTIONS_MGR_TRANS_UI)? != 0;
    let live_pip = read_u8(mem, VA_OPTIONS_MGR_LIVE_PIP)? != 0;
    let char_raw = read_u32(mem, VA_CHAR_DETAIL)?;
    let character = DetailLevel::from_u32(char_raw).unwrap_or(fallback.character);

    let terrain = (|| -> Option<DetailLevel> {
        let app = read_u32(mem, VA_G_P_APP)? as usize;
        if app == 0 {
            return None;
        }
        let lot_view = read_u32(mem, app.checked_add(0x20)?)? as usize;
        if lot_view == 0 {
            return None;
        }
        let terrain_mgr = read_u32(mem, lot_view.checked_add(0x18)?)? as usize;
        if terrain_mgr == 0 {
            return None;
        }
        let raw = read_u32(mem, terrain_mgr.checked_add(0xcc)?)?;
        DetailLevel::from_u32(raw)
    })()
    .unwrap_or(fallback.terrain);

    Some(GfxOptions {
        shadows,
        lighting,
        trans_ui,
        terrain,
        character,
        live_pip,
    })
}

/// Write Graphic Options & Live PiP state directly into `Sims.exe` guest memory
/// (used right after restoring `warmboot.snap` so config changes take effect without cold boot).
pub fn write_to_guest_memory(mem: &mut [u8], opts: GfxOptions) {
    if let Some(b) = mem.get_mut(VA_SHADOWS) {
        *b = u8::from(opts.shadows);
    }
    if let Some(b) = mem.get_mut(VA_LIGHTING) {
        *b = u8::from(opts.lighting);
    }
    if let Some(b) = mem.get_mut(VA_OPTIONS_MGR_TRANS_UI) {
        *b = u8::from(opts.trans_ui);
    }
    if let Some(b) = mem.get_mut(VA_OPTIONS_MGR_LIVE_PIP) {
        *b = u8::from(opts.live_pip);
    }
    if let Some(dst) = mem.get_mut(VA_CHAR_DETAIL..VA_CHAR_DETAIL + 4) {
        dst.copy_from_slice(&(opts.character as u32).to_le_bytes());
    }
    if let Some(terrain_mgr) = (|| -> Option<usize> {
        let app = read_u32(mem, VA_G_P_APP)? as usize;
        if app == 0 {
            return None;
        }
        let lot_view = read_u32(mem, app.checked_add(0x20)?)? as usize;
        if lot_view == 0 {
            return None;
        }
        let tm = read_u32(mem, lot_view.checked_add(0x18)?)? as usize;
        (tm != 0).then_some(tm)
    })() {
        if let Some(off) = terrain_mgr.checked_add(0xcc) {
            if let Some(dst) = mem.get_mut(off..off + 4) {
                dst.copy_from_slice(&(opts.terrain as u32).to_le_bytes());
            }
        }
    }
}

/// Update `SIMS_GFX_*` keys in-place in `sims.cfg`, preserving all comments and other keys.
pub fn persist_gfx_options_in_cfg(path: &Path, opts: GfxOptions) -> io::Result<()> {
    let bit = |b: bool| if b { "1" } else { "0" };
    let pairs: [(&str, String); 6] = [
        ("SIMS_GFX_SHADOWS", format!("SIMS_GFX_SHADOWS=\"{}\"", bit(opts.shadows))),
        ("SIMS_GFX_LIGHTING", format!("SIMS_GFX_LIGHTING=\"{}\"", bit(opts.lighting))),
        ("SIMS_GFX_TRANS_UI", format!("SIMS_GFX_TRANS_UI=\"{}\"", bit(opts.trans_ui))),
        ("SIMS_GFX_TERRAIN", format!("SIMS_GFX_TERRAIN=\"{}\"", opts.terrain.as_str())),
        ("SIMS_GFX_CHAR", format!("SIMS_GFX_CHAR=\"{}\"", opts.character.as_str())),
        ("SIMS_GFX_PIP", format!("SIMS_GFX_PIP=\"{}\"", bit(opts.live_pip))),
    ];

    let content = match std::fs::read_to_string(path) {
        Ok(c) => c,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            let mut out = pairs
                .iter()
                .map(|(_, line)| line.as_str())
                .collect::<Vec<_>>()
                .join("\n");
            out.push('\n');
            return std::fs::write(path, out);
        }
        Err(e) => return Err(e),
    };

    let mut seen = [false; 6];
    let mut out_lines: Vec<String> = Vec::new();
    for line in content.lines() {
        let trimmed = line.trim_start();
        let mut matched = false;
        for (idx, (key, new_line)) in pairs.iter().enumerate() {
            if trimmed.starts_with(key) && trimmed[key.len()..].starts_with('=') {
                out_lines.push(new_line.clone());
                seen[idx] = true;
                matched = true;
                break;
            }
        }
        if !matched {
            out_lines.push(line.to_string());
        }
    }

    for (idx, (_, new_line)) in pairs.iter().enumerate() {
        if !seen[idx] {
            out_lines.push(new_line.clone());
        }
    }

    let mut out = out_lines.join("\n");
    out.push('\n');
    std::fs::write(path, out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_match_reference_screenshot_and_pip_off() {
        let opts = GfxOptions::default();
        assert!(!opts.shadows);
        assert!(!opts.lighting);
        assert!(!opts.trans_ui);
        assert_eq!(opts.terrain, DetailLevel::Med);
        assert_eq!(opts.character, DetailLevel::Low);
        assert!(!opts.live_pip);
        assert_eq!(
            opts.to_cli_flags(),
            "-shadows off -lighting off -transui off -terrdtl med -chardtl low -livepip off"
        );
        assert_eq!(opts.signature(), "0,0,0,med,low,0");
    }

    #[test]
    fn parse_variants_and_signature() {
        let opts = GfxOptions {
            shadows: GfxOptions::parse_bool_flag("1"),
            lighting: GfxOptions::parse_bool_flag("on"),
            trans_ui: GfxOptions::parse_bool_flag("true"),
            terrain: DetailLevel::parse("high"),
            character: DetailLevel::parse_char_default_low("med"),
            live_pip: GfxOptions::parse_bool_flag("yes"),
        };
        assert_eq!(
            opts.to_cli_flags(),
            "-shadows on -lighting on -transui on -terrdtl high -chardtl med -livepip on"
        );
        assert_eq!(opts.signature(), "1,1,1,high,med,1");
    }

    #[test]
    fn read_from_guest_memory_reads_all_six_fields() {
        let mut mem = vec![0u8; 0x0070_0000];
        mem[VA_SHADOWS] = 1;
        mem[VA_LIGHTING] = 0;
        mem[VA_OPTIONS_MGR_TRANS_UI] = 1;
        mem[VA_OPTIONS_MGR_LIVE_PIP] = 1;
        mem[VA_CHAR_DETAIL..VA_CHAR_DETAIL + 4].copy_from_slice(&2u32.to_le_bytes());

        // Pointer chain: [0x6e486c] -> 0x10000, [0x10020] -> 0x20000, [0x20018] -> 0x30000, [0x300cc] -> 2
        mem[VA_G_P_APP..VA_G_P_APP + 4].copy_from_slice(&0x0001_0000u32.to_le_bytes());
        mem[0x0001_0020..0x0001_0024].copy_from_slice(&0x0002_0000u32.to_le_bytes());
        mem[0x0002_0018..0x0002_001c].copy_from_slice(&0x0003_0000u32.to_le_bytes());
        mem[0x0003_00cc..0x0003_00d0].copy_from_slice(&2u32.to_le_bytes());

        let parsed = read_from_guest_memory(&mem, GfxOptions::default()).unwrap();
        assert!(parsed.shadows);
        assert!(!parsed.lighting);
        assert!(parsed.trans_ui);
        assert!(parsed.live_pip);
        assert_eq!(parsed.character, DetailLevel::High);
        assert_eq!(parsed.terrain, DetailLevel::High);

        let new_opts = GfxOptions {
            shadows: false,
            lighting: true,
            trans_ui: false,
            terrain: DetailLevel::Low,
            character: DetailLevel::Med,
            live_pip: false,
        };
        write_to_guest_memory(&mut mem, new_opts);
        let roundtrip = read_from_guest_memory(&mem, GfxOptions::default()).unwrap();
        assert_eq!(roundtrip, new_opts);
    }

    #[test]
    fn persist_gfx_options_updates_in_place_and_preserves_comments() {
        let dir = std::env::temp_dir().join(format!("sims_gfx_cfg_test_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let cfg = dir.join("sims.cfg");
        std::fs::write(
            &cfg,
            "# Comment\nSIMS_LANG=\"Thai\"\nSIMS_GFX_SHADOWS=\"0\"\nSIMS_GFX_TERRAIN=\"med\"\n",
        )
        .unwrap();

        let opts = GfxOptions {
            shadows: true,
            lighting: false,
            trans_ui: true,
            terrain: DetailLevel::High,
            character: DetailLevel::Low,
            live_pip: true,
        };
        persist_gfx_options_in_cfg(&cfg, opts).unwrap();

        let updated = std::fs::read_to_string(&cfg).unwrap();
        assert!(updated.contains("# Comment\n"));
        assert!(updated.contains("SIMS_LANG=\"Thai\"\n"));
        assert!(updated.contains("SIMS_GFX_SHADOWS=\"1\"\n"));
        assert!(updated.contains("SIMS_GFX_LIGHTING=\"0\"\n"));
        assert!(updated.contains("SIMS_GFX_TRANS_UI=\"1\"\n"));
        assert!(updated.contains("SIMS_GFX_TERRAIN=\"high\"\n"));
        assert!(updated.contains("SIMS_GFX_CHAR=\"low\"\n"));
        assert!(updated.contains("SIMS_GFX_PIP=\"1\"\n"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
