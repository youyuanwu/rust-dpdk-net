fn main() -> Result<(), Box<dyn std::error::Error>> {
    println!("cargo:rerun-if-changed=proto");
    println!("cargo:rerun-if-changed=vendor/dpdk");
    println!("cargo:rerun-if-env-changed=PKG_CONFIG_PATH");
    println!("cargo:rerun-if-env-changed=PKG_CONFIG_LIBDIR");

    // Driver structures are internal to DPDK, unlike the public ethdev API.
    let version = include_str!("vendor/dpdk/VERSION").trim();
    let cflags =
        pkgconf::PkgConfigParser::run_pkg_config_cflags([format!("libdpdk = {version}")], None)
            .map_err(|err| format!("Vendored PMD headers require DPDK {version}: {err}"))?;
    // An in-place package upgrade must also recheck the version on incremental builds.
    let pc_dir = std::process::Command::new("pkg-config")
        .args(["--variable=pcfiledir", "libdpdk"])
        .output()?;
    if !pc_dir.status.success() {
        return Err(format!(
            "Cannot locate libdpdk.pc: {}",
            String::from_utf8_lossy(&pc_dir.stderr)
        )
        .into());
    }
    println!(
        "cargo:rerun-if-changed={}/libdpdk.pc",
        std::str::from_utf8(&pc_dir.stdout)?.trim()
    );

    let out = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
    let wrappers = out.join("mock_inlines.c");
    bindgen::builder()
        .header("vendor/dpdk/ethdev_vdev.h")
        .clang_args(["-Ivendor/dpdk", "-DALLOW_INTERNAL_API"])
        .clang_args(cflags.split_whitespace())
        .allowlist_function("rte_vdev_(register|init|device_name)")
        .allowlist_function("rte_eth_vdev_allocate")
        .allowlist_function("rte_pktmbuf_copy")
        .allowlist_function("rte_intr_(instance_alloc|instance_free|type_set|nb_efd_set|max_intr_set|efd_counter_size_set|efds_index_set|vec_list_alloc|vec_list_index_set|vec_list_free)")
        .allowlist_var("RTE_INTR_VEC_RXTX_OFFSET")
        .allowlist_var("RTE_ETH_QUEUE_STATE_(STARTED|STOPPED)")
        .allowlist_function("rte_eth_dev_(allocated|release_port|probing_finish|get_port_by_name)")
        // The PMD callbacks and the public API must share the same Rust types.
        .blocklist_type("rte_(eth_dev_info|mbuf|mempool)")
        .wrap_unsafe_ops(true)
        .wrap_static_fns(true)
        .wrap_static_fns_path(&wrappers)
        .generate()?
        .write_to_file(out.join("mock_bindings.rs"))?;

    cc::Build::new()
        .file(wrappers)
        .include(".")
        .include("vendor/dpdk")
        .define("ALLOW_INTERNAL_API", None)
        .flags(cflags.split_whitespace())
        .compile("dpdk_test_mock");

    tonic_prost_build::configure()
        .build_transport(false)
        .compile_protos(&["proto/greeter.proto"], &["proto"])?;
    Ok(())
}
