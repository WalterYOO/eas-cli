//! 构建辅助：Windows MSVC 调试构建的主线程默认栈为 1 MiB，CLI 解析在未优化构建下
//! 需要更大栈空间；统一把主线程栈预留提升到 8 MiB（release 同样适用且无副作用）。

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows")
        && std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc")
    {
        println!("cargo:rustc-link-arg=/STACK:8388608");
    }
}
