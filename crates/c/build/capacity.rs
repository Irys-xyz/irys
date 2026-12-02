use crate::cargo_callbacks::RelativeCargoCallbacks;
use std::{
    env,
    path::{Path, PathBuf},
};

pub(crate) fn build_capacity_cuda(c_src: &Path) {
    let mut cc = cc::Build::new();

    // Temporarily unset RUSTC_WRAPPER to prevent sccache from wrapping nvcc.
    // Cargo translates CARGO_BUILD_RUSTC_WRAPPER → RUSTC_WRAPPER when spawning
    // build-script subprocesses. cc-rs reads RUSTC_WRAPPER and prepends it to
    // all compiler invocations, including nvcc, which sccache cannot handle.

    let _guard = RestoreEnv {
        key: "RUSTC_WRAPPER",
        val: env::var_os("RUSTC_WRAPPER"),
    };
    // SAFETY: build scripts are single-threaded; no other threads observe this env var.
    unsafe { env::remove_var("RUSTC_WRAPPER") };

    cc.cuda(true)
        .cudart("static")
        .opt_level(3)
        .cpp(true)
        .std("c++17")
        .pic(true)
        .define("CAP_IMPL_CUDA", None)
        .flag("-O3")
        .flag("--use_fast_math")
        .flag("--gpu-architecture=native") // optimise for local GPU
        // .flag("--ptxas-options=-v") // enable to see register usage
        .flag("--extra-device-vectorization")
        .flag("--fmad=true")
        .flag("--maxrregcount=0")
        .flag("-Xcompiler=-O3")
        .flag("-Xcompiler=-march=native")
        .flag("-Xcompiler=-mtune=native")
        .flag("-Xcompiler=-ffast-math")
        .flag("-dlto")
        .debug(false);

    cc.file(c_src.join("capacity_cuda.cu"));

    cc.compile("capacity_cuda");
}

pub(crate) fn bind_capacity_cuda(c_src: &Path) {
    let bindings = bindgen::Builder::default()
        .header(c_src.join("capacity_cuda.h").to_string_lossy())
        .rustified_enum("entropy_chunk_errors")
        .parse_callbacks(Box::new(RelativeCargoCallbacks::new()))
        .wrap_unsafe_ops(true)
        .generate()
        .expect("Unable to generate bindings");

    let out_path = PathBuf::from(env::var("OUT_DIR").unwrap());
    bindings
        .write_to_file(out_path.join("capacity_bindings_cuda.rs"))
        .expect("Couldn't write bindings!");
}

/// RAII guard that restores an env var on drop (including panic unwind).
struct RestoreEnv {
    key: &'static str,
    val: Option<std::ffi::OsString>,
}
impl Drop for RestoreEnv {
    fn drop(&mut self) {
        // SAFETY: build scripts are single-threaded; no other threads observe this env var.
        match self.val.take() {
            Some(v) => unsafe { env::set_var(self.key, v) },
            None => unsafe { env::remove_var(self.key) },
        }
    }
}
