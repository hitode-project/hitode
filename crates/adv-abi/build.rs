//! Keep the checked-in ABI tables readable and compress only the embedded copies.
use std::{env, fs, path::PathBuf};

fn main() {
    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    for name in [
        "signatures",
        "com",
        "constants",
        "system-exports",
        "import-ordinals",
    ] {
        let path = format!("../../data/abi/{name}.tsv");
        println!("cargo:rerun-if-changed={path}");
        let text = fs::read_to_string(path).unwrap();
        let packed = miniz_oxide::deflate::compress_to_vec_zlib(text.as_bytes(), 9);
        let decoded = miniz_oxide::inflate::decompress_to_vec_zlib(&packed).unwrap();
        assert_eq!(text.as_bytes(), decoded, "{name} metadata");
        fs::write(out.join(format!("{name}.zlib")), packed).unwrap();
    }
}
