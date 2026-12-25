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
        println!("cargo:rerun-if-changed=src/content_blocker_macos.m");
        println!("cargo:rerun-if-env-changed=SDKROOT");
        println!("cargo:rerun-if-env-changed=MACOSX_DEPLOYMENT_TARGET");

        if let Ok(out_dir) = std::env::var("OUT_DIR") {
            let out_path = std::path::PathBuf::from(&out_dir);
            let auth_obj = out_path.join("os_auth_macos.o");
            let blocker_obj = out_path.join("content_blocker_macos.o");
            let lib_path = out_path.join("libcrown_macos_native.a");

            let target_arch = std::env::var("CARGO_CFG_TARGET_ARCH").unwrap_or_default();
            let sdkroot = std::env::var("SDKROOT").ok().filter(|v| !v.is_empty());
            let deploy_target = std::env::var("MACOSX_DEPLOYMENT_TARGET")
                .ok()
                .filter(|v| !v.is_empty());

            let compile_objc = |src: &str, obj: &std::path::Path| {
                let mut clang = std::process::Command::new("clang");
                clang.args([
                    "-O2",
                    "-fobjc-arc",
                    "-fstack-protector-strong",
                    "-Wall",
                    "-Werror=implicit-function-declaration",
                    "-c",
                    src,
                    "-o",
                ]);
                clang.arg(obj);
                if target_arch == "aarch64" {
                    clang.args(["-arch", "arm64"]);
                } else if target_arch == "x86_64" {
                    clang.args(["-arch", "x86_64"]);
                }
                if let Some(ref sdk) = sdkroot {
                    clang.args(["-isysroot", sdk]);
                }
                if let Some(ref min_ver) = deploy_target {
                    clang.arg(format!("-mmacosx-version-min={}", min_ver));
                }
                let status = clang
                    .status()
                    .unwrap_or_else(|e| panic!("Failed to invoke clang for {}: {}", src, e));
                assert!(status.success(), "clang failed compiling {}", src);
            };

            compile_objc("src/os_auth_macos.m", &auth_obj);
            compile_objc("src/content_blocker_macos.m", &blocker_obj);

            let ar_status = std::process::Command::new("ar")
                .args(["rcs"])
                .arg(&lib_path)
                .arg(&auth_obj)
                .arg(&blocker_obj)
                .status()
                .expect("Failed to invoke ar for macOS native helpers");
            assert!(ar_status.success(), "ar failed archiving macOS native helpers");

            println!("cargo:rustc-link-search=native={}", out_dir);
            println!("cargo:rustc-link-lib=static=crown_macos_native");
            println!("cargo:rustc-link-lib=framework=LocalAuthentication");
            println!("cargo:rustc-link-lib=framework=WebKit");
            println!("cargo:rustc-link-lib=framework=Foundation");
        }
    }
}
