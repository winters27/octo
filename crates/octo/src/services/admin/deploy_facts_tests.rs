//! Reading `OCTO_APP_PORT`: a port is taken, nothing is nothing, and anything else is one
//! warning and the listener's port.

use tracing::Level;

use super::*;
use crate::controllers::admin::system::app_address;
use crate::services::test_support::LogCapture;

fn read(value: Option<&str>) -> DeployFacts {
    DeployFacts::from_lookup(
        |name| value.filter(|_| name == "OCTO_APP_PORT").map(str::to_string),
        InstallKind::Docker,
        8080,
        0,
    )
}

/// T-R1m. Fails without the change because `DeployFacts` does not exist.
#[test]
fn a_value_that_is_not_a_port_is_ignored_with_one_warning() {
    for bad in ["abc", "0", "65536", "-1", "80.5"] {
        let (logs, _guard) = LogCapture::start();
        let facts = read(Some(bad));
        assert_eq!(facts.app_port_env, None, "{bad}");
        assert_eq!(
            app_address(&facts, "").app_port,
            8080,
            "{bad}: the listener's port"
        );
        let warnings = logs.at(Level::WARN);
        assert_eq!(warnings.len(), 1, "{bad}: {warnings:?}");
        assert!(warnings[0].contains("OCTO_APP_PORT"), "{bad}: {warnings:?}");
    }
}

#[test]
fn a_port_or_nothing_reads_without_a_warning() {
    for (raw, want) in [
        (Some("5274"), Some(5274)),
        (Some(" 6000 "), Some(6000)),
        (Some(""), None),
        (None, None),
    ] {
        let (logs, _guard) = LogCapture::start();
        assert_eq!(read(raw).app_port_env, want, "{raw:?}");
        assert!(logs.at(Level::WARN).is_empty(), "{raw:?}");
    }
}

#[test]
fn unset_facts_are_an_other_install_on_one_port() {
    assert_eq!(
        DeployFacts::unset(),
        DeployFacts {
            install: InstallKind::Other,
            app_port_env: None,
            listener_port: 8080,
            admin_port: 0,
        }
    );
}
