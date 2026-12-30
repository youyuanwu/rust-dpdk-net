use std::path::PathBuf;

#[derive(Debug)]
struct HeaderDocs;

impl bindgen::callbacks::ParseCallbacks for HeaderDocs {
    fn process_comment(&self, comment: &str) -> Option<String> {
        // Preserve Doxygen text without treating C arrays as links or prose as Rust.
        Some(format!("```text\n{comment}\n```"))
    }
}

fn main() {
    // Rebuild if wrapper files change
    println!("cargo:rerun-if-changed=include/wrapper.h");
    println!("cargo:rerun-if-changed=src/wrapper.c");

    // Use pkgconf to get linker and compiler flags
    let pkg = pkgconf::PkgConfigParser::new()
        .probe(["libdpdk"], None)
        .unwrap();

    // Emit cargo metadata for linking (no_bundle=true for -sys crates)
    pkgconf::emit_cargo_metadata(&pkg.libs, true);

    // Preserve every compiler flag reported by DPDK. In addition to include
    // paths, distro packages require flags such as `-include rte_config.h`
    // and architecture-specific feature flags when parsing public headers.
    let cflags = pkgconf::PkgConfigParser::run_pkg_config_cflags(["libdpdk"], None)
        .expect("Unable to read DPDK compiler flags");
    let cflags: Vec<String> = cflags.split_whitespace().map(str::to_owned).collect();

    generate_bindings(&cflags);
}

fn generate_bindings(cflags: &[String]) {
    // Generate bindings using bindgen if needed
    // Generate the dpdk rust bindings.
    let outdir = PathBuf::from(std::env::var("OUT_DIR").unwrap());

    // Compile wrapper.c with cc
    let mut cc_builder = cc::Build::new();
    cc_builder.file("src/wrapper.c");
    cc_builder.include("include"); // For wrapper.h
    for flag in cflags {
        cc_builder.flag(flag);
    }
    cc_builder.compile("dpdk_wrapper");

    let bgbuilder = bindgen::builder()
        .parse_callbacks(Box::new(HeaderDocs))
        .clang_args(cflags)
        // generate all the wrapper functions defined in csrc/header.h
        .allowlist_function("rte_.*_")
        // allow our rust wrapper functions
        .allowlist_function("rust_.*")
        .allowlist_function("rte_strerror")
        // generate useful dpdk functions
        .allowlist_function("rte_thread_set_affinity")
        .allowlist_function("rte_thread_register")
        .allowlist_function("rte_thread_unregister")
        .allowlist_function("rte_pktmbuf_pool_create")
        .allowlist_function("rte_mempool_free")
        .allowlist_function("rte_mempool_lookup")
        .allowlist_function("rte_mp_disable")
        .allowlist_function("rte_eal_process_type")
        .allowlist_function("rte_pktmbuf_free_bulk")
        .allowlist_function("rte_mempool_avail_count") // this can be removed
        .allowlist_function("rte_ip_frag_table_create")
        .allowlist_function("rte_ip_frag_table_destroy")
        .allowlist_function("rte_ip_frag_table_del_expired_entries")
        .allowlist_function("rte_ip_frag_free_death_row")
        .allowlist_function("rte_ring_create")
        .allowlist_function("rte_ring_free")
        .allowlist_function("rte_eth_from_rings")
        .allowlist_function("rte_vdev_uninit")
        .allowlist_function("rte_eth_dev_info_get")
        .allowlist_function("rte_eth_dev_count_avail")
        .allowlist_function("rte_eth_find_next")
        .allowlist_function("rte_eth_find_next_owned_by")
        .allowlist_var("RTE_MAX_ETHPORTS")
        .allowlist_var("RTE_ETH_DEV_NO_OWNER")
        .allowlist_function("rte_eth_dev_get_name_by_port")
        .allowlist_function("rte_eth_macaddr_get")
        .allowlist_function("rte_eth_stats_get")
        .allowlist_function("rte_eth_dev_socket_id")
        .allowlist_function("rte_eth_dev_configure")
        .allowlist_function("rte_eth_dev_start")
        .allowlist_function("rte_eth_dev_stop")
        .allowlist_function("rte_eth_dev_close")
        .allowlist_function("rte_eth_dev_rx_intr_ctl_q_get_fd")
        .allowlist_function("rte_eth_dev_rx_intr_ctl_q")
        .allowlist_function("rte_eth_dev_rx_intr_enable")
        .allowlist_function("rte_eth_dev_rx_intr_disable")
        .allowlist_function("rte_epoll_ctl")
        .allowlist_function("rte_epoll_wait")
        .allowlist_var("RTE_INTR_EVENT_(ADD|DEL)")
        .allowlist_function("rte_eth_rx_queue_setup")
        .allowlist_function("rte_eth_tx_queue_setup")
        .allowlist_function("rte_eth_promiscuous_enable")
        .allowlist_function("rte_eth_promiscuous_disable")
        .allowlist_function("rte_eth_dev_rss_reta_update")
        .allowlist_function("rte_eth_dev_rss_reta_query")
        .allowlist_function("rte_eth_dev_rss_hash_update")
        .allowlist_function("rte_eth_dev_rss_hash_conf_get")
        .allowlist_function("rte_eal_init")
        .allowlist_function("rte_eal_cleanup")
        // Lcore management functions
        .allowlist_function("rte_eal_remote_launch")
        .allowlist_function("rte_eal_mp_wait_lcore")
        .allowlist_function("rte_eal_wait_lcore")
        .allowlist_function("rte_eal_get_lcore_state")
        .allowlist_function("rte_eal_lcore_role")
        .allowlist_function("rte_lcore_count")
        .allowlist_function("rte_lcore_is_enabled")
        .allowlist_function("rte_lcore_to_socket_id")
        .allowlist_function("rte_lcore_to_cpu_id")
        .allowlist_function("rte_get_next_lcore")
        // Lcore wrapper functions for inlines
        .allowlist_function("rust_rte_lcore_id")
        .allowlist_function("rust_rte_get_main_lcore")
        // generate useful dpdk types
        .allowlist_type("rte_eth_conf")
        .allowlist_type("rte_eth_dev_info")
        .allowlist_type("rte_ether_addr")
        .allowlist_type("rte_mempool")
        .allowlist_type("rte_mbuf")
        .allowlist_type("rte_eth_stats")
        .allowlist_type("rte_proc_type_t")
        // Lcore types
        .allowlist_type("rte_lcore_state_t")
        .allowlist_type("rte_lcore_role_t")
        .allowlist_type("lcore_function_t")
        // generate useful dpdk macros defined in rte_build_config.h.
        .allowlist_var("RTE_MAX_LCORE")
        .allowlist_var("LCORE_ID_ANY")
        .allowlist_var("RTE_MAX_NUMA_NODES")
        .allowlist_var("RTE_MBUF_MAX_NB_SEGS")
        .allowlist_var("RTE_MBUF_DEFAULT_DATAROOM")
        .allowlist_var("RTE_PKTMBUF_HEADROOM")
        .allowlist_var("RTE_ETHDEV_QUEUE_STAT_CNTRS")
        .allowlist_var("RTE_ETH_NAME_MAX_LEN")
        // RSS hash type constants (from wrapper.h static consts)
        .allowlist_var("RUST_RTE_ETH_RSS_.*")
        .allowlist_var("RUST_IP_FRAG_MAX_FRAG")
        .header("include/wrapper.h");

    let bindings = bgbuilder
        .generate()
        .expect("Unable to generate DPDK bindings");

    bindings
        .write_to_file(outdir.join("dpdk_bindings.rs"))
        .expect("Couldn't write bindings!");
    cc_builder.compile("dpdk_static_fns");
}
