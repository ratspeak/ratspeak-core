//! Builds the SQLCipher amalgamation with upstream's flags for a bundled
//! build and the crypto provider in `src/provider.rs` (see ../README.md).

use std::env;
use std::path::Path;

fn main() {
    let out_dir = env::var("OUT_DIR").unwrap();
    std::fs::copy(
        "bindings/bindgen_bundled_version.rs",
        Path::new(&out_dir).join("bindgen.rs"),
    )
    .expect("copy the bindings");
    println!("cargo:rerun-if-changed=bindings/bindgen_bundled_version.rs");
    println!("cargo:rerun-if-changed=src/sqlcipher_rust.c");

    let sources = sqlcipher_src::source_dir();
    let mut build = cc::Build::new();
    build
        .file("src/sqlcipher_rust.c")
        .include(sources)
        .warnings(false);
    for flag in [
        "SQLITE_CORE",
        "SQLITE_DEFAULT_FOREIGN_KEYS=1",
        "SQLITE_ENABLE_API_ARMOR",
        "SQLITE_ENABLE_COLUMN_METADATA",
        "SQLITE_ENABLE_DBSTAT_VTAB",
        "SQLITE_ENABLE_FTS3",
        "SQLITE_ENABLE_FTS3_PARENTHESIS",
        "SQLITE_ENABLE_FTS5",
        "SQLITE_ENABLE_JSON1",
        "SQLITE_ENABLE_LOAD_EXTENSION=1",
        "SQLITE_ENABLE_RTREE",
        "SQLITE_ENABLE_STAT4",
        "SQLITE_SOUNDEX",
        "SQLITE_THREADSAFE=1",
        "SQLITE_USE_URI",
        "HAVE_USLEEP=1",
        "HAVE_ISNAN",
        "_POSIX_THREAD_SAFE_FUNCTIONS",
        "SQLITE_HAS_CODEC",
        "SQLITE_EXTRA_INIT=sqlcipher_extra_init",
        "SQLITE_EXTRA_SHUTDOWN=sqlcipher_extra_shutdown",
        "HAVE_STDINT_H=1",
        "SQLCIPHER_OMIT_DEFAULT_LOGGING",
    ] {
        build.flag(format!("-D{flag}"));
    }
    // Temporary tables and sorts stay in memory: SQLCipher does not encrypt
    // every temporary file. Android has nowhere to put them anyway.
    let android = env::var("CARGO_CFG_TARGET_OS").is_ok_and(|os| os == "android");
    build.flag(if android {
        "-DSQLITE_TEMP_STORE=3"
    } else {
        "-DSQLITE_TEMP_STORE=2"
    });
    if env::var_os("CARGO_CFG_WINDOWS").is_none() {
        build.flag("-DHAVE_LOCALTIME_R");
    }
    let crt_static = env::var("CARGO_CFG_TARGET_FEATURE")
        .is_ok_and(|features| features.split(',').any(|feature| feature == "crt-static"));
    if crt_static && env::var("CARGO_CFG_TARGET_ENV").is_ok_and(|env| env == "msvc") {
        build.static_crt(true);
    }
    build.compile("sqlcipher");
    println!("cargo:include={}", sources.display());
    println!("cargo:lib_dir={out_dir}");
}
