use std::process::Command;

use crate::common::axon_bin;

#[test]
fn spec_cli_commands_are_present_in_help_output() {
    // SPEC.md §6 command inventory.
    let expected = [
        "daemon", "request", "notify", "peers", "status", "identity", "connect", "forget",
        "whoami", "doctor", "config", "examples",
    ];

    let output = Command::new(axon_bin())
        .arg("--help")
        .output()
        .expect("failed running axon --help");
    assert!(output.status.success());
    let help = String::from_utf8_lossy(&output.stdout);

    for command in expected {
        assert!(
            help.contains(&format!("  {command}")),
            "command '{command}' listed in spec should appear in `axon --help`"
        );
    }

    assert!(
        help.contains("--state-root"),
        "global state-root flag documented in spec should appear in `axon --help`"
    );
}
