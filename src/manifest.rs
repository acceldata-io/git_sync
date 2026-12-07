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

//! Parse component manifests and turn them into validated Git reference plans.

use crate::error::GitError;
use serde::Deserialize;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::Path;

/// A build's component manifest.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub struct ComponentManifest {
    /// Build artifact directory represented by this manifest.
    pub build_artifact_path: Option<String>,
    /// Release version represented by this manifest.
    pub release_version: Option<String>,
    /// Repositories and exact revisions used by the build.
    pub repos: BTreeMap<String, ManifestRepository>,
}

/// One component entry in a component manifest.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub struct ManifestRepository {
    /// GitHub repository URL.
    pub url: String,
    /// Source branch used by the build.
    pub branch: String,
    /// Exact commit used by the build. Required to create branches and tags, and ignored when
    /// editing branches in place, so a hand-edited manifest may leave it out for that.
    #[serde(default)]
    pub sha: String,
}

/// One validated reference creation operation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ManifestRefPlan {
    /// Manifest component name.
    pub component: String,
    /// Normalized HTTPS GitHub repository URL.
    pub repository: String,
    /// Source branch recorded in the manifest.
    pub source_branch: String,
    /// Branch or tag that will be created.
    pub target_ref: String,
    /// Exact commit for the new reference.
    pub sha: String,
}

/// One validated pull request: a component branch merged into its own base branch.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ManifestPrPlan {
    /// Manifest component name.
    pub component: String,
    /// Normalized HTTPS GitHub repository URL.
    pub repository: String,
    /// Branch recorded in the manifest, which holds the changes.
    pub head: String,
    /// Branch the changes are merged into.
    pub base: String,
    /// Commit the manifest recorded for the head. It is the commit that gets merged, even when
    /// the branch has moved on since. May be empty in a hand-edited manifest, in which case the
    /// branch tip is merged.
    pub sha: String,
}

impl ComponentManifest {
    /// Parse a component manifest from YAML.
    pub fn from_yaml(yaml: &str) -> Result<Self, GitError> {
        let mut manifest: Self = serde_yaml_ng::from_str(yaml).map_err(|e| {
            GitError::Other(format!("Failed to parse component manifest YAML: {e}"))
        })?;

        if manifest.repos.is_empty() {
            return Err(GitError::Other(
                "Component manifest contains no repositories".to_string(),
            ));
        }

        manifest.build_artifact_path = trim_optional(manifest.build_artifact_path);
        manifest.release_version = trim_optional(manifest.release_version);
        for repository in manifest.repos.values_mut() {
            repository.url = repository.url.trim().to_string();
            repository.branch = repository.branch.trim().to_string();
            repository.sha = repository.sha.trim().to_string();
        }
        Ok(manifest)
    }

    /// Load a component manifest from a local path or an HTTP(S) URL.
    pub async fn load(source: &str) -> Result<Self, GitError> {
        let source = source.trim();
        if source.is_empty() {
            return Err(GitError::Other(
                "Component manifest path or URL must not be empty".to_string(),
            ));
        }

        let yaml = if source.starts_with("https://") || source.starts_with("http://") {
            reqwest::get(source)
                .await
                .map_err(|e| GitError::Other(format!("Failed to fetch '{source}': {e}")))?
                .error_for_status()
                .map_err(|e| GitError::Other(format!("Failed to fetch '{source}': {e}")))?
                .text()
                .await
                .map_err(|e| GitError::Other(format!("Failed to read '{source}': {e}")))?
        } else {
            fs::read_to_string(Path::new(source)).map_err(|e| {
                GitError::Other(format!("Failed to read component manifest '{source}': {e}"))
            })?
        };

        Self::from_yaml(&yaml)
    }

    /// Build and validate branch creation operations for all manifest entries.
    pub fn branch_plan(
        &self,
        source_release_version: &str,
        new_version: &str,
        new_branch_prefix: &str,
    ) -> Result<Vec<ManifestRefPlan>, GitError> {
        self.build_plan(
            source_release_version,
            new_version,
            Some(new_branch_prefix),
            true,
        )
    }

    /// Build the branches that [`Self::branch_plan`] would create, for editing them in place
    /// (for example `branch modify`). Names are derived identically, but commit SHAs are not
    /// needed or checked, so a hand-edited manifest may omit them.
    pub fn edit_branch_plan(
        &self,
        source_release_version: &str,
        new_version: &str,
        new_branch_prefix: &str,
    ) -> Result<Vec<ManifestRefPlan>, GitError> {
        self.build_plan(
            source_release_version,
            new_version,
            Some(new_branch_prefix),
            false,
        )
    }

    /// Build and validate tag creation operations for all manifest entries.
    pub fn tag_plan(
        &self,
        source_release_version: &str,
        new_version: &str,
    ) -> Result<Vec<ManifestRefPlan>, GitError> {
        self.build_plan(source_release_version, new_version, None, true)
    }

    /// Build the list of branches recorded in the manifest, without deriving new names.
    ///
    /// This is for operations that edit a branch in place (for example `branch modify`) rather
    /// than creating one. The component skip rules match [`Self::branch_plan`], so a component
    /// that never gets a derived branch is not edited here either. Entries that share a
    /// repository and branch, such as aliases of the same component, appear once.
    /// `target_ref` and `source_branch` are both the manifest branch. Commit SHAs are not needed
    /// or checked.
    pub fn source_branch_plan(&self) -> Result<Vec<ManifestRefPlan>, GitError> {
        let mut plan = Vec::with_capacity(self.repos.len());
        let mut seen: HashSet<(String, String)> = HashSet::new();

        for (component, entry) in &self.repos {
            if should_skip_manifest_component(component, entry, true) {
                eprintln!("Skipping component '{component}'");
                continue;
            }

            validate_entry(component, entry, false)?;
            let repository = normalize_github_url(&entry.url)?;
            validate_ref_name(component, &entry.branch)?;

            if !seen.insert((repository.clone(), entry.branch.clone())) {
                continue;
            }
            plan.push(ManifestRefPlan {
                component: component.clone(),
                repository,
                source_branch: entry.branch.clone(),
                target_ref: entry.branch.clone(),
                sha: entry.sha.clone(),
            });
        }

        Ok(plan)
    }

    /// Build the branches to delete: the branches of [`Self::source_branch_plan`], except the ones
    /// that belong to the components named in `excluded_components`.
    ///
    /// Names are matched against the manifest's component names exactly (for example
    /// `odp-bigtop`, `hadoop-p1`, `livy3_5_1`), ignoring surrounding spaces and empty names. A
    /// name that is not in the manifest fails the plan, because a mistyped name would otherwise
    /// quietly leave the branch in the plan. The exclusion is by repository and branch, so when
    /// several components share one (aliases of the same component), excluding any of them keeps
    /// that branch. Excluding a component that is skipped anyway, such as `accelbuild`, is fine.
    pub fn delete_plan(
        &self,
        excluded_components: &[String],
    ) -> Result<Vec<ManifestRefPlan>, GitError> {
        let excluded: Vec<&str> = excluded_components
            .iter()
            .map(|name| name.trim())
            .filter(|name| !name.is_empty())
            .collect();

        let unknown: Vec<&str> = excluded
            .iter()
            .copied()
            .filter(|name| !self.repos.contains_key(*name))
            .collect();
        if !unknown.is_empty() {
            return Err(GitError::Other(format!(
                "Cannot exclude component(s) that are not in the manifest: {}. Components in the manifest: {}",
                unknown.join(", "),
                self.repos.keys().cloned().collect::<Vec<_>>().join(", ")
            )));
        }

        let mut kept: HashSet<(String, String)> = HashSet::new();
        for name in &excluded {
            let entry = &self.repos[*name];
            let repository = normalize_github_url(&entry.url)?;
            eprintln!(
                "Excluding component '{name}': keeping '{}' in {repository}",
                entry.branch
            );
            kept.insert((repository, entry.branch.clone()));
        }

        let plan: Vec<ManifestRefPlan> = self
            .source_branch_plan()?
            .into_iter()
            .filter(|operation| {
                !kept.contains(&(operation.repository.clone(), operation.target_ref.clone()))
            })
            .collect();
        if plan.is_empty() {
            return Err(GitError::Other(
                "Nothing is left to delete after excluding the requested components".to_string(),
            ));
        }
        Ok(plan)
    }

    /// Build one pull request per branch recorded in the manifest, each into its own base.
    ///
    /// `base` is the main line for the release, for example `ODP-3.2.x-main`. A branch that
    /// carries a component version in front of the release, such as `hf/ODP-3.5.1.3.2.3.701-2`
    /// with release `3.2.3.701-2`, is a variant of that component and is merged into the matching
    /// variant of the base, `ODP-3.2.x-main-3.5.1`. Without this, a variant would be merged into
    /// the plain main line. A branch that does not contain the release version fails the plan, so
    /// nothing is opened for a manifest that does not match the release.
    pub fn pr_plan(
        &self,
        base: &str,
        source_release_version: &str,
    ) -> Result<Vec<ManifestPrPlan>, GitError> {
        let base = required_value(base, "Base branch must not be empty")?;
        let release = required_value(
            source_release_version,
            "Source release version must not be empty",
        )?;

        let mut plan = Vec::new();
        for operation in self.source_branch_plan()? {
            let pr_base = derive_pr_base(
                &operation.component,
                &operation.source_branch,
                base,
                release,
            )?;
            validate_ref_name(&operation.component, &pr_base)?;
            // An empty sha means "merge the branch tip". Anything else must be a real commit,
            // because that is what gets merged.
            if !operation.sha.is_empty()
                && (operation.sha.len() != 40
                    || !operation.sha.bytes().all(|byte| byte.is_ascii_hexdigit()))
            {
                return Err(GitError::Other(format!(
                    "Component '{}' has an invalid commit SHA '{}'",
                    operation.component, operation.sha
                )));
            }
            plan.push(ManifestPrPlan {
                component: operation.component,
                repository: operation.repository,
                head: operation.source_branch,
                base: pr_base,
                sha: operation.sha,
            });
        }
        Ok(plan)
    }

    fn build_plan(
        &self,
        source_release_version: &str,
        new_version: &str,
        branch_prefix: Option<&str>,
        require_sha: bool,
    ) -> Result<Vec<ManifestRefPlan>, GitError> {
        let source_release_version = required_value(
            source_release_version,
            "Source release version must not be empty",
        )?;
        let new_version = required_value(new_version, "New version must not be empty")?;
        let branch_prefix = branch_prefix.map(|prefix| prefix.trim().trim_matches('/'));

        let mut plan = Vec::with_capacity(self.repos.len());
        let mut targets: HashMap<(String, String), String> = HashMap::new();

        for (component, entry) in &self.repos {
            if should_skip_manifest_component(component, entry, branch_prefix.is_some()) {
                eprintln!("Skipping component '{component}'");
                continue;
            }

            validate_entry(component, entry, require_sha)?;
            let repository = normalize_github_url(&entry.url)?;
            let source_body = entry
                .branch
                .split_once('/')
                .map_or(entry.branch.as_str(), |(_, body)| body);

            let target_body = if source_body.contains(source_release_version) {
                derive_target_body(source_body, source_release_version, new_version)
            } else if branch_prefix.is_none() && is_ambari_mpacks(component, &entry.url) {
                let ambari_version = new_version
                    .strip_prefix("ODP-AMBARI-")
                    .unwrap_or(new_version);
                format!("ODP-AMBARI-{ambari_version}")
            } else {
                return Err(GitError::Other(format!(
                    "Component '{component}' branch '{}' does not contain source release version '{source_release_version}'",
                    entry.branch
                )));
            };
            let target_ref = match branch_prefix {
                Some("") => target_body,
                Some(prefix) => format!("{prefix}/{target_body}"),
                None => format!("{target_body}-tag"),
            };
            validate_ref_name(component, &target_ref)?;

            let key = (repository.clone(), target_ref.clone());
            if let Some(existing_sha) = targets.get(&key) {
                if require_sha && existing_sha != &entry.sha {
                    return Err(GitError::Other(format!(
                        "Manifest target collision for {repository} '{target_ref}': {existing_sha} and {}",
                        entry.sha
                    )));
                }
                continue;
            }
            targets.insert(key, entry.sha.clone());
            plan.push(ManifestRefPlan {
                component: component.clone(),
                repository,
                source_branch: entry.branch.clone(),
                target_ref,
                sha: entry.sha.clone(),
            });
        }

        Ok(plan)
    }
}

fn should_skip_manifest_component(
    component: &str,
    entry: &ManifestRepository,
    creating_branches: bool,
) -> bool {
    component.eq_ignore_ascii_case("accelbuild")
        || is_odp_build_configs(component, &entry.url)
        || (creating_branches && is_ambari_mpacks(component, &entry.url))
}

fn is_odp_build_configs(component: &str, url: &str) -> bool {
    component.eq_ignore_ascii_case("odp-build-configs")
        || repository_name(&url.to_ascii_lowercase())
            .is_some_and(|name| name == "odp-build-configs" || name == "ambari-build-configs")
}

fn is_ambari_mpacks(component: &str, url: &str) -> bool {
    component.eq_ignore_ascii_case("ambari-mpacks")
        || repository_name(&url.to_ascii_lowercase()).is_some_and(|name| name == "ambari-mpacks")
}

fn repository_name(url: &str) -> Option<&str> {
    let trimmed = url.trim().trim_end_matches('/');
    let without_git = trimmed.strip_suffix(".git").unwrap_or(trimmed);
    without_git
        .rsplit(['/', ':'])
        .next()
        .filter(|name| !name.is_empty())
}

fn trim_optional(value: Option<String>) -> Option<String> {
    value.map(|value| value.trim().to_string())
}

/// `ODP-main-{x.y.z}` becomes `ODP-{x.y.z}.{new_version}`.
/// When `new_version` is a main line such as `3.4.x-main`, the reverse applies:
/// `ODP-{source}` becomes `ODP-3.4.x-main` and `ODP-{x.y.z}.{source}` becomes
/// `ODP-3.4.x-main-{x.y.z}`.
/// Every other source keeps a single replacement of `source_release_version`.
fn derive_target_body(
    source_body: &str,
    source_release_version: &str,
    new_version: &str,
) -> String {
    let odp_version = new_version.strip_prefix("ODP-").unwrap_or(new_version);
    if let Some(component_version) = source_body.strip_prefix("ODP-main-") {
        if is_dotted_version(component_version) {
            return format!("ODP-{component_version}.{odp_version}");
        }
    }
    let source_version = source_release_version
        .strip_prefix("ODP-")
        .unwrap_or(source_release_version);
    // Versioned main line (for example `ODP-3.4.x-main`) cut into a release:
    // `ODP-3.4.x-main` becomes `ODP-{new}` and `ODP-3.4.x-main-{x.y.z}`
    // becomes `ODP-{x.y.z}.{new}`.
    if source_version.ends_with("-main") && !odp_version.ends_with("-main") {
        if let Some(stacked) = source_body.strip_prefix("ODP-") {
            if stacked == source_version {
                return format!("ODP-{odp_version}");
            }
            if let Some(component_version) = stacked
                .strip_prefix(source_version)
                .and_then(|rest| rest.strip_prefix('-'))
            {
                if is_dotted_version(component_version) {
                    return format!("ODP-{component_version}.{odp_version}");
                }
            }
        }
    }
    if odp_version.ends_with("-main") {
        if let Some(stacked) = source_body.strip_prefix("ODP-") {
            if stacked == source_version {
                return format!("ODP-{odp_version}");
            }
            if let Some(component_version) = stacked
                .strip_suffix(source_version)
                .and_then(|rest| rest.strip_suffix('.'))
            {
                if is_dotted_version(component_version) {
                    return format!("ODP-{odp_version}-{component_version}");
                }
            }
        }
    }
    source_body.replacen(source_release_version, new_version, 1)
}

/// The base a component branch is merged into.
///
/// `ODP-{release}` is the plain line and goes to `base`. `ODP-{variant}.{release}` is a variant of
/// the component and goes to `{base}-{variant}`. The leading `nightly/` or `hf/` is ignored.
fn derive_pr_base(
    component: &str,
    branch: &str,
    base: &str,
    release: &str,
) -> Result<String, GitError> {
    let body = branch.split_once('/').map_or(branch, |(_, body)| body);
    let release_name = release.strip_prefix("ODP-").unwrap_or(release);

    if body == format!("ODP-{release_name}") || body == release_name {
        return Ok(base.to_string());
    }
    if let Some(variant) = body
        .strip_suffix(release_name)
        .and_then(|rest| rest.strip_suffix('.'))
    {
        let variant = variant.strip_prefix("ODP-").unwrap_or(variant);
        if is_dotted_version(variant) {
            return Ok(format!("{base}-{variant}"));
        }
    }
    Err(GitError::Other(format!(
        "Component '{component}' branch '{branch}' is neither 'ODP-{release_name}' nor a variant of it ('ODP-<version>.{release_name}'), so its base branch cannot be worked out"
    )))
}

fn is_dotted_version(value: &str) -> bool {
    let mut parts = 0usize;
    for part in value.split('.') {
        if part.is_empty() || !part.bytes().all(|byte| byte.is_ascii_digit()) {
            return false;
        }
        parts += 1;
    }
    parts >= 2
}

fn required_value<'a>(value: &'a str, message: &str) -> Result<&'a str, GitError> {
    let value = value.trim().trim_matches('/');
    if value.is_empty() {
        Err(GitError::Other(message.to_string()))
    } else {
        Ok(value)
    }
}

fn validate_entry(
    component: &str,
    entry: &ManifestRepository,
    require_sha: bool,
) -> Result<(), GitError> {
    if entry.url.is_empty() {
        return Err(GitError::Other(format!(
            "Component '{component}' has an empty repository URL"
        )));
    }
    if entry.branch.is_empty() {
        return Err(GitError::Other(format!(
            "Component '{component}' has an empty branch"
        )));
    }
    if require_sha
        && (entry.sha.len() != 40 || !entry.sha.bytes().all(|byte| byte.is_ascii_hexdigit()))
    {
        return Err(GitError::Other(format!(
            "Component '{component}' has invalid commit SHA '{}'",
            entry.sha
        )));
    }
    Ok(())
}

fn validate_ref_name(component: &str, reference: &str) -> Result<(), GitError> {
    let invalid_character = reference
        .chars()
        .any(|character| character.is_control() || " ~^:?*[\\".contains(character));
    let invalid_shape = reference.is_empty()
        || reference == "@"
        || reference.starts_with('/')
        || reference.ends_with('/')
        || reference.ends_with('.')
        || reference.ends_with(".lock")
        || reference.contains("..")
        || reference.contains("//")
        || reference.contains("@{");
    if invalid_character || invalid_shape {
        return Err(GitError::Other(format!(
            "Component '{component}' produced invalid Git reference '{reference}'"
        )));
    }
    Ok(())
}

/// Normalize GitHub HTTPS, SSH, or owner/repository syntax to an HTTPS URL.
pub fn normalize_github_url(url: &str) -> Result<String, GitError> {
    let trimmed = url.trim().trim_end_matches('/');
    let owner_repo = if let Some(path) = trimmed.strip_prefix("git@github.com:") {
        path
    } else if let Some(path) = trimmed.strip_prefix("ssh://git@github.com/") {
        path
    } else if let Some(path) = trimmed.strip_prefix("https://github.com/") {
        path
    } else if let Some(path) = trimmed.strip_prefix("http://github.com/") {
        path
    } else {
        trimmed
    };
    let owner_repo = owner_repo.strip_suffix(".git").unwrap_or(owner_repo);
    let mut parts = owner_repo.split('/');
    let owner = parts.next().unwrap_or_default();
    let repo = parts.next().unwrap_or_default();
    let valid_part = |part: &str| {
        !part.is_empty()
            && part
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte))
    };
    if !valid_part(owner) || !valid_part(repo) || parts.next().is_some() {
        return Err(GitError::InvalidRepository(url.to_string()));
    }
    Ok(format!("https://github.com/{owner}/{repo}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    const ODP_MANIFEST: &str = r#"
build_artifact_path: 3.3.6.5-1009
release_version: 3.3.6.5-1009
repos:
  hadoop:
    url: git@github.com:acceldata-io/hadoop.git
    branch: nightly/ODP-3.3.6.5
    sha: 68e511577e6e77e3f47427d05643d076bfe896ca
  hadoop-p1:
    url: git@github.com:acceldata-io/hadoop.git
    branch: " nightly/ODP-3.3.6.5 "
    sha: "68e511577e6e77e3f47427d05643d076bfe896ca "
  spark3_3_5_1:
    url: https://github.com/acceldata-io/spark3.git
    branch: nightly/ODP-3.5.1.3.3.6.5
    sha: e646270c889c18d24f4801a7c8617bf5e84527d9
  accelbuild:
    url: git@github.com:acceldata-io/accelbuild.git
    branch: main
    sha: 85eb777852fdae23fafec9d096e28d3842dcc98f
"#;

    const AMBARI_MANIFEST: &str = r#"
build_artifact_path: 3.0.0.2-1
release_version: 3.0.0.2-1
repos:
  ambari-infra:
    url: git@github.com:acceldata-io/odp-ambari-infra.git
    branch: rel/ODP-AMBARI-3.0.0.2-1
    sha: 2f596b80bbf467fedbb608f37d48bb7ebd6719a9
  ambari-mpacks:
    url: git@github.com:acceldata-io/ambari-mpacks.git
    branch: rel/ODP-AMBARI-3.0.0.2-1
    sha: 1111111111111111111111111111111111111111
  odp-build-configs:
    url: git@github.com:acceldata-io/ambari-build-configs.git
    branch: nightly/ambari-3.0.0.3
    sha: not-a-sha
"#;

    const ODP_MAIN_MANIFEST: &str = r#"
build_artifact_path: 3.3.6.6-1001
release_version: 3.3.6.6-1001
repos:
  hadoop:
    url: git@github.com:acceldata-io/hadoop.git
    branch: ODP-main
    sha: 68e511577e6e77e3f47427d05643d076bfe896ca
  spark3_3_3_3:
    url: https://github.com/acceldata-io/spark3.git
    branch: ODP-main-3.3.3
    sha: e646270c889c18d24f4801a7c8617bf5e84527d9
  spark3_3_5_1:
    url: https://github.com/acceldata-io/spark3.git
    branch: ODP-main-3.5.1
    sha: aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa
  ozone2:
    url: https://github.com/acceldata-io/ozone.git
    branch: ODP-main-2.1.0
    sha: bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb
"#;

    #[test]
    fn parses_and_normalizes_odp_manifest() {
        let manifest = ComponentManifest::from_yaml(ODP_MANIFEST).unwrap();
        assert_eq!(manifest.repos.len(), 4);
        assert_eq!(manifest.repos["hadoop-p1"].branch, "nightly/ODP-3.3.6.5");
        assert_eq!(
            normalize_github_url(&manifest.repos["hadoop"].url).unwrap(),
            "https://github.com/acceldata-io/hadoop"
        );
    }

    #[tokio::test]
    async fn loads_a_local_manifest() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("component-manifest.yaml");
        fs::write(&path, AMBARI_MANIFEST).unwrap();
        let manifest = ComponentManifest::load(path.to_str().unwrap())
            .await
            .unwrap();
        assert_eq!(manifest.repos.len(), 3);
    }

    #[test]
    fn normalizes_supported_github_url_styles() {
        for url in [
            "git@github.com:acceldata-io/hadoop.git",
            "ssh://git@github.com/acceldata-io/hadoop.git",
            "https://github.com/acceldata-io/hadoop.git",
            "acceldata-io/hadoop",
        ] {
            assert_eq!(
                normalize_github_url(url).unwrap(),
                "https://github.com/acceldata-io/hadoop"
            );
        }
    }

    #[test]
    fn derives_distinct_odp_branches_and_deduplicates_aliases() {
        let manifest = ComponentManifest::from_yaml(ODP_MANIFEST).unwrap();
        let plan = manifest.branch_plan("3.3.6.5", "3.3.6.6-1", "rel").unwrap();
        assert_eq!(plan.len(), 2);
        assert_eq!(plan[0].target_ref, "rel/ODP-3.3.6.6-1");
        assert_eq!(plan[1].target_ref, "rel/ODP-3.5.1.3.3.6.6-1");
    }

    #[test]
    fn derives_odp_tags() {
        let manifest = ComponentManifest::from_yaml(ODP_MANIFEST).unwrap();
        let plan = manifest.tag_plan("3.3.6.5", "3.3.6.6-1").unwrap();
        assert_eq!(plan[0].target_ref, "ODP-3.3.6.6-1-tag");
        assert_eq!(plan[1].target_ref, "ODP-3.5.1.3.3.6.6-1-tag");
    }

    #[test]
    fn derives_ambari_refs() {
        let manifest = ComponentManifest::from_yaml(AMBARI_MANIFEST).unwrap();
        let branch_plan = manifest
            .branch_plan("3.0.0.2-1", "3.0.0.2-2", "rel")
            .unwrap();
        let tag_plan = manifest.tag_plan("3.0.0.2-1", "3.0.0.2-2").unwrap();
        assert_eq!(branch_plan.len(), 1);
        assert_eq!(tag_plan.len(), 2);
        assert_eq!(branch_plan[0].component, "ambari-infra");
        assert_eq!(branch_plan[0].target_ref, "rel/ODP-AMBARI-3.0.0.2-2");
        assert_eq!(tag_plan[0].component, "ambari-infra");
        assert_eq!(tag_plan[0].target_ref, "ODP-AMBARI-3.0.0.2-2-tag");
        assert_eq!(tag_plan[1].component, "ambari-mpacks");
        assert_eq!(tag_plan[1].target_ref, "ODP-AMBARI-3.0.0.2-2-tag");
        assert_eq!(
            tag_plan[1].repository,
            "https://github.com/acceldata-io/ambari-mpacks"
        );
    }

    #[test]
    fn skips_ambari_mpacks_for_branches_even_when_branch_does_not_match() {
        let yaml = AMBARI_MANIFEST.replace(
            "branch: rel/ODP-AMBARI-3.0.0.2-1\n    sha: 1111111111111111111111111111111111111111",
            "branch: main\n    sha: not-a-sha",
        );
        let manifest = ComponentManifest::from_yaml(&yaml).unwrap();
        let plan = manifest
            .branch_plan("3.0.0.2-1", "3.0.0.2-2", "rel")
            .unwrap();
        assert_eq!(plan.len(), 1);
        assert!(plan.iter().all(|operation| {
            operation.component != "ambari-mpacks"
                && !operation.repository.ends_with("/ambari-mpacks")
        }));
    }

    #[test]
    fn includes_ambari_mpacks_when_creating_tags() {
        let manifest = ComponentManifest::from_yaml(AMBARI_MANIFEST).unwrap();
        let plan = manifest.tag_plan("3.0.0.2-1", "3.0.0.2-2").unwrap();
        assert!(
            plan.iter()
                .any(|operation| operation.component == "ambari-mpacks")
        );
    }

    #[test]
    fn derives_unprefixed_branches_for_empty_prefix() {
        let manifest = ComponentManifest::from_yaml(AMBARI_MANIFEST).unwrap();
        let plan = manifest
            .branch_plan("ODP-AMBARI-3.0.0.2-1", "ODP-3.4.x-main", "")
            .unwrap();
        assert_eq!(plan.len(), 1);
        assert_eq!(plan[0].component, "ambari-infra");
        assert_eq!(plan[0].target_ref, "ODP-3.4.x-main");
    }

    #[test]
    fn tags_ambari_mpacks_even_when_branch_does_not_match() {
        let yaml = AMBARI_MANIFEST.replace(
            "branch: rel/ODP-AMBARI-3.0.0.2-1\n    sha: 1111111111111111111111111111111111111111",
            "branch: ODP-3.4.x-main\n    sha: 1111111111111111111111111111111111111111",
        );
        let manifest = ComponentManifest::from_yaml(&yaml).unwrap();
        let plan = manifest.tag_plan("3.0.0.2-1", "3.0.0.2-2").unwrap();
        let mpacks = plan
            .iter()
            .find(|operation| operation.component == "ambari-mpacks")
            .unwrap();
        assert_eq!(mpacks.source_branch, "ODP-3.4.x-main");
        assert_eq!(mpacks.target_ref, "ODP-AMBARI-3.0.0.2-2-tag");
        assert_eq!(mpacks.sha, "1111111111111111111111111111111111111111");
    }

    #[test]
    fn skips_odp_build_configs_even_when_branch_does_not_match() {
        let manifest = ComponentManifest::from_yaml(AMBARI_MANIFEST).unwrap();
        let branch_plan = manifest
            .branch_plan("3.0.0.2-1", "3.0.0.2-2", "rel")
            .unwrap();
        let tag_plan = manifest.tag_plan("3.0.0.2-1", "3.0.0.2-2").unwrap();
        assert!(branch_plan.iter().all(|operation| {
            operation.component != "odp-build-configs"
                && !operation.repository.ends_with("/ambari-build-configs")
        }));
        assert!(tag_plan.iter().all(|operation| {
            operation.component != "odp-build-configs"
                && !operation.repository.ends_with("/ambari-build-configs")
        }));
    }

    #[test]
    fn skips_accelbuild_even_when_branch_does_not_match() {
        let manifest = ComponentManifest::from_yaml(ODP_MANIFEST).unwrap();
        let plan = manifest.branch_plan("3.3.6.5", "3.3.6.6-1", "rel").unwrap();
        assert!(
            plan.iter()
                .all(|operation| operation.component != "accelbuild")
        );
    }

    #[test]
    fn derives_odp_main_nightlies_with_stacked_component_versions() {
        let manifest = ComponentManifest::from_yaml(ODP_MAIN_MANIFEST).unwrap();
        let plan = manifest
            .branch_plan("ODP-main", "ODP-3.3.6.6", "nightly")
            .unwrap();
        assert_eq!(plan.len(), 4);
        assert_eq!(plan[0].source_branch, "ODP-main");
        assert_eq!(plan[0].target_ref, "nightly/ODP-3.3.6.6");
        assert_eq!(plan[1].source_branch, "ODP-main-2.1.0");
        assert_eq!(plan[1].target_ref, "nightly/ODP-2.1.0.3.3.6.6");
        assert_eq!(plan[2].source_branch, "ODP-main-3.3.3");
        assert_eq!(plan[2].target_ref, "nightly/ODP-3.3.3.3.3.6.6");
        assert_eq!(plan[3].source_branch, "ODP-main-3.5.1");
        assert_eq!(plan[3].target_ref, "nightly/ODP-3.5.1.3.3.6.6");
    }

    #[test]
    fn derives_odp_main_nightlies_when_new_version_has_no_odp_prefix() {
        let manifest = ComponentManifest::from_yaml(ODP_MAIN_MANIFEST).unwrap();
        let plan = manifest.branch_plan("main", "3.3.6.6", "nightly").unwrap();
        assert_eq!(plan[0].target_ref, "nightly/ODP-3.3.6.6");
        assert_eq!(plan[2].target_ref, "nightly/ODP-3.3.3.3.3.6.6");
    }

    #[test]
    fn derives_odp_main_tags_with_stacked_component_versions() {
        let manifest = ComponentManifest::from_yaml(ODP_MAIN_MANIFEST).unwrap();
        let plan = manifest.tag_plan("ODP-main", "ODP-3.3.6.6").unwrap();
        assert_eq!(plan[0].target_ref, "ODP-3.3.6.6-tag");
        assert_eq!(plan[2].target_ref, "ODP-3.3.3.3.3.6.6-tag");
    }

    #[test]
    fn derive_target_body_keeps_plain_odp_main_replacement() {
        assert_eq!(
            derive_target_body("ODP-main", "ODP-main", "ODP-3.3.6.6"),
            "ODP-3.3.6.6"
        );
        assert_eq!(
            derive_target_body("ODP-3.5.1.3.3.6.5", "3.3.6.5", "3.3.6.6-1"),
            "ODP-3.5.1.3.3.6.6-1"
        );
        assert_eq!(
            derive_target_body("ODP-main-3.2.x", "ODP-main", "ODP-3.3.6.6"),
            "ODP-3.3.6.6-3.2.x"
        );
    }

    #[test]
    fn derive_target_body_unstacks_component_versions_for_main_lines() {
        assert_eq!(
            derive_target_body("ODP-3.4.3.0", "3.4.3.0", "3.4.x-main"),
            "ODP-3.4.x-main"
        );
        assert_eq!(
            derive_target_body("ODP-4.3.1.3.4.3.0", "3.4.3.0", "ODP-3.4.x-main"),
            "ODP-3.4.x-main-4.3.1"
        );
        assert_eq!(
            derive_target_body("ODP-2.5.146.3.4.3.0", "3.4.3.0", "3.4.x-main"),
            "ODP-3.4.x-main-2.5.146"
        );
    }

    #[test]
    fn derive_target_body_cuts_release_from_versioned_main_line() {
        assert_eq!(
            derive_target_body("ODP-3.4.x-main", "ODP-3.4.x-main", "ODP-3.4.3.1"),
            "ODP-3.4.3.1"
        );
        assert_eq!(
            derive_target_body("ODP-3.4.x-main-4.3.1", "ODP-3.4.x-main", "ODP-3.4.3.1"),
            "ODP-4.3.1.3.4.3.1"
        );
        assert_eq!(
            derive_target_body("ODP-3.4.x-main-2.5.146", "3.4.x-main", "3.4.3.1"),
            "ODP-2.5.146.3.4.3.1"
        );
    }

    const MULTI_VERSION_MANIFEST: &str = r#"
build_artifact_path: 3.3.6.7-1001
release_version: 3.3.6.7-1001
repos:
  livy3_3_3:
    url: git@github.com:acceldata-io/livy.git
    branch: nightly/ODP-3.3.3.3.3.6.7
    sha: aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa
  livy3_5_1:
    url: git@github.com:acceldata-io/livy.git
    branch: nightly/ODP-3.5.1.3.3.6.7
    sha: bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb
  livy3_5_1_alias:
    url: https://github.com/acceldata-io/livy.git
    branch: nightly/ODP-3.5.1.3.3.6.7
    sha: bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb
  hadoop:
    url: git@github.com:acceldata-io/hadoop.git
    branch: nightly/ODP-3.3.6.7
    sha: cccccccccccccccccccccccccccccccccccccccc
  accelbuild:
    url: git@github.com:acceldata-io/accelbuild.git
    branch: main
    sha: dddddddddddddddddddddddddddddddddddddddd
"#;

    #[test]
    fn source_branch_plan_lists_every_version_of_a_repository_once() {
        let manifest = ComponentManifest::from_yaml(MULTI_VERSION_MANIFEST).unwrap();
        let plan = manifest.source_branch_plan().unwrap();
        let targets: Vec<(&str, &str)> = plan
            .iter()
            .map(|operation| (operation.repository.as_str(), operation.target_ref.as_str()))
            .collect();
        assert_eq!(
            targets,
            [
                (
                    "https://github.com/acceldata-io/hadoop",
                    "nightly/ODP-3.3.6.7"
                ),
                (
                    "https://github.com/acceldata-io/livy",
                    "nightly/ODP-3.3.3.3.3.6.7"
                ),
                (
                    "https://github.com/acceldata-io/livy",
                    "nightly/ODP-3.5.1.3.3.6.7"
                ),
            ]
        );
        assert!(
            plan.iter()
                .all(|operation| operation.target_ref == operation.source_branch)
        );
    }

    fn delete_targets(plan: &[ManifestRefPlan]) -> Vec<(&str, &str)> {
        plan.iter()
            .map(|operation| {
                (
                    operation.repository.rsplit('/').next().unwrap(),
                    operation.target_ref.as_str(),
                )
            })
            .collect()
    }

    #[test]
    fn delete_plan_without_exclusions_is_the_source_branch_plan() {
        let manifest = ComponentManifest::from_yaml(MULTI_VERSION_MANIFEST).unwrap();
        assert_eq!(
            manifest.delete_plan(&[]).unwrap(),
            manifest.source_branch_plan().unwrap()
        );
        // Blank names are ignored, so an empty job parameter excludes nothing.
        assert_eq!(
            manifest
                .delete_plan(&[String::new(), "  ".to_string()])
                .unwrap(),
            manifest.source_branch_plan().unwrap()
        );
    }

    #[test]
    fn delete_plan_leaves_out_excluded_components() {
        let manifest = ComponentManifest::from_yaml(MULTI_VERSION_MANIFEST).unwrap();
        let plan = manifest
            .delete_plan(&["hadoop".to_string(), " livy3_3_3 ".to_string()])
            .unwrap();
        assert_eq!(
            delete_targets(&plan),
            [("livy", "nightly/ODP-3.5.1.3.3.6.7")]
        );
    }

    #[test]
    fn delete_plan_keeps_a_branch_when_any_alias_of_it_is_excluded() {
        let manifest = ComponentManifest::from_yaml(MULTI_VERSION_MANIFEST).unwrap();
        // livy3_5_1 and livy3_5_1_alias are the same repository and branch.
        let plan = manifest
            .delete_plan(&["livy3_5_1_alias".to_string()])
            .unwrap();
        assert_eq!(
            delete_targets(&plan),
            [
                ("hadoop", "nightly/ODP-3.3.6.7"),
                ("livy", "nightly/ODP-3.3.3.3.3.6.7"),
            ]
        );
    }

    #[test]
    fn delete_plan_rejects_a_component_that_is_not_in_the_manifest() {
        let manifest = ComponentManifest::from_yaml(MULTI_VERSION_MANIFEST).unwrap();
        let error = manifest
            .delete_plan(&["hadop".to_string(), "hadoop".to_string()])
            .unwrap_err()
            .to_string();
        assert!(error.contains("not in the manifest: hadop."), "{error}");
        assert!(error.contains("livy3_5_1"), "{error}");
    }

    #[test]
    fn delete_plan_allows_excluding_a_component_that_is_skipped_anyway() {
        let manifest = ComponentManifest::from_yaml(MULTI_VERSION_MANIFEST).unwrap();
        let plan = manifest.delete_plan(&["accelbuild".to_string()]).unwrap();
        assert_eq!(plan, manifest.source_branch_plan().unwrap());
    }

    #[test]
    fn delete_plan_fails_when_everything_is_excluded() {
        let manifest = ComponentManifest::from_yaml(MULTI_VERSION_MANIFEST).unwrap();
        let all: Vec<String> = ["hadoop", "livy3_3_3", "livy3_5_1"]
            .map(String::from)
            .to_vec();
        assert!(manifest.delete_plan(&all).is_err());
    }

    #[test]
    fn pr_plan_sends_each_variant_to_its_own_base() {
        let manifest = ComponentManifest::from_yaml(MULTI_VERSION_MANIFEST).unwrap();
        let plan = manifest.pr_plan("ODP-main", "3.3.6.7").unwrap();
        let pairs: Vec<(&str, &str, &str)> = plan
            .iter()
            .map(|pr| {
                (
                    pr.repository.rsplit('/').next().unwrap(),
                    pr.head.as_str(),
                    pr.base.as_str(),
                )
            })
            .collect();
        assert_eq!(
            pairs,
            [
                ("hadoop", "nightly/ODP-3.3.6.7", "ODP-main"),
                ("livy", "nightly/ODP-3.3.3.3.3.6.7", "ODP-main-3.3.3"),
                ("livy", "nightly/ODP-3.5.1.3.3.6.7", "ODP-main-3.5.1"),
            ]
        );
    }

    #[test]
    fn pr_plan_handles_hotfix_branches_and_a_versioned_main() {
        let yaml = "repos:\n  spark3:\n    url: git@github.com:acceldata-io/spark3.git\n    branch: hf/ODP-3.2.3.701-2\n  spark3_3_5_1:\n    url: git@github.com:acceldata-io/spark3.git\n    branch: hf/ODP-3.5.1.3.2.3.701-2\n";
        let manifest = ComponentManifest::from_yaml(yaml).unwrap();
        let plan = manifest.pr_plan("ODP-3.2.x-main", "3.2.3.701-2").unwrap();
        let bases: Vec<&str> = plan.iter().map(|pr| pr.base.as_str()).collect();
        assert_eq!(bases, ["ODP-3.2.x-main", "ODP-3.2.x-main-3.5.1"]);
    }

    #[test]
    fn pr_plan_rejects_a_branch_that_is_not_part_of_the_release() {
        let manifest = ComponentManifest::from_yaml(MULTI_VERSION_MANIFEST).unwrap();
        let error = manifest.pr_plan("ODP-main", "3.3.6.8").unwrap_err();
        assert!(error.to_string().contains("cannot be worked out"));
    }

    #[test]
    fn pr_plan_keeps_the_manifest_commit_of_each_head() {
        let manifest = ComponentManifest::from_yaml(MULTI_VERSION_MANIFEST).unwrap();
        let plan = manifest.pr_plan("ODP-main", "3.3.6.7").unwrap();
        assert_eq!(plan[0].sha, "cccccccccccccccccccccccccccccccccccccccc");
        assert_eq!(plan[1].sha, "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
    }

    #[test]
    fn pr_plan_rejects_a_malformed_sha_but_allows_a_missing_one() {
        let manifest = ComponentManifest::from_yaml(
            &MULTI_VERSION_MANIFEST
                .replace("cccccccccccccccccccccccccccccccccccccccc", "not-a-sha"),
        )
        .unwrap();
        assert!(manifest.pr_plan("ODP-main", "3.3.6.7").is_err());

        let without_shas = ComponentManifest::from_yaml(
            &MULTI_VERSION_MANIFEST
                .lines()
                .filter(|line| !line.trim_start().starts_with("sha:"))
                .collect::<Vec<_>>()
                .join("\n"),
        )
        .unwrap();
        let plan = without_shas.pr_plan("ODP-main", "3.3.6.7").unwrap();
        assert!(plan.iter().all(|operation| operation.sha.is_empty()));
    }

    #[test]
    fn pr_plan_requires_a_base_and_a_release() {
        let manifest = ComponentManifest::from_yaml(MULTI_VERSION_MANIFEST).unwrap();
        assert!(manifest.pr_plan("", "3.3.6.7").is_err());
        assert!(manifest.pr_plan("ODP-main", " ").is_err());
    }

    #[test]
    fn source_branch_plan_skips_excluded_components() {
        let manifest = ComponentManifest::from_yaml(AMBARI_MANIFEST).unwrap();
        let plan = manifest.source_branch_plan().unwrap();
        assert_eq!(plan.len(), 1);
        assert_eq!(plan[0].component, "ambari-infra");
    }

    #[test]
    fn editing_in_place_does_not_need_commit_shas() {
        let yaml = ODP_MANIFEST.replace("68e511577e6e77e3f47427d05643d076bfe896ca", "not-a-sha");
        let manifest = ComponentManifest::from_yaml(&yaml).unwrap();
        assert!(manifest.source_branch_plan().is_ok());
        assert!(
            manifest
                .edit_branch_plan("3.3.6.5", "3.3.6.6-1", "rel")
                .is_ok()
        );
        // Creating refs still requires a valid SHA.
        assert!(manifest.branch_plan("3.3.6.5", "3.3.6.6-1", "rel").is_err());
        assert!(manifest.tag_plan("3.3.6.5", "3.3.6.6-1").is_err());
    }

    #[test]
    fn a_manifest_without_shas_can_edit_but_not_create() {
        let yaml = "repos:\n  livy:\n    url: git@github.com:acceldata-io/livy.git\n    branch: nightly/ODP-3.3.6.5\n";
        let manifest = ComponentManifest::from_yaml(yaml).unwrap();
        let plan = manifest.source_branch_plan().unwrap();
        assert_eq!(plan[0].target_ref, "nightly/ODP-3.3.6.5");
        assert!(
            manifest
                .branch_plan("3.3.6.5", "3.3.6.6", "nightly")
                .is_err()
        );
    }

    #[test]
    fn derived_branch_plan_covers_every_version_in_one_pass() {
        let manifest = ComponentManifest::from_yaml(MULTI_VERSION_MANIFEST).unwrap();
        let plan = manifest
            .branch_plan("3.3.6.7", "3.3.6.8", "nightly")
            .unwrap();
        let targets: Vec<&str> = plan
            .iter()
            .map(|operation| operation.target_ref.as_str())
            .collect();
        assert_eq!(
            targets,
            [
                "nightly/ODP-3.3.6.8",
                "nightly/ODP-3.3.3.3.3.6.8",
                "nightly/ODP-3.5.1.3.3.6.8",
            ]
        );
    }

    #[test]
    fn rejects_unmatched_source_version() {
        let manifest = ComponentManifest::from_yaml(AMBARI_MANIFEST).unwrap();
        let error = manifest
            .branch_plan("3.3.6.5", "3.3.6.6-1", "rel")
            .unwrap_err();
        assert!(error.to_string().contains("does not contain"));
    }

    #[test]
    fn rejects_invalid_sha() {
        let yaml = ODP_MANIFEST.replace("68e511577e6e77e3f47427d05643d076bfe896ca", "not-a-sha");
        let manifest = ComponentManifest::from_yaml(&yaml).unwrap();
        assert!(manifest.branch_plan("3.3.6.5", "3.3.6.6-1", "rel").is_err());
    }

    #[test]
    fn rejects_target_collisions_with_different_shas() {
        let yaml = ODP_MANIFEST.replace(
            "sha: \"68e511577e6e77e3f47427d05643d076bfe896ca \"",
            "sha: 1111111111111111111111111111111111111111",
        );
        let manifest = ComponentManifest::from_yaml(&yaml).unwrap();
        let error = manifest
            .branch_plan("3.3.6.5", "3.3.6.6-1", "rel")
            .unwrap_err();
        assert!(error.to_string().contains("collision"));
    }
}
