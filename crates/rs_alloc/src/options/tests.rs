use super::*;

struct Capture(std::vec::Vec<std::string::String>);

impl Out for Capture {
    fn put(&mut self, msg: &str) {
        self.0.push(msg.into());
    }
}

/// `mi_options_print_out`: the version, one line per option of the table
/// with its unit, then the build configuration.
#[test]
fn options_print_in_upstream_format() {
    let mut c = Capture(std::vec::Vec::new());
    options_print_to(&mut c);
    let v = crate::version();
    let version = std::format!("v{}.{}.{}\n", v / 10000, (v % 10000) / 100, v % 100);
    assert_eq!(c.0.first(), Some(&version));
    for (i, name) in OPTION_NAMES.iter().enumerate() {
        let line = c.0.get(i + 1).expect("option line");
        let unit = option_unit(name);
        assert_eq!(
            line,
            &std::format!("option '{name}': {} {unit}\n", option_get(i))
        );
    }
    let config: std::vec::Vec<_> = c.0.iter().skip(OPTION_COUNT + 1).collect();
    assert!(
        config
            .first()
            .is_some_and(|l| l.starts_with("free mode   : "))
    );
    assert_eq!(
        config
            .iter()
            .any(|l| l.starts_with("free lists  : encoded (")),
        ENCODE_FREELIST
    );
    assert_eq!(
        config
            .iter()
            .any(|l| l.starts_with("guarded mode: enabled, rate=")),
        GUARDED
    );
    assert!(config.iter().any(|l| *l == "mem tracking: none\n"));
    assert!(config.iter().any(|l| l.starts_with("debug level : ")));
    assert!(
        config
            .iter()
            .any(|l| *l == &std::format!("secure level: {SECURE_LEVEL}\n"))
    );
    assert!(
        config
            .last()
            .is_some_and(|l| l.starts_with("padding     : "))
    );
}

/// The units go by upstream's option names.
#[test]
fn option_units_follow_upstream_names() {
    assert_eq!(option_unit("arena_reserve"), "KiB");
    assert_eq!(option_unit("reserve_os_memory"), "KiB");
    assert_eq!(option_unit("stats_merge_threshold"), "B");
    assert_eq!(option_unit("verbose"), "");
}
