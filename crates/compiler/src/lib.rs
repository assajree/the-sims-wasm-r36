//! Compile PE32 x86 images to WebAssembly, without filesystem or browser dependencies.

mod guestmem;
mod pe;
mod translate;
mod wasm;
mod x86;

#[cfg(feature = "browser")]
mod browser;
mod compiler;

pub use compiler::{Artifact, CompileError, Compiler, Metadata, ModuleMetadata};

mod profile;
pub use profile::complete_profile_json;

mod load;
pub use load::{LoadPlan, LoadSpan};
pub use pe::{ExportTarget, PeExport};

#[doc(hidden)]
pub fn promote_native_wasm_for_test(
    code: &[u8],
    block_trace_import: Option<u32>,
    allow_func_wide: bool,
    has_loops: bool,
) -> (Vec<u8>, Vec<(u32, u32)>) {
    translate::optimize::promote_native_wasm_for_test(
        code,
        block_trace_import,
        allow_func_wide,
        has_loops,
    )
}
