use super::*;
use clap::error::ErrorKind;

#[test]
fn parse_agent_id_arg_normalizes_case() {
    let parsed = parse_agent_id_arg("ED25519.AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA")
        .expect("mixed/upper case should parse");
    assert_eq!(parsed, "ed25519.aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
}

#[test]
fn cli_verbose_flag_counts() {
    let one = Cli::try_parse_from(["axon", "-v", "status"]).expect("parse -v");
    assert_eq!(one.verbose, 1);

    let two = Cli::try_parse_from(["axon", "-vv", "status"]).expect("parse -vv");
    assert_eq!(two.verbose, 2);

    let long = Cli::try_parse_from(["axon", "--verbose", "status"]).expect("parse --verbose");
    assert_eq!(long.verbose, 1);

    let default = Cli::try_parse_from(["axon", "status"]).expect("parse without flags");
    assert_eq!(default.verbose, 0);
    assert!(!default.quiet);
}

#[test]
fn cli_quiet_flag_parses_short_and_long() {
    let long = Cli::try_parse_from(["axon", "--quiet", "status"]).expect("parse --quiet");
    assert!(long.quiet);
    assert_eq!(long.verbose, 0);

    let short = Cli::try_parse_from(["axon", "-q", "status"]).expect("parse -q");
    assert!(short.quiet);
}

#[test]
fn cli_quiet_and_verbose_conflict() {
    let err = Cli::try_parse_from(["axon", "--quiet", "-v", "status"])
        .expect_err("--quiet and -v should conflict");
    assert_eq!(err.kind(), ErrorKind::ArgumentConflict);
}

#[test]
fn doctor_rekey_requires_fix_flag() {
    let err = Cli::try_parse_from(["axon", "doctor", "--rekey"])
        .expect_err("--rekey without --fix should fail");
    assert_eq!(err.kind(), ErrorKind::MissingRequiredArgument);
}

#[test]
fn identity_flags_parse_json_and_addr() {
    let cli = Cli::try_parse_from(["axon", "identity", "--json", "--addr", "10.0.0.7:7100"])
        .expect("parse identity flags");
    match cli.command {
        Commands::Identity {
            json,
            addr,
            legacy: false,
        } => {
            assert!(json);
            assert_eq!(addr.as_deref(), Some("10.0.0.7:7100"));
        }
        _ => panic!("expected identity command"),
    }
}

#[test]
fn connect_command_parses_token() {
    let cli = Cli::try_parse_from(["axon", "connect", "axon://abc@127.0.0.1:7100"])
        .expect("parse connect");
    match cli.command {
        Commands::Connect { peer } => assert_eq!(peer, "axon://abc@127.0.0.1:7100"),
        _ => panic!("expected connect command"),
    }
}

#[test]
fn request_command_parses_timeout() {
    let cli = Cli::try_parse_from([
        "axon",
        "request",
        "--timeout",
        "9",
        "ed25519.aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        "hello",
    ])
    .expect("parse request");

    match cli.command {
        Commands::Request {
            agent_id,
            timeout,
            message,
        } => {
            assert_eq!(agent_id, "ed25519.aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
            assert_eq!(timeout, 9);
            assert_eq!(message, "hello");
        }
        _ => panic!("expected request command"),
    }
}

#[test]
fn send_subcommand_is_not_accepted() {
    let err = Cli::try_parse_from([
        "axon",
        "send",
        "ed25519.aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        "hello",
    ])
    .expect_err("send should be unknown");
    assert_eq!(err.kind(), ErrorKind::InvalidSubcommand);
}

#[test]
fn select_identity_addr_prefers_override_then_config() {
    let override_addr =
        select_identity_addr(Some("10.0.0.1:7100"), Some("ignored:7200"), 7300).expect("override");
    assert_eq!(override_addr, "10.0.0.1:7100");

    let config_addr =
        select_identity_addr(None, Some("alice.tailnet:7100"), 7300).expect("config advertise");
    assert_eq!(config_addr, "alice.tailnet:7100");
}

#[test]
fn select_identity_addr_falls_back_to_local_host_without_network_probe() {
    let addr = select_identity_addr(None, None, 7300).expect("fallback addr");
    let (host, port) = split_addr_port(&addr).expect("split");
    assert!(!host.is_empty());
    assert_eq!(port, 7300);
}

#[test]
fn notify_payload_respects_literal_and_json_modes() {
    assert_eq!(
        parse_notify_payload("{bad", false).expect("literal mode keeps text"),
        json!("{bad")
    );
    assert_eq!(
        parse_notify_payload("{\"x\":1}", true).expect("json mode parses object"),
        json!({"x": 1})
    );
    let err = parse_notify_payload("{bad", true).expect_err("invalid json fails");
    assert!(err.to_string().contains("invalid JSON"));
}

#[test]
fn build_log_filter_honors_rust_log_directives_and_cli_verbosity() {
    use tracing::level_filters::LevelFilter;

    let default = build_log_filter(0, false, None);
    assert_eq!(default.default_level(), Some(LevelFilter::INFO));
    assert!(default.would_enable("mdns_sd", &tracing::Level::WARN));
    assert!(!default.would_enable("mdns_sd", &tracing::Level::INFO));

    let quiet = build_log_filter(0, true, None);
    assert_eq!(quiet.default_level(), Some(LevelFilter::WARN));

    let custom = build_log_filter(0, false, Some("error,axon=debug"));
    assert_eq!(custom.default_level(), Some(LevelFilter::ERROR));
    assert!(custom.would_enable("axon::daemon", &tracing::Level::DEBUG));
    assert!(!custom.would_enable("axon::daemon", &tracing::Level::TRACE));

    let fallback = build_log_filter(1, false, Some("not===valid"));
    assert_eq!(fallback.default_level(), Some(LevelFilter::DEBUG));
}

#[test]
fn daemon_pqc_only_flag_parses() {
    let default = Cli::try_parse_from(["axon", "daemon"]).expect("default daemon");
    assert!(matches!(
        default.command,
        Commands::Daemon {
            pqc_only: false,
            ..
        }
    ));

    let strict = Cli::try_parse_from(["axon", "daemon", "--pqc-only"]).expect("pqc-only daemon");
    assert!(matches!(
        strict.command,
        Commands::Daemon { pqc_only: true, .. }
    ));
}
