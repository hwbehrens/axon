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
    match inspect_identity_key(&paths.identity_key)? {
        IdentityKeyStatus::Valid => {
            report.add_check(
                "identity",
                true,
                false,
                "identity.key is valid base64 seed".to_string(),
            );
        }
        IdentityKeyStatus::Missing => {
            if args.fix {
                let identity = Identity::load_or_generate(paths)?;
                report.add_fix(
                    "identity_generate",
                    format!("generated new identity ({})", identity.agent_id()),
                );
                report.add_check(
                    "identity",
                    true,
                    true,
                    format!("generated new identity ({})", identity.agent_id()),
                );
            } else {
                report.add_check(
                    "identity",
                    false,
                    true,
                    "identity.key missing (run `axon doctor --fix` to generate)".to_string(),
                );
            }
        }
        IdentityKeyStatus::Invalid(reason) => {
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
                        "rekeyed identity after unrecoverable key ({backup_summary}) ({})",
                        identity.agent_id()
                    ),
                );
                report.add_check(
                    "identity",
                    true,
                    true,
                    format!(
                        "unrecoverable key replaced with fresh identity ({})",
                        identity.agent_id()
                    ),
                );
            } else {
                report.add_check(
                    "identity",
                    false,
                    true,
                    format!(
                        "unrecoverable identity.key: {reason}; run `axon doctor --fix --rekey` to back up and regenerate identity"
                    ),
                );
            }
        }
    }

    Ok(())
}

fn backup_identity_files(paths: &AxonPaths) -> Result<Vec<String>> {
    let mut backups = Vec::new();

    if fs::symlink_metadata(&paths.identity_key).is_ok() {
        let backup = backup_file_with_timestamp(&paths.identity_key)?;
        backups.push(backup.display().to_string());
    }

    if fs::symlink_metadata(&paths.identity_pub).is_ok() {
        let backup = backup_file_with_timestamp(&paths.identity_pub)?;
        backups.push(backup.display().to_string());
    }

    Ok(backups)
}
