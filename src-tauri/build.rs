fn main() {
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        use sha2::{Digest, Sha256};
        let target = std::env::var("TARGET").unwrap();
        let path = format!("binaries/sing-box-{target}.exe");
        println!("cargo:rerun-if-changed={path}");
        let mut hash = Sha256::new();
        std::io::copy(
            &mut std::fs::File::open(path).expect("missing sing-box sidecar"),
            &mut hash,
        )
        .unwrap();
        println!("cargo:rustc-env=SING_BOX_SHA256={:x}", hash.finalize());
    }
    tauri_build::build()
}
