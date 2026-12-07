//! `nerv_engine::paths` lists every directory nerv writes, including the
//! ones PTY mode's absorbed crates (`nerv-util::directories`) compute on
//! their own. The engine does not depend on nerv-util, so this crate —
//! which depends on both — pins the two to the same paths: a drift would
//! leave a directory `nerv uninstall` no longer finds.

#[cfg(test)]
mod tests {
    use nerv_engine::paths;
    use nerv_util::directories;

    #[test]
    fn paths_parity_data_dir() {
        assert_eq!(paths::data_dir(), directories::fig_data_dir().ok());
    }

    #[test]
    fn paths_parity_runtime_dirs() {
        assert_eq!(paths::runtime_dir(), directories::runtime_dir().ok());
        assert_eq!(
            paths::runtime_sockets_dir(),
            directories::sockets_dir().ok()
        );
        assert_eq!(paths::runtime_logs_dir(), directories::logs_dir().ok());
    }
}
