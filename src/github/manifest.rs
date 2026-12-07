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

//! Execute validated component-manifest reference plans.

use crate::error::GitError;
use crate::github::client::GithubClient;
use crate::manifest::{ManifestPrPlan, ManifestRefPlan};
use crate::utils::pr::{CreatePrOptions, MergeMethod, MergePrOptions};
use futures::{StreamExt, stream::FuturesUnordered};
use std::collections::BTreeSet;
use std::future::Future;

/// Create all branches in a validated component-manifest plan.
pub async fn create_manifest_branches(
    client: &GithubClient,
    plan: Vec<ManifestRefPlan>,
    quiet: bool,
    dry_run: bool,
) -> Result<(), GitError> {
    if dry_run {
        print_plan("branch", &plan);
        return Ok(());
    }

    let count = plan.len();
    let futures = FuturesUnordered::new();
    for operation in plan {
        futures.push(async move {
            let result = client
                .create_branch_from_sha(
                    &operation.repository,
                    &operation.sha,
                    &operation.target_ref,
                    quiet,
                )
                .await;
            (operation, result)
        });
    }

    collect_results("branch", count, futures).await
}

/// Create all tags in a validated component-manifest plan.
pub async fn create_manifest_tags(
    client: &GithubClient,
    plan: Vec<ManifestRefPlan>,
    dry_run: bool,
) -> Result<(), GitError> {
    if dry_run {
        print_plan("tag", &plan);
        return Ok(());
    }

    let count = plan.len();
    let futures = FuturesUnordered::new();
    for operation in plan {
        futures.push(async move {
            let result = client
                .create_tag_from_sha(&operation.repository, &operation.target_ref, &operation.sha)
                .await;
            (operation, result)
        });
    }

    collect_results("tag", count, futures).await
}

/// Text replacement settings applied to every branch in a manifest plan.
#[derive(Clone, Debug)]
pub struct ManifestModifyOptions {
    /// The text to replace.
    pub old_text: String,
    /// The text to replace it with.
    pub new_text: String,
    /// Optional commit message that overrides the automatic one.
    pub message: Option<String>,
    /// Prepare the changes without pushing them.
    pub dry_run: bool,
    /// Whether the replaced text is a version (enables the odp-bigtop special cases).
    pub is_version: bool,
    /// Reduce output.
    pub quiet: bool,
}

/// Replace text in every branch of a validated component-manifest plan.
///
/// Each branch is cloned, edited, committed and pushed independently, so a repository that
/// appears with several versions (for example livy) is handled in the same run.
///
/// During a dry run a branch that does not exist yet, such as one that `branch create` has not
/// made, is reported and skipped rather than treated as an error. That lets a full create,
/// modify, tag dry run succeed before anything has been written.
pub async fn modify_manifest_branches(
    client: &GithubClient,
    plan: Vec<ManifestRefPlan>,
    options: ManifestModifyOptions,
) -> Result<(), GitError> {
    if options.dry_run {
        print_modify_plan(&plan, &options);
    }

    let mut futures = FuturesUnordered::new();
    for operation in plan {
        let options = options.clone();
        futures.push(async move {
            let result = modify_one(client, &operation, options).await;
            (operation, result)
        });
    }

    let mut errors = Vec::new();
    while let Some((operation, result)) = futures.next().await {
        if let Err(error) = result {
            eprintln!(
                "Failed to modify branch '{}' for {} ({}): {error}",
                operation.target_ref, operation.component, operation.repository
            );
            errors.push((
                format!("{} ({})", operation.component, operation.target_ref),
                error,
            ));
        }
    }

    if errors.is_empty() {
        Ok(())
    } else {
        // Every branch in a manifest is part of the same release, so any failed edit must fail
        // the run. `ErrorWithRepoInfo` exits 0 when fewer errors than repositories were
        // reported, so report the error count as the repository count to always exit non-zero.
        let failed = errors.len();
        Err(GitError::ErrorWithRepoInfo(
            Box::new(GitError::MultipleErrors(errors)),
            failed,
        ))
    }
}

async fn modify_one(
    client: &GithubClient,
    operation: &ManifestRefPlan,
    options: ManifestModifyOptions,
) -> Result<(), GitError> {
    if options.dry_run
        && !branch_exists(client, &operation.repository, &operation.target_ref).await?
    {
        println!(
            "Branch '{}' does not exist in {} yet; skipping the dry-run edit for {}",
            operation.target_ref, operation.repository, operation.component
        );
        return Ok(());
    }

    client
        .modify_branch(
            operation.repository.clone(),
            operation.target_ref.clone(),
            options.old_text,
            options.new_text,
            options.message,
            options.dry_run,
            options.is_version,
            options.quiet,
        )
        .await
}

/// The commit a branch points at, or `None` when it does not exist. GitHub is asked directly
/// instead of using the on-disk cache so a branch that was just created is seen.
pub(super) async fn branch_tip(
    client: &GithubClient,
    repository: &str,
    branch: &str,
) -> Result<Option<String>, GitError> {
    match client.get_branch_sha(repository, branch).await {
        Ok(sha) => Ok(Some(sha)),
        Err(GitError::NoSuchBranch(_)) => Ok(None),
        Err(GitError::GithubApiError(octocrab::Error::GitHub { source, .. }))
            if source.status_code == http::StatusCode::NOT_FOUND =>
        {
            Ok(None)
        }
        Err(error) => Err(error),
    }
}

/// Whether a branch exists. See [`branch_tip`].
async fn branch_exists(
    client: &GithubClient,
    repository: &str,
    branch: &str,
) -> Result<bool, GitError> {
    Ok(branch_tip(client, repository, branch).await?.is_some())
}

/// Name of the temporary branch that holds `sha` so a pull request can be opened from it.
///
/// A pull request can only be opened from a branch, and a manifest records a commit. The name
/// carries the head branch and the commit, so a rerun finds the branch again, and two heads that
/// point at the same commit never share one.
fn pinned_branch_name(head: &str, sha: &str) -> String {
    let short: String = sha.chars().take(12).collect();
    format!("manifest-merge/{head}-{short}")
}

/// The first seven characters of a commit, for messages.
fn short_sha(sha: &str) -> String {
    sha.chars().take(7).collect()
}

/// Pull request settings applied to every branch in a manifest plan. The head and base of each
/// pull request come from the plan itself.
#[derive(Clone, Debug)]
pub struct ManifestPrOptions {
    /// Title used for every pull request. When empty, each one is named from its own head and base.
    pub title: Option<String>,
    /// Body used for every pull request.
    pub body: Option<String>,
    /// Reviewers requested on every pull request.
    pub reviewers: Option<Vec<String>>,
    /// Merge each pull request after creating it.
    pub merge: bool,
    /// Title of the merge commit, when merging.
    pub merge_title: Option<String>,
    /// Extra detail appended to the merge commit, when merging.
    pub merge_message: Option<String>,
    /// Merge method. The direct-write fallback used by `force_merge` always creates a merge commit.
    pub merge_method: MergeMethod,
    /// If branch rules refuse the pull request merge, write the head into the base directly.
    pub force_merge: bool,
    /// Print the plan and do not open pull requests.
    pub dry_run: bool,
}

/// Open a pull request from every branch in a validated component-manifest plan into its base.
///
/// A repository that appears with several versions (for example livy) gets one pull request per
/// branch, each into the base of its own version. Entries that share a repository and branch are
/// opened once.
///
/// Before anything is opened, every base branch is checked to exist, so a missing base fails the
/// run without leaving a half-merged release. A dry run only prints the plan.
pub async fn open_manifest_prs(
    client: &GithubClient,
    plan: Vec<ManifestPrPlan>,
    options: ManifestPrOptions,
) -> Result<(), GitError> {
    if options.dry_run {
        print_pr_plan(&plan, &options);
        return Ok(());
    }

    let total = plan.len();
    verify_pr_bases(client, &plan).await?;

    let mut futures = FuturesUnordered::new();
    for operation in plan {
        let options = options.clone();
        futures.push(async move {
            let result = open_one(client, &operation, &options).await;
            (operation, result)
        });
    }

    let mut errors = Vec::new();
    let mut up_to_date = 0usize;
    let mut opened = 0usize;
    while let Some((operation, result)) = futures.next().await {
        let repository = repo_label(&operation.repository);
        match result {
            Ok(PrOutcome::Merged { branch_tip }) => {
                let message = match branch_tip {
                    Some(tip) => format!(
                        "{repository}: merged '{}' at manifest commit {} into '{}', not including newer commits up to {}",
                        operation.head,
                        short_sha(&operation.sha),
                        operation.base,
                        short_sha(&tip)
                    ),
                    None => format!(
                        "{repository}: merged '{}' into '{}'",
                        operation.head, operation.base
                    ),
                };
                client.append_slack_message(message).await;
            }
            Ok(PrOutcome::Opened) => opened += 1,
            Ok(PrOutcome::UpToDate) => up_to_date += 1,
            Ok(PrOutcome::SkippedMissingHead) => {
                client
                    .append_slack_message(format!(
                        "{repository}: skipped '{}', the branch no longer exists and its commit is already in '{}'",
                        operation.head, operation.base
                    ))
                    .await;
            }
            Err(error) => {
                eprintln!(
                    "Failed to open a pull request for {} ({}) from '{}' into '{}': {error}",
                    operation.component, operation.repository, operation.head, operation.base
                );
                errors.push((
                    format!(
                        "{} ({} -> {})",
                        operation.component, operation.head, operation.base
                    ),
                    error,
                ));
            }
        }
    }

    queue_pr_summary(client, total, up_to_date, opened, &errors).await;

    if errors.is_empty() {
        Ok(())
    } else {
        // Every branch in a manifest is part of the same release, so any failed pull request
        // must fail the run. `ErrorWithRepoInfo` exits 0 when fewer errors than repositories
        // were reported, so report the error count as the repository count to always exit
        // non-zero.
        let failed = errors.len();
        Err(GitError::ErrorWithRepoInfo(
            Box::new(GitError::MultipleErrors(errors)),
            failed,
        ))
    }
}

/// Queue the Slack lines that summarize a manifest pull request run.
///
/// Per-branch successes are queued as they happen. Branches with nothing to merge are only
/// counted, so a run where most branches are already merged does not bury the few that were. The
/// failures that come from creating or merging a pull request are already queued with their
/// details. The final line makes sure every failure is reported, including the ones that are not,
/// such as a missing head branch, and says which components were affected.
async fn queue_pr_summary(
    client: &GithubClient,
    total: usize,
    up_to_date: usize,
    opened: usize,
    errors: &[(String, GitError)],
) {
    if up_to_date > 0 {
        client
            .append_slack_message(format!(
                "{up_to_date} branch(es) already in their base, nothing to merge"
            ))
            .await;
    }
    if opened > 0 {
        client
            .append_slack_message(format!(
                "Opened pull requests for {opened} branch(es), merging was not requested"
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
                "{} of {total} pull request(s) failed: {failed}",
                errors.len()
            ))
            .await;
    }
}

/// What happened to one pull request in a manifest run.
enum PrOutcome {
    /// The pull request was opened and merged. `branch_tip` is the commit the head branch has
    /// now, when that is later than the manifest commit that was merged.
    Merged { branch_tip: Option<String> },
    /// The pull request was opened and merging was not requested. A branch with nothing to merge
    /// also ends up here, because `create_pr` does not say which it was.
    Opened,
    /// The head has no commits that are not already in the base.
    UpToDate,
    /// The head branch no longer exists, and its commit is already in the base.
    SkippedMissingHead,
}

/// `owner/repository` for a normalized HTTPS repository URL.
pub(super) fn repo_label(repository: &str) -> &str {
    repository.trim_start_matches("https://github.com/")
}

/// The first line of an error, limited in length, so it fits on one Slack line.
pub(super) fn first_line(error: &GitError) -> String {
    error
        .to_string()
        .lines()
        .next()
        .unwrap_or_default()
        .chars()
        .take(140)
        .collect()
}

/// Check that every distinct base branch in a pull request plan exists, and fail listing all the
/// ones that do not, so nothing is opened for a plan that cannot be completed.
async fn verify_pr_bases(client: &GithubClient, plan: &[ManifestPrPlan]) -> Result<(), GitError> {
    let bases: BTreeSet<(&str, &str)> = plan
        .iter()
        .map(|operation| (operation.repository.as_str(), operation.base.as_str()))
        .collect();

    let futures = FuturesUnordered::new();
    for (repository, base) in bases {
        futures.push(async move {
            (
                repository,
                base,
                branch_exists(client, repository, base).await,
            )
        });
    }
    let results: Vec<_> = futures.collect().await;

    let mut problems: Vec<String> = results
        .into_iter()
        .filter_map(|(repository, base, result)| match result {
            Ok(true) => None,
            Ok(false) => Some(format!("{repository}: base branch '{base}' does not exist")),
            Err(error) => Some(format!(
                "{repository}: could not check base branch '{base}': {error}"
            )),
        })
        .collect();
    if problems.is_empty() {
        return Ok(());
    }
    problems.sort();
    // Slack only shows the first line of an error, so queue the details on a single line.
    client
        .append_slack_error(format!(
            "No pull requests were opened, {} base branch(es) could not be confirmed: {}",
            problems.len(),
            problems.join("; ")
        ))
        .await;
    Err(GitError::Other(format!(
        "No pull requests were opened because {} base branch(es) could not be confirmed:\n  {}",
        problems.len(),
        problems.join("\n  ")
    )))
}

async fn open_one(
    client: &GithubClient,
    operation: &ManifestPrPlan,
    options: &ManifestPrOptions,
) -> Result<PrOutcome, GitError> {
    // A head branch can be deleted or renamed after the manifest is generated, typically once it
    // has been merged. That is only fine to skip when the commit the manifest recorded is already
    // in the base. Anything else is a real problem and fails the run.
    let Some(tip) = branch_tip(client, &operation.repository, &operation.head).await? else {
        if !operation.sha.is_empty()
            && client
                .commit_is_in_branch(&operation.repository, &operation.base, &operation.sha)
                .await?
        {
            println!(
                "Skipping {} ({}): branch '{}' no longer exists, and its manifest commit {} is already in '{}'",
                operation.component,
                operation.repository,
                operation.head,
                operation.sha,
                operation.base
            );
            return Ok(PrOutcome::SkippedMissingHead);
        }
        return Err(GitError::NoSuchBranch(operation.head.clone()));
    };

    // Merge the commit the manifest recorded, not whatever the branch has gained since. When the
    // branch has moved on, the commit is put on a temporary branch to open the pull request from.
    let moved_on = !operation.sha.is_empty() && !tip.eq_ignore_ascii_case(&operation.sha);
    if !moved_on {
        return open_and_merge(client, operation, options, &operation.head, None).await;
    }

    let pinned = pinned_branch_name(&operation.head, &operation.sha);
    match branch_tip(client, &operation.repository, &pinned).await? {
        Some(existing) if existing.eq_ignore_ascii_case(&operation.sha) => {}
        Some(existing) => {
            return Err(GitError::Other(format!(
                "Temporary branch '{pinned}' already exists at {existing} instead of {}; delete it and run again",
                operation.sha
            )));
        }
        None => {
            client
                .create_branch_from_sha(&operation.repository, &operation.sha, &pinned, true)
                .await?;
        }
    }

    let result = open_and_merge(client, operation, options, &pinned, Some(tip)).await;
    // The branch is only needed until the pull request is merged. After a failure, or when the
    // pull requests are only opened, it stays because an open pull request needs its head.
    match &result {
        Ok(PrOutcome::Merged { .. } | PrOutcome::UpToDate) if options.merge => {
            if let Err(error) = client.delete_branch(&operation.repository, &pinned).await {
                eprintln!(
                    "Could not delete temporary branch '{pinned}' in {}: {error}",
                    operation.repository
                );
            }
        }
        _ => eprintln!(
            "Temporary branch '{pinned}' was left in {}",
            operation.repository
        ),
    }
    result
}

/// Open a pull request from `pr_head` into the base of `operation` and merge it when asked to.
///
/// `branch_tip` is set when `pr_head` holds the manifest commit while the branch itself has moved
/// on to the commit given.
async fn open_and_merge(
    client: &GithubClient,
    operation: &ManifestPrPlan,
    options: &ManifestPrOptions,
    pr_head: &str,
    branch_tip: Option<String>,
) -> Result<PrOutcome, GitError> {
    let title = options
        .title
        .clone()
        .unwrap_or_else(|| format!("Merge '{}' into '{}'", operation.head, operation.base));
    let created = client
        .create_pr(&CreatePrOptions {
            url: operation.repository.clone(),
            head: pr_head.to_string(),
            base: operation.base.clone(),
            title,
            body: options.body.clone(),
            reviewers: options.reviewers.clone(),
            should_merge: options.merge,
        })
        .await?;
    let Some((pr_number, sha)) = created else {
        // Without a merge, `create_pr` never returns the pull request. With one, it only returns
        // nothing when the head has no commits that are not already in the base.
        return Ok(if options.merge {
            PrOutcome::UpToDate
        } else {
            PrOutcome::Opened
        });
    };
    client
        .merge_pr(&MergePrOptions {
            url: operation.repository.clone(),
            pr_number,
            method: options.merge_method,
            title: options.merge_title.clone(),
            message: options.merge_message.clone(),
            sha: Some(sha),
            force: options.force_merge,
        })
        .await?;
    Ok(PrOutcome::Merged { branch_tip })
}

fn print_pr_plan(plan: &[ManifestPrPlan], options: &ManifestPrOptions) {
    let action = if options.merge {
        "opened and merged"
    } else {
        "opened"
    };
    println!(
        "DRY RUN: {} pull request(s) would be {action}. Base branches and the current branch tips are checked when it runs for real.",
        plan.len()
    );
    for operation in plan {
        let commit = if operation.sha.is_empty() {
            "branch tip".to_string()
        } else {
            short_sha(&operation.sha)
        };
        println!(
            "{}\t{}\t{}@{commit} -> {}",
            operation.component, operation.repository, operation.head, operation.base
        );
    }
}

async fn collect_results<F>(
    kind: &str,
    count: usize,
    mut futures: FuturesUnordered<F>,
) -> Result<(), GitError>
where
    F: Future<Output = (ManifestRefPlan, Result<(), GitError>)>,
{
    let mut errors = Vec::new();
    while let Some((operation, result)) = futures.next().await {
        match result {
            Ok(()) => println!(
                "Successfully created {kind} '{}' for {} ({})",
                operation.target_ref, operation.component, operation.repository
            ),
            Err(error) => {
                eprintln!(
                    "Failed to create {kind} '{}' for {} ({}): {error}",
                    operation.target_ref, operation.component, operation.repository
                );
                errors.push((operation.component, error));
            }
        }
    }

    if errors.is_empty() {
        Ok(())
    } else {
        Err(GitError::ErrorWithRepoInfo(
            Box::new(GitError::MultipleErrors(errors)),
            count,
        ))
    }
}

fn print_modify_plan(plan: &[ManifestRefPlan], options: &ManifestModifyOptions) {
    println!(
        "DRY RUN: '{}' would be replaced with '{}' in {} branch(es)",
        options.old_text,
        options.new_text,
        plan.len()
    );
    for operation in plan {
        println!(
            "{}\t{}\t{}",
            operation.component, operation.repository, operation.target_ref
        );
    }
}

fn print_plan(kind: &str, plan: &[ManifestRefPlan]) {
    println!(
        "DRY RUN: {} {kind} reference(s) would be created",
        plan.len()
    );
    for operation in plan {
        println!(
            "{}\t{}\t{}\t{}\t{}",
            operation.component,
            operation.repository,
            operation.source_branch,
            operation.target_ref,
            operation.sha
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repo_label_drops_the_host() {
        assert_eq!(
            repo_label("https://github.com/acceldata-io/livy"),
            "acceldata-io/livy"
        );
    }

    #[test]
    fn pinned_branch_name_carries_the_head_and_the_commit() {
        let sha = "2ab44f41e318542d6dd59ce8564a19314ee13128";
        assert_eq!(
            pinned_branch_name("rel/ODP-AMBARI-3.0.1.1", sha),
            "manifest-merge/rel/ODP-AMBARI-3.0.1.1-2ab44f41e318"
        );
        // Two heads on the same commit never share a temporary branch.
        assert_ne!(
            pinned_branch_name("nightly/ODP-3.3.6.7", sha),
            pinned_branch_name("nightly/ODP-3.5.1.3.3.6.7", sha)
        );
        assert_eq!(short_sha(sha), "2ab44f4");
    }

    #[test]
    fn first_line_keeps_one_short_line() {
        let error = GitError::Other(format!("{}\nsecond line", "x".repeat(300)));
        let line = first_line(&error);
        assert!(!line.contains('\n'));
        assert_eq!(line.chars().count(), 140);
    }

    #[test]
    fn dry_run_plan_does_not_require_a_client() {
        let plan = [ManifestRefPlan {
            component: "hadoop".to_string(),
            repository: "https://github.com/acceldata-io/hadoop".to_string(),
            source_branch: "nightly/ODP-3.3.6.5".to_string(),
            target_ref: "rel/ODP-3.3.6.6-1".to_string(),
            sha: "68e511577e6e77e3f47427d05643d076bfe896ca".to_string(),
        }];
        print_plan("branch", &plan);
    }
}
