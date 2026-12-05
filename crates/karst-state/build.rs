use std::env;
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-env-changed=PKG_CONFIG_PATH");
    println!("cargo:rerun-if-env-changed=KARST_SQLITE_STATIC");
    println!("cargo:rerun-if-env-changed=KARST_SQLITE_LIB_DIR");

    if let Ok(dir) = env::var("KARST_SQLITE_LIB_DIR") {
        let trimmed = dir.trim();
        if !trimmed.is_empty() {
            println!("cargo:rustc-link-search=native={trimmed}");
        }
    } else if let Ok(out) = Command::new("pkg-config")
        .args(["--libs-only-L", "sqlite3"])
        .output()
    {
        if out.status.success() {
            let stdout = String::from_utf8_lossy(&out.stdout);
            for token in stdout.split_whitespace() {
                if let Some(dir) = token.strip_prefix("-L") {
                    println!("cargo:rustc-link-search=native={dir}");
                }
            }
        }
    }

    let force_static = env::var("KARST_SQLITE_STATIC")
        .map(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes"))
        .unwrap_or(false);
    let is_musl = env::var("CARGO_CFG_TARGET_ENV")
        .map(|v| v == "musl")
        .unwrap_or(false);

    if force_static || is_musl {
        println!("cargo:rustc-link-lib=static=sqlite3");
    } else {
        println!("cargo:rustc-link-lib=sqlite3");
    }
}
