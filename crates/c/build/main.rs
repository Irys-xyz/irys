//! Builds the CUDA packer (`nvidia` feature). Without the feature there is nothing to compile:
//! CPU packing is Rust (`src/capacity_single.rs`).

#[cfg(feature = "nvidia")]
mod capacity;
#[cfg(feature = "nvidia")]
mod cargo_callbacks;

fn main() {
    // Without this (or the CUDA sources' rerun-if-changed lines), cargo reruns the script
    // whenever any file in the package changes.
    #[cfg(not(feature = "nvidia"))]
    println!("cargo:rerun-if-changed=build/main.rs");
    #[cfg(feature = "nvidia")]
    build_cuda();
}

#[cfg(feature = "nvidia")]
fn build_cuda() {
    use std::{env, path::PathBuf};

    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
    let c_src = manifest_dir.join("c_src");

    // Watch individual files instead of the directory.
    // Directory-level watches use mtime which can change even when rsync
    // doesn't modify any files, triggering unnecessary full rebuilds.
    // Emit them sorted and relative to the package root (cargo resolves them there):
    // cargo fingerprints this list in order, and both read_dir order and absolute
    // paths differ between checkouts, so a target/ copied between worktrees would
    // rerun this script and rebuild everything that depends on irys-c.
    let mut sources: Vec<PathBuf> = std::fs::read_dir(&c_src)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    sources.sort();
    for path in &sources {
        let rel = path.strip_prefix(&manifest_dir).unwrap_or(path);
        println!("cargo:rerun-if-changed={}", rel.display());
    }

    capacity::build_capacity_cuda(&c_src);
    capacity::bind_capacity_cuda(&c_src);
    link_cuda()
}

#[cfg(feature = "nvidia")]
fn link_cuda() {
    {
        // Try to find CUDA in common locations
        let cuda_paths = vec![
            "/usr/local/cuda/lib64",
            "/usr/lib/x86_64-linux-gnu",
            "/opt/cuda/lib64",
        ];

        let mut found = false;
        for path in &cuda_paths {
            if std::path::Path::new(path).exists() {
                println!("cargo:rustc-link-search=native={}", path);
                found = true;
                break;
            }
        }

        // Also check CUDA_PATH environment variable
        if let Ok(cuda_path) = std::env::var("CUDA_PATH") {
            println!("cargo:rustc-link-search=native={}/lib64", cuda_path);
            found = true;
        }

        if !found {
            println!(
                "cargo:warning=CUDA library path not found in standard locations. Set CUDA_PATH or add -L flag manually."
            );
        }

        println!("cargo:rustc-link-lib=cudart");
        println!("cargo:rerun-if-env-changed=CUDA_PATH");
    }
}
