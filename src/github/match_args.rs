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
#[cfg(feature = "aws")]
use crate::cli::BackupDestination;
use crate::cli::{
    AppArgs, BackupCommand, BranchCommand, Command, PRCommand, ReleaseCommand, RepoCommand,
    RepositoryType, TagCommand, cli,
};
use crate::config::Config;
use crate::error::GitError;
use crate::github::client::{GithubClient, OutputMode};
use crate::github::manifest::{
    ManifestModifyOptions, ManifestPrOptions, create_manifest_branches, create_manifest_tags,
    modify_manifest_branches, open_manifest_prs,
};
use crate::github::manifest_delete::delete_manifest_branches;
use crate::init::generate_config;
use crate::manifest::ComponentManifest;
use crate::utils::pr::{CreatePrOptions, MergePrOptions};
use crate::utils::repo::Checks;
use crate::utils::repo::RepoChecks;
use clap_complete::{
    generate_to,
    shells::{Bash, Fish, Zsh},
};
use clap_mangen::Man;
use clap_verbosity_flag::log::LevelFilter;
use fancy_regex::Regex;
use indicatif::ProgressBar;
use std::collections::{HashMap, HashSet};
use std::env;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Parse the argument that gets passed, and run their associated methods
pub async fn match_arguments(app: &AppArgs, config: Config) -> Result<(), GitError> {
    // If we're trying to generate man pages or shell completion, we don't need
    // a GitHub token
    let token = match &app.command {
        Command::Generate { .. } | Command::Config { .. } => String::new(),
        _ => app
            .token
            .clone()
            .or_else(|| config.get_github_token().clone())
            .ok_or(GitError::MissingToken)?,
    };
    let verbose = if let Some(level) = app.verbosity.log_level() {
        level > LevelFilter::Info
    } else {
        false
    };
    let quiet = if let Some(level) = app.verbosity.log_level() {
        level <= LevelFilter::Error
    } else {
        false
    };
    let dry_run = app.dry_run;

    let fork_workaround_repositories = if app.with_fork_workaround {
        config.get_fork_workaround_repositories()
    } else {
        HashMap::new()
    };

    let repos = match app.repository_type {
        RepositoryType::Public => config.get_public_repositories(),
        RepositoryType::Private => config.get_private_repositories(),
        RepositoryType::Fork => config.get_fork_repositories(),
        RepositoryType::All => config.get_all_repositories(),
        RepositoryType::Custom => {
            let name = app.repository_group.clone().unwrap_or_default();
            let repository: Option<Vec<String>> = config
                .repos
                .custom
                .get(&app.repository_group.clone().unwrap_or_default())
                .cloned();
            if let Some(repository) = &repository {
                if repository.is_empty() {
                    return Err(GitError::EmptyGroup(name));
                }
                repository.clone()
            } else {
                return Err(GitError::InvalidGroup(name));
            }
        }
    };
    // Remove any duplicate repositories. This shouldn't have any meaningful performance impact
    // since there won't ever be thousands of repositories configured.
    // Collect it into a Vec so that we have a consistent ordered collection
    let repos = repos
        .into_iter()
        .collect::<HashSet<_>>()
        .into_iter()
        .collect::<Vec<_>>();
    let number_of_repos = repos.len();
    // If for some reason we cannot get the number of threads and the user doesn't try to define it,
    // default to 4, which seems like a reasonable minimum expectation for most systems.
    let default_jobs = std::thread::available_parallelism()
        .map(std::num::NonZero::get)
        .unwrap_or(4);

    // Prioritize the command line argument or env variable over the config file
    let slack_webhook = app
        .slack_webhook
        .clone()
        .or_else(|| config.slack.webhook_url.clone());

    // This value must be greater than 0
    let jobs: usize = app.jobs.unwrap_or(default_jobs);

    let cache_file = app.cache_file.to_owned();
    let cache_ttl = app.ttl;
    let cache_update = app.update_cache;

    let client = GithubClient::new(
        &token,
        &config,
        jobs,
        slack_webhook,
        cache_file,
        cache_ttl,
        cache_update,
    )?;
    if !token.is_empty() && verbose {
        let (rest_limit, graphql_limit) =
            tokio::join!(client.get_rate_limit(), client.get_graphql_limit());

        if rest_limit.is_err() {
            eprintln!("Warning: Could not fetch REST API rate limit");
        }
        if graphql_limit.is_err() {
            eprintln!("Warning: Could not fetch GraphQL API rate limit");
        }
    }

    let result = match &app.command {
        Command::Tag { cmd } => {
            match_tag_cmds(&client, repos, cmd, fork_workaround_repositories, dry_run).await
        }
        Command::Repo { cmd } => {
            match_repo_cmds(
                &client,
                repos,
                config,
                cmd,
                fork_workaround_repositories,
                dry_run,
            )
            .await
        }
        Command::Branch { cmd } => match_branch_cmds(&client, repos, cmd, quiet, dry_run).await,
        Command::Release { cmd } => match_release_cmds(&client, repos, config, cmd).await,
        Command::PR { cmd } => match_pr_cmds(&client, repos, config, cmd, dry_run).await,
        Command::Backup { cmd } => {
            match_backup_cmds(&client, repos, config, cmd, fork_workaround_repositories).await
        }
        Command::Config { file, force } => {
            generate_config(file.as_ref(), *force)?;
            Ok(())
        }
        Command::Generate { kind, out } => {
            let mut cmd = cli();

            let out_dir = out.clone().unwrap_or_else(|| env::current_dir().unwrap());
            match kind.as_str() {
                "bash" => {
                    generate_to(Bash, &mut cmd, "git_sync", out_dir)?;
                    println!("Generated bash completions");
                }
                "zsh" => {
                    generate_to(Zsh, &mut cmd, "git_sync", out_dir)?;
                    println!("Generated zsh completions");
                }
                "fish" => {
                    generate_to(Fish, &mut cmd, "git_sync", out_dir)?;
                    println!("Generated fish completions");
                }
                "man" => {
                    let out_dir = out.clone().unwrap_or_else(|| env::current_dir().unwrap());
                    let cmd = cli();
                    generate_man_pages(cmd, &out_dir, None);
                    println!("Man pages generated");
                }
                _ => {}
            }
            Ok(())
        }
    };
    // despite collecting the messages and errors always, we only actually send them to slack if
    // it's enabled.
    #[cfg(feature = "slack")]
    if app.slack {
        client.slack_message().await;
    }
    if let Err(e) = result {
        match e {
            GitError::MultipleErrors(_) => {
                Err(GitError::ErrorWithRepoInfo(Box::new(e), number_of_repos))
            }
            _ => Err(e),
        }
    } else {
        Ok(())
    }
}

/// Process all Tag commands
#[allow(clippy::too_many_lines)]
async fn match_tag_cmds(
    client: &GithubClient,
    repos: Vec<String>,
    cmd: &TagCommand,
    fork_workaround: HashMap<String, String>,
    dry_run: bool,
) -> Result<(), GitError> {
    match cmd {
        TagCommand::Compare(compare_cmd) => {
            let repository = compare_cmd.repository.as_ref();
            if compare_cmd.all && !repos.is_empty() {
                client.diff_all_tags(repos).await?;
            } else if compare_cmd.all && repos.is_empty() {
                return Err(GitError::NoReposConfigured);
            } else if let Some(repository) = repository {
                let _diffs = client.diff_tags(repository).await?;
            } else {
                return Err(GitError::MissingRepositoryName);
            }
        }
        TagCommand::Show(show_cmd) => {
            let repository = show_cmd.repository.as_ref();

            let pb = spinner(client.is_tty, "Fetching tags...");

            let sorted = if let Some(repository) = repository {
                let mut output = client.filter_tags(repository, &show_cmd.filter).await?;
                output.sort();
                if !output.is_empty() && client.is_tty {
                    println!("Repository '{repository}'");
                }
                vec![(repository.clone(), output)]
            } else if show_cmd.all {
                let output = client.filter_all_tags(&repos[..], &show_cmd.filter).await?;
                pb.set_message("Sorting tags...");
                let sorted: Vec<(String, Vec<String>)> = output
                    .into_iter()
                    .map(|(repo, mut tags)| {
                        tags.sort();
                        (repo, tags)
                    })
                    .collect();

                pb.finish_with_message("Tag processing complete");
                sorted
            } else {
                return Err(GitError::MissingRepositoryName);
            };

            for (repository, tags) in &sorted {
                if client.is_tty {
                    println!("Repository '{repository}'");
                }
                let prefix = if client.is_tty {
                    "Tag"
                } else {
                    repository.as_str()
                };
                for tag in tags {
                    println!("\t{prefix}: '{tag}'");
                }
            }

            /*if let Some(repository) = repository {
                let mut output = client.filter_tags(repository, &show_cmd.filter).await?;
                output.sort();
                if !output.is_empty() && client.is_tty {
                    println!("Repository '{repository}'");
                }
                for tag in output {
                    println!("\tTag: '{tag}'");
                }
            } else if show_cmd.all {
                let output = client.filter_all_tags(&repos[..], &show_cmd.filter).await?;
                let sorted: Vec<(String, Vec<String>)> = output
                    .into_iter()
                    .map(|(repo, mut tags)| {
                        tags.sort();
                        (repo, tags)
                    })
                    .collect();
                if !sorted.is_empty() {
                    for (repository, tags) in sorted {
                        if client.is_tty {
                            println!("Repository '{repository}'");
                        }
                        for tag in tags {
                            // Give some extra context to non-interactive use
                            // This could come up if piping the output or redirecting stdout to a
                            // file.
                            let prefix = if client.is_tty {
                                String::from("Tag")
                            } else {
                                repository.clone()
                            };
                            println!("\t{prefix}: '{tag}'");
                        }
                    }
                }
            }
            */
        }
        TagCommand::Missing(missing_cmd) => {
            let repository = missing_cmd.repository.as_ref();
            let tag = missing_cmd.tag.trim_ascii();

            if missing_cmd.all {
                let mut no_missing_tags = true;
                let present = client.is_tag_present_all(&repos[..], tag).await?;
                for (repo, found) in present {
                    if !found {
                        println!("Tag '{tag}' is missing from {repo}");
                        no_missing_tags = false;
                    }
                }
                if no_missing_tags {
                    println!("Tag '{tag}' is present in all checked repositories");
                }
            } else if let Some(repository) = repository {
                let present = client.is_tag_present(repository, tag).await?;
                if present {
                    println!("'{tag}' is present in {repository}");
                } else {
                    println!("'{tag}' is missing from {repository}");
                }
            } else {
                return Err(GitError::MissingRepositoryName);
            }
        }
        TagCommand::Create(create_cmd) => {
            if let Some(manifest_source) = &create_cmd.manifest {
                let source_release_version = create_cmd
                    .source_release_version
                    .as_deref()
                    .ok_or_else(|| {
                        GitError::Other(
                            "--source-release-version is required with --manifest".to_string(),
                        )
                    })?;
                let new_version = create_cmd.new_version.as_deref().ok_or_else(|| {
                    GitError::Other("--new-version is required with --manifest".to_string())
                })?;
                let manifest = ComponentManifest::load(manifest_source).await?;
                let plan = manifest.tag_plan(source_release_version, new_version)?;
                create_manifest_tags(client, plan, dry_run).await?;
                return Ok(());
            }

            let tag = create_cmd.tag.as_ref().ok_or_else(|| {
                GitError::Other("--tag is required without --manifest".to_string())
            })?;
            let branch = create_cmd.branch.as_ref().ok_or_else(|| {
                GitError::Other("--branch is required without --manifest".to_string())
            })?;
            let repository = create_cmd.repository.as_ref();

            if create_cmd.all {
                client.create_all_tags(tag, branch, &repos[..]).await?;
            } else if let Some(repository) = repository {
                client.create_tag(repository, tag, branch).await?;
            } else {
                return Err(GitError::MissingRepositoryName);
            }
        }
        TagCommand::Delete(delete_cmd) => {
            let repository = delete_cmd.repository.as_ref();

            if delete_cmd.all {
                client.delete_all_tags(&delete_cmd.tag, &repos).await?;
            } else if let Some(repository) = repository {
                client.delete_tag(repository, &delete_cmd.tag).await?;
            } else {
                return Err(GitError::MissingRepositoryName);
            }
        }
        TagCommand::Download(download_cmd) => {
            let repository = download_cmd.repository.as_ref();
            let output_folder = download_cmd.output_dir.clone();
            let filter = download_cmd.filter.clone().unwrap_or(String::new());
            let prefix = download_cmd.prefix.clone();

            if download_cmd.all {
                client
                    .download_all_tags(
                        &repos[..],
                        download_cmd.tag.clone(),
                        filter,
                        &output_folder,
                        prefix,
                    )
                    .await?;
            } else if let Some(repository) = repository {
                client
                    .download_tags(
                        repository,
                        download_cmd.tag.clone(),
                        filter,
                        &output_folder,
                        prefix,
                    )
                    .await?;
            } else {
                return Err(GitError::MissingRepositoryName);
            }
        }
        TagCommand::Sync(sync_cmd) => {
            let repository = sync_cmd.repository.as_ref();
            // By default, this is false
            let process_annotated_tags = sync_cmd.with_annotated;

            if sync_cmd.all {
                client
                    .sync_all_tags(process_annotated_tags, &repos[..], fork_workaround, dry_run)
                    .await?;
            } else if let Some(repository) = repository {
                if let Some(parent) = fork_workaround.get(repository) {
                    client
                        .sync_tags(repository, Some(parent), process_annotated_tags, dry_run)
                        .await?;
                } else {
                    client
                        .sync_tags(repository, None, process_annotated_tags, dry_run)
                        .await?;
                }
            } else {
                return Err(GitError::MissingRepositoryName);
            }
        }
    }
    Ok(())
}
/// Process all Branch commands
#[allow(clippy::too_many_lines)]
async fn match_branch_cmds(
    client: &GithubClient,
    repos: Vec<String>,
    cmd: &BranchCommand,
    quiet: bool,
    dry_run: bool,
) -> Result<(), GitError> {
    match cmd {
        BranchCommand::Create(create_cmd) => {
            if let Some(manifest_source) = &create_cmd.manifest {
                let source_release_version = create_cmd
                    .source_release_version
                    .as_deref()
                    .ok_or_else(|| {
                        GitError::Other(
                            "--source-release-version is required with --manifest".to_string(),
                        )
                    })?;
                let new_version = create_cmd.new_version.as_deref().ok_or_else(|| {
                    GitError::Other("--new-version is required with --manifest".to_string())
                })?;
                let new_branch_prefix =
                    create_cmd.new_branch_prefix.as_deref().ok_or_else(|| {
                        GitError::Other(
                            "--new-branch-prefix is required with --manifest".to_string(),
                        )
                    })?;
                let manifest = ComponentManifest::load(manifest_source).await?;
                let plan =
                    manifest.branch_plan(source_release_version, new_version, new_branch_prefix)?;
                create_manifest_branches(client, plan, quiet, dry_run).await?;
                return Ok(());
            }

            let repository = create_cmd.repository.as_ref();
            let (base_branch, base_tag, new) = (
                create_cmd.base_branch.clone(),
                create_cmd.base_tag.clone(),
                create_cmd.new_branch.as_ref().ok_or_else(|| {
                    GitError::Other("--new-branch is required without --manifest".to_string())
                })?,
            );
            if let Some(base) = &base_branch {
                if create_cmd.all {
                    client
                        .create_all_branches(base, &String::new(), new, &repos[..], quiet)
                        .await?;
                } else if let Some(repository) = repository {
                    client.create_branch(repository, &base, new, quiet).await?;
                }
            } else if let Some(tag) = &base_tag {
                if create_cmd.all {
                    client
                        .create_all_branches(&String::new(), tag, new, &repos[..], quiet)
                        .await?;
                } else if let Some(repository) = repository {
                    client
                        .create_branch_from_tag(repository, &tag, new, quiet)
                        .await?;
                }
            } else {
                return Err(GitError::Other(
                    "--base-branch or --base-tag is required without --manifest".to_string(),
                ));
            }
        }
        BranchCommand::Delete(delete_cmd) => {
            if let Some(manifest_source) = &delete_cmd.manifest {
                let manifest = ComponentManifest::load(manifest_source).await?;
                let plan = manifest.delete_plan(&delete_cmd.exclude_component)?;
                delete_manifest_branches(client, plan, dry_run).await?;
                return Ok(());
            }

            if !delete_cmd.exclude_component.is_empty() {
                return Err(GitError::Other(
                    "--exclude-component can only be used with --manifest".to_string(),
                ));
            }

            let branch = delete_cmd.branch.as_ref().ok_or_else(|| {
                GitError::Other("--branch is required without --manifest".to_string())
            })?;
            let repository = delete_cmd.repository.as_ref();
            if dry_run {
                let targets = if delete_cmd.all {
                    repos.clone()
                } else {
                    repository.cloned().into_iter().collect()
                };
                println!(
                    "DRY RUN: branch '{branch}' would be deleted in {} repository(ies)",
                    targets.len()
                );
                for target in targets {
                    println!("{target}");
                }
                return Ok(());
            }
            if delete_cmd.all {
                client.delete_all_branches(branch, &repos).await?;
            } else if let Some(repository) = repository {
                client.delete_branch(repository, branch).await?;
            }
        }
        BranchCommand::Download(download_cmd) => {
            let repository = download_cmd.repository.as_ref();
            let output_folder = download_cmd.output_dir.clone();
            let filter = download_cmd.filter.clone().unwrap_or(String::new());
            let prefix = download_cmd.prefix.clone();

            if download_cmd.all {
                client
                    .download_all_branches(
                        &repos[..],
                        download_cmd.branch.clone(),
                        filter,
                        &output_folder,
                        prefix,
                    )
                    .await?;
            } else if let Some(repository) = repository {
                client
                    .download_branches(
                        repository,
                        download_cmd.branch.clone(),
                        filter,
                        &output_folder,
                        prefix,
                    )
                    .await?;
            } else {
                return Err(GitError::MissingRepositoryName);
            }
        }
        BranchCommand::Modify(modify_cmd) => {
            let repository = modify_cmd.repository.clone();
            let message = modify_cmd.message.clone();
            // Awkwardly named, I know, but since it's a boolean we don't have too many options
            let is_version = !modify_cmd.not_version;
            let (old_text, new_text) = (modify_cmd.old.clone(), modify_cmd.new.clone());

            if let Some(manifest_source) = &modify_cmd.manifest {
                let manifest = ComponentManifest::load(manifest_source).await?;
                // By default the branches listed in the manifest are changed as they are. The
                // three version options together switch to the branches `branch create` would
                // derive from it.
                let plan = match (
                    modify_cmd.source_release_version.as_deref(),
                    modify_cmd.new_version.as_deref(),
                    modify_cmd.new_branch_prefix.as_deref(),
                ) {
                    (None, None, None) => manifest.source_branch_plan()?,
                    (Some(source_release_version), Some(new_version), Some(new_branch_prefix)) => {
                        manifest.edit_branch_plan(
                            source_release_version,
                            new_version,
                            new_branch_prefix,
                        )?
                    }
                    _ => {
                        return Err(GitError::Other(
                            "--source-release-version, --new-version and --new-branch-prefix must be given together, or all left out to change the manifest's own branches"
                                .to_string(),
                        ));
                    }
                };
                modify_manifest_branches(
                    client,
                    plan,
                    ManifestModifyOptions {
                        old_text,
                        new_text,
                        message,
                        dry_run,
                        is_version,
                        quiet,
                    },
                )
                .await?;
                return Ok(());
            }

            let branch = modify_cmd.branch.clone().ok_or_else(|| {
                GitError::Other("--branch is required without --manifest".to_string())
            })?;
            if modify_cmd.all {
                client
                    .modify_all_branches(
                        branch,
                        old_text,
                        new_text,
                        &repos[..],
                        message,
                        dry_run,
                        is_version,
                        quiet,
                    )
                    .await?;
            } else if let Some(repository) = &repository {
                client
                    .modify_branch(
                        repository.clone(),
                        branch,
                        old_text,
                        new_text,
                        message,
                        dry_run,
                        is_version,
                        quiet,
                    )
                    .await?;
            }
        }
        BranchCommand::Show(show_cmd) => {
            let repository = show_cmd.repository.as_ref();
            let pb = spinner(client.is_tty, "Fetching branches...");
            let sorted: Vec<(String, Vec<String>)> = if let Some(repository) = repository {
                let mut branches = client.filter_branches(repository, &show_cmd.filter).await?;
                branches.sort();
                if repository.is_empty() {
                    vec![]
                } else {
                    vec![(repository.clone(), branches)]
                }
            } else if show_cmd.all {
                let output = client
                    .filter_all_branches(&repos[..], &show_cmd.filter)
                    .await?;
                pb.set_message("Sorting branches...");
                let sorted: Vec<(String, Vec<String>)> = output
                    .into_iter()
                    .map(|(repo, mut branches)| {
                        branches.sort();
                        (repo, branches)
                    })
                    .collect();

                pb.finish_with_message("Branch processing complete");
                sorted
            } else {
                return Err(GitError::MissingRepositoryName);
            };

            for (repository, branches) in sorted {
                if client.is_tty {
                    println!("Repository '{repository}'");
                }
                let prefix = if client.is_tty {
                    "Branch"
                } else {
                    repository.as_str()
                };
                for branch in &branches {
                    println!("\t{prefix}: '{branch}'");
                }
            }
        }
        BranchCommand::Missing(missing_cmd) => {
            let repository = missing_cmd.repository.as_ref();
            let branch = missing_cmd.branch.trim_ascii();

            if missing_cmd.all {
                let pb = spinner(client.is_tty, "Checking for Missing Branches...");
                let mut no_missing_branches = true;
                let present = client.is_branch_present_all(&repos[..], branch).await?;
                pb.finish_with_message("Branch presence check complete");
                for (repo, found) in present {
                    if !found {
                        println!("Branch '{branch}' is missing from {repo}");
                        no_missing_branches = false;
                    }
                }
                if no_missing_branches {
                    println!("Branch '{branch}' is present in all checked repositories");
                }
            } else if let Some(repository) = repository {
                let present = client.is_branch_present(repository, branch).await?;
                if present {
                    println!("'{branch}' is present in {repository}");
                } else {
                    println!("'{branch}' is missing from {repository}");
                }
            } else {
                return Err(GitError::MissingRepositoryName);
            }
        }
    }
    Ok(())
}

/// Process all Repo commands
async fn match_repo_cmds(
    client: &GithubClient,
    repos: Vec<String>,
    config: Config,
    cmd: &RepoCommand,
    fork_workaround: HashMap<String, String>,
    dry_run: bool,
) -> Result<(), GitError> {
    match cmd {
        RepoCommand::Sync(sync_cmd) => {
            let repository = sync_cmd.repository.as_ref();
            let recursive = sync_cmd.recursive;
            let branch = sync_cmd.branch.as_ref();
            let forks_with_workaround = config.repos.fork_workaround.clone().unwrap_or_default();

            if sync_cmd.all {
                if fork_workaround.is_empty() {
                    client
                        .sync_all_forks(&repos[..], recursive, dry_run)
                        .await?;
                } else {
                    let (task1, task2) = tokio::join!(
                        client.sync_all_forks_workaround(fork_workaround.clone(), dry_run),
                        client.sync_all_forks(&repos[..], recursive, dry_run),
                    );
                    task1?;
                    task2?;
                }
            } else if let Some(repository) = repository {
                // Process repositories using git
                if let Some(parent) = fork_workaround.get(repository) {
                    client
                        .sync_with_upstream(repository, parent, dry_run)
                        .await?;
                } else if forks_with_workaround.contains_key(repository) {
                    return Err(GitError::NoUpstreamRepo(repository.clone()));
                } else if recursive {
                    client.sync_fork_recursive(repository, dry_run).await?;
                } else {
                    client.sync_fork(repository, branch, dry_run).await?;
                }
            } else {
                return Err(GitError::MissingRepositoryName);
            }
        }
        RepoCommand::Check(check_cmd) => {
            let repository = check_cmd.repository.as_ref();
            let (protected, license) = (check_cmd.protected, check_cmd.license);
            let old_branches = (check_cmd.old_branches, check_cmd.days_ago);
            let blacklist = config.misc.branch_blacklist.unwrap_or_default();
            let license_blacklist = config.misc.license_blacklist.unwrap_or_default();
            let filter = check_cmd.branch_filter.clone();
            let branch_filter = if let Some(filter) = filter {
                Some(Regex::new(&filter).map_err(|err| GitError::RegexError(Box::new(err)))?)
            } else {
                None
            };
            let checks = &RepoChecks {
                protected,
                license,
                old_branches,
                branch_filter: branch_filter.clone(),
            };

            if check_cmd.all {
                let result = client
                    .check_all_repositories(repos, checks, &blacklist)
                    .await?;

                if !client.is_tty {
                    println!("Repository,Branch,Date,License,Rules");
                }
                for res in &result {
                    let Checks {
                        branches,
                        rules,
                        license,
                        repo,
                    } = res.clone();
                    let check = res.clone();

                    let branches: Vec<Vec<String>> = branches
                        .iter()
                        .map(|(b, d)| vec![b.clone(), d.clone()])
                        .collect();
                    client.display_check_results(
                        vec!["Branch".to_string(), "Date".to_string()],
                        branches,
                        &rules,
                        license.as_ref(),
                        &repo,
                    );

                    client
                        .validate_check_results(
                            &repo,
                            check,
                            blacklist.clone(),
                            license_blacklist.clone(),
                        )
                        .await?;
                }
            } else if let Some(repository) = repository {
                let result = client
                    .check_repository(repository, blacklist.clone(), checks)
                    .await?;

                let Checks {
                    branches,
                    rules,
                    license,
                    repo,
                } = &result.clone();
                let branches = branches
                    .iter()
                    .map(|(b, d)| vec![b.clone(), d.clone()])
                    .collect();
                if !client.is_tty {
                    println!("Repository,Branch,Date,License,Rules");
                }
                client.display_check_results(
                    vec!["Branch".to_string(), "Date".to_string()],
                    branches,
                    rules,
                    license.as_ref(),
                    repo,
                );
                client
                    .validate_check_results(repository, result, blacklist, license_blacklist)
                    .await?;
            } else {
                return Err(GitError::MissingRepositoryName);
            }
        }
    }

    Ok(())
}

/// Process all PR commands
async fn match_pr_cmds(
    client: &GithubClient,
    repos: Vec<String>,
    _config: Config,
    cmd: &PRCommand,
    dry_run: bool,
) -> Result<(), GitError> {
    match cmd {
        PRCommand::Open(open_cmd) => {
            if let Some(manifest_source) = &open_cmd.manifest {
                let release = open_cmd
                    .source_release_version
                    .as_deref()
                    .unwrap_or_default();
                // Nothing has been opened yet if either of these fail, so report it to Slack here.
                let planned = match ComponentManifest::load(manifest_source).await {
                    Ok(manifest) => manifest.pr_plan(&open_cmd.base, release),
                    Err(error) => Err(error),
                };
                let plan = match planned {
                    Ok(plan) => plan,
                    Err(error) => {
                        client
                            .append_slack_error(format!(
                                "No pull requests were opened, the manifest plan failed: {error}"
                            ))
                            .await;
                        return Err(error);
                    }
                };
                open_manifest_prs(
                    client,
                    plan,
                    ManifestPrOptions {
                        title: open_cmd.title.clone(),
                        body: open_cmd.body.clone(),
                        reviewers: open_cmd.reviewers.clone(),
                        merge: open_cmd.merge,
                        merge_title: open_cmd.merge_title.clone(),
                        merge_message: open_cmd.merge_body.clone(),
                        merge_method: open_cmd.merge_method,
                        force_merge: open_cmd.force_merge,
                        dry_run,
                    },
                )
                .await?;
                return Ok(());
            }

            let repository = open_cmd
                .repository
                .clone()
                .unwrap_or_default()
                .trim()
                .to_owned();
            let head = open_cmd.head.clone().ok_or_else(|| {
                GitError::Other("--head is required without --manifest".to_string())
            })?;
            let merge = open_cmd.merge;
            let title = if let Some(t) = &open_cmd.title {
                t.clone()
            } else {
                format!("Merge '{head}' into '{}'", open_cmd.base)
            };
            let opts = CreatePrOptions {
                url: repository.clone(),
                head,
                base: open_cmd.base.clone(),
                title,
                body: open_cmd.body.clone(),
                reviewers: open_cmd.reviewers.clone(),
                should_merge: merge,
            };

            let mut merge_opts = if merge {
                Some(MergePrOptions {
                    url: repository.clone(),
                    pr_number: 0,
                    method: open_cmd.merge_method,
                    title: open_cmd.merge_title.clone(),
                    message: open_cmd.merge_body.clone(),
                    sha: open_cmd.sha.clone(),
                    force: open_cmd.force_merge,
                })
            } else {
                None
            };

            if open_cmd.all {
                // Merging is handled within the create_all_prs method. It gets complicated
                // managing the SHA for the latest commit across multiple repositories otherwise
                let _pr_hashmap = client.create_all_prs(&opts, merge_opts, repos).await?;
            } else if !repository.is_empty() {
                let Some((pr_number, sha)) = client.create_pr(&opts).await? else {
                    return Ok(());
                };
                if let Some(opts) = merge_opts.as_mut() {
                    opts.pr_number = pr_number;
                    if let Some(sha) = open_cmd.sha.clone() {
                        opts.sha = Some(sha);
                    } else {
                        opts.sha = Some(sha);
                    }
                    client.merge_pr(opts).await?;
                }
            } else {
                return Err(GitError::MissingRepositoryName);
            }
        }
    }
    Ok(())
}
/// Process all Release commands
async fn match_release_cmds(
    client: &GithubClient,
    repos: Vec<String>,
    _config: Config,
    cmd: &ReleaseCommand,
) -> Result<(), GitError> {
    match cmd {
        ReleaseCommand::Create(create_cmd) => {
            let repository = create_cmd.repository.as_ref();
            let skip_missing_previous_tag = create_cmd.skip_missing_tag;
            let previous_release = create_cmd.previous_release.clone().unwrap_or_default();
            if create_cmd.all {
                client
                    .create_all_releases(
                        &create_cmd.current_release,
                        &previous_release,
                        create_cmd.release_name.as_deref(),
                        repos,
                        skip_missing_previous_tag,
                    )
                    .await?;
            } else if let Some(repository) = repository {
                client
                    .create_release(
                        repository,
                        &create_cmd.current_release,
                        &previous_release,
                        create_cmd.release_name.as_deref(),
                        skip_missing_previous_tag,
                    )
                    .await?;
            }
        }
    }

    Ok(())
}
/// Process all backup commands
async fn match_backup_cmds(
    client: &GithubClient,
    repos: Vec<String>,
    config: Config,
    cmd: &BackupCommand,
    fork_workaround: HashMap<String, String>,
) -> Result<(), GitError> {
    match cmd {
        BackupCommand::Create(create_cmd) => {
            let repository = create_cmd.repository.as_ref();
            let passed_path = create_cmd.path.as_ref();
            let current_dir;
            #[cfg(feature = "aws")]
            let dest = create_cmd.destination;
            let atomic = create_cmd.atomic;
            // This is only a meaningful option when '--all' is passed
            let enable_blacklist = create_cmd.blacklist;
            let blacklist = if enable_blacklist {
                config.misc.backup_blacklist.unwrap_or_default()
            } else {
                HashSet::new()
            };

            let path = if let Some(p) = passed_path {
                p
            } else {
                current_dir = env::current_dir()?;
                current_dir.as_path()
            };
            #[cfg(feature = "aws")]
            let bucket = create_cmd.bucket.as_ref();

            if create_cmd.all {
                let mut repos = repos;
                if !fork_workaround.is_empty() {
                    repos.extend(fork_workaround.keys().cloned());
                }
                #[cfg_attr(not(feature = "aws"), allow(unused_variables))]
                let successful = client
                    .backup_all_repos(&repos[..], path, blacklist, atomic)
                    .await?;
                #[cfg(feature = "aws")]
                if dest == BackupDestination::S3 {
                    if let Some(bucket) = bucket {
                        client.backup_all_to_s3(successful, bucket).await?;
                    } else {
                        return Err(GitError::Other(
                            "No bucket provided for aws backup".to_string(),
                        ));
                    }
                    return Ok(());
                }
            } else if let Some(repository) = repository {
                if client.is_tty {
                    // If this fails, we just won't get cli output.
                    let _ = client.output.set(OutputMode::Print);
                }
                #[cfg_attr(not(feature = "aws"), allow(unused_variables))]
                let repo_dist = client.backup_repo(repository.clone(), path, atomic).await?;
                #[cfg(feature = "aws")]
                if dest == BackupDestination::S3 {
                    if let Some(bucket) = bucket {
                        client.backup_to_s3(&repo_dist, bucket).await?;
                    } else {
                        return Err(GitError::Other(
                            "No bucket provided for aws backup".to_string(),
                        ));
                    }
                    return Ok(());
                }
            }
        }
    }
    Ok(())
}

/// Helper to write man pages
fn write_man(cmd: &mut clap::Command, out_dir: &Path, name: &str) {
    let man = Man::new(cmd.clone());
    let mut file = File::create(out_dir.join(name)).unwrap();
    man.render(&mut file).unwrap();
}

/// Generate man pages for all subcommands. Otherwise, we only get a manpage for the root command.
fn generate_man_pages(mut cmd: clap::Command, out_dir: &PathBuf, parent: Option<String>) {
    let name = if let Some(parent) = parent {
        format!("git_sync-{parent}.1")
    } else {
        "git_sync.1".to_string()
    };
    write_man(&mut cmd, out_dir, &name);

    for subcommand in cmd.get_subcommands() {
        if subcommand.is_hide_set() {
            continue;
        }
        let sub_name = subcommand.get_name().to_string().replace('_', "-");
        generate_man_pages(subcommand.clone(), out_dir, Some(sub_name));
    }
}

fn spinner(is_tty: bool, msg: &str) -> ProgressBar {
    let pb = if is_tty {
        ProgressBar::new_spinner()
    } else {
        ProgressBar::hidden()
    };
    pb.enable_steady_tick(Duration::from_millis(100));
    pb.set_message(msg.to_string());
    pb
}
