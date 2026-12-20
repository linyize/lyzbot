// 构建脚本：把 git 短哈希编进二进制（`lyzbot --version` 显示 "0.1.1 (git abcd123)"），
// 没有 git（如 Windows 拷贝源码 zip 构建）时退化为 "nogit"，不影响构建。
use std::process::Command;

fn main() {
    // HEAD / refs 变化时重新触发
    println!("cargo:rerun-if-changed=.git/HEAD");
    println!("cargo:rerun-if-changed=.git/refs/heads/main");
    let sha = Command::new("git")
        .args(["rev-parse", "--short", "HEAD"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "nogit".to_string());
    println!("cargo:rustc-env=LYZBOT_GIT_SHA={sha}");
}
