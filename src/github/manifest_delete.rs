/*
Licensed to the Apache Software Foundation (ASF) under one
or more contributor license agreements.  See the NOTICE file
distributed with this work for additional information
regarding copyright ownership.  The ASF licenses this file
to you under the Apache License, Version 2.0 (the
"License"); you may not use this file except in compliance
with the License.  You may obtain a copy of the License at

  http://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing,
software distributed under the License is distributed on an
"AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY
KIND, either express or implied.  See the License for the
specific language governing permissions and limitations
under the License.
*/

//! Delete the branches listed in a component manifest.

use crate::error::GitError;
use crate::github::client::GithubClient;
use crate::github::manifest::{branch_tip, first_line, repo_label};
use crate::manifest::ManifestRefPlan;
use futures::{StreamExt, stream::FuturesUnordered};

/// Whether a branch is a main line that a release run must never delete.
///
/// Only the last part of the name is looked at, so `nightly/ODP-3.3.6.7` is judged by
/// `ODP-3.3.6.7`. The main lines are `main`, `master`, `develop`, `trunk`, `ODP-main` and every
/// version or variant of it (`ODP-3.4.x-main`, `ODP-main-3.5.1`, `ODP-3.4.x-main-4.1.2`).
fn is_main_line(branch: &str) -> bool {
    let name = branch
        .rsplit('/')
        .next()
        .unwrap_or(branch)
        .to_ascii_lowercase();
    matches!(name.as_str(), "main" | "master" | "develop" | "trunk")
        || name.starts_with("odp-main")
        || name.ends_with("-main")
        || name.contains("-main-")
}

/// Fail, listing every one, when the plan contains a branch that must not be deleted. Nothing is
/// deleted for a plan that fails this check, so a release is never half cleaned up.
fn ensure_deletable(plan: &[ManifestRefPlan]) -> Result<(), GitError> {
    let mut protected: Vec<String> = plan
        .iter()
        .filter(|operation| is_main_line(&operation.target_ref))
        .map(|operation| {
            format!(
                "{} ({}): '{}'",
                operation.component,
                repo_label(&operation.repository),
                operation.target_ref
            )
        })
        .collect();
    if protected.is_empty() {
        return Ok(());
    }
    protected.sort();
    Err(GitError::Other(format!(
        "No branches were deleted because {} branch(es) look like a main line and are never deleted:\n  {}",
        protected.len(),
        protected.join("\n  ")
    )))
}

/// What happened to one branch in a manifest deletion run.
enum DeleteOutcome {
    /// The branch was deleted. Holds the commit it pointed at.
    Deleted(String),
    /// The branch did not exist, so there was nothing to delete.
    Gone,
}

/// Delete every branch in a validated component-manifest plan.
///
/// Branches are deleted independently, so a failure on one does not stop the others, and the run
/// fails at the end if any of them failed. A branch that does not exist counts as already deleted,
/// which lets a failed run be started again. The commit each deleted branch pointed at is
/// printed with a command that restores it, and reported to Slack.
///
/// A plan that contains a main line (see [`is_main_line`]) is refused before anything is deleted.
/// A dry run lists each branch with the commit it currently points at and deletes nothing.
pub async fn delete_manifest_branches(
    client: &GithubClient,
    plan: Vec<ManifestRefPlan>,
    dry_run: bool,
) -> Result<(), GitError> {
    if let Err(error) = ensure_deletable(&plan) {
        client.append_slack_error(first_line(&error)).await;
        return Err(error);
    }

    if dry_run {
        print_delete_plan(client, &plan).await;
        return Ok(());
    }

    let total = plan.len();
    let mut futures = FuturesUnordered::new();
    for operation in plan {
        futures.push(async move {
            let result = delete_one(client, &operation).await;
            (operation, result)
        });
    }

    let mut errors = Vec::new();
    let mut deleted = 0usize;
    let mut gone = 0usize;
    while let Some((operation, result)) = futures.next().await {
        let repository = repo_label(&operation.repository);
        match result {
            Ok(DeleteOutcome::Deleted(sha)) => {
                deleted += 1;
                println!(
                    "Deleted '{}' in {} ({}). It pointed at {sha}. To restore it: git push {} {sha}:refs/heads/{}",
                    operation.target_ref,
                    operation.repository,
                    operation.component,
                    operation.repository,
                    operation.target_ref
                );
                client
                    .append_slack_message(format!(
                        "{repository}: deleted '{}' (it pointed at {sha})",
                        operation.target_ref
                    ))
                    .await;
            }
            Ok(DeleteOutcome::Gone) => {
                gone += 1;
                println!(
                    "Branch '{}' does not exist in {} ({}), nothing to delete",
                    operation.target_ref, operation.repository, operation.component
                );
            }
            Err(error) => {
                eprintln!(
                    "Failed to delete '{}' for {} ({}): {error}",
                    operation.target_ref, operation.component, operation.repository
                );
                errors.push((
                    format!("{} ({})", operation.component, operation.target_ref),
                    error,
                ));
            }
        }
    }

    queue_delete_summary(client, total, deleted, gone, &errors).await;

    if errors.is_empty() {
        Ok(())
    } else {
        // Every branch in a manifest is part of the same release, so any failure must fail the
        // run. `ErrorWithRepoInfo` exits 0 when fewer errors than repositories were reported, so
        // report the error count as the repository count to always exit non-zero.
        let failed = errors.len();
        Err(GitError::ErrorWithRepoInfo(
            Box::new(GitError::MultipleErrors(errors)),
            failed,
        ))
    }
}

async fn delete_one(
    client: &GithubClient,
    operation: &ManifestRefPlan,
) -> Result<DeleteOutcome, GitError> {
    // The commit is read first so it can be reported, and so a missing branch is not an error.
    let Some(sha) = branch_tip(client, &operation.repository, &operation.target_ref).await? else {
        return Ok(DeleteOutcome::Gone);
    };
    client
        .delete_branch(&operation.repository, &operation.target_ref)
        .await?;
    Ok(DeleteOutcome::Deleted(sha))
}

/// Queue the Slack lines that summarize a manifest deletion run. Each deleted branch is already
/// queued with its commit. Slack only shows the first line of an error, so the failures go on one.
async fn queue_delete_summary(
    client: &GithubClient,
    total: usize,
    deleted: usize,
    gone: usize,
    errors: &[(String, GitError)],
) {
    if deleted > 0 || !errors.is_empty() {
        client
            .append_slack_message(format!("Deleted {deleted} of {total} branch(es)"))
            .await;
    }
    if gone > 0 {
        client
            .append_slack_message(format!(
                "{gone} branch(es) did not exist, nothing to delete"
            ))
            .await;
    }
    if !errors.is_empty() {
        let failed = errors
            .iter()
            .map(|(context, error)| format!("{context}: {}", first_line(error)))
            .collect::<Vec<_>>()
            .join("; ");
        client
            .append_slack_error(format!(
                "{} of {total} branch deletion(s) failed: {failed}",
                errors.len()
            ))
            .await;
    }
}

/// Print what a run would delete, with the commit each branch points at now. This only reads from
/// GitHub, and a branch that cannot be looked up is listed as such instead of failing the dry run.
async fn print_delete_plan(client: &GithubClient, plan: &[ManifestRefPlan]) {
    let futures = FuturesUnordered::new();
    for (index, operation) in plan.iter().enumerate() {
        futures.push(async move {
            let tip = branch_tip(client, &operation.repository, &operation.target_ref).await;
            (index, tip)
        });
    }
    let mut tips: Vec<_> = futures.collect().await;
    tips.sort_by_key(|(index, _)| *index);

    let missing = tips
        .iter()
        .filter(|(_, tip)| matches!(tip, Ok(None)))
        .count();
    println!(
        "DRY RUN: {} branch(es) are in the plan and would be deleted, {missing} of them do not exist and would be skipped.",
        plan.len()
    );
    for (index, tip) in tips {
        let operation = &plan[index];
        let state = match tip {
            Ok(Some(sha)) => sha,
            Ok(None) => "does not exist".to_string(),
            Err(error) => format!("could not be checked: {}", first_line(&error)),
        };
        println!(
            "{}\t{}\t{}\t{state}",
            operation.component, operation.repository, operation.target_ref
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn operation(component: &str, branch: &str) -> ManifestRefPlan {
        ManifestRefPlan {
            component: component.to_string(),
            repository: format!("https://github.com/acceldata-io/{component}"),
            source_branch: branch.to_string(),
            target_ref: branch.to_string(),
            sha: String::new(),
        }
    }

    #[test]
    fn main_lines_are_recognised() {
        for branch in [
            "main",
            "master",
            "develop",
            "ODP-main",
            "ODP-3.4.x-main",
            "ODP-3.2.x-main",
            "ODP-main-3.5.1",
            "ODP-3.4.x-main-4.1.2",
            "ODP-3.2.x-main-3.3.3",
            "release/ODP-main",
        ] {
            assert!(is_main_line(branch), "{branch} should be protected");
        }
    }

    #[test]
    fn release_branches_are_not_main_lines() {
        for branch in [
            "nightly/ODP-3.3.6.7",
            "nightly/ODP-3.5.1.3.3.6.7",
            "hf/ODP-3.2.3.701-2",
            "hf/ODP-AMBARI-3.0.1.001",
            "rel/ODP-AMBARI-3.0.1.1",
            "rel/ODP-3.3.6.6-1",
            "ODP-8850",
        ] {
            assert!(!is_main_line(branch), "{branch} should be deletable");
        }
    }

    #[test]
    fn a_plan_of_release_branches_can_be_deleted() {
        let plan = [
            operation("hadoop", "nightly/ODP-3.3.6.7"),
            operation("livy", "nightly/ODP-3.5.1.3.3.6.7"),
        ];
        assert!(ensure_deletable(&plan).is_ok());
    }

    #[test]
    fn a_plan_with_a_main_line_is_refused_and_lists_each_one() {
        let plan = [
            operation("hadoop", "nightly/ODP-3.3.6.7"),
            operation("ambari", "ODP-3.4.x-main"),
            operation("spark3", "main"),
        ];
        let message = ensure_deletable(&plan).unwrap_err().to_string();
        assert!(message.contains("2 branch(es)"));
        assert!(message.contains("ambari (acceldata-io/ambari): 'ODP-3.4.x-main'"));
        assert!(message.contains("spark3 (acceldata-io/spark3): 'main'"));
        assert!(!message.contains("hadoop"));
    }
}
