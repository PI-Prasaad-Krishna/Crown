fn main() {
    tauri_build::build();

    let target_os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    if target_os == "windows" {
        if let Ok(out_dir) = std::env::var("OUT_DIR") {
            for name in ["libresource.a", "resource.lib"] {
                let res_path = std::path::Path::new(&out_dir).join(name);
                if res_path.exists() {
                    println!("cargo:rustc-link-arg-tests={}", res_path.display());
                    break;
                }
            }
        }
    } else if target_os == "macos" {
        println!("cargo:rerun-if-changed=src/os_auth_macos.m");
        if let Ok(out_dir) = std::env::var("OUT_DIR") {
            let out_path = std::path::PathBuf::from(&out_dir);
            let obj_path = out_path.join("os_auth_macos.o");
            let lib_path = out_path.join("libcrown_os_auth_macos.a");

            let mut clang = std::process::Command::new("clang");
            clang.args(["-fobjc-arc", "-c", "src/os_auth_macos.m", "-o"]);
            clang.arg(&obj_path);

            let target_arch = std::env::var("CARGO_CFG_TARGET_ARCH").unwrap_or_default();
            if target_arch == "aarch64" {
                clang.args(["-arch", "arm64"]);
            } else if target_arch == "x86_64" {
                clang.args(["-arch", "x86_64"]);
            }

            let status = clang
                .status()
                .expect("Failed to invoke clang for macOS LocalAuthentication helper");
            assert!(status.success(), "clang failed compiling src/os_auth_macos.m");

            let ar_status = std::process::Command::new("ar")
                .args(["rcs"])
                .arg(&lib_path)
                .arg(&obj_path)
                .status()
                .expect("Failed to invoke ar for macOS LocalAuthentication helper");
            assert!(ar_status.success(), "ar failed archiving os_auth_macos.o");

            println!("cargo:rustc-link-search=native={}", out_dir);
            println!("cargo:rustc-link-lib=static=crown_os_auth_macos");
            println!("cargo:rustc-link-lib=framework=LocalAuthentication");
            println!("cargo:rustc-link-lib=framework=Foundation");
        }
    }
}
