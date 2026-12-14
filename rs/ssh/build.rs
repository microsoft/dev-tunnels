// Copyright (c) Microsoft Corporation.
// Licensed under the MIT license.

use std::{env, process};

fn main() {
    // openssl-sys 0.9.112 (links = "openssl") emits version_number as
    // lowercase hexadecimal without a 0x prefix in build/main.rs.
    for name in [
        "DEP_OPENSSL_VERSION_NUMBER",
        "DEP_OPENSSL_LIBRESSL_VERSION_NUMBER",
        "DEP_OPENSSL_LIBRESSL",
        "DEP_OPENSSL_BORINGSSL",
        "DEP_OPENSSL_AWSLC",
    ] {
        println!("cargo:rerun-if-env-changed={name}");
    }
    let alternative = [
        "DEP_OPENSSL_LIBRESSL_VERSION_NUMBER",
        "DEP_OPENSSL_LIBRESSL",
        "DEP_OPENSSL_BORINGSSL",
        "DEP_OPENSSL_AWSLC",
    ]
    .iter()
    .any(|name| env::var_os(name).is_some());
    let version = env::var("DEP_OPENSSL_VERSION_NUMBER")
        .ok()
        .and_then(|value| u64::from_str_radix(&value, 16).ok());
    if alternative || !matches!(version, Some(version) if version >= 0x3_00_00_00_0) {
        eprintln!(
            "tunnels-ssh requires OpenSSL >= 3.0.0 with provider-backed SSHKDF and DH; \
             OpenSSL 1.x, LibreSSL, BoringSSL and AWS-LC are not supported. \
             Configure openssl-sys to use OpenSSL 3 (for example with OPENSSL_DIR)."
        );
        process::exit(1);
    }
}
