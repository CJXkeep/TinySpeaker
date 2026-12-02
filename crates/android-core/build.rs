fn main() {
    // Oboe is a C++ library; statically link libc++ & libc++abi into libaudio_sock.so
    // so the APK stays a single self-contained .so with zero missing __cxa_* symbols.
    println!("cargo:rustc-link-lib=static=c++_static");
    println!("cargo:rustc-link-lib=static=c++abi");
}
