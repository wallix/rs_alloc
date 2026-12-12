//! Helpers shared by the override's integration tests.

/// `RS_OVERRIDE_SO` when set: a packaged build to test, such as
/// `task build:preload`'s. Otherwise the newest `librs_alloc_override.so`
/// under the binary's nearest ancestor containing `build`. This works across profile names and the
/// directory layout change in Cargo 1.100.
///
/// Cargo builds the cdylib before running its tests, but exposes
/// `CARGO_CDYLIB_FILE_*` only for artifact dependencies. Modification time
/// is a best guess if a later build used different features.
pub fn override_so() -> std::path::PathBuf {
    fn walk(dir: &std::path::Path, best: &mut Option<(std::time::SystemTime, std::path::PathBuf)>) {
        let Ok(rd) = std::fs::read_dir(dir) else {
            return;
        };
        for e in rd.flatten() {
            let p = e.path();
            if p.is_dir() {
                walk(&p, best);
            } else if p
                .file_name()
                .is_some_and(|n| n == "librs_alloc_override.so")
            {
                let t = e.metadata().and_then(|m| m.modified()).unwrap();
                if best.as_ref().is_none_or(|(bt, _)| t > *bt) {
                    *best = Some((t, p));
                }
            }
        }
    }
    if let Some(so) = std::env::var_os("RS_OVERRIDE_SO") {
        let so = std::path::PathBuf::from(so);
        assert!(
            so.is_file(),
            "RS_OVERRIDE_SO={} is not a file",
            so.display()
        );
        return so;
    }
    let exe = std::env::current_exe().unwrap();
    let profile = exe
        .ancestors()
        .skip(1)
        .find(|a| a.join("build").is_dir())
        .expect("test binary outside a profile directory");
    let mut best = None;
    walk(profile, &mut best);
    best.expect("librs_alloc_override.so not built").1
}
