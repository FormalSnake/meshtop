//! Compiles the shader to SPIR-V, so that no machine needs a shader compiler.

use std::{env, fs, path::Path};

use naga::{
    back::spv,
    valid::{Capabilities, ValidationFlags, Validator},
};

fn main() {
    const SHADER: &str = "src/linux/convert.wgsl";
    println!("cargo::rerun-if-changed={SHADER}");
    let source = fs::read_to_string(SHADER).unwrap();
    let module = naga::front::wgsl::parse_str(&source).unwrap_or_else(|e| panic!("{}", e.emit_to_string(&source)));
    let info = Validator::new(ValidationFlags::all(), Capabilities::empty()).validate(&module).unwrap();
    let words = spv::write_vec(&module, &info, &spv::Options::default(), None).unwrap();
    let bytes: Vec<u8> = words.into_iter().flat_map(u32::to_ne_bytes).collect();
    fs::write(Path::new(&env::var("OUT_DIR").unwrap()).join("convert.spv"), bytes).unwrap();
}
