use std::fs;

use anyhow::Result;

use axon::config::AxonPaths;
use axon::identity::{Identity, IdentityKeyStatus, inspect_identity_key};

use super::checks::backup_file_with_timestamp;
use super::{DoctorArgs, DoctorReport};

pub(super) fn check_identity(
    paths: &AxonPaths,
    args: &DoctorArgs,
    report: &mut DoctorReport,
) -> Result<()> {
    let ed_status = inspect_identity_key(&paths.identity_key)?;
    let pqc_status = inspect_identity_key(&paths.pqc_identity_key)?;

    match (ed_status, pqc_status) {
        (IdentityKeyStatus::Valid, IdentityKeyStatus::Valid) => {
            report.add_check(
                "identity",
                true,
                false,
                "identity.key and identity.pqc.key are valid base64 seeds".to_string(),
            );
        }
        (IdentityKeyStatus::Missing, IdentityKeyStatus::Missing)
        | (IdentityKeyStatus::Valid, IdentityKeyStatus::Missing)
        | (IdentityKeyStatus::Missing, IdentityKeyStatus::Valid) => {
            if args.fix {
                let identity = Identity::load_or_generate(paths)?;
                report.add_fix(
                    "identity_generate",
                    format!(
                        "generated identity ({} / {})",
                        identity.pq_agent_id(),
                        identity.agent_id()
                    ),
                );
                report.add_check(
                    "identity",
                    true,
                    true,
                    format!(
                        "generated identity ({} / {})",
                        identity.pq_agent_id(),
                        identity.agent_id()
                    ),
                );
            } else {
                report.add_check(
                    "identity",
                    false,
                    true,
                    "identity key material missing (run `axon doctor --fix` to generate)"
                        .to_string(),
                );
            }
        }
        (IdentityKeyStatus::Invalid(reason), _) | (_, IdentityKeyStatus::Invalid(reason)) => {
            if args.fix && args.rekey {
                let backups = backup_identity_files(paths)?;
                let identity = Identity::load_or_generate(paths)?;
                let backup_summary = if backups.is_empty() {
                    "no backup files created".to_string()
                } else {
                    format!("backup files: {}", backups.join(", "))
                };
                report.add_fix(
                    "identity_rekey",
                    format!(
                        "rekeyed identity after unrecoverable key ({backup_summary}) ({} / {})",
                        identity.pq_agent_id(),
                        identity.agent_id()
                    ),
                );
                report.add_check(
                    "identity",
                    true,
                    true,
                    format!(
                        "unrecoverable key replaced with fresh identity ({} / {})",
                        identity.pq_agent_id(),
                        identity.agent_id()
                    ),
                );
            } else {
                report.add_check(
                    "identity",
                    false,
                    true,
                    format!(
                        "unrecoverable identity key: {reason}; run `axon doctor --fix --rekey` to back up and regenerate identity"
                    ),
                );
            }
        }
    }

    Ok(())
}

fn backup_identity_files(paths: &AxonPaths) -> Result<Vec<String>> {
    let mut backups = Vec::new();

    for path in [
        &paths.identity_key,
        &paths.identity_pub,
        &paths.pqc_identity_key,
        &paths.pqc_identity_pub,
    ] {
        if fs::symlink_metadata(path).is_ok() {
            let backup = backup_file_with_timestamp(path)?;
            backups.push(backup.display().to_string());
        }
    }

    Ok(backups)
}
