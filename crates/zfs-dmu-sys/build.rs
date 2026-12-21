use std::env;
use std::path::PathBuf;

fn main() {
    println!("cargo:rerun-if-changed=wrapper.h");
    println!("cargo:rerun-if-env-changed=ZFS_DMU_SYS_INCLUDE_DIR");

    // libzfs.pc ships the include paths (-I…/libzfs -I…/libspl) that libzpool
    // consumers need. It also tells us where the shared libraries live.
    let zfs = pkg_config::Config::new()
        .atleast_version("2.2")
        .cargo_metadata(false)
        .probe("libzfs")
        .expect(
            "could not find OpenZFS >= 2.2 through pkg-config (libzfs.pc). \
             Use `nix develop`, or install the OpenZFS userspace development files.",
        );

    // The libzpool headers pull in <rpc/xdr.h>, which lives in libtirpc on
    // modern glibc. It is optional: older distributions still ship it in libc.
    let tirpc = pkg_config::Config::new()
        .cargo_metadata(false)
        .probe("libtirpc")
        .ok();

    for p in &zfs.link_paths {
        println!("cargo:rustc-link-search=native={}", p.display());
    }
    // libzpool contains the DMU, SPA, ZAP, ... plus libzutil (pool discovery)
    // and the userspace kernel emulation. Do *not* also link libzfs: it carries
    // its own copy of libzutil.
    println!("cargo:rustc-link-lib=dylib=zpool");
    println!("cargo:rustc-link-lib=dylib=nvpair");

    let mut include_paths: Vec<PathBuf> = zfs.include_paths.clone();
    if let Some(t) = &tirpc {
        include_paths.extend(t.include_paths.iter().cloned());
    }
    if let Ok(extra) = env::var("ZFS_DMU_SYS_INCLUDE_DIR") {
        include_paths.extend(env::split_paths(&extra));
    }
    for p in &include_paths {
        println!("cargo:include={}", p.display());
    }

    let bindings = bindgen::Builder::default()
        .header("wrapper.h")
        .clang_args(include_paths.iter().map(|p| format!("-I{}", p.display())))
        .parse_callbacks(Box::new(bindgen::CargoCallbacks::new()))
        // Userspace kernel emulation.
        .allowlist_function("kernel_(init|fini)")
        .allowlist_type("spa_mode(_t)?")
        .allowlist_var("SPA_MODE_.*")
        // SPA: pools.
        .allowlist_function("spa_(create|open|close|export|import|destroy|lookup|name|guid|get_dsl|last_synced_txg|first_txg|version|freeze|sync_allpools|maxblocksize)")
        .allowlist_var("SPA_(MINDEVSIZE|MINBLOCKSIZE|MAXBLOCKSIZE|OLD_MAXBLOCKSIZE|VERSION)")
        // Pool discovery (libzutil, bundled in libzpool).
        .allowlist_function("zpool_(find_config|search_import|read_label)")
        .allowlist_function("spa_checkpoint(_discard|_get_stats)?")
        .allowlist_type("pool_checkpoint_stat_t|checkpoint_state_t")
        .allowlist_var("CS_.*")
        .allowlist_function("spa_vdev_(add|attach|detach|split_mirror|trim|initialize|remove|remove_cancel)|spa_writeable|vdev_(online|offline)|spa_raidz_expand_get_stats")
        .allowlist_type("pool_raidz_expand_stat_t|vdev_rebuild_stat_t|vdev_rebuild_state_t")
        .allowlist_type("pool_removal_stat_t")
        .allowlist_type("pool_(trim|initialize)_func_t|vdev_trim_state_t|vdev_initializing_state_t")
        .allowlist_var("POOL_(TRIM|INITIALIZE)_.*|VDEV_(TRIM|INITIALIZE)_.*")
        .allowlist_var("ZFS_(ONLINE|OFFLINE)_.*")
        .allowlist_function("libpc_error_description")
        .allowlist_type("importargs_t|libpc_handle_t|pool_config_ops_t")
        .allowlist_var("libzpool_config_ops")
        .allowlist_var("ZFS_IMPORT_.*")
        // DSL: destroying datasets.
        .allowlist_function("dsl_destroy_(head|snapshot)")
        .allowlist_function("dsl_dataset_(clone|promote|hold|rele|long_held|rollback|rename_snapshot)|dsl_dir_rename")
        .allowlist_var("DS_FIND_.*")
        // Native encryption.
        .allowlist_function("dsl_crypto_params_(create_nvlist|free)|spa_keystore_(load|unload)_wkey|dsl_dataset_crypt_stats")
        .allowlist_type("dsl_crypto_params_t|dcp_cmd_t|zio_encrypt|zfs_keyformat_t")
        .allowlist_var("WRAPPING_KEY_LEN|DMU_OT_ENCRYPTED|dmu_ot")
        .allowlist_type("dmu_object_type_info_t")
        // Dataset accessors. dsl_dataset_t stays opaque: its layout depends
        // on ZFS_DEBUG (dmu_buf_user_t), which libzpool may be built with
        // or without, so never read its fields from Rust.
        .allowlist_function("dsl_get_.*|dsl_dataset_space")
        .allowlist_function("dsl_pool_config_(enter|exit)")
        .opaque_type("dsl_dataset|dsl_pool|dsl_dir")
        // Block traversal.
        .allowlist_function("traverse_dataset")
        .allowlist_type("blkptr_t|zbookmark_phys_t|dnode_phys_t|blkptr_cb_t")
        .allowlist_var("TRAVERSE_.*")
        .allowlist_type("zio_checksum|zio_compress|bp_embedded_type_t")
        // TXG.
        .allowlist_function("txg_wait_(synced|open|callbacks)")
        .allowlist_var("zfs_(dirty_data_max|delay_min_dirty_percent|delay_scale|txg_timeout)")
        // DMU proper.
        .allowlist_function("dmu_.*")
        .allowlist_type("dmu_.*")
        .allowlist_var("DMU_.*")
        // (-1ULL) macros: bindgen types them as i32, we redefine them as u64.
        .blocklist_item("DMU_NEW_OBJECT|DMU_OBJECT_END")
        // Block cloning (BRT): dnode holds for dmu_tx_hold_clone_by_dnode,
        // and the pool-wide BRT counters. dnode_t's layout depends on
        // ZFS_DEBUG: keep it opaque.
        .allowlist_function("dnode_(hold|rele)|brt_get_(used|saved|ratio)|spa_feature_is_(enabled|active)")
        .opaque_type("dnode|dnode_t")
        // ZAP.
        .allowlist_function("sa_(setup|handle_get|handle_destroy|lookup|update|remove|size|replace_all_by_template)")
        .allowlist_type("sa_attr_reg_t|sa_bulk_attr_t|sa_bswap_type_t|sa_handle_type_t")
        .allowlist_var("SA_ATTR_MAX_LEN")
        .opaque_type("sa_handle_t|sa_handle")
        .allowlist_function("zap_.*")
        .allowlist_type("zap_.*")
        .allowlist_var("ZAP_.*")
        // nvlists, used to describe vdevs and pool configs.
        .allowlist_function("f?nvlist_.*")
        .allowlist_function("nvpair_.*")
        .allowlist_var("NV_UNIQUE_NAME.*")
        .allowlist_var("ZPOOL_CONFIG_.*")
        .allowlist_var("VDEV_TYPE_.*|VDEV_ALLOC_BIAS_.*")
        .allowlist_function("zpool_prop_to_name|zfs_prop_to_name")
        // Dataset properties (compression, checksum, recordsize, copies...).
        .allowlist_function("dsl_props_set|dsl_prop_get_integer")
        .allowlist_function("zfs_name_to_prop|zfs_prop_(string_to_index|index_to_string|get_type|valid_for_type|readonly|default_numeric)")
        .allowlist_type("zprop_type_t|zprop_source_t|zfs_type_t")
        .allowlist_var("ZPROP_.*")
        // Pool-wide space and dedup accounting.
        .allowlist_function("metaslab_class_get_(alloc|space)|spa_(normal|special|dedup|log)_class|spa_get_dspace|ddt_get_pool_dedup_ratio")
        .opaque_type("metaslab_class|ddt.*")
        // Send streams (zfs send / zfs receive, without the ioctls).
        .allowlist_function("zfs_file_(open|close|read)")
        .allowlist_type("dmu_send_outparams_t|dmu_recv_cookie_t")
        .opaque_type("dmu_replay_record|receive_record_arg|objlist")
        // The ZFS Intent Log.
        .allowlist_function("zil_(open|close|replay|replaying|commit|itx_create|itx_assign|itx_destroy|max_copied_data|write_state|sums_init|sums_fini)")
        .allowlist_type("itx_t|lr_write_t|lr_t|zil_sums_t|itx_wr_state_t")
        .allowlist_var("TX_WRITE|TX_MAX_TYPE")
        .opaque_type("lwb|zio")
        // Pool health: vdev stats, scrub.
        .allowlist_function("spa_(scan|scan_stop|scan_get_stats|get_stats)")
        .allowlist_type("vdev_stat_t|pool_scan_stat_t|vdev_state_t|vdev_aux_t|pool_scan_func_t|dsl_scan_state_t")
        // Name validation, as zpool(8) and zfs(8) do it.
        .allowlist_function("(pool|entity|dataset|snapshot|zfs_component)_namecheck")
        .allowlist_type("namecheck_err_t")
        // Pool feature flags (zpool create enables them all).
        .allowlist_var("spa_feature_table")
        .allowlist_type("zfeature_info_t|spa_feature_t")
        .allowlist_type("zpool_prop_t|zfs_prop_t|pool_state(_t)?")
        .default_enum_style(bindgen::EnumVariation::Consts)
        .prepend_enum_name(false)
        .derive_default(true)
        .layout_tests(true)
        .generate_comments(false)
        .generate()
        .expect("unable to generate libzpool bindings");

    let out = PathBuf::from(env::var("OUT_DIR").unwrap()).join("bindings.rs");
    bindings
        .write_to_file(out)
        .expect("couldn't write bindings");
}
